package dev.pdalink.prototype;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertNotNull;
import static org.junit.Assert.assertNull;

import org.junit.Test;

public class WifiDirectKeepAwakeTest {
    private final FakeScheduler scheduler = new FakeScheduler();
    private final FakeRadio radio = new FakeRadio();
    private final WifiDirectKeepAwake keepAwake = new WifiDirectKeepAwake(scheduler, radio);

    @Test
    public void requiresOptInOwnedGroupScreenOffAndZeroClients() {
        keepAwake.update(false, true, false, 0, 90);
        keepAwake.update(true, false, false, 0, 90);
        keepAwake.update(true, true, true, 0, 90);
        keepAwake.update(true, true, false, 1, 90);
        keepAwake.update(true, true, false, -1, 90);
        assertNull(scheduler.pending);
        assertEquals(0, radio.pulses);
    }

    @Test
    public void schedulesAndRepeatsWithoutRestartingOnDuplicateGroupReports() {
        eligible(90);
        Runnable first = scheduler.pending;
        eligible(90);
        assertEquals(first, scheduler.pending);
        assertEquals(90_000, scheduler.delay);
        scheduler.pending.run();
        assertNotNull(scheduler.pending);
        assertEquals(1, radio.pulses);
        scheduler.pending.run();
        assertEquals(2, radio.pulses);
    }

    @Test
    public void cancelsImmediatelyOnJoinScreenOnGroupLossOrOptOut() {
        eligible(90);
        Runnable stale = scheduler.pending;
        keepAwake.update(true, true, false, 1, 90);
        assertNull(scheduler.pending);
        stale.run();
        assertEquals(0, radio.pulses);
        eligible(90);
        keepAwake.update(true, true, true, 0, 90);
        eligible(90);
        keepAwake.update(true, false, false, 0, 90);
        eligible(90);
        keepAwake.update(false, true, false, 0, 90);
        assertNull(scheduler.pending);
        assertEquals(4, radio.stops);
    }

    @Test
    public void intervalChangesCancelStaleAlarmAndClampToSupportedRange() {
        eligible(15);
        assertEquals(60_000, scheduler.delay);
        Runnable stale = scheduler.pending;
        eligible(180);
        assertEquals(120_000, scheduler.delay);
        stale.run();
        assertEquals(0, radio.pulses);
        scheduler.pending.run();
        keepAwake.stop();
        assertEquals(1, radio.pulses);
        assertEquals(1, radio.stops);
        assertNull(scheduler.pending);
    }

    private void eligible(int seconds) {
        keepAwake.update(true, true, false, 0, seconds);
    }

    private static final class FakeScheduler implements WifiDirectKeepAwake.Scheduler {
        Runnable pending;
        long delay;

        @Override
        public void set(Runnable callback, long delayMillis) {
            pending = callback;
            delay = delayMillis;
        }

        @Override
        public void cancel() {
            pending = null;
        }
    }

    private static final class FakeRadio implements WifiDirectKeepAwake.Radio {
        int pulses;
        int stops;

        @Override
        public void checkAndListen() {
            pulses++;
        }

        @Override
        public void stopListening() {
            stops++;
        }
    }
}
