package dev.pdalink.prototype;

import org.json.JSONException;
import org.json.JSONObject;

import java.io.DataInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;
import java.util.regex.Pattern;

final class ProductHostBundle {
    static final String ASSET_ROOT = "host-bundle/linux-x86_64/";
    static final String MANIFEST = "manifest.json";
    static final String SIGNATURE = "manifest.json.sig";
    static final String BINARY = "pdalink-aoa";
    private static final int MAX_MANIFEST = 4096;
    private static final int SIGNATURE_SIZE = 64;
    private static final long MAX_BINARY = 128 * 1024 * 1024;
    private static final int REQUEST_LENGTH = 1 + Long.BYTES + Integer.BYTES;
    private static final Pattern VERSION = Pattern.compile(
            "[0-9]+\\.[0-9]+\\.[0-9]+(?:-[0-9A-Za-z.-]+)?(?:\\+[0-9A-Za-z.-]+)?");
    private static final Pattern SHA256 = Pattern.compile("[0-9a-f]{64}");

    interface BinarySource {
        void readFully(long offset, byte[] bytes) throws IOException;
    }

    final String version;
    private final String sha256;
    private final long size;
    private final byte[] manifest;
    private final byte[] signature;
    private final BinarySource binary;

    private ProductHostBundle(String version, String sha256, long size, byte[] manifest,
            byte[] signature, BinarySource binary) {
        this.version = version;
        this.sha256 = sha256;
        this.size = size;
        this.manifest = manifest;
        this.signature = signature;
        this.binary = binary;
    }

    static ProductHostBundle read(InputStream manifestAsset, InputStream signatureAsset,
            long binarySize, BinarySource binary) throws IOException, JSONException {
        byte[] manifest = readBounded(manifestAsset, MAX_MANIFEST);
        byte[] signature = readBounded(signatureAsset, SIGNATURE_SIZE);
        JSONObject fields = new JSONObject(new String(manifest, StandardCharsets.UTF_8));
        Object version = fields.opt("bundle_version");
        Object sha256 = fields.opt("sha256");
        Object size = fields.opt("size");
        if (!(version instanceof String) || ((String) version).length() > 128
                || !VERSION.matcher((String) version).matches()
                || !(sha256 instanceof String) || !SHA256.matcher((String) sha256).matches()
                || !(size instanceof Integer || size instanceof Long)
                || ((Number) size).longValue() != binarySize
                || binarySize <= 0 || binarySize > MAX_BINARY
                || signature.length != SIGNATURE_SIZE) {
            throw new IOException("Invalid Product USB bundle metadata");
        }
        return new ProductHostBundle((String) version, (String) sha256, binarySize, manifest,
                signature, binary);
    }

    JSONObject offer() throws JSONException {
        return new JSONObject().put("version", version).put("sha256", sha256).put("size", size);
    }

    byte[] respond(ProductUsbFrames.BundleFrame request) {
        try {
            byte[] chunk = readChunk(request.payload);
            if (chunk.length > 0) {
                return request.reply(ProductUsbFrames.BUNDLE_DATA, chunk);
            }
            return request.reply(ProductUsbFrames.BUNDLE_END, new byte[] {0});
        } catch (IOException ex) {
            return request.reply(ProductUsbFrames.BUNDLE_END, new byte[] {1});
        }
    }

    private byte[] readChunk(byte[] payload) throws IOException {
        if (payload.length != REQUEST_LENGTH) {
            throw new IOException("Invalid Product USB bundle request length");
        }
        ByteBuffer request = ByteBuffer.wrap(payload);
        int item = request.get();
        long offset = request.getLong();
        int credit = request.getInt();
        byte[] itemBytes;
        switch (item) {
            case 1: itemBytes = manifest; break;
            case 2: itemBytes = signature; break;
            case 3: itemBytes = null; break;
            default: throw new IOException("Unknown Product USB bundle item");
        }
        long length = itemBytes == null ? size : itemBytes.length;
        if (offset < 0 || offset > length || credit <= 0 || credit > ProductUsbFrames.DATA_SIZE) {
            throw new IOException("Invalid Product USB bundle range");
        }
        int count = (int) Math.min(credit, length - offset);
        if (itemBytes != null) {
            return Arrays.copyOfRange(itemBytes, (int) offset, (int) offset + count);
        }
        byte[] chunk = new byte[count];
        if (count > 0) {
            binary.readFully(offset, chunk);
        }
        return chunk;
    }

    private static byte[] readBounded(InputStream input, int maximum) throws IOException {
        byte[] buffer = new byte[maximum + 1];
        int count = 0;
        while (count < buffer.length) {
            int n = input.read(buffer, count, buffer.length - count);
            if (n < 0) {
                return Arrays.copyOf(buffer, count);
            }
            count += n;
        }
        throw new IOException("Product USB bundle metadata too large");
    }

    static void readRange(InputStream input, long offset, byte[] bytes) throws IOException {
        while (offset > 0) {
            long skipped = input.skip(offset);
            if (skipped <= 0) {
                throw new IOException("Could not seek Product USB bundle asset");
            }
            offset -= skipped;
        }
        new DataInputStream(input).readFully(bytes);
    }
}
