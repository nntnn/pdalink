package dev.pdalink.prototype;

/** Runs only on the service's main thread. */
final class WifiDirectKeepAwake {
    static final int MIN_SECONDS = 60;
    static final int DEFAULT_SECONDS = 90;
    static final int MAX_SECONDS = 120;
    static final long LISTEN_MILLIS = 2_000;

    interface Scheduler {
        void set(Runnable callback, long delayMillis);
        void cancel();
    }

    interface Radio {
        void checkAndListen();
        void stopListening();
    }

    private final Scheduler scheduler;
    private final Radio radio;
    private long intervalMillis;
    private Runnable nextTick;

    WifiDirectKeepAwake(Scheduler scheduler, Radio radio) {
        this.scheduler = scheduler;
        this.radio = radio;
    }

    static int intervalSeconds(int seconds) {
        return Math.max(MIN_SECONDS, Math.min(MAX_SECONDS, seconds));
    }

    void update(boolean enabled, boolean ownedGroup, boolean interactive, int clientCount,
            int seconds) {
        if (!enabled || !ownedGroup || interactive || clientCount != 0) {
            stop();
            return;
        }
        long interval = intervalSeconds(seconds) * 1_000L;
        if (nextTick == null || interval != intervalMillis) {
            if (nextTick != null) {
                scheduler.cancel();
            }
            intervalMillis = interval;
            schedule();
        }
    }

    private void schedule() {
        nextTick = new Runnable() {
            @Override
            public void run() {
                if (nextTick == this) {
                    schedule();
                    radio.checkAndListen();
                }
            }
        };
        scheduler.set(nextTick, intervalMillis);
    }

    void stop() {
        if (nextTick != null) {
            nextTick = null;
            scheduler.cancel();
            radio.stopListening();
        }
    }
}
