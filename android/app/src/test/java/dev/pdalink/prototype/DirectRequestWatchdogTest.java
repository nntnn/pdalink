package dev.pdalink.prototype;

import org.junit.Test;

import java.util.ArrayList;
import java.util.List;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertTrue;

public class DirectRequestWatchdogTest {
    private final List<Runnable> scheduled = new ArrayList<>();
    private int timeouts;
    private final DirectRequestWatchdog watchdog = new DirectRequestWatchdog(
            new DirectRequestWatchdog.Scheduler() {
                @Override public void schedule(Runnable task) { scheduled.add(task); }
                @Override public void cancel(Runnable task) { scheduled.remove(task); }
            }, () -> timeouts++);

    @Test public void unansweredRequestReportsWaitingAndRejectsStaleCallbacks() {
        DirectRequestWatchdog.Request first = watchdog.begin();
        DirectRequestWatchdog.Request second = watchdog.begin();
        scheduled.remove(0).run();
        scheduled.remove(0).run();
        assertTrue(watchdog.isWaiting());
        assertEquals(1, timeouts);
        assertFalse(first.finish());
        assertFalse(second.finish());
    }

    @Test public void hotspotPauseInvalidatesOldRequestsAndResumeCanComplete() {
        DirectRequestWatchdog.Request beforeHotspot = watchdog.begin();
        watchdog.reset();
        scheduled.remove(0).run();
        assertFalse(beforeHotspot.finish());
        assertFalse(watchdog.isWaiting());
        assertTrue(watchdog.begin().finish());
        assertTrue(scheduled.isEmpty());
        assertEquals(0, timeouts);
    }

    @Test public void retryAfterWaitingStartsWithAFreshDeadline() {
        DirectRequestWatchdog.Request first = watchdog.begin();
        scheduled.remove(0).run();
        watchdog.reset();
        assertFalse(watchdog.isWaiting());
        DirectRequestWatchdog.Request retry = watchdog.begin();
        assertFalse(first.finish());
        assertTrue(retry.finish());
        assertTrue(scheduled.isEmpty());
    }
}
