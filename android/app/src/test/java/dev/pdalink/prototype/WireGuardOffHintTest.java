package dev.pdalink.prototype;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertTrue;

import org.junit.Test;

import java.util.Collections;
import java.util.Set;

public final class WireGuardOffHintTest {
    private static final String IPAD = "192.168.49.210";
    private static final String LEGACY_LAPTOP = "192.168.49.200";
    private static final String LAPTOP = "192.168.49.201";
    private static final String APPLE_PAC = "networkd/1 CFNetwork/1 Darwin/24.0.0";
    private static final String MOBILE = "Mozilla/5.0 (iPad; CPU OS 18_0 like Mac OS X)";
    private static final Set<String> NO_HANDSHAKES = Collections.emptySet();

    @Test
    public void excludesCurrentAndLegacyLaptopProbes() {
        WireGuardOffHint tracker = new WireGuardOffHint();
        tracker.record(LEGACY_LAPTOP, true, null, 0);
        tracker.record(LEGACY_LAPTOP, false, null, 10);
        tracker.record(LEGACY_LAPTOP, false, "Mozilla/5.0 (X11; Linux x86_64)", 20);
        tracker.record(LAPTOP, true, "PdaLink/0.1.0", 0);
        tracker.record(LAPTOP, false, MOBILE, 10);
        assertTrue(tracker.warnedClients(20, true, NO_HANDSHAKES).isEmpty());
    }

    @Test
    public void requiresRegisteredPeerAndRecentProxyTraffic() {
        WireGuardOffHint tracker = new WireGuardOffHint();
        tracker.record(IPAD, true, APPLE_PAC, 0);
        assertTrue(tracker.warnedClients(1, true, NO_HANDSHAKES).isEmpty());
        tracker.record(IPAD, false, null, 2);
        assertTrue(tracker.warnedClients(2, false, NO_HANDSHAKES).isEmpty());
        assertEquals(Collections.singletonList(IPAD), tracker.warnedClients(2, true, NO_HANDSHAKES));
    }

    @Test
    public void activeTunnelSuppressesHintAndReconnectionClearsIt() {
        WireGuardOffHint tracker = new WireGuardOffHint();
        tracker.record(IPAD, true, APPLE_PAC, 0);
        tracker.record(IPAD, false, null, 10);
        Set<String> ipadTunnel = Collections.singleton(IPAD);
        assertTrue(tracker.warnedClients(10, true, ipadTunnel).isEmpty());
        long stale = WireGuardOffHint.HANDSHAKE_WINDOW_MS;
        tracker.record(IPAD, false, null, stale);
        assertEquals(Collections.singletonList(IPAD),
                tracker.warnedClients(stale, true, Collections.singleton(LAPTOP)));
        assertTrue(tracker.warnedClients(stale + 5_000, true, ipadTunnel).isEmpty());
    }

    @Test
    public void expiresTrafficAndEventuallyForgetsMobileEvidence() {
        WireGuardOffHint tracker = new WireGuardOffHint();
        tracker.record(IPAD, false, MOBILE, 0);
        long expired = WireGuardOffHint.PROXY_WINDOW_MS;
        assertTrue(tracker.warnedClients(expired, true, NO_HANDSHAKES).isEmpty());
        tracker.record(IPAD, false, null, expired + 1);
        assertEquals(Collections.singletonList(IPAD),
                tracker.warnedClients(expired + 1, true, NO_HANDSHAKES));
        long forgotten = expired + 1 + WireGuardOffHint.IDLE_RETENTION_MS;
        tracker.warnedClients(forgotten, true, NO_HANDSHAKES);
        tracker.record(IPAD, false, null, forgotten);
        assertTrue(tracker.warnedClients(forgotten, true, NO_HANDSHAKES).isEmpty());
    }

    @Test
    public void departureClearsImmediatelyAndTrackingHasAFixedCapacity() {
        WireGuardOffHint tracker = new WireGuardOffHint();
        tracker.record(IPAD, false, MOBILE, 0);
        tracker.forget(Collections.singleton(IPAD));
        assertTrue(tracker.warnedClients(1, true, NO_HANDSHAKES).isEmpty());
        tracker.record(IPAD, false, MOBILE, 2);
        for (int i = 0; i < WireGuardOffHint.MAX_CLIENTS; i++) {
            tracker.record("192.168.49." + (i + 2), false, MOBILE, i + 3);
        }
        assertEquals(WireGuardOffHint.MAX_CLIENTS, tracker.warnedClients(100, true, NO_HANDSHAKES).size());
        tracker.record(IPAD, false, null, 101);
        assertFalse(tracker.warnedClients(101, true, NO_HANDSHAKES).contains(IPAD));
    }
}
