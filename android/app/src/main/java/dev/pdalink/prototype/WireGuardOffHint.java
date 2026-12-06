package dev.pdalink.prototype;

import java.util.ArrayList;
import java.util.Collections;
import java.util.Iterator;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.List;
import java.util.Locale;
import java.util.Set;

/** Short-lived proxy activity for one Direct listener. Stores no raw User-Agent values. */
final class WireGuardOffHint {
    static final long HANDSHAKE_WINDOW_MS = 180_000;
    static final long PROXY_WINDOW_MS = 120_000;
    static final long IDLE_RETENTION_MS = 30 * 60_000;
    static final int MAX_CLIENTS = 64;

    private static final class Client {
        long lastPac = -1;
        long lastProxy = -1;
        boolean mobile;
        boolean pdalink;
    }

    private final LinkedHashMap<String, Client> clients = new LinkedHashMap<>(16, 0.75f, true);

    synchronized void record(String ip, boolean pac, String userAgent, long now) {
        if (ip.isEmpty()) {
            return;
        }
        Client client = clients.get(ip);
        if (client == null || idle(client, now)) {
            if (client == null && clients.size() == MAX_CLIENTS) {
                clients.remove(clients.keySet().iterator().next());
            }
            client = new Client();
            clients.put(ip, client);
        }
        if (pac) {
            client.lastPac = Math.max(client.lastPac, now);
        } else {
            client.lastProxy = Math.max(client.lastProxy, now);
        }
        if (userAgent != null) {
            String agent = userAgent.toLowerCase(Locale.ROOT);
            client.pdalink |= agent.startsWith("pdalink/");
            client.mobile |= agent.contains("iphone") || agent.contains("ipad")
                    || agent.contains("android")
                    || (pac && agent.contains("cfnetwork/") && agent.contains("darwin/"));
        }
    }

    synchronized List<String> warnedClients(long now, boolean registeredPeers,
            Set<String> recentHandshakeEndpoints) {
        Iterator<Client> entries = clients.values().iterator();
        while (entries.hasNext()) {
            if (idle(entries.next(), now)) {
                entries.remove();
            }
        }
        if (!registeredPeers) {
            return Collections.emptyList();
        }
        List<String> warnings = new ArrayList<>();
        for (Map.Entry<String, Client> entry : clients.entrySet()) {
            String ip = entry.getKey();
            Client client = entry.getValue();
            if (client.mobile && !client.pdalink && client.lastProxy >= 0
                    && now - client.lastProxy < PROXY_WINDOW_MS
                    && !recentHandshakeEndpoints.contains(ip)) {
                warnings.add(ip);
            }
        }
        Collections.sort(warnings);
        return warnings;
    }

    private static boolean idle(Client client, long now) {
        return now - Math.max(client.lastPac, client.lastProxy) >= IDLE_RETENTION_MS;
    }

    synchronized void forget(Set<String> departed) {
        clients.keySet().removeAll(departed);
    }

    synchronized void clear() {
        clients.clear();
    }
}
