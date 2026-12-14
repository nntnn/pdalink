package dev.pdalink.prototype;

import java.io.IOException;

final class ConnectTarget {
    static final int CONNECT_TIMEOUT_MS = 8_000;

    final String host;
    final int port;

    ConnectTarget(String host, int port) {
        this.host = host;
        this.port = port;
    }

    static ConnectTarget parse(String value) throws IOException {
        if (value == null || value.isEmpty()) {
            throw new IOException("Missing CONNECT target");
        }
        if (value.startsWith("[")) {
            int end = value.indexOf(']');
            if (end < 0) {
                throw new IOException("Malformed IPv6 CONNECT target");
            }
            String host = value.substring(1, end);
            int port = 443;
            if (end + 1 < value.length()) {
                if (value.charAt(end + 1) != ':') {
                    throw new IOException("Malformed CONNECT target");
                }
                port = parsePort(value.substring(end + 2));
            }
            if (host.isEmpty()) {
                throw new IOException("Missing CONNECT host");
            }
            return new ConnectTarget(host, port);
        }

        int idx = value.lastIndexOf(':');
        if (idx < 0) {
            return new ConnectTarget(value, 443);
        }
        if (idx == 0) {
            throw new IOException("Missing CONNECT host");
        }
        return new ConnectTarget(value.substring(0, idx), parsePort(value.substring(idx + 1)));
    }

    private static int parsePort(String value) throws IOException {
        try {
            int parsed = Integer.parseInt(value);
            if (parsed <= 0 || parsed > 65535) {
                throw new NumberFormatException("out of range");
            }
            return parsed;
        } catch (NumberFormatException ex) {
            throw new IOException("Invalid CONNECT port");
        }
    }
}
