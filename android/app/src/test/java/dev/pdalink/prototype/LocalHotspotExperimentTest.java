package dev.pdalink.prototype;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertNull;
import static org.junit.Assert.assertTrue;

import org.junit.Test;

import java.util.Arrays;
import java.util.Collections;

public class LocalHotspotExperimentTest {
    @Test
    public void startsOffAndOnlyExposesGatewayAfterProxyBinds() {
        LocalHotspotExperiment hotspot = new LocalHotspotExperiment();
        assertFalse(hotspot.isSelected());
        assertEquals("", hotspot.wireGuardEndpoint("192.168.43.1", true));
        hotspot.select(true);
        assertTrue(hotspot.isSelected());
        assertTrue(hotspot.preservesSavedDirect());
        assertEquals("", hotspot.wireGuardEndpoint("192.168.43.1", false));
        assertEquals("192.168.43.1", hotspot.wireGuardEndpoint("192.168.43.1", true));
    }

    @Test
    public void stopOrSystemFailureRestoresOnlyAnExistingDirectRequest() {
        LocalHotspotExperiment hotspot = new LocalHotspotExperiment();
        hotspot.select(true);
        hotspot.select(false);
        assertTrue(hotspot.end(true));
        assertFalse(hotspot.isSelected());
        assertEquals("", hotspot.wireGuardEndpoint("192.168.43.1", true));
        hotspot.select(false);
        assertFalse(hotspot.end(true));
    }

    @Test
    public void stoppingAllTransportsDoesNotRestartDirect() {
        LocalHotspotExperiment hotspot = new LocalHotspotExperiment();
        hotspot.select(true);
        assertFalse(hotspot.end(false));
        assertFalse(hotspot.preservesSavedDirect());
        assertFalse(hotspot.end(true));
    }

    @Test
    public void experimentalListenerNeverBindsToConcurrentStaOrEthernet() {
        LocalHotspotAddressSelector.InterfaceAddress sta =
                new LocalHotspotAddressSelector.InterfaceAddress("wlan0", "192.168.1.12");
        LocalHotspotAddressSelector.InterfaceAddress ethernet =
                new LocalHotspotAddressSelector.InterfaceAddress("eth0", "192.168.4.12");
        LocalHotspotAddressSelector.InterfaceAddress hotspot =
                new LocalHotspotAddressSelector.InterfaceAddress("swlan0", "192.168.80.1");
        assertNull(LocalHotspotAddressSelector.select(Collections.emptyList(),
                Arrays.asList(sta, ethernet), true));
        assertEquals(hotspot, LocalHotspotAddressSelector.select(Collections.emptyList(),
                Arrays.asList(sta, ethernet, hotspot), true));
    }
}
