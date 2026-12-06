package dev.pdalink.prototype;

/** Keeps the service's Wi-Fi locks scoped to an owned, enabled Direct group. */
final class WifiDirectLocks {
    interface Lock {
        void setHeld(boolean held);
        boolean isHeld();
    }

    private final Lock highPerf;
    private final Lock lowLatency;
    private boolean closed;

    WifiDirectLocks(Lock highPerf, Lock lowLatency) {
        this.highPerf = highPerf;
        this.lowLatency = lowLatency;
    }

    void update(boolean groupRunning, boolean enabled) {
        boolean hold = !closed && groupRunning && enabled;
        setHeld(highPerf, hold);
        setHeld(lowLatency, hold);
    }

    void close() {
        closed = true;
        update(false, false);
    }

    boolean isHighPerfHeld() {
        return highPerf != null && highPerf.isHeld();
    }

    boolean isLowLatencyHeld() {
        return lowLatency != null && lowLatency.isHeld();
    }

    private static void setHeld(Lock lock, boolean held) {
        if (lock != null && lock.isHeld() != held) {
            lock.setHeld(held);
        }
    }
}
