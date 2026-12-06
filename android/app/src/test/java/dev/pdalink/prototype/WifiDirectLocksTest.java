package dev.pdalink.prototype;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertTrue;

import org.junit.Test;

public class WifiDirectLocksTest {
    private final FakeLock highPerf = new FakeLock();
    private final FakeLock lowLatency = new FakeLock();
    private final WifiDirectLocks locks = new WifiDirectLocks(highPerf, lowLatency);

    @Test
    public void groupStartAcquiresOnceAndStopReleasesBoth() {
        locks.update(false, true);
        assertReleased();
        locks.update(true, true);
        locks.update(true, true);
        assertHeld();
        assertEquals(1, highPerf.acquisitions);
        assertEquals(1, lowLatency.acquisitions);

        locks.update(false, true);
        locks.update(false, true);
        assertReleased();
        assertEquals(1, highPerf.releases);
        assertEquals(1, lowLatency.releases);
    }

    @Test
    public void settingOffReleasesImmediatelyAndCanBeReenabled() {
        locks.update(true, false);
        assertReleased();
        assertEquals(0, highPerf.acquisitions);
        assertEquals(0, lowLatency.acquisitions);
        locks.update(true, true);
        assertHeld();
        locks.update(true, false);
        assertReleased();
        locks.update(true, true);
        assertHeld();
    }

    @Test
    public void serviceDestroyReleasesBothAndLateCallbacksCannotReacquire() {
        locks.update(true, true);
        locks.close();
        locks.update(true, true);
        locks.close();
        assertReleased();
        assertEquals(1, highPerf.releases);
        assertEquals(1, lowLatency.releases);
    }

    @Test
    public void replacementServiceHoldsItsOwnLocksOnlyAfterGroupRestores() {
        locks.update(true, true);
        locks.close();
        FakeLock replacementHighPerf = new FakeLock();
        FakeLock replacementLowLatency = new FakeLock();
        WifiDirectLocks replacement = new WifiDirectLocks(replacementHighPerf, replacementLowLatency);
        replacement.update(false, true);
        assertFalse(replacement.isHighPerfHeld());
        assertFalse(replacement.isLowLatencyHeld());
        replacement.update(true, true);
        assertTrue(replacement.isHighPerfHeld());
        assertTrue(replacement.isLowLatencyHeld());
        assertReleased();
    }

    @Test
    public void highPerformanceStillWorksWhenLowLatencyIsUnavailable() {
        WifiDirectLocks legacy = new WifiDirectLocks(highPerf, null);
        legacy.update(true, true);
        assertTrue(legacy.isHighPerfHeld());
        assertFalse(legacy.isLowLatencyHeld());
        legacy.close();
        assertFalse(legacy.isHighPerfHeld());
    }

    private void assertHeld() {
        assertTrue(locks.isHighPerfHeld());
        assertTrue(locks.isLowLatencyHeld());
    }

    private void assertReleased() {
        assertFalse(locks.isHighPerfHeld());
        assertFalse(locks.isLowLatencyHeld());
    }

    private static final class FakeLock implements WifiDirectLocks.Lock {
        private boolean held;
        private int acquisitions;
        private int releases;

        @Override
        public void setHeld(boolean value) {
            held = value;
            if (value) {
                acquisitions++;
            } else {
                releases++;
            }
        }

        @Override
        public boolean isHeld() {
            return held;
        }
    }
}
