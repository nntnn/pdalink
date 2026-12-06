package dev.pdalink.prototype;

import android.net.wifi.SoftApConfiguration;

import java.security.SecureRandom;

final class FixedHotspotConfig {
    static final int BAND = 1; // SoftApConfiguration.BAND_2GHZ (SystemApi)
    static final int SECURITY = SoftApConfiguration.SECURITY_TYPE_WPA2_PSK;
    static final boolean HIDDEN = false;
    static final boolean AUTO_SHUTDOWN = false;

    final String ssid;
    final String passphrase;

    FixedHotspotConfig(String ssid, String passphrase) {
        if (!ssid.matches("PdaLink-[A-Za-z0-9]{6}") || !passphrase.matches("[A-Za-z0-9]{20}")) {
            throw new IllegalArgumentException("Invalid fixed hotspot credentials");
        }
        this.ssid = ssid;
        this.passphrase = passphrase;
    }

    static FixedHotspotConfig generate(SecureRandom random) {
        return new FixedHotspotConfig("PdaLink-" + WifiDirectCredentials.token(random, 6),
                WifiDirectCredentials.token(random, 20));
    }
}
