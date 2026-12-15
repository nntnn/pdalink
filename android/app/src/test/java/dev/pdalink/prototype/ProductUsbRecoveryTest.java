package dev.pdalink.prototype;

import org.junit.Test;

import static dev.pdalink.prototype.ProductUsbRecovery.UsbState.CHECK_ACCESSORY;
import static dev.pdalink.prototype.ProductUsbRecovery.UsbState.DETACH;
import static dev.pdalink.prototype.ProductUsbRecovery.UsbState.IGNORE;
import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertTrue;

public class ProductUsbRecoveryTest {
    private final ProductUsbRecovery recovery = new ProductUsbRecovery();

    @Test
    public void configuredAccessoryAfterExhaustionCanReopen() {
        assertEquals(DETACH, ProductUsbRecovery.usbState(true, true, false, false, false));
        assertTrue(recovery.detached());
        exhaustFastRetries();
        assertEquals(CHECK_ACCESSORY, ProductUsbRecovery.usbState(true, false, true, true, true));
        assertEquals(500, ProductUsbRecovery.ENUMERATION_DELAY_MS);
        assertTrue(ProductUsbRecovery.canReopen(true, false, 4, 4));
        assertFalse(recovery.accessoryReady(false));
        assertTrue(recovery.accessoryReady(true));
        assertEquals(new ProductUsbRecovery.Retry(1000, false), recovery.nextRetry());
    }

    @Test
    public void slowWatchContinuesWithoutUsbStateAndCanReopenWhenAccessoryAppears() {
        exhaustFastRetries();
        assertFalse(recovery.accessoryReady(false));
        assertEquals(new ProductUsbRecovery.Retry(30_000, true), recovery.nextRetry());
        assertFalse(recovery.accessoryReady(false));
        assertEquals(new ProductUsbRecovery.Retry(30_000, true), recovery.nextRetry());
        assertTrue(ProductUsbRecovery.canReopen(true, false, 4, 4));
        assertTrue(recovery.accessoryReady(true));
        assertEquals(new ProductUsbRecovery.Retry(1000, false), recovery.nextRetry());
    }

    @Test
    public void duplicateDetachDoesNotResetBackoff() {
        assertTrue(recovery.detached());
        assertEquals(new ProductUsbRecovery.Retry(1000, false), recovery.nextRetry());
        assertFalse(recovery.detached());
        assertEquals(new ProductUsbRecovery.Retry(2000, false), recovery.nextRetry());
        recovery.accessorySeen();
        assertTrue(recovery.detached());
    }

    @Test
    public void ignoresConnectedBridgeAndObsoleteGeneration() {
        assertEquals(IGNORE, ProductUsbRecovery.usbState(true, true, true, true, true));
        assertFalse(ProductUsbRecovery.canReopen(true, true, 4, 4));
        assertFalse(ProductUsbRecovery.canReopen(true, false, 5, 4));
    }

    @Test
    public void ignoresOtherUsbModesAndIncompleteEnumeration() {
        assertEquals(IGNORE, ProductUsbRecovery.usbState(false, false, true, true, true));
        assertEquals(IGNORE, ProductUsbRecovery.usbState(false, true, false, false, false));
        assertEquals(IGNORE, ProductUsbRecovery.usbState(true, false, true, false, true));
        assertEquals(IGNORE, ProductUsbRecovery.usbState(true, false, true, true, false));
        assertFalse(ProductUsbRecovery.canReopen(false, false, 4, 4));
    }

    @Test
    public void permissionNoticeIsShownOnceUntilCleared() {
        assertTrue(recovery.showPermissionNotice());
        assertFalse(recovery.showPermissionNotice());
        assertTrue(recovery.clearPermissionNotice());
        assertFalse(recovery.clearPermissionNotice());
        assertTrue(recovery.showPermissionNotice());
    }

    private void exhaustFastRetries() {
        for (long expected : new long[]{1000, 2000, 4000, 8000, 16000}) {
            assertEquals(new ProductUsbRecovery.Retry(expected, false), recovery.nextRetry());
        }
    }
}
