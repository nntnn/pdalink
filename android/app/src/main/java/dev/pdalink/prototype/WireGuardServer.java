package dev.pdalink.prototype;

import android.content.Context;
import android.net.Uri;
import android.os.Build;
import android.os.Handler;
import android.os.Looper;
import android.os.SystemClock;
import android.util.Base64;

import java.io.OutputStream;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.ScheduledThreadPoolExecutor;
import java.util.concurrent.TimeUnit;

final class WireGuardServer {
    static final int PORT = 51820;
    static final int MTU = 1400;
    private static final String DNS = "10.66.0.1";
    private static final long SAVE_INTERVAL_MS = 60_000;

    enum Status { STOPPED, STARTING, READY, FAILED, UNSUPPORTED }

    static final class PeerInfo {
        final String id;
        final String name;
        final String address;
        final long created;
        final long handshake;
        final long received;
        final long sent;

        PeerInfo(WireGuardStore.Peer peer) {
            id = peer.id;
            name = peer.name;
            address = ipv4(peer.suffix) + "/32";
            created = peer.created;
            handshake = peer.handshake;
            received = peer.received;
            sent = peer.sent;
        }
    }

    static final class Snapshot {
        final Status status;
        final List<PeerInfo> peers;
        final long traffic;
        final Set<String> recentHandshakeEndpoints;

        Snapshot(Status status, List<PeerInfo> peers, long traffic, Set<String> recentHandshakeEndpoints) {
            this.status = status;
            this.peers = Collections.unmodifiableList(peers);
            this.traffic = traffic;
            this.recentHandshakeEndpoints = Collections.unmodifiableSet(recentHandshakeEndpoints);
        }
    }

    interface Result<T> {
        void complete(T value);
    }

    private static WireGuardServer instance;

    static synchronized WireGuardServer get(Context context) {
        if (instance == null) {
            instance = new WireGuardServer(context.getApplicationContext());
        }
        return instance;
    }

    private final Context context;
    private final Handler main = new Handler(Looper.getMainLooper());
    private final List<Runnable> observers = new ArrayList<>(); // Main thread only.
    private final ScheduledThreadPoolExecutor worker = new ScheduledThreadPoolExecutor(1,
            task -> new Thread(task, "pdalink-wireguard-control"));

    private String requestedEndpoint = ""; // Main thread only.
    private volatile Snapshot snapshot = new Snapshot(Status.STOPPED,
            Collections.emptyList(), 0, Collections.emptySet());

    // Remaining mutable state belongs to the worker.
    private final Map<String, long[]> lastStats = new HashMap<>();
    private final Map<String, String> recentHandshakeEndpoints = new HashMap<>();
    private WireGuardStore store;
    private String endpoint = "";
    private String serverPublicKey;
    private long handle;
    private long lastSave;
    private boolean statsDirty;
    private ScheduledFuture<?> task;
    private String testPeerId;
    private int testPeerSuffix;
    private long testPeerDeadline;

    private WireGuardServer(Context context) {
        this.context = context;
        worker.setRemoveOnCancelPolicy(true);
    }

    Snapshot snapshot() {
        return snapshot;
    }

    void addObserver(Runnable observer) {
        observers.add(observer);
    }

    void removeObserver(Runnable observer) {
        observers.remove(observer);
    }

    void loadSavedPeers() {
        worker.execute(() -> {
            if (store == null && WireGuardStore.exists(context)) {
                try {
                    store = new WireGuardStore(context);
                    publish(snapshot.status);
                } catch (Exception ignored) {
                    publish(Status.FAILED);
                }
            }
        });
    }

    void setEndpoint(String address) {
        if (!address.equals(requestedEndpoint)) {
            requestedEndpoint = address;
            worker.execute(() -> {
                stop();
                endpoint = address;
                if (address.isEmpty()) {
                    publish(Status.STOPPED);
                } else if (Build.VERSION.SDK_INT < 29) {
                    publish(Status.UNSUPPORTED);
                } else {
                    connect(0);
                }
            });
        }
    }

    private void connect(int retries) {
        publish(Status.STARTING);
        try {
            if (store == null) {
                store = new WireGuardStore(context);
            }
            byte[] secret = store.serverPrivateKey();
            try {
                byte[] key = WireGuardNative.publicKey(secret);
                if (key == null || key.length != 32) {
                    throw new IllegalStateException("Invalid server key");
                }
                serverPublicKey = Base64.encodeToString(key, Base64.NO_WRAP);
                handle = WireGuardNative.start(endpoint, secret);
            } finally {
                Arrays.fill(secret, (byte) 0);
            }
            if (handle == 0) {
                if (retries < 3) {
                    task = worker.schedule(() -> connect(retries + 1), 1L << retries,
                            TimeUnit.SECONDS);
                } else {
                    publish(Status.FAILED);
                }
                return;
            }
            for (WireGuardStore.Peer peer : store.peers) {
                if (!WireGuardNative.setPeer(handle, peer.publicKey, peer.suffix)) {
                    throw new IllegalStateException("Peer registration failed");
                }
            }
            lastSave = SystemClock.elapsedRealtime();
            task = worker.scheduleWithFixedDelay(this::tick, 5, 5, TimeUnit.SECONDS);
            publish(Status.READY);
        } catch (Exception | LinkageError error) {
            stop();
            publish(Status.FAILED);
        }
    }

    private void tick() {
        try {
            collectStats();
            publish(Status.READY);
            if (SystemClock.elapsedRealtime() - lastSave >= SAVE_INTERVAL_MS) {
                flushStats();
            }
        } catch (RuntimeException | LinkageError error) {
            stop();
            publish(Status.FAILED);
        }
    }

    private void collectStats() {
        boolean changed = false;
        recentHandshakeEndpoints.clear();
        for (WireGuardStore.Peer peer : store.peers) {
            long[] current = WireGuardNative.peerStats(handle, peer.suffix);
            if (current == null || current.length != 5) {
                continue;
            }
            long ip = current[3];
            if (ip != 0 && current[4] >= 0 && current[4] < WireGuardOffHint.HANDSHAKE_WINDOW_MS) {
                recentHandshakeEndpoints.put(peer.id, (ip >>> 24) + "." + ((ip >>> 16) & 255)
                        + "." + ((ip >>> 8) & 255) + "." + (ip & 255));
            }
            long[] previous = lastStats.put(peer.id, current);
            long received = Math.max(0, current[1] - (previous == null ? 0 : previous[1]));
            long sent = Math.max(0, current[2] - (previous == null ? 0 : previous[2]));
            if (current[0] > peer.handshake || received != 0 || sent != 0) {
                peer.handshake = Math.max(peer.handshake, current[0]);
                peer.received += received;
                peer.sent += sent;
                changed = true;
            }
        }
        statsDirty |= changed;
    }

    private void flushStats() {
        if (statsDirty) {
            try {
                store.save();
                statsDirty = false;
            } catch (Exception ignored) {
                // Try again in the next interval. Registration saves report errors to the UI.
            }
        }
        lastSave = SystemClock.elapsedRealtime();
    }

    private void stop() {
        clearTestPeer();
        if (task != null) {
            task.cancel(false);
            task = null;
        }
        if (handle != 0) {
            try {
                collectStats();
            } catch (RuntimeException | LinkageError ignored) {
                // Always close the listener, even if the counters cannot be read.
            }
            WireGuardNative.stop(handle);
            handle = 0;
            lastStats.clear();
            recentHandshakeEndpoints.clear();
            flushStats();
        }
        serverPublicKey = null;
    }

    void addPeer(String name, Result<Boolean> result) {
        worker.execute(() -> {
            boolean added = false;
            if (handle != 0 && peerSlotsUsed() < WireGuardStore.MAX_PEERS) {
                try {
                    WireGuardStore.Peer peer = store.newPeer(name, availableAddress());
                    if (WireGuardNative.setPeer(handle, peer.publicKey, peer.suffix)) {
                        store.peers.add(peer);
                        try {
                            store.save();
                            added = true;
                        } catch (Exception error) {
                            store.peers.remove(peer);
                            WireGuardNative.removePeer(handle, peer.suffix);
                        }
                    }
                } catch (Exception | LinkageError ignored) {
                    // Native and storage errors are surfaced without exposing key data.
                }
            }
            if (added) {
                publish(Status.READY);
            }
            boolean success = added;
            main.post(() -> result.complete(success));
        });
    }

    // The performance receiver is the only caller. State is confined to the listener worker
    // and never passed to WireGuardStore, peer exports, or UI snapshots.
    void addTestPeer(String id, byte[] publicKey, long ttlMs, Result<String[]> result) {
        worker.execute(() -> {
            expireTestPeer();
            String[] registration = null;
            if (handle != 0 && snapshot.status == Status.READY && testPeerId == null
                    && peerSlotsUsed() < WireGuardStore.MAX_PEERS) {
                int suffix = availableAddress();
                long deadline = SystemClock.elapsedRealtime() + ttlMs;
                try {
                    if (WireGuardNative.addTestPeer(handle, publicKey, suffix, ttlMs)) {
                        testPeerId = id;
                        testPeerSuffix = suffix;
                        testPeerDeadline = deadline;
                        registration = new String[] {serverPublicKey, endpoint + ":" + PORT,
                                ipv4(suffix) + "/32",
                                "fd66:7064:616c:696e::" + Integer.toHexString(suffix) + "/128"};
                    }
                } catch (RuntimeException | LinkageError ignored) {
                    // No key material enters error output.
                }
            }
            String[] reply = registration;
            main.post(() -> result.complete(reply));
        });
    }

    void transportStats(Result<long[]> result) {
        worker.execute(() -> {
            long[] counters = handle == 0 ? null : WireGuardNative.transportStats(handle);
            main.post(() -> result.complete(counters));
        });
    }

    void removeTestPeer(String id, Result<Boolean> result) {
        worker.execute(() -> {
            expireTestPeer();
            boolean removed = testPeerId == null;
            if (id.equals(testPeerId)) {
                try {
                    WireGuardNative.removeTestPeer(handle, testPeerSuffix);
                    clearTestPeer();
                    removed = true;
                } catch (RuntimeException | LinkageError ignored) {
                    // Keep the reservation until native expiry or listener shutdown.
                }
            }
            boolean reply = removed;
            main.post(() -> result.complete(reply));
        });
    }

    private void expireTestPeer() {
        if (testPeerId != null && SystemClock.elapsedRealtime() >= testPeerDeadline) {
            try {
                WireGuardNative.removeTestPeer(handle, testPeerSuffix);
                clearTestPeer();
            } catch (RuntimeException | LinkageError ignored) {
                // Keep the suffix reserved until the listener resets.
            }
        }
    }

    private void clearTestPeer() {
        testPeerId = null;
        testPeerSuffix = 0;
        testPeerDeadline = 0;
    }

    private int peerSlotsUsed() {
        expireTestPeer();
        return store.peers.size() + (testPeerId == null ? 0 : 1);
    }

    void revokePeer(String id, Result<Boolean> result) {
        worker.execute(() -> {
            WireGuardStore.Peer peer = findPeer(id);
            boolean removed = false;
            if (peer != null) {
                int index = store.peers.indexOf(peer);
                store.peers.remove(index);
                try {
                    store.save();
                    removed = true;
                } catch (Exception error) {
                    store.peers.add(index, peer);
                }
                if (removed) {
                    if (handle != 0) {
                        try {
                            WireGuardNative.removePeer(handle, peer.suffix);
                        } catch (RuntimeException | LinkageError error) {
                            stop();
                            connect(0);
                        }
                    }
                    lastStats.remove(id);
                    recentHandshakeEndpoints.remove(id);
                    publish(snapshot.status);
                }
            }
            boolean success = removed;
            main.post(() -> result.complete(success));
        });
    }

    private void withConfig(String id, Result<String> result) {
        withConfig(id, null, result);
    }

    void withConfig(String id, String expectedEndpoint, Result<String> result) {
        worker.execute(() -> {
            String value = expectedEndpoint == null || expectedEndpoint.equals(endpoint)
                    ? config(id) : null;
            main.post(() -> result.complete(value));
        });
    }

    void saveConfig(String id, Uri destination, Result<Boolean> result) {
        withConfig(id, value -> {
            if (value == null) {
                result.complete(false);
                return;
            }
            new Thread(() -> {
                byte[] data = value.getBytes(StandardCharsets.UTF_8);
                boolean saved = false;
                try (OutputStream stream = context.getContentResolver()
                        .openOutputStream(destination, "wt")) {
                    if (stream != null) {
                        stream.write(data);
                        saved = true;
                    }
                } catch (Exception ignored) {
                    saved = false;
                } finally {
                    Arrays.fill(data, (byte) 0);
                }
                boolean success = saved;
                main.post(() -> result.complete(success));
            }, "pdalink-wireguard-export").start();
        });
    }

    private String config(String id) {
        WireGuardStore.Peer peer = findPeer(id);
        if (peer == null || handle == 0) {
            return null;
        }
        try {
            byte[] secret = store.peerPrivateKey(peer);
            try {
                return "[Interface]\nPrivateKey = " + Base64.encodeToString(secret, Base64.NO_WRAP)
                        + "\nAddress = " + ipv4(peer.suffix) + "/32, fd66:7064:616c:696e::"
                        + Integer.toHexString(peer.suffix) + "/128\nDNS = " + DNS
                        + "\nMTU = " + MTU + "\n\n[Peer]\nPublicKey = " + serverPublicKey
                        + "\nEndpoint = " + endpoint + ":" + PORT
                        + "\nAllowedIPs = 0.0.0.0/0, ::/0\nPersistentKeepalive = 25\n";
            } finally {
                Arrays.fill(secret, (byte) 0);
            }
        } catch (Exception ignored) {
            return null;
        }
    }

    private int availableAddress() {
        boolean[] used = new boolean[256];
        used[testPeerSuffix] = true;
        for (WireGuardStore.Peer peer : store.peers) {
            used[peer.suffix] = true;
        }
        for (int suffix = 2; suffix < 255; suffix++) {
            if (!used[suffix]) {
                return suffix;
            }
        }
        throw new IllegalStateException("No WireGuard address available");
    }

    private WireGuardStore.Peer findPeer(String id) {
        if (store != null) {
            for (WireGuardStore.Peer peer : store.peers) {
                if (peer.id.equals(id)) {
                    return peer;
                }
            }
        }
        return null;
    }

    private void publish(Status status) {
        List<PeerInfo> peers = new ArrayList<>();
        long traffic = 0;
        if (store != null) {
            for (WireGuardStore.Peer peer : store.peers) {
                peers.add(new PeerInfo(peer));
                traffic += peer.received + peer.sent;
            }
        }
        snapshot = new Snapshot(status, peers, traffic,
                new HashSet<>(recentHandshakeEndpoints.values()));
        main.post(() -> {
            for (Runnable observer : observers) {
                observer.run();
            }
        });
    }

    private static String ipv4(int suffix) {
        return "10.66.0." + suffix;
    }
}
