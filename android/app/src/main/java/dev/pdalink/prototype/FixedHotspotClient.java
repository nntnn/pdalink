package dev.pdalink.prototype;

import android.content.ComponentName;
import android.content.Context;
import android.content.ServiceConnection;
import android.os.Handler;
import android.os.IBinder;
import android.os.RemoteException;

import rikka.shizuku.Shizuku;

/** Bridges one ProxyService activation to its non-daemon Shizuku UserService. */
final class FixedHotspotClient implements ServiceConnection {
    interface Listener {
        void onReady();
        void onStarted();
        void onFailure(int message);
    }

    private final Handler main;
    private final Listener listener;
    private final Shizuku.UserServiceArgs args;
    private final Runnable timeout = () -> fail(R.string.fixed_hotspot_failed);
    private IFixedHotspotService service;
    private boolean closed;

    FixedHotspotClient(Context context, Handler main, Listener listener) {
        this.main = main;
        this.listener = listener;
        args = new Shizuku.UserServiceArgs(new ComponentName(context, FixedHotspotUserService.class))
                .processNameSuffix("fixed_hotspot").daemon(false);
    }

    void bind() {
        main.postDelayed(timeout, 25_000);
        try {
            Shizuku.bindUserService(args, this);
        } catch (RuntimeException e) {
            fail(R.string.fixed_hotspot_failed);
        }
    }

    @Override public void onServiceConnected(ComponentName name, IBinder binder) {
        main.post(() -> {
            if (closed) return;
            service = IFixedHotspotService.Stub.asInterface(binder);
            try {
                if (service.canStart()) {
                    listener.onReady();
                } else {
                    fail(R.string.fixed_hotspot_shell_background);
                }
            } catch (RemoteException | RuntimeException e) {
                fail(R.string.fixed_hotspot_failed);
            }
        });
    }

    @Override public void onServiceDisconnected(ComponentName name) {
        main.post(() -> fail(R.string.fixed_hotspot_failed));
    }

    void start(FixedHotspotConfig config) {
        if (closed || service == null) return;
        try {
            service.start(config.ssid, config.passphrase, new IFixedHotspotCallback.Stub() {
                @Override public void started() {
                    main.post(() -> {
                        if (closed) return;
                        main.removeCallbacks(timeout);
                        listener.onStarted();
                    });
                }

                @Override public void failed(int reason) {
                    main.post(() -> fail(reason == FixedHotspotUserService.STOPPED
                            ? R.string.hotspot_ended : R.string.fixed_hotspot_failed));
                }
            });
        } catch (RemoteException | RuntimeException e) {
            fail(R.string.fixed_hotspot_failed);
        }
    }

    void close() {
        if (closed) return;
        closed = true;
        main.removeCallbacks(timeout);
        IFixedHotspotService remote = service;
        service = null;
        if (remote != null) {
            try {
                remote.destroy();
            } catch (RemoteException | RuntimeException ignored) {
                // The Wi-Fi callback dies with the remote process.
            }
        }
        try {
            Shizuku.unbindUserService(args, this, true);
        } catch (RuntimeException ignored) {
            // The remote destroy request also covers losing the Shizuku manager connection.
        }
    }

    private void fail(int message) {
        if (!closed) listener.onFailure(message);
    }
}
