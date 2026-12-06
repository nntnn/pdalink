package dev.pdalink.prototype;

import org.junit.Test;

import java.security.SecureRandom;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertTrue;

public class FixedHotspotTest {
    @Test public void generatesVisibleFixedWpa2ConfigWithIdleShutdownDisabled() {
        FixedHotspotConfig config = FixedHotspotConfig.generate(new SecureRandom());
        assertTrue(config.ssid.matches("PdaLink-[A-Za-z0-9]{6}"));
        assertTrue(config.passphrase.matches("[A-Za-z0-9]{20}"));
        assertEquals(android.net.wifi.SoftApConfiguration.SECURITY_TYPE_WPA2_PSK,
                FixedHotspotConfig.SECURITY);
        assertEquals(1, FixedHotspotConfig.BAND);
        assertFalse(FixedHotspotConfig.HIDDEN);
        assertFalse(FixedHotspotConfig.AUTO_SHUTDOWN);
    }

    @Test(expected = IllegalArgumentException.class)
    public void rejectsInvalidPersistedCredentials() {
        new FixedHotspotConfig("PdaLink-abc123", "too-short");
    }

    @Test public void missingPermissionOrBinderKeepsDirectAndDoesNotPublishTheHotspotEndpoint() {
        assertEquals(FixedHotspotAccess.UNSUPPORTED, FixedHotspotAccess.classify(32, true, true));
        assertEquals(FixedHotspotAccess.SERVER_MISSING, FixedHotspotAccess.classify(35, false, true));
        assertEquals(FixedHotspotAccess.PERMISSION_REQUIRED, FixedHotspotAccess.classify(35, true, false));
        assertEquals(FixedHotspotAccess.READY, FixedHotspotAccess.classify(35, true, true));
        LocalHotspotExperiment state = new LocalHotspotExperiment();
        assertEquals("", state.wireGuardEndpoint("192.168.10.1", true));
        assertFalse(state.end(true));
    }

    @Test public void stopOrFailureClearsEndpointAndResumesPreviousDirectOnlyOnce() {
        LocalHotspotExperiment state = new LocalHotspotExperiment();
        state.select(true);
        assertTrue(state.preservesSavedDirect());
        assertEquals("", state.wireGuardEndpoint("192.168.10.1", false));
        assertEquals("192.168.10.1", state.wireGuardEndpoint("192.168.10.1", true));
        assertTrue(state.end(true));
        assertFalse(state.end(true));
        assertEquals("", state.wireGuardEndpoint("192.168.10.1", true));
    }
}
