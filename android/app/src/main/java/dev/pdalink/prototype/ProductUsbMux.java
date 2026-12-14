package dev.pdalink.prototype;

import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

import java.io.BufferedInputStream;
import java.io.ByteArrayOutputStream;
import java.io.Closeable;
import java.io.DataInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ArrayBlockingQueue;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.Semaphore;
import java.util.concurrent.SynchronousQueue;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.regex.Pattern;

final class ProductUsbMux implements Closeable {
    interface HostTrust {
        boolean isTrusted(String fingerprint);
        void requestApproval(String fingerprint, String hostName);

        default void negotiated(int version, int maxStreams, int windowBytes) {}
    }

    interface PayloadEncoder {
        String encode(byte[] payload);
    }

    static final String CAPABILITY = "connect-mux-v1";
    static final int MAX_STREAMS = 256;
    static final int MUX_VERSION = 2;
    static final int V2_CREDIT = 128 * 1024;
    static final int CREDIT = 256 * 1024;
    private static final int LEGACY_MAX_STREAMS = 64;
    private static final int WRITE_QUEUE_TIMEOUT_SECS = 3;
    private static final int CONNECT_TIMEOUT_MS = 10_000;
    private static final int CONNECT_HEADER_LIMIT = 8192;
    private static final Pattern HOST_ID = Pattern.compile("[A-Za-z0-9.:_-]{1,128}");
    private static final Pattern AUTHORITY = Pattern.compile(
            "(?:[A-Za-z0-9_.-]{1,253}|\\[[0-9A-Fa-f:.]{1,45}\\]):[0-9]{1,5}");
    private static final ThreadPoolExecutor BUNDLE_IO = new ThreadPoolExecutor(
            1, 1, 15, TimeUnit.SECONDS, new ArrayBlockingQueue<>(1),
            task -> ProductUsbNio.thread(task, "PdaLinkProductUsbBundle"));

    static {
        BUNDLE_IO.allowCoreThreadTimeOut(true);
    }

    interface EgressFactory {
        ProductUsbNio.Egress snapshot();
    }

    private static final class Outgoing {
        final byte[] bytes;
        final int generation;
        final boolean bundle;

        Outgoing(byte[] bytes, int generation, boolean bundle) {
            this.bytes = bytes;
            this.generation = generation;
            this.bundle = bundle;
        }
    }

    private static final class BundleSession {
        final int helloId;
        final int generation;

        BundleSession(int helloId, int generation) {
            this.helloId = helloId;
            this.generation = generation;
        }
    }

    private final DataInputStream input;
    private final OutputStream output;
    private final Closeable link;
    private final int proxyPort;
    private final HostTrust trust;
    private final PayloadEncoder encodePayload;
    private final EgressFactory egress;
    private final ProductUsbNio.Clock clock;
    private final ProductUsbNio.Accounting accounting;
    private final ProductHostBundle hostBundle;
    private final ArrayBlockingQueue<Outgoing> outgoing;
    private final Semaphore ordinaryOutputSlots = new Semaphore(MAX_STREAMS);
    private final AtomicBoolean bundleBusy = new AtomicBoolean();
    private volatile BundleSession bundleSession;
    private volatile ProductUsbNio nio;
    private volatile Thread writer;
    private final AtomicBoolean closed = new AtomicBoolean();
    private final Object writeLock = new Object();
    private final Map<Integer, Tunnel> streams = new HashMap<>();
    private final ExecutorService workers = new ThreadPoolExecutor(
            0, 2 * LEGACY_MAX_STREAMS, 15, TimeUnit.SECONDS, new SynchronousQueue<>(), task -> {
                Thread worker = new Thread(task, "PdaLinkProductUsbStream");
                worker.setDaemon(true);
                return worker;
            });
    private volatile int generation;
    private boolean muxApproved;
    private boolean legacyApproved;
    private int lastStreamId;
    private int streamLimit = LEGACY_MAX_STREAMS;
    private int window = CREDIT;

    ProductUsbMux(
            InputStream input,
            OutputStream output,
            Closeable link,
            int proxyPort,
            HostTrust trust,
            PayloadEncoder encodePayload) {
        this(input, output, link, proxyPort, trust, encodePayload, null, System::nanoTime);
    }

    ProductUsbMux(
            InputStream input, OutputStream output, Closeable link, int proxyPort,
            HostTrust trust, PayloadEncoder encodePayload, ProductUsbNio.Egress egress) {
        this(input, output, link, proxyPort, trust, encodePayload, () -> egress, System::nanoTime);
    }

    ProductUsbMux(
            InputStream input, OutputStream output, Closeable link, int proxyPort,
            HostTrust trust, PayloadEncoder encodePayload, EgressFactory egress, ProductUsbNio.Clock clock) {
        this(input, output, link, proxyPort, trust, encodePayload, egress, clock, ProductUsbNio.Accounting.NONE);
    }

    ProductUsbMux(
            InputStream input, OutputStream output, Closeable link, int proxyPort,
            HostTrust trust, PayloadEncoder encodePayload, EgressFactory egress, ProductUsbNio.Clock clock,
            ProductUsbNio.Accounting accounting) {
        this(input, output, link, proxyPort, trust, encodePayload, egress, clock, accounting, null);
    }

    ProductUsbMux(
            InputStream input, OutputStream output, Closeable link, int proxyPort,
            HostTrust trust, PayloadEncoder encodePayload, EgressFactory egress, ProductUsbNio.Clock clock,
            ProductUsbNio.Accounting accounting, ProductHostBundle hostBundle) {
        this.input = ProductUsbFrames.bufferedSource(input);
        this.output = output;
        this.link = link;
        this.proxyPort = proxyPort;
        this.trust = trust;
        this.encodePayload = encodePayload;
        this.egress = egress;
        this.clock = clock;
        this.accounting = accounting;
        this.hostBundle = hostBundle;
        outgoing = egress == null ? null : new ArrayBlockingQueue<>(MAX_STREAMS + 1);
    }

    void serve() throws IOException {
        try {
            if (egress != null) {
                nio = new ProductUsbNio(clock, this::dispatch, this::queueNioFrame, this::close, accounting);
                nio.start();
                writer = ProductUsbNio.thread(this::pumpUsbWrites, "PdaLinkProductUsbWriter");
                writer.start();
            }
            JSONObject ready = new JSONObject().put("version", 1).put("state", "ready");
            control("device-ready", 0, ready, "", null, generation);
            while (!closed.get()) {
                ProductUsbFrames.Frame frame = ProductUsbFrames.read(input);
                if (frame.bundle != null) {
                    requestBundle(frame.bundle);
                } else if (nio == null) {
                    dispatch(frame);
                } else {
                    nio.submit(frame);
                }
            }
        } catch (JSONException ex) {
            throw new IOException("Invalid Product USB control fields");
        } finally {
            close();
            if (nio != null) {
                nio.close();
            }
        }
    }

    boolean isClosed() {
        return closed.get();
    }

    private void dispatch(ProductUsbFrames.Frame frame) throws IOException, JSONException {
        if (frame.binaryBody == null && "hello".equals(frame.type)) {
            hello(frame);
            return;
        }
        if (frame.id <= 0) {
            throw new IOException("Invalid Product USB control stream ID");
        }
        if (frame.binaryBody == null && "stream-open".equals(frame.type)) {
            open(frame);
            return;
        }

        if (nio != null) {
            nio.receive(frame);
            return;
        }

        Tunnel tunnel;
        synchronized (streams) {
            tunnel = streams.get(frame.id);
        }
        if (tunnel == null) {
            // DATA, WINDOW and FIN already in flight can arrive after a reset.
            return;
        }

        if (frame.binaryBody != null) {
            if (!tunnel.receive(frame)) {
                tunnel.reset("invalid receive window");
            }
            return;
        }
        switch (frame.type) {
            case "stream-window":
                if (!tunnel.addCredit(ProductUsbFrames.protocolInteger(frame.fields, "credit"))) {
                    tunnel.reset("invalid send window");
                }
                break;
            case "stream-close":
                tunnel.receiveFin();
                break;
            case "stream-error":
                tunnel.finish();
                break;
            default:
                tunnel.reset("unexpected stream frame");
                break;
        }
    }

    private void hello(ProductUsbFrames.Frame frame) throws IOException, JSONException {
        bundleSession = null;
        if (nio == null) {
            clearStreams();
        } else {
            generation++;
            nio.clearStreams();
        }
        boolean muxRequested = hasCapability(frame.fields.optJSONArray("capabilities"), CAPABILITY);
        lastStreamId = frame.id;
        String fingerprint = frame.fields.optString("fingerprint", "").trim();
        String hostName = frame.fields.optString("host_name", "");
        if (!HOST_ID.matcher(hostName).matches()) {
            hostName = "unknown";
        }
        boolean hasIdentity = HOST_ID.matcher(fingerprint).matches() && !"unknown".equals(fingerprint);
        // A legacy PAC-only approval does not grant access to the CONNECT mux.
        String approvalId = muxRequested ? CAPABILITY + "." + fingerprint : fingerprint;
        boolean approved = hasIdentity && trust.isTrusted(approvalId);
        muxApproved = muxRequested && approved;
        legacyApproved = approved;
        JSONArray capabilities = new JSONArray().put("proxy-pac");
        if (muxRequested) {
            capabilities.put(CAPABILITY);
        }
        JSONObject reply = new JSONObject()
                .put("version", 1)
                .put("permission", "granted")
                .put("host_trust", approved ? "trusted" : "untrusted")
                .put("fingerprint", hasIdentity ? fingerprint : "")
                .put("capabilities", capabilities);
        int peerLimit = ProductUsbFrames.protocolInteger(frame.fields, "max_streams");
        boolean version2 = nio != null && muxRequested
                && ProductUsbFrames.protocolInteger(frame.fields, "mux_version") == MUX_VERSION
                && peerLimit >= 3;
        streamLimit = version2 ? Math.min(MAX_STREAMS, peerLimit) : LEGACY_MAX_STREAMS;
        window = version2 ? V2_CREDIT : CREDIT;
        if (version2) {
            reply.put("mux_version", MUX_VERSION).put("max_streams", MAX_STREAMS);
        }
        if (muxApproved && hostBundle != null) {
            reply.put("host_bundle", hostBundle.offer());
            if (frame.id > 0 && ProductUsbFrames.protocolInteger(frame.fields, "host_bundle_protocol") == 1) {
                bundleSession = new BundleSession(frame.id, generation);
            }
        }
        control("hello", frame.id, reply, "", null, generation);
        if (muxApproved) {
            trust.negotiated(version2 ? MUX_VERSION : 1, streamLimit, window);
        }
        if (hasIdentity && !approved) {
            trust.requestApproval(approvalId, hostName);
        }
    }

    private void requestBundle(ProductUsbFrames.BundleFrame request) {
        BundleSession session = bundleSession;
        if (request.kind != ProductUsbFrames.BUNDLE_GET || session == null
                || request.helloId != session.helloId || !bundleBusy.compareAndSet(false, true)) {
            return;
        }
        try {
            BUNDLE_IO.execute(() -> answerBundle(request, session.generation));
        } catch (RejectedExecutionException ex) {
            bundleBusy.set(false);
        }
    }

    private void answerBundle(ProductUsbFrames.BundleFrame request, int session) {
        boolean releaseSlot = true;
        try {
            if (closed.get() || generation != session) {
                return;
            }
            byte[] response = hostBundle.respond(request);
            if (outgoing == null) {
                bundleBusy.set(false);
                releaseSlot = false;
                writeNow(response, null, session);
            } else if (!closed.get() && generation == session) {
                // The worker owns the reserved output slot until the writer dequeues it.
                releaseSlot = !outgoing.offer(new Outgoing(response, session, true));
            }
        } catch (IOException ignored) {
            // writeNow closes the mux after a broken write.
        } finally {
            if (releaseSlot) {
                bundleBusy.set(false);
            }
        }
    }

    private static boolean hasCapability(JSONArray capabilities, String wanted) {
        if (capabilities != null) {
            for (int i = 0; i < capabilities.length(); i++) {
                if (wanted.equals(capabilities.optString(i))) {
                    return true;
                }
            }
        }
        return false;
    }

    private void open(ProductUsbFrames.Frame frame) throws IOException, JSONException {
        if (!legacyApproved) {
            error(frame.id, "host approval required", generation);
            return;
        }
        if (muxApproved) {
            if (frame.id <= lastStreamId) {
                return;
            }
            lastStreamId = frame.id;
        }
        switch (frame.fields.optString("target")) {
            case "proxy-pac":
                reply(frame.id, "function FindProxyForURL(url, host) { return \"PROXY 127.0.0.1:"
                        + proxyPort + "; DIRECT\"; }");
                break;
            case "health":
                if (muxApproved) {
                    reply(frame.id, "ok");
                } else {
                    error(frame.id, "feature not negotiated", generation);
                }
                break;
            case "connect":
                if (muxApproved) {
                    openConnect(frame);
                } else {
                    error(frame.id, "feature not negotiated", generation);
                }
                break;
            default:
                error(frame.id, "unsupported stream target", generation);
                break;
        }
    }

    private void openConnect(ProductUsbFrames.Frame frame) throws IOException, JSONException {
        String authority = frame.fields.optString("authority");
        ConnectTarget target;
        try {
            if (!AUTHORITY.matcher(authority).matches()) {
                throw new IOException("invalid CONNECT target");
            }
            target = ConnectTarget.parse(authority);
        } catch (IOException ex) {
            error(frame.id, "invalid CONNECT target", generation);
            return;
        }
        if (nio != null) {
            nio.open(frame.id, target, egress.snapshot(), streamLimit, window);
            return;
        }
        Tunnel tunnel = null;
        synchronized (streams) {
            if (closed.get()) {
                return;
            }
            if (streams.size() < LEGACY_MAX_STREAMS) {
                tunnel = new Tunnel(frame.id, generation, authority);
                streams.put(frame.id, tunnel);
            }
        }
        if (tunnel == null) {
            error(frame.id, "too many open streams", generation);
            return;
        }
        try {
            workers.execute(tunnel::run);
        } catch (RejectedExecutionException ex) {
            tunnel.reset("too many open streams");
        }
    }

    private void reply(int id, String text) throws IOException {
        control("stream-data", id, new JSONObject(),
                encodePayload.encode(text.getBytes(StandardCharsets.UTF_8)), null, generation);
        control("stream-close", id, new JSONObject(), "", null, generation);
    }

    private void error(int id, String reason, int session) throws IOException {
        try {
            control("stream-error", id, new JSONObject().put("reason", reason), "", null, session);
        } catch (JSONException ex) {
            throw new IOException("Could not encode Product USB reset");
        }
    }

    private boolean control(
            String type, int id, JSONObject fields, String payload, Tunnel tunnel, int session)
            throws IOException {
        return write(ProductUsbFrames.control(type, id, fields, payload), tunnel, session);
    }

    private void queueNioFrame(byte[] frame) throws IOException {
        if (!write(frame, null, generation)) {
            throw new IOException("Product USB session closed");
        }
    }

    private boolean write(byte[] frame, Tunnel tunnel, int session) throws IOException {
        if (outgoing == null) {
            return writeNow(frame, tunnel, session);
        }
        if (closed.get() || generation != session) {
            return false;
        }
        try {
            if (ordinaryOutputSlots.tryAcquire(WRITE_QUEUE_TIMEOUT_SECS, TimeUnit.SECONDS)) {
                if (outgoing.offer(new Outgoing(frame, session, false))) {
                    return true;
                }
                ordinaryOutputSlots.release();
            }
            close();
            throw new IOException("Product USB output queue timed out");
        } catch (InterruptedException ex) {
            Thread.currentThread().interrupt();
            throw new IOException("Product USB output interrupted", ex);
        }
    }

    private void pumpUsbWrites() {
        try {
            while (!closed.get()) {
                Outgoing frame = outgoing.take();
                if (frame.bundle) {
                    bundleBusy.set(false);
                } else {
                    ordinaryOutputSlots.release();
                }
                writeNow(frame.bytes, null, frame.generation);
            }
        } catch (InterruptedException ex) {
            Thread.currentThread().interrupt();
        } catch (IOException ignored) {
            // writeNow closes the session.
        } finally {
            outgoing.clear();
        }
    }

    private boolean writeNow(byte[] frame, Tunnel tunnel, int session) throws IOException {
        synchronized (writeLock) {
            if (closed.get() || generation != session || (tunnel != null && tunnel.finished)) {
                return false;
            }
            try {
                // The length and payload have to be written in the same USB transfer.
                output.write(frame);
                output.flush();
                return true;
            } catch (IOException ex) {
                close();
                throw ex;
            }
        }
    }

    private void clearStreams() {
        List<Tunnel> previous;
        synchronized (streams) {
            generation++;
            previous = new ArrayList<>(streams.values());
            streams.clear();
        }
        for (Tunnel tunnel : previous) {
            tunnel.finish();
        }
    }

    @Override
    public void close() {
        if (closed.compareAndSet(false, true)) {
            if (nio != null) {
                nio.close();
            } else {
                clearStreams();
            }
            if (writer != null) {
                writer.interrupt();
            }
            closeQuietly(link);
            workers.shutdownNow();
        }
    }

    private static void closeQuietly(Closeable resource) {
        try {
            resource.close();
        } catch (IOException ignored) {
        }
    }

    private final class Tunnel {
        private final int id;
        private final int session;
        private final String authority;
        private final Socket socket = new Socket();

        private volatile boolean finished;
        private boolean opened;
        private boolean receivedFin;
        private boolean inputDone;
        private boolean outputDone;
        private int sendCredit = CREDIT;
        private int receiveCredit = CREDIT;
        private byte[] ring;
        private int readAt;
        private int buffered;

        Tunnel(int id, int session, String authority) {
            this.id = id;
            this.session = session;
            this.authority = authority;
        }

        void run() {
            try {
                socket.connect(new InetSocketAddress("127.0.0.1", proxyPort), CONNECT_TIMEOUT_MS);
                socket.setSoTimeout(CONNECT_TIMEOUT_MS);
                socket.setTcpNoDelay(true);
                InputStream proxyInput = new BufferedInputStream(socket.getInputStream());
                OutputStream proxyOutput = socket.getOutputStream();
                proxyOutput.write(("CONNECT " + authority + " HTTP/1.1\r\nHost: "
                        + authority + "\r\n\r\n").getBytes(StandardCharsets.US_ASCII));
                require200(proxyInput);
                socket.setSoTimeout(0);
                synchronized (this) {
                    opened = true;
                }
                if (!control("stream-opened", id, new JSONObject(), "", this, session)) {
                    finish();
                    return;
                }
                workers.execute(() -> pumpToProxy(proxyOutput));
                pumpFromProxy(proxyInput);
            } catch (IOException | RejectedExecutionException ex) {
                reset("proxy connection failed");
            } catch (InterruptedException ex) {
                Thread.currentThread().interrupt();
                reset("stream cancelled");
            }
        }

        private void pumpFromProxy(InputStream proxyInput) throws IOException, InterruptedException {
            byte[] scratch = new byte[ProductUsbFrames.DATA_SIZE];
            while (true) {
                int allowed = awaitSendCredit();
                if (allowed == 0) {
                    return;
                }
                int count = proxyInput.read(scratch, 0, allowed);
                if (count < 0) {
                    if (control("stream-close", id, new JSONObject(), "", this, session)) {
                        directionDone(false);
                    }
                    return;
                }
                synchronized (this) {
                    sendCredit -= count;
                }
                if (!write(ProductUsbFrames.data(id, scratch, count), this, session)) {
                    return;
                }
            }
        }

        private void pumpToProxy(OutputStream proxyOutput) {
            byte[] scratch = new byte[ProductUsbFrames.DATA_SIZE];
            try {
                while (true) {
                    int count = take(scratch);
                    if (count == 0) {
                        return;
                    }
                    if (count < 0) {
                        socket.shutdownOutput();
                        directionDone(true);
                        return;
                    }
                    proxyOutput.write(scratch, 0, count);
                    synchronized (this) {
                        receiveCredit += count;
                    }
                    if (!control("stream-window", id, new JSONObject().put("credit", count),
                            "", this, session)) {
                        return;
                    }
                }
            } catch (IOException | JSONException ex) {
                reset("proxy stream failed");
            } catch (InterruptedException ex) {
                Thread.currentThread().interrupt();
                reset("stream cancelled");
            }
        }

        synchronized int awaitSendCredit() throws InterruptedException {
            while (!finished && sendCredit == 0) {
                wait();
            }
            return finished ? 0 : Math.min(sendCredit, ProductUsbFrames.DATA_SIZE);
        }

        synchronized boolean addCredit(int count) {
            if (finished) {
                return true;
            }
            if (!opened || count <= 0 || count > CREDIT - sendCredit) {
                return false;
            }
            sendCredit += count;
            notifyAll();
            return true;
        }

        synchronized boolean receive(ProductUsbFrames.Frame frame) {
            if (finished) {
                return true;
            }
            int count = frame.dataLength();
            if (!opened || receivedFin || count > receiveCredit) {
                return false;
            }
            if (ring == null) {
                ring = new byte[CREDIT];
            }
            int writeAt = (readAt + buffered) % ring.length;
            int first = Math.min(count, ring.length - writeAt);
            frame.copyData(0, ring, writeAt, first);
            frame.copyData(first, ring, 0, count - first);
            buffered += count;
            receiveCredit -= count;
            notifyAll();
            return true;
        }

        private synchronized int take(byte[] scratch) throws InterruptedException {
            while (!finished && buffered == 0 && !receivedFin) {
                wait();
            }
            if (finished) {
                return 0;
            }
            if (buffered == 0) {
                return -1;
            }
            int count = Math.min(scratch.length, buffered);
            int first = Math.min(count, ring.length - readAt);
            System.arraycopy(ring, readAt, scratch, 0, first);
            System.arraycopy(ring, 0, scratch, first, count - first);
            readAt = (readAt + count) % ring.length;
            buffered -= count;
            return count;
        }

        synchronized void receiveFin() {
            receivedFin = true;
            notifyAll();
        }

        private void directionDone(boolean sentToProxy) {
            boolean drained;
            synchronized (this) {
                if (sentToProxy) {
                    outputDone = true;
                } else {
                    inputDone = true;
                }
                drained = inputDone && outputDone;
            }
            if (drained) {
                finish();
            }
        }

        void reset(String reason) {
            if (finish()) {
                try {
                    error(id, reason, session);
                } catch (IOException ignored) {
                    // A broken write already closes the accessory session.
                }
            }
        }

        boolean finish() {
            synchronized (this) {
                if (finished) {
                    return false;
                }
                finished = true;
                ring = null;
                notifyAll();
            }
            synchronized (streams) {
                if (streams.get(id) == this) {
                    streams.remove(id);
                }
            }
            closeQuietly(socket);
            return true;
        }
    }

    private static void require200(InputStream input) throws IOException {
        ByteArrayOutputStream header = new ByteArrayOutputStream();
        int trailer = 0;
        while (header.size() < CONNECT_HEADER_LIMIT) {
            int value = input.read();
            if (value < 0) {
                break;
            }
            header.write(value);
            trailer = (trailer << 8) | value;
            if (trailer == 0x0d0a0d0a) {
                String response = new String(header.toByteArray(), StandardCharsets.US_ASCII);
                if (response.startsWith("HTTP/1.1 200 ") || response.startsWith("HTTP/1.0 200 ")) {
                    return;
                }
                break;
            }
        }
        throw new IOException("Loopback proxy rejected CONNECT");
    }
}
