package dev.pdalink.prototype;

/** Describes the USB function, not whether a particular computer is authorized. */
enum AdbUsbState {
    ACTIVE, INACTIVE, UNKNOWN;

    static AdbUsbState fromUsb(boolean connected, boolean configured, boolean adb) {
        if (!connected) return UNKNOWN;
        if (adb) return ACTIVE;
        return configured ? INACTIVE : UNKNOWN;
    }
}
