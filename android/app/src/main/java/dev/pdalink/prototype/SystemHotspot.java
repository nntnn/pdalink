package dev.pdalink.prototype;

import java.util.Collections;
import java.util.List;

/** Combines the Wi-Fi AP transition and the downstream interfaces reported by Android. */
final class SystemHotspot {
    static final String AP_ACTION = "android.net.wifi.WIFI_AP_STATE_CHANGED";
    static final String TETHER_ACTION = "android.net.conn.TETHER_STATE_CHANGED";
    static final String AP_INTERFACE = "android.net.wifi.extra.WIFI_AP_INTERFACE_NAME";
    static final String AP_MODE = "android.net.wifi.extra.WIFI_AP_MODE";
    static final String TETHER_INTERFACES = "tetherArray";
    static final String LOCAL_INTERFACES = "android.net.extra.ACTIVE_LOCAL_ONLY";
    static final int TETHERED = 1;
    static final int DISABLING = 10;
    static final int DISABLED = 11;
    static final int ENABLING = 12;
    static final int ENABLED = 13;
    static final int FAILED = 14;

    private int apState = -1;
    private String apInterface;
    private List<String> tethered;
    private List<String> localOnly = Collections.emptyList();

    void onApState(int state, int mode, String iface, boolean localHotspotRequested) {
        if (mode != TETHERED && (mode != -1 || localHotspotRequested)) {
            return;
        }
        switch (state) {
            case ENABLING:
            case ENABLED:
            case DISABLING:
                apState = state;
                if (iface != null && !iface.isEmpty()) {
                    apInterface = iface;
                }
                break;
            case DISABLED:
            case FAILED:
                apState = state;
                apInterface = null;
                break;
            default:
                break;
        }
    }

    void onTetherState(List<String> tethered, List<String> localOnly) {
        this.tethered = tethered;
        this.localOnly = localOnly == null ? Collections.emptyList() : localOnly;
    }

    boolean establishedDownstream() {
        return tethered != null && !tethered.isEmpty();
    }

    boolean downstreamStateKnown() {
        return tethered != null;
    }

    boolean active(List<LocalHotspotAddressSelector.InterfaceAddress> addresses,
                   boolean localHotspotRequested) {
        return apState == ENABLING || apState == ENABLED || apState == DISABLING
                || tetheredApInterface() != null
                || (apState == -1 && tethered == null && !localHotspotRequested
                    && LocalHotspotAddressSelector.systemHotspot(addresses, null, localOnly) != null);
    }

    LocalHotspotAddressSelector.InterfaceAddress gateway(
            List<LocalHotspotAddressSelector.InterfaceAddress> addresses) {
        String iface = tetheredApInterface();
        if (iface == null && apState == ENABLED) {
            iface = apInterface;
        }
        if (iface == null && (apState == ENABLING || apState == DISABLING || tethered != null)
                && apState != ENABLED) {
            return null;
        }
        return LocalHotspotAddressSelector.systemHotspot(addresses, iface, localOnly);
    }

    private String tetheredApInterface() {
        if (tethered == null) return null;
        if (apInterface != null && tethered.contains(apInterface)) return apInterface;
        for (String iface : tethered) {
            if (LocalHotspotAddressSelector.isSoftApInterface(iface) || "wlan1".equals(iface)) {
                return iface;
            }
        }
        return null;
    }

    static boolean gatewayChanged(String lastGateway, String gateway) {
        return !lastGateway.isEmpty() && !lastGateway.equals(gateway);
    }
}
