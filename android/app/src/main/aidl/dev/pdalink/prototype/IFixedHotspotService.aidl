package dev.pdalink.prototype;

import dev.pdalink.prototype.IFixedHotspotCallback;

interface IFixedHotspotService {
    // Shizuku's reserved user-service destroy transaction.
    oneway void destroy() = 16777114;
    boolean canStart() = 0;
    oneway void start(String ssid, String passphrase, IFixedHotspotCallback callback) = 1;
}
