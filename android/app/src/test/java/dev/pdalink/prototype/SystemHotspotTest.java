package dev.pdalink.prototype;

import org.junit.Test;

import java.util.Arrays;
import java.util.Collections;
import java.util.List;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertNotNull;
import static org.junit.Assert.assertNull;
import static org.junit.Assert.assertTrue;

public class SystemHotspotTest {
    private static final List<String> NONE = Collections.emptyList();
    private static final List<LocalHotspotAddressSelector.InterfaceAddress> NO_ADDRESS =
            Collections.emptyList();
    private static final LocalHotspotAddressSelector.InterfaceAddress STA = ip("wlan0", "192.168.0.2");
    private static final LocalHotspotAddressSelector.InterfaceAddress AP = ip("swlan0", "10.93.98.170");

    @Test public void pausesBeforeAddressAndResumesOnlyAfterApAndTetheringGoDown() {
        SystemHotspot hotspot = new SystemHotspot();
        hotspot.onTetherState(NONE, NONE);
        assertFalse(hotspot.active(NO_ADDRESS, false));

        hotspot.onApState(SystemHotspot.ENABLING, SystemHotspot.TETHERED, "swlan0", false);
        assertTrue(hotspot.active(NO_ADDRESS, false));
        assertNull(hotspot.gateway(NO_ADDRESS));

        hotspot.onApState(SystemHotspot.ENABLED, SystemHotspot.TETHERED, "swlan0", false);
        hotspot.onTetherState(Collections.singletonList("swlan0"), NONE);
        assertEquals(AP, hotspot.gateway(Arrays.asList(STA, AP)));

        hotspot.onApState(SystemHotspot.DISABLING, SystemHotspot.TETHERED, "swlan0", false);
        hotspot.onTetherState(NONE, NONE);
        assertTrue(hotspot.active(NO_ADDRESS, false));
        assertNull(hotspot.gateway(NO_ADDRESS));
        hotspot.onApState(SystemHotspot.DISABLED, SystemHotspot.TETHERED, "swlan0", false);
        assertFalse(hotspot.active(Arrays.asList(STA, AP), false));
    }

    @Test public void stickyDownstreamDetectsExistingApAndResumesWithoutApBroadcast() {
        SystemHotspot hotspot = new SystemHotspot();
        LocalHotspotAddressSelector.InterfaceAddress bridge = ip("ap_br_wlan1", "192.168.158.1");
        hotspot.onTetherState(Arrays.asList("rndis0", "ap_br_wlan1"), NONE);
        assertTrue(hotspot.active(NO_ADDRESS, false));
        assertEquals(bridge, hotspot.gateway(Arrays.asList(STA, bridge)));
        hotspot.onTetherState(Collections.singletonList("rndis0"), NONE);
        assertFalse(hotspot.active(Arrays.asList(STA, bridge), false));
        assertTrue(hotspot.establishedDownstream());
    }

    @Test public void onlyMatchesWlan1WithTetheringProof() {
        SystemHotspot hotspot = new SystemHotspot();
        LocalHotspotAddressSelector.InterfaceAddress wlan1 = ip("wlan1", "192.168.68.1");
        List<LocalHotspotAddressSelector.InterfaceAddress> addresses = Arrays.asList(STA, wlan1);
        assertFalse(hotspot.active(addresses, false));
        assertNull(hotspot.gateway(addresses));

        hotspot.onTetherState(Collections.singletonList("wlan1"), NONE);
        assertTrue(hotspot.active(addresses, false));
        assertEquals(wlan1, hotspot.gateway(addresses));
    }

    @Test public void ignoresDirectAndLocalOnlyAddressesAndUsesSoftApFallback() {
        SystemHotspot hotspot = new SystemHotspot();
        LocalHotspotAddressSelector.InterfaceAddress direct = ip("p2p-wlan0-0", "192.168.49.1");
        assertFalse(hotspot.active(Arrays.asList(STA, AP, direct), true));
        assertTrue(hotspot.active(Arrays.asList(STA, AP, direct), false));
        assertEquals(AP, hotspot.gateway(Arrays.asList(STA, AP, direct)));

        hotspot.onApState(SystemHotspot.ENABLED, 2, "swlan0", false);
        hotspot.onTetherState(NONE, Collections.singletonList("swlan0"));
        assertFalse(hotspot.active(Arrays.asList(STA, AP, direct), false));
        assertNull(hotspot.gateway(Arrays.asList(STA, AP, direct)));
    }

    @Test public void changedGatewayRequiresQrRefreshAfterFirstSession() {
        SystemHotspot hotspot = new SystemHotspot();
        hotspot.onTetherState(Collections.singletonList("swlan0"), NONE);
        assertFalse(SystemHotspot.gatewayChanged("", AP.address));
        assertFalse(SystemHotspot.gatewayChanged(AP.address, AP.address));
        LocalHotspotAddressSelector.InterfaceAddress newAp = ip("swlan0", "192.168.76.42");
        LocalHotspotAddressSelector.InterfaceAddress selected = hotspot.gateway(Arrays.asList(STA, newAp));
        assertNotNull(selected);
        assertTrue(SystemHotspot.gatewayChanged(AP.address, selected.address));
    }

    @Test public void apFailureReleasesDirectWithoutReusingOldAddress() {
        SystemHotspot hotspot = new SystemHotspot();
        hotspot.onApState(SystemHotspot.ENABLING, SystemHotspot.TETHERED, "swlan0", false);
        assertTrue(hotspot.active(NO_ADDRESS, false));
        hotspot.onApState(SystemHotspot.FAILED, SystemHotspot.TETHERED, "swlan0", false);
        assertFalse(hotspot.active(Collections.singletonList(AP), false));
    }

    private static LocalHotspotAddressSelector.InterfaceAddress ip(String iface, String address) {
        return new LocalHotspotAddressSelector.InterfaceAddress(iface, address);
    }
}
