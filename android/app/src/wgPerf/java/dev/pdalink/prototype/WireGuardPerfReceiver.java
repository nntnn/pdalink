package dev.pdalink.prototype;

import android.app.Activity;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.util.Base64;

import org.json.JSONObject;

import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;
import java.nio.charset.StandardCharsets;

public final class WireGuardPerfReceiver extends BroadcastReceiver {
    private static final String ACTION = "dev.pdalink.prototype.WG_PERF";
    private static final int MAX_REQUEST_BYTES = 512;

    @Override public void onReceive(Context context, Intent intent) {
        setResultCode(Activity.RESULT_CANCELED);
        String request = intent.getStringExtra("request");
        if (!ACTION.equals(intent.getAction()) || !isToken(request)) {
            return;
        }

        File input = new File(context.getCacheDir(), "wgperf-" + request + ".in");
        File output = new File(context.getCacheDir(), "wgperf-" + request + ".out");
        try {
            JSONObject command = readRequest(input);
            String lease = command.getString("lease");
            if (!isToken(lease)) {
                return;
            }
            WireGuardServer server = WireGuardServer.get(context);
            switch (command.getString("op")) {
                case "add":
                    byte[] key = decodePublicKey(command.getString("public_key"));
                    long ttlSeconds = command.getLong("ttl_seconds");
                    if (key == null || ttlSeconds < 1 || ttlSeconds > 7200) {
                        return;
                    }
                    PendingResult added = goAsync();
                    server.addTestPeer(lease, key, ttlSeconds * 1000, reply -> {
                        if (reply == null) {
                            finish(added, false);
                        } else if (writeRegistration(output, reply)) {
                            finish(added, true);
                        } else {
                            server.removeTestPeer(lease, removed -> finish(added, false));
                        }
                    });
                    break;
                case "stats":
                    PendingResult stats = goAsync();
                    server.transportStats(values -> finish(stats, values != null
                            && writeStats(output, values)));
                    break;
                case "remove":
                    PendingResult removed = goAsync();
                    server.removeTestPeer(lease, ok -> finish(removed, ok));
                    break;
                default:
                    break;
            }
        } catch (Exception ignored) {
            // The caller receives only a result code.
        } finally {
            input.delete();
        }
    }

    private static boolean isToken(String value) {
        return value != null && value.matches("[a-f0-9]{32}");
    }

    private static byte[] decodePublicKey(String value) {
        byte[] key = Base64.decode(value, Base64.NO_WRAP);
        return key.length == 32 && Base64.encodeToString(key, Base64.NO_WRAP).equals(value)
                ? key : null;
    }

    private static JSONObject readRequest(File path) throws Exception {
        byte[] bytes = new byte[MAX_REQUEST_BYTES + 1];
        int used = 0;
        try (FileInputStream input = new FileInputStream(path)) {
            while (used < bytes.length) {
                int count = input.read(bytes, used, bytes.length - used);
                if (count < 0) {
                    break;
                }
                used += count;
            }
        }
        if (used == 0 || used > MAX_REQUEST_BYTES) {
            throw new IOException("Invalid benchmark request length");
        }
        return new JSONObject(new String(bytes, 0, used, StandardCharsets.UTF_8));
    }

    private static boolean writeRegistration(File path, String[] reply) {
        try {
            return writeResponse(path, new JSONObject()
                    .put("server_public_key", reply[0]).put("endpoint", reply[1])
                    .put("ipv4", reply[2]).put("ipv6", reply[3]));
        } catch (Exception ignored) {
            return false;
        }
    }

    private static boolean writeStats(File path, long[] values) {
        if (values.length != 5) {
            return false;
        }
        try {
            return writeResponse(path, new JSONObject()
                    .put("eagain", values[0]).put("enobufs", values[1]).put("retried", values[2])
                    .put("dropped", values[3]).put("other_errors", values[4]));
        } catch (Exception ignored) {
            return false;
        }
    }

    private static boolean writeResponse(File path, JSONObject response) throws IOException {
        try (FileOutputStream output = new FileOutputStream(path)) {
            output.write(response.toString().getBytes(StandardCharsets.UTF_8));
            return true;
        } catch (IOException error) {
            path.delete();
            throw error;
        }
    }

    private static void finish(PendingResult result, boolean success) {
        result.setResultCode(success ? Activity.RESULT_OK : Activity.RESULT_CANCELED);
        result.finish();
    }
}
