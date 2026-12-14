package dev.pdalink.prototype;

import org.json.JSONArray;
import org.json.JSONObject;
import org.junit.Test;

import java.io.DataInputStream;
import java.io.IOException;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.UnknownHostException;
import java.nio.channels.SocketChannel;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Base64;
import java.util.List;
import java.util.Queue;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;

import static org.junit.Assert.assertArrayEquals;
import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertTrue;
import static org.junit.Assert.fail;

public class ProductUsbNioTest {
    private static final int TIMEOUT_MS = 5_000;
    private static final InetAddress LOOPBACK = InetAddress.getLoopbackAddress();

    @Test
    public void maxStreamsUsesTheSmallerValidOffer() throws Exception {
        try (Link link = new Link(new Egress())) {
            JSONObject agreed = link.hello(1, 3);
            assertEquals(ProductUsbMux.MUX_VERSION, agreed.getInt("mux_version"));
            assertEquals(ProductUsbMux.MAX_STREAMS, agreed.getInt("max_streams"));
            try (Socket one = link.connect(2); Socket two = link.connect(3); Socket three = link.connect(4)) {
                link.open(5, "sample.test");
                link.expectError(5, "too many open streams");
                assertFalse(link.hello(6, 2).has("max_streams"));
                assertFalse(link.hello(7, 0).has("max_streams"));
            }
        }
    }

    @Test
    public void threadCountStaysBoundedWith250ConnectedStreams() throws Exception {
        try (Link link = new Link(new Egress())) {
            link.hello(1, ProductUsbMux.MAX_STREAMS);
            List<Socket> upstreams = new ArrayList<>();
            try {
                upstreams.add(link.connect(2));
                assertUsbThreadCounts();
                for (int id = 3; id <= 251; id++) {
                    upstreams.add(link.connect(id));
                }
                assertUsbThreadCounts();
                System.out.printf("250 open: 1 selector + %d DNS + 1 USB reader + 1 USB writer%n",
                        threads("PdaLinkProductUsbDns"));
            } finally {
                for (Socket socket : upstreams) {
                    socket.close();
                }
            }
        }
    }

    private static void assertUsbThreadCounts() {
        long dns = threads("PdaLinkProductUsbDns");
        assertTrue(dns > 0 && dns <= ProductUsbNio.DNS_WORKERS);
        assertEquals(1, threads("PdaLinkProductUsbSelector"));
        assertEquals(1, threads("PdaLinkProductUsbWriter"));
        assertEquals(1, threads("PdaLinkProductUsbTestReader"));
        assertEquals(0, threads("PdaLinkProductUsbStream"));
    }

    @Test
    public void exhaustedWindowOnOneStreamLeavesAnotherResponsive() throws Exception {
        try (Link link = new Link(new Egress())) {
            link.hello(1, ProductUsbMux.MAX_STREAMS);
            try (Socket slow = link.connect(2); Socket fast = link.connect(3)) {
                byte[] body = new byte[ProductUsbMux.V2_CREDIT + 1];
                body[body.length - 1] = 57;
                slow.getOutputStream().write(body);
                int withheld = 0;
                while (withheld < ProductUsbMux.V2_CREDIT) {
                    withheld += link.expect("data", 2).dataLength();
                }
                assertEquals(ProductUsbMux.V2_CREDIT, withheld);

                link.data(3, new byte[] {11, 12, 13});
                assertArrayEquals(new byte[] {11, 12, 13}, fast.getInputStream().readNBytes(3));
                assertEquals(3, link.expect("stream-window", 3).fields.getInt("credit"));
                fast.getOutputStream().write(new byte[] {21, 22});
                byte[] echoed = new byte[2];
                int received = 0;
                while (received < echoed.length) {
                    ProductUsbFrames.Frame data = link.expect("data", 3);
                    data.copyData(0, echoed, received, data.dataLength());
                    received += data.dataLength();
                }
                assertArrayEquals(new byte[] {21, 22}, echoed);

                link.control("stream-window", 2, new JSONObject().put("credit", withheld));
                ProductUsbFrames.Frame resumed = link.expect("data", 2);
                byte[] tail = new byte[resumed.dataLength()];
                resumed.copyData(0, tail, 0, tail.length);
                assertArrayEquals(new byte[] {57}, tail);
            }
        }
    }

    @Test
    public void finInEitherDirectionAllowsDataForSixtySeconds() throws Exception {
        for (boolean hostFirst : new boolean[] {true, false}) {
            try (Link link = new Link(new Egress())) {
                link.hello(1, ProductUsbMux.MAX_STREAMS);
                try (Socket upstream = link.connect(2)) {
                    if (hostFirst) {
                        link.control("stream-close", 2, new JSONObject());
                        assertEquals(-1, upstream.getInputStream().read());
                        upstream.getOutputStream().write(51);
                        link.expect("data", 2);
                    } else {
                        upstream.shutdownOutput();
                        link.expect("stream-close", 2);
                        link.data(2, new byte[] {51});
                        assertEquals(51, upstream.getInputStream().read());
                        link.expect("stream-window", 2);
                    }
                    link.advance(59, 3);
                    assertTrue(link.resets.isEmpty());
                    link.advance(1, 4);
                    link.expectError(2, "half-close timeout");
                }
            }
        }
    }

    @Test
    public void idleDeadlineRefreshesOnlyAfterPayloadProgress() throws Exception {
        try (Link link = new Link(new Egress())) {
            link.hello(1, ProductUsbMux.MAX_STREAMS);
            try (Socket upstream = link.connect(2)) {
                link.advance(59 * 60, 3);
                link.data(2, new byte[] {42});
                assertEquals(42, upstream.getInputStream().read());
                link.expect("stream-window", 2);
                link.advance(59 * 60, 4);
                assertTrue(link.resets.isEmpty());
                link.advance(60, 5);
                link.expectError(2, "idle timeout");
                assertEquals(-1, upstream.getInputStream().read());
            }
        }
    }

    @Test
    public void dnsExpiryAndResetReleaseStreamsWhileLateAnswersAreIgnored() throws Exception {
        CountDownLatch lookupStarted = new CountDownLatch(1);
        CountDownLatch releaseLookup = new CountDownLatch(1);
        Egress resolver = new Egress() {
            @Override
            public InetAddress[] resolve(String host, boolean fallback) throws IOException {
                if (host.equals("slow.test")) {
                    lookupStarted.countDown();
                    // The underlying platform DNS call may ignore cancellation.
                    long until = System.nanoTime() + TimeUnit.SECONDS.toNanos(10);
                    while (System.nanoTime() < until) {
                        try {
                            if (releaseLookup.await(100, TimeUnit.MILLISECONDS)) {
                                break;
                            }
                        } catch (InterruptedException ignored) {
                        }
                    }
                }
                return super.resolve(host, fallback);
            }
        };
        try (Link link = new Link(resolver)) {
            link.hello(1, ProductUsbMux.MAX_STREAMS);
            link.open(2, "slow.test");
            assertTrue(lookupStarted.await(TIMEOUT_MS, TimeUnit.MILLISECONDS));
            try (Socket upstream = link.connect(3)) {
                link.control("stream-error", 3, new JSONObject());
                assertEquals(-1, upstream.getInputStream().read());
            }
            link.advance(14, 4);
            link.advance(1, 5);
            link.expectError(2, "open timeout");
            releaseLookup.countDown();
            try (Socket upstream = link.connect(6)) {
                link.data(6, new byte[] {18});
                assertEquals(18, upstream.getInputStream().read());
                link.expect("stream-window", 6);
            }
        } finally {
            releaseLookup.countDown();
        }
    }

    @Test
    public void literalAndDnsPolicyBlocksPrivateWhilePublicAndFallbackCanConnect() throws Exception {
        AtomicInteger lookups = new AtomicInteger();
        AtomicInteger cellularBinds = new AtomicInteger();
        AtomicInteger fallbackBinds = new AtomicInteger();
        Egress routes = new Egress() {
            @Override
            public InetAddress[] resolve(String host, boolean fallback) throws IOException {
                lookups.incrementAndGet();
                InetAddress privateAddress = InetAddress.getByAddress(new byte[] {10, 0, 0, 5});
                if (host.equals("private.test")) {
                    return new InetAddress[] {privateAddress};
                }
                if (host.equals("fallback.test") && !fallback) {
                    throw new UnknownHostException(host);
                }
                return new InetAddress[] {privateAddress, publicAddress()};
            }

            @Override
            public void bind(SocketChannel channel, boolean fallback) {
                (fallback ? fallbackBinds : cellularBinds).incrementAndGet();
            }

            @Override
            public InetSocketAddress endpoint(InetAddress address, int port) {
                assertFalse(DestinationPolicy.isLocalOnly(address));
                return super.endpoint(address, port);
            }
        };
        try (Link link = new Link(routes)) {
            link.hello(1, ProductUsbMux.MAX_STREAMS);
            link.open(2, "127.0.0.1");
            link.expectError(2, "destination blocked");
            link.open(3, "[::1]");
            link.expectError(3, "destination blocked");
            assertEquals(0, lookups.get());

            link.open(4, "private.test");
            link.expectError(4, "destination blocked");
            assertEquals(1, lookups.get());
            assertEquals(0, cellularBinds.get() + fallbackBinds.get());

            link.open(5, "mixed.test");
            link.expect("stream-opened", 5);
            try (Socket cellular = link.upstream.accept()) {
                assertEquals(1, cellularBinds.get());
                assertEquals(0, fallbackBinds.get());
                link.open(6, "fallback.test");
                link.expect("stream-opened", 6);
                try (Socket fallback = link.upstream.accept()) {
                    assertEquals(1, cellularBinds.get());
                    assertEquals(1, fallbackBinds.get());
                }
            }
            assertEquals(4, lookups.get());
        }
    }

    private static long threads(String name) {
        return Thread.getAllStackTraces().keySet().stream().filter(thread -> thread.getName().equals(name)).count();
    }

    private static InetAddress publicAddress() throws UnknownHostException {
        return InetAddress.getByAddress(new byte[] {8, 8, 4, 4});
    }

    private static class Egress implements ProductUsbNio.Egress {
        @Override
        public boolean hasPreferredNetwork() {
            return true;
        }

        @Override
        public InetAddress[] resolve(String host, boolean fallback) throws IOException {
            return new InetAddress[] {publicAddress()};
        }

        @Override
        public void bind(SocketChannel channel, boolean fallback) throws IOException {
        }

        @Override
        public InetSocketAddress endpoint(InetAddress address, int port) {
            return new InetSocketAddress(LOOPBACK, port);
        }
    }

    private static final class Link implements AutoCloseable {
        final ServerSocket upstream = new ServerSocket(0, 32, LOOPBACK);
        final AtomicLong clock = new AtomicLong(TimeUnit.SECONDS.toNanos(1));
        final Queue<ProductUsbFrames.Frame> resets = new ArrayDeque<>();
        final Socket host;
        final ProductUsbMux mux;
        final Thread reader;
        final DataInputStream input;

        Link(Egress egress) throws Exception {
            upstream.setSoTimeout(TIMEOUT_MS);
            Socket phone;
            try (ServerSocket usb = new ServerSocket(0, 1, LOOPBACK)) {
                host = new Socket(LOOPBACK, usb.getLocalPort());
                phone = usb.accept();
            }
            host.setSoTimeout(TIMEOUT_MS);
            host.setTcpNoDelay(true);
            phone.setTcpNoDelay(true);
            input = ProductUsbFrames.bufferedSource(host.getInputStream());
            mux = new ProductUsbMux(phone.getInputStream(), phone.getOutputStream(), phone,
                    8000, new ProductUsbMux.HostTrust() {
                        @Override
                        public boolean isTrusted(String fingerprint) {
                            return true;
                        }

                        @Override
                        public void requestApproval(String fingerprint, String hostName) {
                            fail("unexpected approval request");
                        }
                    }, Base64.getEncoder()::encodeToString, () -> egress, clock::get);
            reader = ProductUsbNio.thread(() -> {
                try {
                    mux.serve();
                } catch (IOException ignored) {
                    // Closing the simulated USB link unblocks the reader.
                }
            }, "PdaLinkProductUsbTestReader");
            reader.start();
            expect("device-ready", 0);
        }

        JSONObject hello(int id, int limit) throws Exception {
            JSONObject offer = new JSONObject()
                    .put("capabilities", new JSONArray().put(ProductUsbMux.CAPABILITY))
                    .put("fingerprint", "test-host")
                    .put("host_name", "jvm")
                    .put("mux_version", ProductUsbMux.MUX_VERSION)
                    .put("max_streams", limit);
            control("hello", id, offer);
            return expect("hello", id).fields;
        }

        Socket connect(int id) throws Exception {
            open(id, "sample.test");
            expect("stream-opened", id);
            Socket socket = upstream.accept();
            socket.setSoTimeout(TIMEOUT_MS);
            return socket;
        }

        void open(int id, String hostName) throws Exception {
            control("stream-open", id, new JSONObject().put("target", "connect")
                    .put("authority", hostName + ":" + upstream.getLocalPort()));
        }

        void control(String type, int id, JSONObject fields) throws IOException {
            host.getOutputStream().write(ProductUsbFrames.control(type, id, fields, ""));
        }

        void data(int id, byte[] bytes) throws IOException {
            host.getOutputStream().write(ProductUsbFrames.data(id, bytes, bytes.length));
        }

        void advance(long seconds, int healthId) throws Exception {
            clock.addAndGet(TimeUnit.SECONDS.toNanos(seconds));
            control("stream-open", healthId, new JSONObject().put("target", "health"));
            // A ready socket can wake the selector before the health frame arrives.
            expect("stream-data", healthId);
            expect("stream-close", healthId);
        }

        void expectError(int id, String reason) throws Exception {
            ProductUsbFrames.Frame frame = resets.isEmpty()
                    ? expect("stream-error", id) : resets.remove();
            assertEquals(id, frame.id);
            assertEquals(reason, frame.fields.getString("reason"));
        }

        ProductUsbFrames.Frame expect(String type, int id) throws IOException {
            ProductUsbFrames.Frame frame = ProductUsbFrames.read(input);
            while (!"stream-error".equals(type) && "stream-error".equals(frame.type)) {
                resets.add(frame);
                frame = ProductUsbFrames.read(input);
            }
            assertEquals(type + " for stream " + id, type, frame.type);
            assertEquals(id, frame.id);
            return frame;
        }

        @Override
        public void close() throws Exception {
            host.close();
            mux.close();
            upstream.close();
            reader.join(TIMEOUT_MS);
            assertFalse("USB reader remained active", reader.isAlive());
            long deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(TIMEOUT_MS);
            while (usbWorkerCount() > 0 && System.nanoTime() < deadline) {
                Thread.sleep(1);
            }
            assertEquals(0, usbWorkerCount());
        }

        private long usbWorkerCount() {
            return threads("PdaLinkProductUsbSelector") + threads("PdaLinkProductUsbWriter");
        }
    }
}
