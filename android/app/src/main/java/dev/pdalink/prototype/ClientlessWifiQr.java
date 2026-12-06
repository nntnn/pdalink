package dev.pdalink.prototype;

final class ClientlessWifiQr {
    private ClientlessWifiQr() {
    }

    static String encode(String ssid, String passphrase) {
        return encode(ssid, passphrase, "WPA2-PSK");
    }

    static String encode(String ssid, String passphrase, String security) {
        String mode = "WPA3-SAE".equals(security) ? "SAE" : "WPA";
        return "WIFI:T:" + mode + ";S:" + escape(ssid) + ";P:" + escape(passphrase) + ";;";
    }

    private static String escape(String value) {
        StringBuilder escaped = new StringBuilder(value.length());
        for (int index = 0; index < value.length(); index++) {
            char character = value.charAt(index);
            if ("\\;,:\"".indexOf(character) >= 0) {
                escaped.append('\\');
            }
            escaped.append(character);
        }
        return escaped.toString();
    }
}
