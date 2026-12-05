package dev.pdalink.prototype;

import org.json.JSONException;
import org.json.JSONObject;

import java.io.BufferedInputStream;
import java.io.DataInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;

final class ProductUsbFrames {
    static final int TRANSFER_SIZE = 16 * 1024;
    static final int DATA_SIZE = 8 * 1024;
    private static final int LENGTH_BYTES = Integer.BYTES;
    private static final int DATA_HEADER_SIZE = 1 + Integer.BYTES;

    private ProductUsbFrames() {
    }

    static DataInputStream bufferedSource(InputStream input) {
        // UsbManager drops bytes that do not fit in a read from the accessory FD.
        // Read at least a whole USB transfer even when consuming only a frame header.
        return new DataInputStream(new BufferedInputStream(input, TRANSFER_SIZE));
    }

    static Frame read(DataInputStream input) throws IOException {
        int size = input.readInt();
        if (size <= 0 || size > TRANSFER_SIZE - LENGTH_BYTES) {
            throw new IOException("Invalid Product USB frame length");
        }
        byte[] body = new byte[size];
        input.readFully(body);
        if (body[0] == 0) {
            int payloadSize = body.length - DATA_HEADER_SIZE;
            if (payloadSize <= 0 || payloadSize > DATA_SIZE) {
                throw new IOException("Invalid Product USB data length");
            }
            int id = ByteBuffer.wrap(body, 1, Integer.BYTES).getInt();
            if (id <= 0) {
                throw new IOException("Invalid Product USB stream ID");
            }
            return new Frame(id, "data", null, body);
        }
        try {
            JSONObject json = new JSONObject(new String(body, StandardCharsets.UTF_8));
            int id = protocolInteger(json, "stream_id");
            if (id < 0) {
                throw new IOException("Invalid Product USB stream ID");
            }
            JSONObject fields = json.optJSONObject("fields");
            return new Frame(id, json.getString("type"),
                    fields == null ? new JSONObject() : fields, null);
        } catch (JSONException ex) {
            // Never put peer-supplied content into the Android status log.
            throw new IOException("Invalid Product USB control frame");
        }
    }

    static int protocolInteger(JSONObject object, String key) {
        Object value = object.opt(key);
        if (!(value instanceof Integer) && !(value instanceof Long)) {
            return -1;
        }
        long number = ((Number) value).longValue();
        return number >= 0 && number <= Integer.MAX_VALUE ? (int) number : -1;
    }

    static byte[] control(String type, int id, JSONObject fields, String payload) throws IOException {
        try {
            JSONObject json = new JSONObject()
                    .put("type", type)
                    .put("stream_id", id)
                    .put("fields", fields)
                    .put("payload", payload);
            byte[] body = json.toString().getBytes(StandardCharsets.UTF_8);
            if (body.length > TRANSFER_SIZE - LENGTH_BYTES) {
                throw new IOException("Product USB control frame too large");
            }
            return ByteBuffer.allocate(LENGTH_BYTES + body.length)
                    .putInt(body.length)
                    .put(body)
                    .array();
        } catch (JSONException ex) {
            throw new IOException("Could not encode Product USB control frame");
        }
    }

    static byte[] data(int id, byte[] payload, int length) {
        return ByteBuffer.allocate(LENGTH_BYTES + DATA_HEADER_SIZE + length)
                .putInt(DATA_HEADER_SIZE + length)
                .put((byte) 0)
                .putInt(id)
                .put(payload, 0, length)
                .array();
    }

    static final class Frame {
        final int id;
        final String type;
        final JSONObject fields;
        final byte[] binaryBody;

        Frame(int id, String type, JSONObject fields, byte[] binaryBody) {
            this.id = id;
            this.type = type;
            this.fields = fields;
            this.binaryBody = binaryBody;
        }

        int dataLength() {
            return binaryBody.length - DATA_HEADER_SIZE;
        }

        void copyData(int offset, byte[] target, int targetOffset, int length) {
            System.arraycopy(binaryBody, DATA_HEADER_SIZE + offset, target, targetOffset, length);
        }
    }
}
