package dev.pdalink.prototype;

/** Invalidates pending callbacks when Android leaves a P2P operation unanswered. */
final class DirectRequestWatchdog {
    interface Scheduler {
        void schedule(Runnable task);
        void cancel(Runnable task);
    }

    private final Scheduler scheduler;
    private final Runnable onTimeout;
    private int generation;
    private volatile boolean waiting;

    DirectRequestWatchdog(Scheduler scheduler, Runnable onTimeout) {
        this.scheduler = scheduler;
        this.onTimeout = onTimeout;
    }

    final class Request {
        private final int started = generation;
        private final Runnable timeout = () -> {
            if (started == generation) {
                generation++;
                waiting = true;
                onTimeout.run();
            }
        };

        boolean finish() {
            scheduler.cancel(timeout);
            return started == generation;
        }
    }

    Request begin() {
        Request request = new Request();
        scheduler.schedule(request.timeout);
        return request;
    }

    boolean isWaiting() {
        return waiting;
    }

    void reset() {
        generation++;
        waiting = false;
    }
}
