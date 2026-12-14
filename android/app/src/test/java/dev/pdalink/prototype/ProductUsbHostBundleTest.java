package dev.pdalink.prototype;

import org.json.JSONArray;
import org.json.JSONObject;
import org.junit.Test;

import java.io.ByteArrayInputStream;
import java.io.DataInputStream;
import java.io.EOFException;
import java.io.IOException;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.SocketTimeoutException;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;
import java.util.Base64;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicReference;

import static org.junit.Assert.assertArrayEquals;
import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertNotNull;
import static org.junit.Assert.assertNull;
import static org.junit.Assert.assertThrows;
import static org.junit.Assert.assertTrue;

public class ProductUsbHostBundleTest {
    private static final int WAIT_MS = 5_000;
    private static final int BINARY_SIZE = 17011;
    private static final String VERSION = "9.8.7";
    private static final String SHA = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
    private static final byte[] MANIFEST = ("{\"bundle_version\":\"" + VERSION + "\",\"sha256\":\""
            + SHA + "\",\"size\":" + BINARY_SIZE + "}\n").getBytes(StandardCharsets.UTF_8);
    private static final byte[] SIGNATURE = new byte[64];
    private static final byte[] BINARY = new byte[BINARY_SIZE];

    static {
        for (int i = 0; i < SIGNATURE.length; i++) {
            SIGNATURE[i] = (byte) i;
        }
        for (int i = 0; i < BINARY.length; i++) {
            BINARY[i] = (byte) (i * 37 + 7);
        }
    }

    @Test
    public void trustedMuxAdvertisesAndServesBoundedChunksAtOffsets() throws Exception {
        try (Link link = new Link(bundle(ProductUsbHostBundleTest::readBinary), true)) {
            JSONObject offer = link.hello(1, true).getJSONObject("host_bundle");
            assertEquals(VERSION, offer.getString("version"));
            assertEquals(SHA, offer.getString("sha256"));
            assertEquals(BINARY_SIZE, offer.getLong("size"));
            assertArrayEquals(MANIFEST, link.fetch(1, 1, 1, 0, 4096, ProductUsbFrames.BUNDLE_DATA));
            assertArrayEquals(SIGNATURE, link.fetch(1, 2, 2, 0, 64, ProductUsbFrames.BUNDLE_DATA));
            assertArrayEquals(Arrays.copyOfRange(BINARY, 7000, 15192),
                    link.fetch(1, 3, 3, 7000, 8192, ProductUsbFrames.BUNDLE_DATA));
            assertArrayEquals(Arrays.copyOfRange(BINARY, 17000, BINARY_SIZE),
                    link.fetch(1, 4, 3, 17000, 8192, ProductUsbFrames.BUNDLE_DATA));
            assertArrayEquals(new byte[] {0},
                    link.fetch(1, 5, 3, BINARY_SIZE, 8192, ProductUsbFrames.BUNDLE_END));
        }
    }

    @Test
    public void absentBundleAndUnapprovedHostCannotUseControlChannel() throws Exception {
        try (Link link = new Link(null, true)) {
            assertFalse(link.hello(1, true).has("host_bundle"));
            link.get(1, 1, 1, 0, 8192);
            link.health(2);
            link.expectQuiet();
        }
        try (Link link = new Link(bundle(ProductUsbHostBundleTest::readBinary), false)) {
            JSONObject hello = link.hello(1, true);
            assertEquals("untrusted", hello.getString("host_trust"));
            assertFalse(hello.has("host_bundle"));
            link.get(1, 1, 1, 0, 8192);
            link.expectQuiet();
        }
    }

    @Test
    public void legacyHostCanIgnoreAdvertisementAndContinueUsingExistingMux() throws Exception {
        try (Link link = new Link(bundle(ProductUsbHostBundleTest::readBinary), true)) {
            assertTrue(link.hello(1, false).has("host_bundle"));
            link.get(1, 1, 1, 0, 8192);
            link.health(2);
            link.expectQuiet();
            assertTrue(link.hello(3, true).has("host_bundle"));
            link.get(1, 2, 1, 0, 8192);
            assertArrayEquals(MANIFEST,
                    link.fetch(3, 3, 1, 0, 8192, ProductUsbFrames.BUNDLE_DATA));
        }
    }

    @Test
    public void invalidRangeAndShortAssetReturnErrorsWithoutClosingMux() throws Exception {
        ProductHostBundle bundle = bundle((offset, bytes) -> { throw new EOFException(); });
        try (Link link = new Link(bundle, true)) {
            link.hello(1, true);
            assertArrayEquals(new byte[] {1},
                    link.fetch(1, 1, 3, 0, 8193, ProductUsbFrames.BUNDLE_END));
            assertArrayEquals(new byte[] {1},
                    link.fetch(1, 2, 3, BINARY_SIZE + 1L, 1, ProductUsbFrames.BUNDLE_END));
            assertArrayEquals(new byte[] {1},
                    link.fetch(1, 3, 3, 0, 8192, ProductUsbFrames.BUNDLE_END));
            link.health(2);
        }
    }

    @Test
    public void slowBundleAssetDoesNotBlockProxyOrAdmitExtraPulls() throws Exception {
        CountDownLatch reading = new CountDownLatch(1);
        CountDownLatch unblock = new CountDownLatch(1);
        ProductHostBundle bundle = bundle((offset, bytes) -> {
            reading.countDown();
            try {
                if (!unblock.await(WAIT_MS, TimeUnit.MILLISECONDS)) {
                    throw new IOException("test did not release the asset");
                }
            } catch (InterruptedException ex) {
                Thread.currentThread().interrupt();
                throw new IOException(ex);
            }
            readBinary(offset, bytes);
        });
        try (Link link = new Link(bundle, true)) {
            link.hello(1, true);
            link.get(1, 1, 3, 0, 1);
            assertTrue(reading.await(WAIT_MS, TimeUnit.MILLISECONDS));
            link.get(1, 2, 1, 0, 8192);
            link.health(2);
            unblock.countDown();
            assertArrayEquals(new byte[] {BINARY[0]}, link.expectBundle(1, 1, ProductUsbFrames.BUNDLE_DATA));
            link.expectQuiet();
        } finally {
            unblock.countDown();
        }
    }

    @Test
    public void invalidMetadataIsRejectedBeforeAdvertising() {
        assertThrows(IOException.class, () -> ProductHostBundle.read(
                new ByteArrayInputStream(new byte[4097]), new ByteArrayInputStream(SIGNATURE),
                BINARY_SIZE, ProductUsbHostBundleTest::readBinary));
        assertThrows(IOException.class, () -> ProductHostBundle.read(
                new ByteArrayInputStream(MANIFEST), new ByteArrayInputStream(SIGNATURE),
                BINARY_SIZE - 1, ProductUsbHostBundleTest::readBinary));
        assertThrows(IOException.class, () -> ProductHostBundle.read(
                new ByteArrayInputStream(MANIFEST), new ByteArrayInputStream(new byte[63]),
                BINARY_SIZE, ProductUsbHostBundleTest::readBinary));
    }

    // Additional desktop mock peer for Rust to exercise the same Android mux over TCP.
    public static void main(String[] args) throws Exception {
        try (Socket phone = new Socket(InetAddress.getLoopbackAddress(), Integer.parseInt(args[0]));
                ProductUsbMux mux = mux(phone, fixtureBundle(), true)) {
            try {
                mux.serve();
            } catch (EOFException expected) {
                // Closing the host side ends the byte pipe.
            }
        }
    }

    static ProductHostBundle fixtureBundle() throws Exception {
        return bundle(ProductUsbHostBundleTest::readBinary);
    }

    private static ProductHostBundle bundle(ProductHostBundle.BinarySource reader) throws Exception {
        return ProductHostBundle.read(new ByteArrayInputStream(MANIFEST),
                new ByteArrayInputStream(SIGNATURE), BINARY_SIZE, reader);
    }

    private static void readBinary(long offset, byte[] bytes) {
        System.arraycopy(BINARY, (int) offset, bytes, 0, bytes.length);
    }

    private static ProductUsbMux mux(Socket phone, ProductHostBundle bundle, boolean trusted)
            throws IOException {
        phone.setTcpNoDelay(true);
        return new ProductUsbMux(phone.getInputStream(), phone.getOutputStream(), phone, 8000,
                new ProductUsbMux.HostTrust() {
                    @Override public boolean isTrusted(String fingerprint) { return trusted; }
                    @Override public void requestApproval(String fingerprint, String hostName) {}
                }, Base64.getEncoder()::encodeToString, () -> null, System::nanoTime,
                ProductUsbNio.Accounting.NONE, bundle);
    }

    private static final class Link implements AutoCloseable {
        private final Socket host;
        private final ProductUsbMux mux;
        private final Thread reader;
        private final DataInputStream input;
        private final AtomicReference<IOException> error = new AtomicReference<>();

        Link(ProductHostBundle bundle, boolean trusted) throws Exception {
            try (ServerSocket listener = new ServerSocket(0, 1, InetAddress.getLoopbackAddress())) {
                host = new Socket(listener.getInetAddress(), listener.getLocalPort());
                host.setSoTimeout(WAIT_MS);
                host.setTcpNoDelay(true);
                mux = mux(listener.accept(), bundle, trusted);
            }
            input = ProductUsbFrames.bufferedSource(host.getInputStream());
            reader = ProductUsbNio.thread(() -> {
                try {
                    mux.serve();
                } catch (EOFException expected) {
                    // Normal teardown after the host closes its socket.
                } catch (IOException ex) {
                    if (!host.isClosed()) {
                        error.set(ex);
                    }
                }
            }, "ProductUsbHostBundleTest");
            reader.start();
            assertEquals("device-ready", ProductUsbFrames.read(input).type);
        }

        JSONObject hello(int id, boolean bundleProtocol) throws Exception {
            JSONObject fields = new JSONObject().put("version", 1).put("fingerprint", "test-host")
                    .put("host_name", "test-host").put("mux_version", 2).put("max_streams", 256)
                    .put("capabilities", new JSONArray().put(ProductUsbMux.CAPABILITY));
            if (bundleProtocol) {
                fields.put("host_bundle_protocol", 1);
            }
            host.getOutputStream().write(ProductUsbFrames.control("hello", id, fields, ""));
            ProductUsbFrames.Frame response = ProductUsbFrames.read(input);
            assertEquals("hello", response.type);
            assertEquals(id, response.id);
            return response.fields;
        }

        void get(int helloId, int requestId, int item, long offset, int credit) throws IOException {
            byte[] body = ByteBuffer.allocate(13).put((byte) item).putLong(offset).putInt(credit).array();
            host.getOutputStream().write(ProductUsbFrames.bundle(
                    ProductUsbFrames.BUNDLE_GET, helloId, requestId, body));
        }

        byte[] fetch(int helloId, int requestId, int item, long offset, int credit, int expectedKind)
                throws IOException {
            get(helloId, requestId, item, offset, credit);
            return expectBundle(helloId, requestId, expectedKind);
        }

        byte[] expectBundle(int helloId, int requestId, int expectedKind) throws IOException {
            ProductUsbFrames.BundleFrame response = ProductUsbFrames.read(input).bundle;
            assertNotNull(response);
            assertEquals(helloId, response.helloId);
            assertEquals(requestId, response.requestId);
            assertEquals(expectedKind, response.kind);
            return response.payload;
        }

        void health(int id) throws Exception {
            JSONObject fields = new JSONObject().put("target", "health");
            host.getOutputStream().write(ProductUsbFrames.control("stream-open", id, fields, ""));
            ProductUsbFrames.Frame data = ProductUsbFrames.read(input);
            assertEquals(id, data.id);
            assertEquals("stream-data", data.type);
            ProductUsbFrames.Frame fin = ProductUsbFrames.read(input);
            assertEquals(id, fin.id);
            assertEquals("stream-close", fin.type);
        }

        void expectQuiet() throws IOException {
            host.setSoTimeout(150);
            try {
                assertThrows(SocketTimeoutException.class, () -> ProductUsbFrames.read(input));
            } finally {
                host.setSoTimeout(WAIT_MS);
            }
        }

        @Override
        public void close() throws Exception {
            host.close();
            reader.join(WAIT_MS);
            mux.close();
            assertFalse(reader.isAlive());
            assertNull(error.get());
        }
    }
}
