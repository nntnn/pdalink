package dev.pdalink.prototype;

import org.junit.Test;
import static org.junit.Assert.assertEquals;

public class AdbUsbStateTest {
    @Test public void accessoryWithAdb() {
        assertEquals(AdbUsbState.ACTIVE, AdbUsbState.fromUsb(true, true, true));
    }

    @Test public void accessoryWithoutAdb() {
        assertEquals(AdbUsbState.INACTIVE, AdbUsbState.fromUsb(true, true, false));
    }

    @Test public void disconnectedOrNegotiatingIsNotEvidenceOfDisabledDebugging() {
        assertEquals(AdbUsbState.UNKNOWN, AdbUsbState.fromUsb(false, false, false));
        assertEquals(AdbUsbState.UNKNOWN, AdbUsbState.fromUsb(false, true, true));
        assertEquals(AdbUsbState.UNKNOWN, AdbUsbState.fromUsb(true, false, false));
    }
}
