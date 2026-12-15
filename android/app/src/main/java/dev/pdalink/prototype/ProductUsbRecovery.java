package dev.pdalink.prototype;

/** Product USB retry state, owned by the service's main thread. */
final class ProductUsbRecovery {
    static final int REOPEN_LIMIT = 5;
    static final long ENUMERATION_DELAY_MS = 500;
    static final long WATCH_DELAY_MS = 30_000;

    enum UsbState { IGNORE, DETACH, CHECK_ACCESSORY }
    record Retry(long delayMillis, boolean watchOnly) {}

    private int attempts;
    private boolean detachHandled;
    private boolean permissionNoticeShown;

    static UsbState usbState(boolean enabled, boolean bridgePresent, boolean connected,
                             boolean configured, boolean accessory) {
        if (!enabled) return UsbState.IGNORE;
        if (!connected) return UsbState.DETACH;
        return !bridgePresent && configured && accessory ? UsbState.CHECK_ACCESSORY : UsbState.IGNORE;
    }

    static boolean canReopen(boolean enabled, boolean bridgePresent, int generation, int scheduledGeneration) {
        return enabled && !bridgePresent && generation == scheduledGeneration;
    }

    boolean detached() {
        if (detachHandled) return false;
        detachHandled = true;
        resetAttempts();
        return true;
    }

    void accessorySeen() {
        detachHandled = false;
    }

    boolean accessoryReady(boolean present) {
        if (!present) return false;
        accessorySeen();
        resetAttempts();
        return true;
    }

    void resetAttempts() {
        attempts = 0;
    }

    boolean shouldLogFailure() {
        return attempts == 0 || attempts == REOPEN_LIMIT;
    }

    Retry nextRetry() {
        if (attempts >= REOPEN_LIMIT) return new Retry(WATCH_DELAY_MS, true);
        return new Retry(1000L << attempts++, false);
    }

    boolean showPermissionNotice() {
        if (permissionNoticeShown) return false;
        permissionNoticeShown = true;
        return true;
    }

    boolean clearPermissionNotice() {
        boolean wasShown = permissionNoticeShown;
        permissionNoticeShown = false;
        return wasShown;
    }
}
