package dev.pdalink.prototype;

import android.content.Context;
import android.hardware.usb.UsbAccessory;
import android.hardware.usb.UsbManager;
import android.os.ParcelFileDescriptor;
import android.util.Base64;
import android.util.Log;

import java.io.Closeable;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;

final class ProductUsbBridge implements Closeable {
    private static final String TAG = "PdaLinkProductUsb";
    private static final boolean DIRECT_USB_NIO = true;

    enum StartResult { CONNECTED, NOT_CONNECTED, PERMISSION_REQUIRED, OPEN_FAILED }

    interface StatusSink {
        void status(String line);
    }

    private final Context context;
    private final int localProxyPort;
    private final NetworkSelector networkSelector;
    private final ProductUsbNio.Accounting accounting;
    private final StatusSink statusSink;
    private final Runnable ended;
    private ProductUsbMux mux;
    private volatile boolean stopped;

    ProductUsbBridge(Context context, int localProxyPort, NetworkSelector networkSelector,
            ProductUsbNio.Accounting accounting, StatusSink statusSink, Runnable ended) {
        this.context = context;
        this.localProxyPort = localProxyPort;
        this.networkSelector = networkSelector;
        this.accounting = accounting;
        this.statusSink = statusSink;
        this.ended = ended;
    }

    static UsbAccessory accessory(UsbManager manager) {
        if (manager != null) {
            UsbAccessory[] accessories = manager.getAccessoryList();
            if (accessories != null) {
                for (UsbAccessory accessory : accessories) {
                    if (matches(accessory)) {
                        return accessory;
                    }
                }
            }
        }
        return null;
    }

    static boolean matches(UsbAccessory accessory) {
        return accessory != null
                && "PdaLink".equals(accessory.getManufacturer())
                && "PdaLink USB".equals(accessory.getModel())
                && "1".equals(accessory.getVersion());
    }

    StartResult start() {
        UsbManager manager = (UsbManager) context.getSystemService(Context.USB_SERVICE);
        UsbAccessory accessory = accessory(manager);
        if (accessory == null) {
            return StartResult.NOT_CONNECTED;
        }
        if (!manager.hasPermission(accessory)) {
            return StartResult.PERMISSION_REQUIRED;
        }
        ParcelFileDescriptor descriptor;
        try {
            descriptor = manager.openAccessory(accessory);
        } catch (RuntimeException ex) {
            return StartResult.OPEN_FAILED;
        }
        if (descriptor == null) {
            return StartResult.OPEN_FAILED;
        }
        mux = new ProductUsbMux(
                new FileInputStream(descriptor.getFileDescriptor()),
                new FileOutputStream(descriptor.getFileDescriptor()),
                descriptor,
                localProxyPort,
                new ProductUsbMux.HostTrust() {
                    @Override
                    public boolean isTrusted(String fingerprint) {
                        boolean trusted = ProductUsbHostTrust.isTrusted(context, fingerprint);
                        if (trusted) {
                            statusSink.status("Product USB host trusted");
                        }
                        return trusted;
                    }

                    @Override
                    public void requestApproval(String fingerprint, String hostName) {
                        statusSink.status("Product USB host approval required: " + fingerprint
                                + " host " + hostName);
                    }

                    @Override
                    public void negotiated(int version, int maxStreams, int windowBytes) {
                        Log.i(TAG, "CONNECT mux v" + version + ": max_streams=" + maxStreams
                                + " window=" + (windowBytes / 1024) + " KiB");
                    }
                },
                bytes -> Base64.encodeToString(bytes, Base64.NO_WRAP),
                DIRECT_USB_NIO ? networkSelector::usbEgress : null,
                System::nanoTime,
                accounting,
                ProductHostBundleAssets.load(context.getAssets()));
        Thread reader = new Thread(this::read, "PdaLinkProductUsbBridge");
        reader.setDaemon(true);
        reader.start();
        return StartResult.CONNECTED;
    }

    private void read() {
        try {
            mux.serve();
        } catch (IOException ex) {
            if (!stopped) {
                statusSink.status("Product USB bridge stopped");
            }
        } finally {
            ended.run();
        }
    }

    boolean isRunning() {
        return mux != null && !mux.isClosed();
    }

    @Override
    public void close() {
        stopped = true;
        if (mux != null) {
            mux.close();
        }
    }
}
