package dev.pdalink.prototype;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.os.Build;
import android.util.Log;

/** Restores saved sharing after Android makes credential-encrypted storage available. */
public final class SharingRecoveryReceiver extends BroadcastReceiver {
    private static final String TAG = "PdaLinkRestore";
    private static final String CHANNEL = "pdalink_restore";
    static final int NOTIFICATION_ID = 78;

    static boolean shouldRestore(String action, boolean enabled) {
        return enabled && (Intent.ACTION_BOOT_COMPLETED.equals(action)
                || Intent.ACTION_MY_PACKAGE_REPLACED.equals(action));
    }

    @Override public void onReceive(Context context, Intent intent) {
        SharedPreferences prefs = context.getSharedPreferences(
                ProxyService.PREFS_NAME, Context.MODE_PRIVATE);
        String mode = prefs.getString(ProxyService.PREF_MODE, "");
        boolean direct = ProxyService.savedDirectEnabled(prefs, mode);
        boolean usb = ProxyService.savedUsbEnabled(prefs, mode);
        boolean fixedHotspot = prefs.getBoolean(ProxyService.PREF_FIXED_HOTSPOT, false);
        String action = intent.getAction();
        if (!shouldRestore(action, direct || usb || fixedHotspot)) {
            Log.i(TAG, "No saved sharing to restore for " + action);
            return;
        }

        Log.i(TAG, "Restoring after " + action + " (Direct=" + direct + ", USB=" + usb + ")");
        Intent service = new Intent(context, ProxyService.class)
                .setAction(ProxyActions.ACTION_RESTORE);
        try {
            if (Build.VERSION.SDK_INT >= 26) context.startForegroundService(service);
            else context.startService(service);
        } catch (IllegalStateException | SecurityException error) {
            Log.w(TAG, "Android blocked sharing restore: " + error.getClass().getSimpleName());
            promptToResume(context, service);
        }
    }

    private void promptToResume(Context context, Intent service) {
        NotificationManager manager = context.getSystemService(NotificationManager.class);
        if (manager == null || (Build.VERSION.SDK_INT >= 24 && !manager.areNotificationsEnabled())) {
            return;
        }
        int flags = PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE;
        Notification.Builder notification;
        PendingIntent resume;
        if (Build.VERSION.SDK_INT >= 26) {
            manager.createNotificationChannel(new NotificationChannel(
                    CHANNEL, "Resume PdaLink sharing", NotificationManager.IMPORTANCE_DEFAULT));
            notification = new Notification.Builder(context, CHANNEL);
            resume = PendingIntent.getForegroundService(context, 0, service, flags);
        } else {
            notification = new Notification.Builder(context);
            resume = PendingIntent.getService(context, 0, service, flags);
        }
        manager.notify(NOTIFICATION_ID, notification.setSmallIcon(R.drawable.ic_app)
                .setContentTitle("Resume PdaLink sharing")
                .setContentText("Tap to restart your saved sharing modes.")
                .setContentIntent(resume)
                .setAutoCancel(true)
                .build());
    }
}
