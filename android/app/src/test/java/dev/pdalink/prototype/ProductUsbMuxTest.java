package dev.pdalink.prototype;

import org.json.JSONArray;
import org.json.JSONObject;
import org.junit.Test;

import java.io.DataInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.SocketTimeoutException;
import java.net.UnknownHostException;
import java.nio.ByteBuffer;
import java.nio.channels.SocketChannel;
import java.nio.charset.StandardCharsets;
import java.util.Base64;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;

import static org.junit.Assert.assertArrayEquals;
import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertTrue;
import static org.junit.Assert.fail;

public class ProductUsbMuxTest {
    private static final int CHUNK = ProductUsbFrames.DATA_SIZE;
    private static final int CREDIT = ProductUsbMux.CREDIT;
    private static final String CAPABILITY = ProductUsbMux.CAPABILITY;
    private static final String FINGERPRINT = "test-host";
    private static final int DEADLINE_MS = 5_000;

    @Test
    public void authorizedMuxCarriesPacAndHealth() throws Exception {
        try (Link link = new Link((target, socket) -> {}, true)) {
            link.hello(1, true, "trusted");
            link.openResource(2, "proxy-pac");
            Frame frame = link.expect("stream-data", 2);
            assertTrue(new String(frame.data, StandardCharsets.UTF_8)
                    .contains("PROXY 127.0.0.1:" + link.proxyPort()));
            link.expect("stream-close", 2);
            link.openResource(3, "health");
            assertArrayEquals(bytes("ok"), link.expect("stream-data", 3).data);
            link.expect("stream-close", 3);
        }
    }

    @Test
    public void pendingAndLegacyApprovalCannotOpenConnect() throws Exception {
        AtomicInteger opened = new AtomicInteger();
        try (Link link = new Link((target, socket) -> opened.incrementAndGet(), false)) {
            link.hello(1, true, "untrusted");
            assertTrue(link.approvalRequested.await(DEADLINE_MS, TimeUnit.MILLISECONDS));
            link.open(2, "test:443");
            link.expect("stream-error", 2);

            link.hello(3, false, "trusted");
            link.open(4, "test:443");
            link.expect("stream-error", 4);
            assertEquals(0, opened.get());
        }
    }

    @Test
    public void twentyFourParallelStreamsEchoBeyondInitialCredit() throws Exception {
        int streams = 24;
        int transferSize = 2 * CREDIT + 539;
        try (Link link = new Link((target, socket) -> {
            byte[] buffer = new byte[CHUNK];
            InputStream input = socket.getInputStream();
            for (int count; (count = input.read(buffer)) != -1; ) {
                socket.getOutputStream().write(buffer, 0, count);
            }
            socket.shutdownOutput();
        }, true)) {
            link.hello(1, true, "trusted");
            for (int index = 0; index < streams; index++) {
                link.open(index + 2, "echo.test:443");
            }

            int[] sent = new int[streams];
            int[] received = new int[streams];
            int[] sendCredit = new int[streams];
            boolean[] sendFin = new boolean[streams];
            boolean[] receiveFin = new boolean[streams];
            int completed = 0;
            while (completed < streams) {
                Frame frame = link.read();
                int index = frame.id - 2;
                assertTrue("expected a stream ID", index >= 0 && index < streams);
                switch (frame.type) {
                    case "stream-opened":
                        assertEquals(0, sendCredit[index]);
                        sendCredit[index] = CREDIT;
                        break;
                    case "stream-window":
                        int credit = frame.fields.getInt("credit");
                        assertTrue(credit > 0 && credit <= CREDIT - sendCredit[index]);
                        sendCredit[index] += credit;
                        break;
                    case "binary-data":
                        assertFalse(receiveFin[index]);
                        assertArrayEquals(pattern(frame.id, received[index], frame.data.length), frame.data);
                        received[index] += frame.data.length;
                        assertTrue(received[index] <= transferSize);
                        link.credit(frame.id, frame.data.length);
                        break;
                    case "stream-close":
                        assertFalse(receiveFin[index]);
                        receiveFin[index] = true;
                        assertTrue(sendFin[index]);
                        assertEquals(transferSize, received[index]);
                        completed++;
                        break;
                    default:
                        fail("unexpected frame " + frame.type);
                }

                // Keep a modest aggregate amount queued while all 24 streams
                // compete for the same physical link and credit is returned.
                if (!sendFin[index] && ("stream-opened".equals(frame.type)
                        || "stream-window".equals(frame.type))) {
                    int length = Math.min(CHUNK, transferSize - sent[index]);
                    if (length <= sendCredit[index]) {
                        link.data(frame.id, pattern(frame.id, sent[index], length));
                        sent[index] += length;
                        sendCredit[index] -= length;
                        if (sent[index] == transferSize) {
                            link.control("stream-close", frame.id, new JSONObject());
                            sendFin[index] = true;
                        }
                    }
                }
            }
        }
    }

    @Test
    public void downstreamWaitsForWindowAndFinPreservesUpload() throws Exception {
        byte[] answer = pattern(2, 0, CREDIT + CHUNK);
        byte[] upload = bytes("data after remote FIN");
        CountDownLatch readUpload = new CountDownLatch(1);
        try (Link link = new Link((target, socket) -> {
            socket.getOutputStream().write(answer);
            socket.shutdownOutput();
            byte[] actual = new byte[upload.length];
            new DataInputStream(socket.getInputStream()).readFully(actual);
            if (java.util.Arrays.equals(upload, actual) && socket.getInputStream().read() == -1) {
                readUpload.countDown();
            }
        }, true)) {
            link.hello(1, true, "trusted");
            link.open(2, "send-first.test:443");
            link.expect("stream-opened", 2);
            int offset = 0;
            while (offset < CREDIT) {
                Frame frame = link.expect("binary-data", 2);
                assertArrayEquals(pattern(2, offset, frame.data.length), frame.data);
                offset += frame.data.length;
            }
            assertEquals(CREDIT, offset);
            link.expectBlocked();
            link.credit(2, CHUNK + 1);
            while (offset < answer.length) {
                Frame frame = link.expect("binary-data", 2);
                assertArrayEquals(pattern(2, offset, frame.data.length), frame.data);
                offset += frame.data.length;
            }
            assertEquals(answer.length, offset);
            link.expect("stream-close", 2);
            link.data(2, upload);
            link.control("stream-close", 2, new JSONObject());
            assertTrue("upstream must receive data and its own FIN",
                    readUpload.await(DEADLINE_MS, TimeUnit.MILLISECONDS));
        }
    }

    @Test
    public void resetIsolatesStreamAndNewHelloClosesOldStreams() throws Exception {
        CountDownLatch peerReset = new CountDownLatch(1);
        CountDownLatch sessionReset = new CountDownLatch(1);
        try (Link link = new Link((target, socket) -> {
            if (socket.getInputStream().read() == -1) {
                if ("reset.test:443".equals(target)) {
                    peerReset.countDown();
                } else if ("session.test:443".equals(target)) {
                    sessionReset.countDown();
                }
            }
        }, true)) {
            link.hello(1, true, "trusted");
            link.open(2, "reset.test:443");
            link.expect("stream-opened", 2);
            link.open(3, "session.test:443");
            link.expect("stream-opened", 3);
            link.control("stream-error", 2, new JSONObject());
            assertTrue(peerReset.await(DEADLINE_MS, TimeUnit.MILLISECONDS));

            link.open(4, "bad.test:443\r\nunexpected header");
            link.expect("stream-error", 4);
            link.hello(1, true, "trusted");
            assertTrue(sessionReset.await(DEADLINE_MS, TimeUnit.MILLISECONDS));
            link.openResource(2, "health");
            link.expect("stream-data", 2);
            link.expect("stream-close", 2);
        }
    }

    // Optional desktop interoperability fixture. Rust supplies the direct
    // upstream ports when exercising NIO over a TCP byte pipe.
    public static void main(String[] args) throws Exception {
        InetAddress loopback = InetAddress.getByName("127.0.0.1");
        if (args.length == 3) {
            serveNioPeer(loopback, Integer.parseInt(args[0]),
                    Integer.parseInt(args[1]), Integer.parseInt(args[2]));
            return;
        }
        ExecutorService threads = Executors.newCachedThreadPool();
        try (ServerSocket proxy = new ServerSocket(0, 64, loopback);
                Socket wire = new Socket(loopback, Integer.parseInt(args[0]));
                ProductUsbMux mux = new ProductUsbMux(wire.getInputStream(), wire.getOutputStream(),
                        wire, proxy.getLocalPort(), fixtureTrust(),
                        data -> Base64.getEncoder().encodeToString(data), null,
                        System::nanoTime, ProductUsbNio.Accounting.NONE,
                        ProductUsbHostBundleTest.fixtureBundle())) {
            wire.setTcpNoDelay(true);
            threads.execute(() -> serveProxy(proxy, threads, (target, socket) -> {
                if ("reset.test:443".equals(target)) {
                    if (socket.getInputStream().read() != -1) {
                        socket.setSoLinger(true, 0);
                    }
                    return;
                }
                byte[] buffer = new byte[CHUNK];
                InputStream input = socket.getInputStream();
                for (int count; (count = input.read(buffer)) != -1; ) {
                    socket.getOutputStream().write(buffer, 0, count);
                }
                // Only send this reply after host half-close has traversed the
                // complete path from local CONNECT to the upstream socket.
                socket.getOutputStream().write(bytes("upstream-eof"));
                socket.shutdownOutput();
            }));
            try {
                mux.serve();
            } catch (java.io.EOFException ignored) {
                // Rust closes the byte pipe after its assertions.
            }
        } finally {
            threads.shutdownNow();
        }
    }

    private static void serveNioPeer(InetAddress loopback, int wirePort, int echoPort, int resetPort)
            throws Exception {
        InetAddress echo = InetAddress.getByAddress(new byte[] {(byte) 192, 0, 2, 1});
        InetAddress reset = InetAddress.getByAddress(new byte[] {(byte) 192, 0, 2, 2});
        ProductUsbNio.Egress egress = new ProductUsbNio.Egress() {
            @Override public InetAddress[] resolve(String host, boolean fallback) throws IOException {
                switch (host) {
                    case "echo.test": return new InetAddress[] {echo};
                    case "reset.test": return new InetAddress[] {reset};
                    default: throw new UnknownHostException(host);
                }
            }

            @Override public void bind(SocketChannel socket, boolean fallback) {}

            @Override public boolean hasPreferredNetwork() {
                return false;
            }

            @Override public InetSocketAddress endpoint(InetAddress address, int port) {
                return new InetSocketAddress(loopback, address.equals(echo) ? echoPort : resetPort);
            }
        };
        try (Socket wire = new Socket(loopback, wirePort);
                ProductUsbMux mux = new ProductUsbMux(wire.getInputStream(), wire.getOutputStream(),
                        wire, 8000, fixtureTrust(),
                        data -> Base64.getEncoder().encodeToString(data), () -> egress,
                        System::nanoTime, ProductUsbNio.Accounting.NONE,
                        ProductUsbHostBundleTest.fixtureBundle())) {
            wire.setTcpNoDelay(true);
            try {
                mux.serve();
            } catch (java.io.EOFException ignored) {
                // The host closed the byte pipe after exercising the mux.
            }
        }
    }

    private static ProductUsbMux.HostTrust fixtureTrust() {
        return new ProductUsbMux.HostTrust() {
            @Override public boolean isTrusted(String identity) {
                return (CAPABILITY + "." + FINGERPRINT).equals(identity);
            }

            @Override public void requestApproval(String identity, String hostName) {}
        };
    }

    private static void serveProxy(ServerSocket proxy, ExecutorService threads, ProxyHandler handler) {
        while (!proxy.isClosed()) {
            try {
                Socket client = proxy.accept();
                threads.execute(() -> serveClient(handler, client));
            } catch (IOException ignored) {
                return;
            }
        }
    }

    private static void serveClient(ProxyHandler handler, Socket client) {
        try (Socket socket = client) {
            socket.setTcpNoDelay(true);
            socket.setSoTimeout(DEADLINE_MS);
            String header = readHeader(socket.getInputStream());
            String target = header.split(" ", 3)[1];
            socket.getOutputStream().write(bytes("HTTP/1.1 200 Connection Established\r\n\r\n"));
            handler.handle(target, socket);
        } catch (IOException ignored) {
            // An aborted stream closes its socket without waiting for the test peer.
        }
    }

    private static String readHeader(InputStream input) throws IOException {
        StringBuilder header = new StringBuilder();
        while (header.length() < 8192) {
            int value = input.read();
            if (value < 0) {
                throw new IOException("CONNECT headers truncated");
            }
            header.append((char) value);
            int size = header.length();
            if (size >= 4 && header.substring(size - 4).equals("\r\n\r\n")) {
                return header.toString();
            }
        }
        throw new IOException("CONNECT headers exceed limit");
    }

    private static byte[] pattern(int id, int offset, int length) {
        byte[] data = new byte[length];
        for (int i = 0; i < length; i++) {
            int position = offset + i;
            data[i] = (byte) (position ^ (position >>> 7) ^ id);
        }
        return data;
    }

    private static byte[] bytes(String text) {
        return text.getBytes(StandardCharsets.US_ASCII);
    }

    private interface ProxyHandler {
        void handle(String target, Socket socket) throws IOException;
    }

    private static final class Frame {
        final int id;
        final String type;
        final JSONObject fields;
        final byte[] data;

        Frame(int id, String type, JSONObject fields, byte[] data) {
            this.id = id;
            this.type = type;
            this.fields = fields;
            this.data = data;
        }
    }

    private static final class Link implements AutoCloseable {
        private final ServerSocket proxy;
        private final Socket host;
        private final DataInputStream input;
        private final ProductUsbMux mux;
        private final ExecutorService threads = Executors.newCachedThreadPool(task -> {
            Thread thread = new Thread(task, "product-usb-test");
            thread.setDaemon(true);
            return thread;
        });
        final CountDownLatch approvalRequested = new CountDownLatch(1);

        Link(ProxyHandler proxyHandler, boolean muxTrusted) throws Exception {
            InetAddress loopback = InetAddress.getByName("127.0.0.1");
            proxy = new ServerSocket(0, 64, loopback);
            threads.execute(() -> serveProxy(proxy, threads, proxyHandler));
            try (ServerSocket pair = new ServerSocket(0, 1, loopback)) {
                host = new Socket(loopback, pair.getLocalPort());
                host.setTcpNoDelay(true);
                host.setSoTimeout(DEADLINE_MS);
                input = new DataInputStream(host.getInputStream());
                Socket phone = pair.accept();
                phone.setTcpNoDelay(true);
                mux = new ProductUsbMux(phone.getInputStream(), phone.getOutputStream(), phone,
                        proxyPort(), new ProductUsbMux.HostTrust() {
                            @Override public boolean isTrusted(String identity) {
                                return FINGERPRINT.equals(identity)
                                        || (muxTrusted && (CAPABILITY + "." + FINGERPRINT).equals(identity));
                            }

                            @Override public void requestApproval(String identity, String hostName) {
                                approvalRequested.countDown();
                            }
                        }, data -> Base64.getEncoder().encodeToString(data));
            }
            threads.execute(() -> {
                try {
                    mux.serve();
                } catch (IOException ignored) {
                    // Closing the fixture interrupts the blocking read.
                }
            });
            expect("device-ready", 0);
        }

        int proxyPort() {
            return proxy.getLocalPort();
        }

        void hello(int id, boolean mux, String trust) throws Exception {
            JSONArray capabilities = new JSONArray();
            if (mux) {
                capabilities.put(CAPABILITY);
            }
            control("hello", id, new JSONObject()
                    .put("capabilities", capabilities)
                    .put("fingerprint", FINGERPRINT)
                    .put("host_name", "test-host"));
            assertEquals(trust, expect("hello", id).fields.getString("host_trust"));
        }

        void open(int id, String authority) throws Exception {
            control("stream-open", id, new JSONObject().put("target", "connect").put("authority", authority));
        }

        void openResource(int id, String target) throws Exception {
            control("stream-open", id, new JSONObject().put("target", target));
        }

        void credit(int id, int count) throws Exception {
            control("stream-window", id, new JSONObject().put("credit", count));
        }

        void control(String type, int id, JSONObject fields) throws IOException {
            host.getOutputStream().write(ProductUsbFrames.control(type, id, fields, ""));
        }

        void data(int id, byte[] data) throws IOException {
            host.getOutputStream().write(ProductUsbFrames.data(id, data, data.length));
        }

        Frame read() throws Exception {
            int length = input.readInt();
            assertTrue(length > 0 && length <= ProductUsbFrames.TRANSFER_SIZE - Integer.BYTES);
            byte[] body = new byte[length];
            input.readFully(body);
            if (body[0] == 0) {
                ByteBuffer binary = ByteBuffer.wrap(body, 1, body.length - 1);
                int id = binary.getInt();
                byte[] data = new byte[binary.remaining()];
                binary.get(data);
                return new Frame(id, "binary-data", new JSONObject(), data);
            }
            JSONObject json = new JSONObject(new String(body, StandardCharsets.UTF_8));
            return new Frame(json.getInt("stream_id"), json.getString("type"), json.getJSONObject("fields"),
                    Base64.getDecoder().decode(json.getString("payload")));
        }

        Frame expect(String type, int id) throws Exception {
            Frame frame = read();
            assertEquals(type, frame.type);
            assertEquals(id, frame.id);
            return frame;
        }

        void expectBlocked() throws Exception {
            host.setSoTimeout(200);
            try {
                fail("expected flow control, got " + read().type);
            } catch (SocketTimeoutException expected) {
                // No additional frame arrives until the host grants credit.
            } finally {
                host.setSoTimeout(DEADLINE_MS);
            }
        }

        @Override public void close() throws IOException {
            mux.close();
            host.close();
            proxy.close();
            threads.shutdownNow();
        }
    }
}
