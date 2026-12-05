package dev.pdalink.prototype;

import android.annotation.TargetApi;
import android.content.Context;
import android.content.SharedPreferences;
import android.net.wifi.p2p.WifiP2pConfig;
import android.os.Build;

final class WifiDirectBand {
    static final String AUTO = "auto";
    static final String BAND_2_GHZ = "2ghz";
    static final String BAND_5_GHZ = "5ghz";
    private static final String PREF_USER_SELECTED_BAND = "wifi_direct_band_user_selected";

    private static final String PREFS_NAME = "pdalink_proxy";
    private static final String PREF_WIFI_DIRECT_BAND = "wifi_direct_band";

    private WifiDirectBand() {
    }

    static boolean supportsSelection() {
        return Build.VERSION.SDK_INT >= 29;
    }

    static String normalize(String value) {
        if (BAND_2_GHZ.equals(value) || BAND_5_GHZ.equals(value)) {
            return value;
        }
        return AUTO;
    }

    static String load(Context context) {
        SharedPreferences preferences =
                context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE);
        String normalized = normalize(preferences.getString(PREF_WIFI_DIRECT_BAND, BAND_2_GHZ));
        // Earlier versions also saved Automatic on an ordinary start.
        if (AUTO.equals(normalized) && !preferences.getBoolean(PREF_USER_SELECTED_BAND, false)) {
            normalized = BAND_2_GHZ;
        }
        return supportsSelection() ? normalized : AUTO;
    }

    static String save(Context context, String value) {
        String normalized = supportsSelection() ? normalize(value) : AUTO;
        context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
                .edit()
                .putString(PREF_WIFI_DIRECT_BAND, normalized)
                .putBoolean(PREF_USER_SELECTED_BAND, true)
                .apply();
        return normalized;
    }

    @TargetApi(29)
    static int toPlatformBand(String value) {
        switch (normalize(value)) {
            case BAND_2_GHZ:
                return WifiP2pConfig.GROUP_OWNER_BAND_2GHZ;
            case BAND_5_GHZ:
                return WifiP2pConfig.GROUP_OWNER_BAND_5GHZ;
            default:
                return WifiP2pConfig.GROUP_OWNER_BAND_AUTO;
        }
    }

    static boolean matchesFrequency(String value, int frequencyMhz) {
        switch (normalize(value)) {
            case BAND_2_GHZ:
                return frequencyMhz >= 2400 && frequencyMhz < 2500;
            case BAND_5_GHZ:
                return frequencyMhz >= 4900 && frequencyMhz < 5900;
            default:
                return true;
        }
    }

    static String label(String value) {
        switch (normalize(value)) {
            case BAND_2_GHZ:
                return "2.4 GHz";
            case BAND_5_GHZ:
                return "5 GHz";
            default:
                return "Automatic";
        }
    }

    static String frequencyLabel(int frequencyMhz) {
        if (frequencyMhz >= 2400 && frequencyMhz < 2500) {
            return "2.4 GHz (" + frequencyMhz + " MHz)";
        }
        if (frequencyMhz >= 4900 && frequencyMhz < 5900) {
            return "5 GHz (" + frequencyMhz + " MHz)";
        }
        return frequencyMhz > 0 ? frequencyMhz + " MHz" : "not active";
    }
}
