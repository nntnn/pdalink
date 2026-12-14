package dev.pdalink.prototype;

import org.json.JSONException;
import org.json.JSONObject;

import java.io.Closeable;
import java.io.IOException;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.SocketTimeoutException;
import java.nio.ByteBuffer;
import java.nio.channels.SelectionKey;
import java.nio.channels.Selector;
import java.nio.channels.SocketChannel;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.Iterator;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ArrayBlockingQueue;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.FutureTask;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;

final class ProductUsbNio implements Closeable {
    interface Egress {
        boolean hasPreferredNetwork();
        InetAddress[] resolve(String host, boolean fallback) throws IOException;
        void bind(SocketChannel socket, boolean fallback) throws IOException;

        default void connected(boolean fallback) {
        }

        default InetSocketAddress endpoint(InetAddress address, int port) {
            return new InetSocketAddress(address, port);
        }
    }

    interface Clock {
        long nanoTime();
    }

    interface Accounting {
        Session begin(ConnectTarget target);

        interface Session {
            void record(boolean upstream, int count);
            void finish();
        }

        Session UNTRACKED = new Session() {
            @Override public void record(boolean upstream, int count) {}
            @Override public void finish() {}
        };
        Accounting NONE = target -> UNTRACKED;
    }

    interface FrameHandler {
        void accept(ProductUsbFrames.Frame frame) throws IOException, JSONException;
    }

    interface FrameWriter {
        void send(byte[] frame) throws IOException;
    }

    static final int DNS_WORKERS = 8;
    static final long OPEN_TIMEOUT = TimeUnit.SECONDS.toNanos(15);
    static final long HALF_CLOSE_TIMEOUT = TimeUnit.SECONDS.toNanos(60);
    static final long IDLE_TIMEOUT = TimeUnit.MINUTES.toNanos(60);
    private static final long ADDRESS_TIMEOUT = TimeUnit.MILLISECONDS.toNanos(ConnectTarget.CONNECT_TIMEOUT_MS);
    private static final int COMMAND_BATCH = 64;
    private static final int QUEUE_TIMEOUT_SECS = 3;

    // Android DNS may continue after interruption. Keep even that work bounded across USB reconnects.
    private static final ThreadPoolExecutor DNS = new ThreadPoolExecutor(
            DNS_WORKERS, DNS_WORKERS, 15, TimeUnit.SECONDS,
            new ArrayBlockingQueue<>(ProductUsbMux.MAX_STREAMS),
            task -> thread(task, "PdaLinkProductUsbDns"));

    static {
        DNS.allowCoreThreadTimeOut(true);
    }

    private final Selector selector;
    private final Clock clock;
    private final Accounting accounting;
    private final FrameHandler handle;
    private final FrameWriter write;
    private final Runnable stopped;
    private final Thread worker;
    private final AtomicBoolean closing = new AtomicBoolean();
    private final ArrayBlockingQueue<ProductUsbFrames.Frame> inbox =
            new ArrayBlockingQueue<>(ProductUsbMux.MAX_STREAMS);

    // All stream, socket and buffer state below belongs to the selector thread.
    private final Map<Integer, Stream> streams = new HashMap<>();
    private final List<Stream> active = new ArrayList<>();
    private final ByteBuffer scratch = ByteBuffer.allocate(ProductUsbFrames.DATA_SIZE);

    ProductUsbNio(Clock clock, FrameHandler handle, FrameWriter write, Runnable stopped,
            Accounting accounting) throws IOException {
        this.clock = clock;
        this.accounting = accounting;
        this.handle = handle;
        this.write = write;
        this.stopped = stopped;
        selector = Selector.open();
        worker = thread(this::run, "PdaLinkProductUsbSelector");
    }

    static Thread thread(Runnable task, String name) {
        Thread thread = new Thread(task, name);
        thread.setDaemon(true);
        return thread;
    }

    void start() {
        worker.start();
    }

    void submit(ProductUsbFrames.Frame frame) throws IOException {
        try {
            if (!inbox.offer(frame, QUEUE_TIMEOUT_SECS, TimeUnit.SECONDS)) {
                throw new IOException("Product USB input queue timed out");
            }
            selector.wakeup();
        } catch (InterruptedException ex) {
            Thread.currentThread().interrupt();
            throw new IOException("Product USB input interrupted", ex);
        }
    }

    private void run() {
        try {
            while (!closing.get()) {
                for (int i = 0; i < COMMAND_BATCH && !closing.get(); i++) {
                    ProductUsbFrames.Frame frame = inbox.poll();
                    if (frame == null) {
                        break;
                    }
                    handle.accept(frame);
                }
                long wait = advanceStreams();
                if (!inbox.isEmpty() || wait <= 0) {
                    selector.selectNow();
                } else if (wait == Long.MAX_VALUE) {
                    selector.select();
                } else {
                    selector.select(Math.max(1, TimeUnit.NANOSECONDS.toMillis(wait)));
                }
                Iterator<SelectionKey> ready = selector.selectedKeys().iterator();
                while (ready.hasNext() && !closing.get()) {
                    SelectionKey key = ready.next();
                    ready.remove();
                    if (key.isValid()) {
                        ((Stream) key.attachment()).onReady(key);
                    }
                }
            }
        } catch (IOException | JSONException ex) {
            // Closing the mux releases both USB pumps and lets the bridge retry.
        } finally {
            clearStreams();
            inbox.clear();
            try {
                selector.close();
            } catch (IOException ignored) {
            }
            stopped.run();
        }
    }

    private long advanceStreams() throws IOException, JSONException {
        long wait = Long.MAX_VALUE;
        long now = clock.nanoTime();
        active.addAll(streams.values());
        for (Stream stream : active) {
            stream.advance(now);
            if (streams.containsKey(stream.id)) {
                wait = Math.min(wait, stream.deadline() - now);
            }
        }
        active.clear();
        return wait;
    }

    void open(int id, ConnectTarget target, Egress egress, int limit, int window)
            throws IOException, JSONException {
        if (streams.size() >= limit) {
            error(id, "too many open streams");
            return;
        }
        Stream stream = new Stream(id, target, egress, window);
        streams.put(id, stream);
        try {
            DestinationPolicy.checkLiteral(target.host);
        } catch (DestinationPolicy.BlockedDestinationException ex) {
            stream.reset("destination blocked");
            return;
        }
        stream.resolve(!egress.hasPreferredNetwork());
    }

    void receive(ProductUsbFrames.Frame frame) throws IOException, JSONException {
        Stream stream = streams.get(frame.id);
        if (stream == null) {
            return; // Frames already in flight after close or reset.
        }
        if (frame.binaryBody != null) {
            stream.receiveData(frame);
            return;
        }
        switch (frame.type) {
            case "stream-window":
                stream.receiveWindow(ProductUsbFrames.protocolInteger(frame.fields, "credit"));
                break;
            case "stream-close":
                stream.receiveFin();
                break;
            case "stream-error":
                stream.finish();
                break;
            default:
                stream.reset("unexpected stream frame");
        }
    }

    void clearStreams() {
        for (Stream stream : streams.values()) {
            stream.dispose();
        }
        streams.clear();
    }

    @Override
    public void close() {
        closing.set(true);
        selector.wakeup();
    }

    private void error(int id, String reason) throws IOException, JSONException {
        send("stream-error", id, new JSONObject().put("reason", reason));
    }

    private void send(String type, int id, JSONObject fields) throws IOException {
        write.send(ProductUsbFrames.control(type, id, fields, ""));
    }

    private final class Stream {
        final int id;
        final ConnectTarget target;
        final Egress egress;
        final int window;
        final Accounting.Session account;
        final long openDeadline = clock.nanoTime() + OPEN_TIMEOUT;

        FutureTask<List<InetAddress>> lookup;
        Iterator<InetAddress> addresses;
        boolean fallback;
        long addressDeadline;
        SocketChannel socket;
        SelectionKey key;
        boolean opened;
        boolean receivedFin;
        boolean sentFin;
        boolean outputShutdown;
        long lastProgress;
        long halfCloseDeadline;
        int sendCredit;
        byte[] pending;
        int readAt;
        int buffered;

        Stream(int id, ConnectTarget target, Egress egress, int window) {
            this.id = id;
            this.target = target;
            this.egress = egress;
            this.window = window;
            account = accounting.begin(target);
            sendCredit = window;
        }

        void resolve(boolean routeFallback) throws IOException, JSONException {
            fallback = routeFallback;
            lookup = new FutureTask<List<InetAddress>>(() ->
                    DestinationPolicy.publicAddresses(target.host, egress.resolve(target.host, routeFallback))) {
                @Override
                protected void done() {
                    if (!closing.get()) {
                        selector.wakeup();
                    }
                }
            };
            try {
                DNS.execute(lookup);
            } catch (RejectedExecutionException ex) {
                reset("DNS queue full");
            }
        }

        long deadline() {
            if (opened) {
                long idleDeadline = lastProgress + IDLE_TIMEOUT;
                return receivedFin || sentFin ? Math.min(idleDeadline, halfCloseDeadline) : idleDeadline;
            }
            return socket == null ? openDeadline : Math.min(openDeadline, addressDeadline);
        }

        void advance(long now) throws IOException, JSONException {
            if (opened) {
                if ((receivedFin || sentFin) && now - halfCloseDeadline >= 0) {
                    reset("half-close timeout");
                } else if (now - lastProgress >= IDLE_TIMEOUT) {
                    reset("idle timeout");
                }
            } else if (now - openDeadline >= 0) {
                reset("open timeout");
            } else if (lookup != null && lookup.isDone()) {
                FutureTask<List<InetAddress>> completed = lookup;
                lookup = null;
                try {
                    addresses = completed.get().iterator();
                } catch (ExecutionException ex) {
                    Throwable cause = ex.getCause();
                    routeFailed(cause instanceof IOException ? (IOException) cause : new IOException(cause));
                    return;
                } catch (InterruptedException ex) {
                    Thread.currentThread().interrupt();
                    throw new IOException("Product USB selector interrupted", ex);
                }
                nextAddress(null);
            } else if (socket != null && now - addressDeadline >= 0) {
                nextAddress(new SocketTimeoutException("connect timeout"));
            }
        }

        void nextAddress(IOException last) throws IOException, JSONException {
            closeSocket();
            while (addresses.hasNext()) {
                if (clock.nanoTime() - openDeadline >= 0) {
                    reset("open timeout");
                    return;
                }
                InetAddress address = addresses.next();
                try {
                    socket = SocketChannel.open();
                    socket.configureBlocking(false);
                    socket.socket().setTcpNoDelay(true);
                    egress.bind(socket, fallback);
                } catch (IOException | SecurityException ex) {
                    routeFailed(ex instanceof IOException ? (IOException) ex : new IOException(ex));
                    return;
                }
                boolean connected;
                try {
                    addressDeadline = clock.nanoTime() + ADDRESS_TIMEOUT;
                    connected = socket.connect(egress.endpoint(address, target.port));
                    key = socket.register(selector, connected ? 0 : SelectionKey.OP_CONNECT, this);
                } catch (IOException ex) {
                    last = ex;
                    closeSocket();
                    continue;
                }
                if (connected) {
                    onConnected();
                }
                return;
            }
            routeFailed(last);
        }

        void routeFailed(IOException failure) throws IOException, JSONException {
            closeSocket();
            if (!fallback && DestinationPolicy.shouldRetryOnDefaultNetwork(failure)) {
                resolve(true);
            } else {
                reset(failure instanceof DestinationPolicy.BlockedDestinationException
                        ? "destination blocked" : "upstream connect failed");
            }
        }

        void onReady(SelectionKey ready) throws IOException, JSONException {
            if (ready.isConnectable()) {
                long now = clock.nanoTime();
                if (now - deadline() >= 0) {
                    advance(now);
                    return;
                }
                try {
                    if (!socket.finishConnect()) {
                        return;
                    }
                } catch (IOException ex) {
                    nextAddress(ex);
                    return;
                }
                onConnected();
                return;
            }
            try {
                if (ready.isReadable() && !sentFin && sendCredit > 0) {
                    readSocket();
                }
                if (ready.isValid() && ready.isWritable() && buffered > 0) {
                    writeSocket();
                }
            } catch (IOException ex) {
                reset("upstream stream failed");
            }
        }

        void onConnected() throws IOException {
            opened = true;
            lastProgress = clock.nanoTime();
            egress.connected(fallback);
            send("stream-opened", id, new JSONObject());
            updateInterest();
        }

        void readSocket() throws IOException {
            scratch.clear();
            scratch.limit(Math.min(sendCredit, scratch.capacity()));
            int count = socket.read(scratch);
            if (count > 0) {
                sendCredit -= count;
                lastProgress = clock.nanoTime();
                write.send(ProductUsbFrames.data(id, scratch.array(), count));
                account.record(false, count);
            } else if (count < 0) {
                beginHalfClose();
                sentFin = true;
                send("stream-close", id, new JSONObject());
                if (outputShutdown) {
                    finish();
                    return;
                }
            }
            updateInterest();
        }

        void writeSocket() throws IOException, JSONException {
            int length = Math.min(ProductUsbFrames.DATA_SIZE, Math.min(buffered, window - readAt));
            int count = socket.write(ByteBuffer.wrap(pending, readAt, length));
            if (count > 0) {
                readAt = (readAt + count) % window;
                buffered -= count;
                lastProgress = clock.nanoTime();
                account.record(true, count);
                send("stream-window", id, new JSONObject().put("credit", count));
            }
            if (buffered == 0 && receivedFin) {
                completeOutput();
            } else {
                updateInterest();
            }
        }

        void receiveData(ProductUsbFrames.Frame frame) throws IOException, JSONException {
            int count = frame.dataLength();
            if (!opened || receivedFin || count > window - buffered) {
                reset("invalid receive window");
                return;
            }
            if (pending == null) {
                pending = new byte[window];
            }
            int writeAt = (readAt + buffered) % window;
            int first = Math.min(count, window - writeAt);
            frame.copyData(0, pending, writeAt, first);
            frame.copyData(first, pending, 0, count - first);
            buffered += count;
            updateInterest();
        }

        void receiveWindow(int count) throws IOException, JSONException {
            if (!opened || count <= 0 || count > window - sendCredit) {
                reset("invalid send window");
                return;
            }
            sendCredit += count;
            updateInterest();
        }

        void receiveFin() throws IOException, JSONException {
            if (!opened) {
                reset("FIN before open");
                return;
            }
            if (!receivedFin) {
                beginHalfClose();
                receivedFin = true;
                if (buffered == 0) {
                    completeOutput();
                }
            }
        }

        void completeOutput() throws IOException, JSONException {
            try {
                socket.socket().shutdownOutput();
            } catch (IOException ex) {
                reset("upstream half-close failed");
                return;
            }
            outputShutdown = true;
            if (sentFin) {
                finish();
            } else {
                updateInterest();
            }
        }

        void beginHalfClose() {
            if (!receivedFin && !sentFin) {
                halfCloseDeadline = clock.nanoTime() + HALF_CLOSE_TIMEOUT;
            }
        }

        void updateInterest() {
            int interests = !sentFin && sendCredit > 0 ? SelectionKey.OP_READ : 0;
            if (buffered > 0) {
                interests |= SelectionKey.OP_WRITE;
            }
            key.interestOps(interests);
        }

        void reset(String reason) throws IOException, JSONException {
            finish();
            error(id, reason);
        }

        void finish() {
            streams.remove(id);
            dispose();
        }

        void dispose() {
            if (lookup != null) {
                lookup.cancel(true);
                DNS.remove(lookup);
                lookup = null;
            }
            closeSocket();
            pending = null;
            account.finish();
        }

        void closeSocket() {
            if (key != null) {
                key.cancel();
                key = null;
            }
            if (socket != null) {
                try {
                    socket.close();
                } catch (IOException ignored) {
                }
                socket = null;
            }
        }
    }
}
