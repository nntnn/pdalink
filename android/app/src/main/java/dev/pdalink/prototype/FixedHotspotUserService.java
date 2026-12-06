package dev.pdalink.prototype;

import android.app.ActivityManager;
import android.content.Context;
import android.content.pm.PackageManager;
import android.net.wifi.SoftApConfiguration;
import android.net.wifi.WifiManager;
import android.os.Binder;
import android.os.Handler;
import android.os.Looper;
import android.os.Process;
import android.os.RemoteException;

import java.lang.reflect.Method;
import java.util.concurrent.Executor;

/** Loaded by Shizuku in its shell-UID app_process. One reservation per process. */
public final class FixedHotspotUserService extends IFixedHotspotService.Stub {
    static final int SHELL_UID = 2000;
    static final int START_ERROR = -1;
    static final int STOPPED = -2;

    private final Handler main = new Handler(Looper.getMainLooper());
    private final Context shell;
    private final int appUid;
    private final Method startWithConfig;
    private WifiManager.LocalOnlyHotspotReservation reservation;
    private IFixedHotspotCallback owner;
    private final DeathRecipient ownerDeath = () -> main.post(this::closeAndExit);

    public FixedHotspotUserService(Context appContext)
            throws PackageManager.NameNotFoundException, NoSuchMethodException {
        appUid = appContext.getApplicationInfo().uid;
        shell = appContext.createPackageContext("com.android.shell", 0);
        startWithConfig = WifiManager.class.getMethod("startLocalOnlyHotspot",
                SoftApConfiguration.class, Executor.class, WifiManager.LocalOnlyHotspotCallback.class);
    }

    @Override public boolean canStart() {
        enforceAppCaller();
        long identity = Binder.clearCallingIdentity();
        try {
            ActivityManager activity = shell.getSystemService(ActivityManager.class);
            // API 35 Wi-Fi service requires a visible calling UID even with NETWORK_SETTINGS.
            return Process.myUid() == SHELL_UID && activity != null
                    && (int) ActivityManager.class.getMethod("getUidImportance", int.class)
                            .invoke(activity, SHELL_UID)
                            <= ActivityManager.RunningAppProcessInfo.IMPORTANCE_VISIBLE;
        } catch (ReflectiveOperationException e) {
            throw new IllegalStateException("Cannot read shell UID importance");
        } finally {
            Binder.restoreCallingIdentity(identity);
        }
    }

    @Override public void start(String ssid, String passphrase, IFixedHotspotCallback callback) {
        enforceAppCaller();
        if (callback != null) main.post(() -> startOnMain(ssid, passphrase, callback));
    }

    private void startOnMain(String ssid, String passphrase, IFixedHotspotCallback callback) {
        if (owner != null) return;
        owner = callback;
        try {
            owner.asBinder().linkToDeath(ownerDeath, 0);
            FixedHotspotConfig credentials = new FixedHotspotConfig(ssid, passphrase);
            SoftApConfiguration config = buildConfiguration(credentials);
            WifiManager wifi = shell.getSystemService(WifiManager.class);
            if (Process.myUid() != SHELL_UID || wifi == null) {
                fail(START_ERROR);
                return;
            }
            startWithConfig.invoke(wifi, (Executor) main::post, new WifiManager.LocalOnlyHotspotCallback() {
                @Override public void onStarted(WifiManager.LocalOnlyHotspotReservation started) {
                    reservation = started;
                    try {
                        if (!matchesConfiguration(started.getSoftApConfiguration(), credentials)) {
                            fail(START_ERROR);
                            return;
                        }
                        callback.started();
                    } catch (RemoteException e) {
                        closeAndExit();
                    } catch (ReflectiveOperationException | RuntimeException e) {
                        fail(START_ERROR);
                    }
                }

                @Override public void onStopped() { fail(STOPPED); }

                @Override public void onFailed(int reason) { fail(reason); }
            });
        } catch (ReflectiveOperationException | RemoteException | RuntimeException e) {
            fail(START_ERROR);
        }
    }

    // These SystemApi types and methods are absent from the public SDK stubs.
    private static SoftApConfiguration buildConfiguration(FixedHotspotConfig credentials)
            throws ReflectiveOperationException {
        Class<?> builder = Class.forName("android.net.wifi.SoftApConfiguration$Builder");
        Object config = builder.getConstructor().newInstance();
        builder.getMethod("setSsid", String.class).invoke(config, credentials.ssid);
        builder.getMethod("setPassphrase", String.class, int.class)
                .invoke(config, credentials.passphrase, FixedHotspotConfig.SECURITY);
        builder.getMethod("setBand", int.class).invoke(config, FixedHotspotConfig.BAND);
        builder.getMethod("setHiddenSsid", boolean.class).invoke(config, FixedHotspotConfig.HIDDEN);
        builder.getMethod("setAutoShutdownEnabled", boolean.class)
                .invoke(config, FixedHotspotConfig.AUTO_SHUTDOWN);
        return (SoftApConfiguration) builder.getMethod("build").invoke(config);
    }

    private static boolean matchesConfiguration(SoftApConfiguration actual,
            FixedHotspotConfig credentials) throws ReflectiveOperationException {
        Class<SoftApConfiguration> type = SoftApConfiguration.class;
        return actual != null && credentials.ssid.equals(actual.getSsid())
                && credentials.passphrase.equals(actual.getPassphrase())
                && actual.getSecurityType() == FixedHotspotConfig.SECURITY
                && (int) type.getMethod("getBand").invoke(actual) == FixedHotspotConfig.BAND
                && actual.isHiddenSsid() == FixedHotspotConfig.HIDDEN
                && (boolean) type.getMethod("isAutoShutdownEnabled").invoke(actual)
                        == FixedHotspotConfig.AUTO_SHUTDOWN;
    }

    private void fail(int reason) {
        try {
            owner.failed(reason);
        } catch (RemoteException ignored) {
            // Closing the process also releases the framework's callback binder.
        } finally {
            closeAndExit();
        }
    }

    @Override public void destroy() {
        int caller = Binder.getCallingUid();
        if (caller != Process.myUid() && caller != appUid) throw new SecurityException();
        main.post(this::closeAndExit);
    }

    private void enforceAppCaller() {
        if (Binder.getCallingUid() != appUid) throw new SecurityException();
    }

    private void closeAndExit() {
        try {
            if (owner != null) owner.asBinder().unlinkToDeath(ownerDeath, 0);
            if (reservation != null) reservation.close();
        } finally {
            // Before onStarted there is no reservation handle. Binder death cancels that request.
            System.exit(0);
        }
    }
}
