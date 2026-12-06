package dev.pdalink.prototype;

import android.content.pm.PackageManager;
import android.os.Build;

import rikka.shizuku.Shizuku;

enum FixedHotspotAccess {
    UNSUPPORTED, SERVER_MISSING, PERMISSION_REQUIRED, READY;

    static FixedHotspotAccess classify(int sdk, boolean server, boolean granted) {
        if (sdk < 33) return UNSUPPORTED;
        if (!server) return SERVER_MISSING;
        return granted ? READY : PERMISSION_REQUIRED;
    }

    static FixedHotspotAccess current() {
        if (Build.VERSION.SDK_INT < 33) return UNSUPPORTED;
        boolean server = Shizuku.pingBinder();
        try {
            return classify(Build.VERSION.SDK_INT, server && !Shizuku.isPreV11(),
                    server && Shizuku.getVersion() >= 11
                            && Shizuku.checkSelfPermission() == PackageManager.PERMISSION_GRANTED);
        } catch (RuntimeException e) {
            return classify(Build.VERSION.SDK_INT, false, false);
        }
    }
}
