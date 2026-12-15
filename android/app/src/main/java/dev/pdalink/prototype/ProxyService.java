package dev.pdalink.prototype;

import android.annotation.TargetApi;
import android.app.AlarmManager;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.SharedPreferences;
import android.content.pm.ServiceInfo;
import android.hardware.usb.UsbAccessory;
import android.hardware.usb.UsbManager;
import android.net.MacAddress;
import android.net.wifi.SoftApConfiguration;
import android.net.wifi.WifiConfiguration;
import android.net.wifi.WifiManager;
import android.net.wifi.p2p.WifiP2pConfig;
import android.net.wifi.p2p.WifiP2pDevice;
import android.net.wifi.p2p.WifiP2pGroup;
import android.net.wifi.p2p.WifiP2pManager;
import android.net.wifi.WpsInfo;
import android.os.Build;
import android.os.Handler;
import android.os.IBinder;
import android.os.PowerManager;
import android.os.SystemClock;
import android.util.Log;

import rikka.shizuku.Shizuku;

import java.io.FileDescriptor;
import java.io.PrintWriter;
import java.security.SecureRandom;
import java.net.Inet4Address;
import java.net.InetAddress;
import java.net.NetworkInterface;
import java.net.SocketException;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Comparator;
import java.util.HashMap;
import java.util.HashSet;
import java.util.Iterator;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.atomic.AtomicBoolean;

public class ProxyService extends Service {
    private static final String TAG = "PdaLinkService";
    private static final String CHANNEL_ID = "pdalink_proxy";
    private static final int NOTIFICATION_ID = 77;
    private static final int PRODUCT_USB_PERMISSION_NOTIFICATION_ID = 79;
    private static final String ACTION_USB_STATE = "android.hardware.usb.action.USB_STATE";
    private static boolean productUsbBridgeConnected;
    static final String PREFS_NAME = "pdalink_proxy";
    static final String PREF_MODE = "mode";
    static final String PREF_SCREEN_OFF_JOIN = "wifi_direct_screen_off_join";
    static final boolean DEFAULT_SCREEN_OFF_JOIN = true;
    static final String PREF_DIRECT_KEEP_AWAKE = "wifi_direct_keep_awake_experiment";
    static final String PREF_DIRECT_KEEP_AWAKE_SECONDS = "wifi_direct_keep_awake_seconds";
    static final String PREF_FIXED_HOTSPOT = "fixed_local_hotspot";
    private static String fixedHotspotUiPassphrase = "";
    private static final String DIRECT_KEEP_AWAKE_TAG = "PdaLink:DirectKeepAwake";
    private static final String PREF_USB_PROXY_ENABLED = "usb_proxy_enabled";
    private static final String PREF_WIFI_DIRECT_ENABLED = "wifi_direct_enabled";
    private static final String PREF_LOCAL_HOTSPOT_ENABLED = "local_hotspot_enabled";
    private static final String PREF_WIFI_DIRECT_SSID = "wifi_direct_ssid";
    private static final String PREF_WIFI_DIRECT_PASSPHRASE = "wifi_direct_passphrase";
    private static final String PREF_WIFI_DIRECT_LEGACY_OWNED_SSID = "wifi_direct_legacy_owned_ssid";
    private static final String PREF_WIFI_DIRECT_NATIVE_PEER =
            "wifi_direct_native_peer";
    private static final String USB_HOST = "127.0.0.1";
    private static final int[] USB_PROXY_CANDIDATE_PORTS = new int[]{8000};
    private static final int[] WIFI_PROXY_CANDIDATE_PORTS = new int[]{8001};
    private static final int MAX_BROADCAST_SESSIONS = 64;
    private static final long PRODUCT_USB_SNAPSHOT_DELAY_MS = 250L;
    private static final int MAX_BROADCAST_RECENT_SESSIONS = 20;
    private static final long WIFI_DIRECT_CLIENT_DROP_RECOVERY_DELAY_MS = 45000L;
    private static final long WIFI_DIRECT_STALL_DELAY_MS = 180000L;
    private static final long WIFI_DIRECT_WAKE_REJOIN_GRACE_MS = 15000L;
    private static final long WIFI_DIRECT_STALL_COOLDOWN_MS = 900000L;
    private static final long WIFI_DIRECT_NATIVE_NEGOTIATION_TIMEOUT_MS = 35000L;
    private static final long WIFI_DIRECT_BIND_INITIAL_RETRY_MS = 100L;
    private static final long WIFI_DIRECT_BIND_MAX_RETRY_MS = 2000L;
    private static final long P2P_CALLBACK_TIMEOUT_MS = 8_000;
    private static final int HOTSPOT_BIND_ATTEMPTS = 20;
    private static final String PREF_LAST_SYSTEM_HOTSPOT_GATEWAY = "last_system_hotspot_gateway";
    private static final long WIFI_DIRECT_REMOVAL_POLL_MS = 250L;
    private static final int WIFI_DIRECT_REMOVAL_POLLS = 12;

    private static final long[] WIFI_DIRECT_GROUP_RECOVERY_DELAYS_MS =
            new long[]{500L, 1500L, 3000L, 6000L, 15000L, 30000L};
    private static final int NORMAL_WIFI_DIRECT_RECOVERY_ATTEMPTS = 4;

    private enum Mode {USB, PRODUCT_USB, WIFI_DIRECT, LOCAL_HOTSPOT}

    private volatile HttpProxyServer usbProxyServer;
    private volatile HttpProxyServer wifiProxyServer;
    private NetworkSelector networkSelector;
    private final SystemHotspot systemHotspot = new SystemHotspot();
    private volatile boolean systemHotspotActive;
    private volatile boolean systemHotspotGatewayChanged;
    private int hotspotBindAttempts;
    private final Runnable hotspotBindRetry = this::bindSystemHotspot;
    private final BroadcastReceiver systemHotspotReceiver = new BroadcastReceiver() {
        @Override public void onReceive(Context context, Intent intent) {
            handleSystemHotspotEvent(intent);
        }
    };
    private final DirectRequestWatchdog directWatchdog = new DirectRequestWatchdog(
            new DirectRequestWatchdog.Scheduler() {
                @Override public void schedule(Runnable task) {
                    mainHandler.postDelayed(task, P2P_CALLBACK_TIMEOUT_MS);
                }

                @Override public void cancel(Runnable task) {
                    mainHandler.removeCallbacks(task);
                }
            }, this::onDirectRequestTimeout);
    private WireGuardServer wireGuard;
    private final Runnable wireGuardObserver = () -> {
        refreshWireGuardOffHint();
        updateNotification();
    };
    private final Map<String, String> directAddressesByStation = new HashMap<>();
    private volatile String wireGuardOffHint = "";
    private WifiDirectLocks wifiDirectLocks;
    private WifiDirectKeepAwake directKeepAwake;
    private WifiP2pManager.Channel directListenChannel;
    private PowerManager.WakeLock directListenLock;
    private final Runnable directListenTimeout = this::stopDirectListen;
    private int directListenGeneration;
    private int directListenTicks;
    private int directListenAccepted;
    private int directListenRejected;
    private final LocalHotspotExperiment hotspotExperiment = new LocalHotspotExperiment();
    private SharedPreferences sharingPrefs;
    private final Runnable prepareFixedHotspotWhenIdle = this::prepareFixedHotspot;
    private FixedHotspotClient fixedHotspotClient;
    private FixedHotspotConfig fixedHotspotConfig;
    private int fixedHotspotIssue;
    private final Shizuku.OnBinderReceivedListener shizukuReceived = this::maybeStartFixedHotspot;
    private final Shizuku.OnBinderDeadListener shizukuDied = () -> {
        if (!systemHotspotActive && fixedHotspotRequested()) {
            failFixedHotspot(R.string.fixed_hotspot_server_missing);
        }
    };
    private final SharedPreferences.OnSharedPreferenceChangeListener sharingPreferenceListener =
            (preferences, key) -> {
                if (PREF_SCREEN_OFF_JOIN.equals(key)) {
                    syncWifiDirectLocks();
                    broadcastSnapshot();
                    updateNotification();
                } else if (PREF_DIRECT_KEEP_AWAKE.equals(key)
                        || PREF_DIRECT_KEEP_AWAKE_SECONDS.equals(key)) {
                    if (directKeepAwakeEnabled()) {
                        cancelWifiDirectClientDropRecovery();
                    }
                    syncDirectKeepAwake();
                } else if (PREF_FIXED_HOTSPOT.equals(key)) {
                    if (fixedHotspotRequested()) {
                        maybeStartFixedHotspot();
                    } else {
                        clearFixedHotspotSelection();
                    }
                }
            };
    private WifiP2pManager wifiP2pManager;
    private WifiP2pManager.Channel wifiP2pChannel;
    private int wifiP2pChannelGeneration;
    private int wifiP2pRequestGeneration;
    private boolean wifiP2pAvailable = true;
    private BroadcastReceiver p2pReceiver;
    private WifiManager.LocalOnlyHotspotReservation localHotspotReservation;
    private Handler mainHandler;
    private ProductUsbBridge productUsbBridge;
    private boolean productUsbEnabled;
    private int productUsbGeneration;
    private final ProductUsbRecovery productUsbRecovery = new ProductUsbRecovery();
    private Runnable productUsbReopen;
    private final AtomicBoolean productUsbSnapshotPending = new AtomicBoolean();
    private final Runnable productUsbSnapshot = () -> {
        productUsbSnapshotPending.set(false);
        if (usbProxyServer != null) {
            broadcastSnapshot();
        }
    };
    private final BroadcastReceiver productUsbReceiver = new BroadcastReceiver() {
        @Override
        public void onReceive(Context context, Intent intent) {
            if (!productUsbEnabled) return;
            switch (intent.getAction()) {
                case ACTION_USB_STATE:
                    switch (ProductUsbRecovery.usbState(productUsbEnabled, productUsbBridge != null,
                            intent.getBooleanExtra("connected", true),
                            intent.getBooleanExtra("configured", false),
                            intent.getBooleanExtra("accessory", false))) {
                        case DETACH:
                            handleProductUsbDetach();
                            break;
                        case CHECK_ACCESSORY:
                            reopenAttachedProductUsb(ProductUsbRecovery.ENUMERATION_DELAY_MS);
                            break;
                        case IGNORE:
                            break;
                    }
                    break;
                case Intent.ACTION_USER_PRESENT:
                    // Android may defer accessory delivery until the phone is unlocked.
                    reopenAttachedProductUsb(0);
                    break;
                case UsbManager.ACTION_USB_ACCESSORY_DETACHED:
                    if (ProductUsbBridge.matches(intent.getParcelableExtra(UsbManager.EXTRA_ACCESSORY))) {
                        handleProductUsbDetach();
                    }
                    break;
            }
        }
    };
    private Mode currentMode = Mode.USB;
    private boolean usbProxyEnabled;
    private boolean wifiDirectEnabled;
    private boolean restoringSharing;
    private boolean localHotspotEnabled;
    private boolean localHotspotStartAuthorized;
    private boolean localHotspotStartPending;
    private boolean localHotspotPreparationPending;
    private String wifiProxyHost = "";
    private String wifiClientPrefix = "";
    private List<LocalHotspotAddressSelector.InterfaceAddress> localHotspotBaseline = new ArrayList<>();
    private int localHotspotGeneration;
    private String groupSsid = "";
    private String groupPassphrase = "";
    private String groupInterface = "";
    private String wifiSecurity = "";
    private String requestedWifiBand = WifiDirectBand.AUTO;
    private int groupFrequencyMhz;
    private int wifiGroupClientCount;
    private String lastGroupInfoSummary = "";
    private String wifiGroupClientAddress = "";
    private boolean wifiGroupOwned;
    private boolean wifiGroupCreationAccepted;
    private boolean wifiNativePeerNegotiationAccepted;
    private boolean wifiNativePeerReconnectEnabled;
    private String wifiNativePeerNegotiationAddress = "";
    private boolean wifiGroupOperationInProgress;
    private boolean startupWifiGroupCheckPending = true;
    private Runnable wifiDirectBindRetry;
    private long wifiDirectBindDelayMs = WIFI_DIRECT_BIND_INITIAL_RETRY_MS;
    private int wifiClientRecoveryGeneration;
    private boolean wifiDirectStallDeferred;
    private long wifiLastStallRecovery = -WIFI_DIRECT_STALL_COOLDOWN_MS;
    private Runnable wifiGroupRecovery;
    private int wifiGroupRecoveryAttempt;
    private int wifiNativePeerNegotiationGeneration;
    private String pendingWifiDirectPeer = "";
    private String lastRequest = "";
    private String lastError = "";
    private String productUsbStatus = "permission missing";

    @Override
    public void onCreate() {
        super.onCreate();
        createNotificationChannel();
        startForegroundCompat("PdaLink starting");
        mainHandler = new Handler(getMainLooper());
        wireGuard = WireGuardServer.get(this);
        wireGuard.addObserver(wireGuardObserver);
        requestedWifiBand = WifiDirectBand.load(this);
        Mode savedMode = loadSavedMode();
        sharingPrefs = getSharedPreferences(PREFS_NAME, MODE_PRIVATE);
        wifiDirectLocks = createWifiDirectLocks();
        directKeepAwake = createDirectKeepAwake();
        sharingPrefs.registerOnSharedPreferenceChangeListener(sharingPreferenceListener);
        usbProxyEnabled = savedUsbEnabled(sharingPrefs, savedMode.name());
        wifiDirectEnabled = savedDirectEnabled(sharingPrefs, savedMode.name());
        if (savedMode == Mode.WIFI_DIRECT || savedMode == Mode.LOCAL_HOTSPOT) {
            currentMode = Mode.USB;
            if (savedMode == Mode.WIFI_DIRECT) {
                setWifiDirectEnabled(true);
            }
            saveMode(Mode.USB);
        } else {
            currentMode = savedMode;
        }
        productUsbEnabled = usbProxyEnabled && currentMode == Mode.PRODUCT_USB;
        registerProductUsbReceiver();
        localHotspotEnabled = false;
        getSharedPreferences(PREFS_NAME, MODE_PRIVATE)
                .edit()
                .remove(PREF_LOCAL_HOTSPOT_ENABLED)
                .remove("local_hotspot_experiment")
                .apply();
        networkSelector = new NetworkSelector(this, this::status);
        startWatchingSystemHotspot();
        networkSelector.start(() -> mainHandler.post(() -> {
            if (systemHotspotActive) refreshSystemHotspot();
        }));
        if (Build.VERSION.SDK_INT >= 33) {
            Shizuku.addBinderReceivedListener(shizukuReceived);
            Shizuku.addBinderDeadListener(shizukuDied);
        }
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        String action = intent == null ? null : intent.getAction();
        if (ProxyActions.ACTION_RESTORE.equals(action) || intent == null) {
            return restoreSharing();
        }
        if (ProxyActions.ACTION_CONFIGURE_DIRECT_KEEP_AWAKE.equals(action)) {
            // Same setting as the UI. The service entry point requires android.permission.DUMP.
            sharingPrefs.edit().putBoolean(PREF_DIRECT_KEEP_AWAKE,
                    intent.getBooleanExtra(ProxyActions.EXTRA_ENABLED, false)).apply();
            if (!systemHotspotActive && !wifiDirectEnabled && !localHotspotEnabled && !usbProxyEnabled) {
                stopSelf();
                return START_NOT_STICKY;
            }
            return START_STICKY;
        }
        if (ProxyActions.ACTION_START_WIFI_DIRECT.equals(action)) {
            restoringSharing = false;
            // The DUMP-protected service can override the band for one test session.
            // Starts without the override always reload the user's saved choice.
            requestedWifiBand = WifiDirectBand.supportsSelection()
                    && intent.hasExtra(ProxyActions.EXTRA_WIFI_BAND)
                    ? WifiDirectBand.normalize(intent.getStringExtra(ProxyActions.EXTRA_WIFI_BAND))
                    : WifiDirectBand.load(this);
            retryDirectAfterApprovalWait();
            boolean switching = localHotspotEnabled;
            disableFixedHotspot();
            if (switching) {
                stopLocalHotspot();
            }
            wifiNativePeerReconnectEnabled = false;
            pendingWifiDirectPeer = "";
            cancelWifiDirectClientDropRecovery();
            resetWifiGroupRecovery();
            setWifiDirectEnabled(true);
            startUsbProxyServer();
            Runnable start = () -> {
                if (!wifiDirectEnabled || systemHotspotActive) {
                    return;
                }
                setupWifiP2p();
                createGroup();
            };
            if (switching) {
                mainHandler.postDelayed(start, 1000);
            } else {
                start.run();
            }
            status(systemHotspotActive ? getString(R.string.system_hotspot_direct_paused)
                    : "Starting Wi-Fi Direct");
            return START_STICKY;
        }
        if (ProxyActions.ACTION_ROTATE_WIFI_DIRECT.equals(action)) {
            // Rotation is allowed only while stopped, so no active/foreign group is removed.
            if (wifiDirectEnabled || wifiGroupOperationInProgress) {
                status("Stop Wi-Fi Direct before rotating credentials");
            } else {
                getSharedPreferences(PREFS_NAME, MODE_PRIVATE).edit()
                        .remove(PREF_WIFI_DIRECT_SSID)
                        .remove(PREF_WIFI_DIRECT_PASSPHRASE).commit();
                loadOrCreateGroupCredentials();
                status("Wi-Fi Direct credentials rotated; clients must import the new QR");
            }
            updateNotification();
            return START_STICKY;
        }
        if (ProxyActions.ACTION_INVITE_WIFI_DIRECT_PEER.equals(action)) {
            startUsbProxyServer();
            inviteWifiDirectPeer(
                    intent.getStringExtra(ProxyActions.EXTRA_WIFI_P2P_PEER),
                    intent.getBooleanExtra(
                            ProxyActions.EXTRA_WIFI_P2P_RENEGOTIATE,
                            false));
            return START_STICKY;
        }
        if (ProxyActions.ACTION_START_LOCAL_HOTSPOT.equals(action)) {
            if (systemHotspotActive) {
                status(getString(R.string.system_hotspot_direct_paused));
                return START_STICKY;
            }
            if (Build.VERSION.SDK_INT < 26) {
                status("Local Hotspot requires Android 8.0 or later");
                return START_STICKY;
            }
            disableFixedHotspot();
            localHotspotStartAuthorized = true;
            setLocalHotspotEnabled(true);
            startUsbProxyServer();
            prepareLocalHotspot();
            status("Transports " + modeLabel() + " active");
            return START_STICKY;
        }
        if (ProxyActions.ACTION_STOP_USB.equals(action)) {
            setUsbProxyEnabled(false);
            setPrimaryMode(Mode.USB);
            closeUsbProxyServer();
            closeProductUsbBridge(true);
            if (!systemHotspotActive && !wifiDirectEnabled && !localHotspotEnabled) {
                status("Stopping USB proxy service");
                stopSelf();
                return START_NOT_STICKY;
            }
            status("USB proxy stopped; " + wifiTransportLabel() + " remains active");
            updateNotification();
            return START_STICKY;
        }
        if (ProxyActions.ACTION_STOP.equals(action)) {
            setUsbProxyEnabled(false);
            setPrimaryMode(Mode.USB);
            disableFixedHotspot();
            setWifiDirectEnabled(false);
            setLocalHotspotEnabled(false);
            status("Stopping service");
            stopSelf();
            return START_NOT_STICKY;
        }
        if (ProxyActions.ACTION_STOP_WIFI.equals(action)) {
            startUsbProxyServer();
            disableFixedHotspot();
            stopWifiDirect();
            stopLocalHotspot();
            status("Wi-Fi stopped; USB proxy remains active");
            return START_STICKY;
        }
        if (ProxyActions.ACTION_STOP_WIFI_DIRECT.equals(action)) {
            startUsbProxyServer();
            stopWifiDirect();
            status("Wi-Fi Direct stopped; USB proxy remains active");
            updateNotification();
            return START_STICKY;
        }
        if (ProxyActions.ACTION_STOP_LOCAL_HOTSPOT.equals(action)) {
            startUsbProxyServer();
            disableFixedHotspot();
            stopLocalHotspot();
            status("Local Hotspot stopped; USB proxy remains active");
            return START_STICKY;
        }

        Mode requestedMode = parseMode(action);
        if (ProxyActions.ACTION_REFRESH.equals(action)) {
            maybeStartFixedHotspot();
            if (usbProxyEnabled || !getSharedPreferences(PREFS_NAME, MODE_PRIVATE)
                    .contains(PREF_USB_PROXY_ENABLED)) {
                startUsbProxyServer();
            }
            if (productUsbEnabled) {
                productUsbRecovery.resetAttempts();
                startProductUsbBridge();
            }
            if (systemHotspotActive) {
                refreshSystemHotspot();
            } else if (wifiDirectEnabled && directWatchdog.isWaiting()) {
                retryDirectAfterApprovalWait();
                createGroup();
            } else if (wifiDirectEnabled) {
                setupWifiP2p();
                requestGroupInfo();
            } else if (localHotspotEnabled) {
                if (hasLocalHotspotReservation()) {
                    scheduleLocalHotspotAddressDiscovery(localHotspotGeneration, 0);
                } else {
                    status("Local Hotspot is not active; start it explicitly to create a new reservation");
                }
            } else {
                inspectStartupGroupWhenIdle();
                status("Wi-Fi transport not active");
            }
            status("Proxies: " + proxySummary());
            updateNotification();
            return START_STICKY;
        }
        if (requestedMode == null) {
            requestedMode = currentMode == null ? loadSavedMode() : currentMode;
        }

        if (requestedMode != Mode.WIFI_DIRECT && requestedMode != Mode.LOCAL_HOTSPOT) {
            setPrimaryMode(requestedMode);
        }

        startUsbProxyServer();
        if (wifiDirectEnabled) {
            setupWifiP2p();
            createGroup();
        } else if (localHotspotEnabled && hasLocalHotspotReservation()) {
            scheduleLocalHotspotAddressDiscovery(localHotspotGeneration, 0);
        } else {
            inspectStartupGroupWhenIdle();
        }
        if (productUsbEnabled) {
            productUsbRecovery.resetAttempts();
            startProductUsbBridge();
        }
        status("Transports " + modeLabel() + " active");
        updateNotification();
        return START_STICKY;
    }

    private int restoreSharing() {
        if (!systemHotspotActive && !usbProxyEnabled && !wifiDirectEnabled && !fixedHotspotRequested()) {
            stopSelf();
            return START_NOT_STICKY;
        }
        if (usbProxyEnabled) {
            ensureUsbProxyServer();
        }
        if (wifiDirectEnabled && !systemHotspotActive && !wifiGroupOwned) {
            restoringSharing = true;
            setupWifiP2p();
            createGroup();
        }
        if (productUsbEnabled) {
            startProductUsbBridge();
        }
        maybeStartFixedHotspot();
        getSystemService(NotificationManager.class).cancel(SharingRecoveryReceiver.NOTIFICATION_ID);
        status("Restoring saved sharing: " + modeLabel());
        updateNotification();
        return START_STICKY;
    }

    @Override
    public void onDestroy() {
        unregisterReceiver(systemHotspotReceiver);
        directWatchdog.reset();
        LocalHotspotDebugState.clear();
        if (Build.VERSION.SDK_INT >= 33) {
            Shizuku.removeBinderReceivedListener(shizukuReceived);
            Shizuku.removeBinderDeadListener(shizukuDied);
        }
        hotspotExperiment.end(false);
        sharingPrefs.unregisterOnSharedPreferenceChangeListener(sharingPreferenceListener);
        wifiDirectLocks.close();
        directKeepAwake.stop();
        wifiDirectEnabled = false;
        localHotspotEnabled = false;
        wifiGroupClientCount = 0;
        if (mainHandler != null) {
            mainHandler.removeCallbacksAndMessages(null);
        }
        if (wifiP2pManager != null && wifiP2pChannel != null) {
            removeWifiGroupBestEffort();
        }
        setWifiGroupOwned(false);
        closeLocalHotspotReservation();
        clearWifiReceiver();
        wireGuard.removeObserver(wireGuardObserver);
        wireGuardOffHint = "";
        closeWifiProxyServer();
        closeUsbProxyServer();
        unregisterReceiver(productUsbReceiver);
        productUsbEnabled = false;
        closeProductUsbBridge(false);
        clearProductUsbPermissionNotification();
        productUsbStatus = "not active";
        if (networkSelector != null) {
            networkSelector.close();
            networkSelector = null;
        }
        broadcastStoppedStatus();
        super.onDestroy();
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    @Override
    protected void dump(FileDescriptor descriptor, PrintWriter output, String[] args) {
        WireGuardServer.Snapshot vpn = wireGuard.snapshot();
        output.println("system_hotspot_active=" + systemHotspotActive);
        output.println("direct_approval_waiting=" + directWatchdog.isWaiting());
        if (systemHotspotActive && !wifiProxyHost.isEmpty()) {
            output.println("system_hotspot_interface=" + groupInterface);
            output.println("system_hotspot_gateway=" + wifiProxyHost);
            output.println("system_hotspot_proxy_port=" + wifiProxyPort());
            output.println("system_hotspot_gateway_changed=" + systemHotspotGatewayChanged);
        }
        NetworkSelector networks = networkSelector;
        if (networks != null) {
            output.println("proxy_upstream=" + networks.proxyUpstream());
            output.println("wireguard_upstream=" + networks.defaultTransport());
            output.println("cellular_dun_visible=" + networks.dunVisibility());
        }
        output.println("tethering_upstream=" + (systemHotspot.downstreamStateKnown()
                && !systemHotspot.establishedDownstream() && !systemHotspotActive
                ? "down" : "unavailable_api35"));
        output.println("direct_keep_awake=" + directKeepAwakeEnabled());
        output.println("direct_keep_awake_ticks=" + directListenTicks);
        output.println("direct_keep_awake_accepted=" + directListenAccepted);
        output.println("direct_keep_awake_rejected=" + directListenRejected);
        output.println("experimental_hotspot=false");
        output.println("fixed_hotspot_requested=" + fixedHotspotRequested());
        output.println("fixed_hotspot_active=" + !fixedHotspotUiPassphrase.isEmpty());
        output.println("lohs_active=" + hasLocalHotspotReservation());
        if (hasLocalHotspotReservation() && !wifiProxyHost.isEmpty()) {
            output.println("lohs_interface=" + groupInterface);
            output.println("lohs_gateway=" + wifiProxyHost);
            output.println("lohs_proxy_port=" + wifiProxyPort());
        }
        output.println("wireguard=" + vpn.status);
        long now = System.currentTimeMillis();
        for (WireGuardServer.PeerInfo peer : vpn.peers) {
            long age = peer.handshake > 0 ? Math.max(0, now - peer.handshake) / 1_000 : -1;
            output.println("wireguard_peer=" + peer.address + " rx=" + peer.received
                    + " tx=" + peer.sent + " handshake_age_s=" + age);
        }
    }

    private void startWatchingSystemHotspot() {
        IntentFilter filter = new IntentFilter(SystemHotspot.AP_ACTION);
        filter.addAction(SystemHotspot.TETHER_ACTION);
        if (Build.VERSION.SDK_INT >= 33) {
            registerReceiver(systemHotspotReceiver, filter, Context.RECEIVER_EXPORTED);
        } else {
            registerReceiver(systemHotspotReceiver, filter);
        }
        // AP events are non-sticky on API 35. Read tethering's sticky state before restoring Direct.
        Intent tether = registerReceiver(null, new IntentFilter(SystemHotspot.TETHER_ACTION));
        if (tether != null) {
            handleSystemHotspotEvent(tether);
        } else {
            refreshSystemHotspot();
        }
    }

    private void handleSystemHotspotEvent(Intent intent) {
        if (SystemHotspot.AP_ACTION.equals(intent.getAction())) {
            systemHotspot.onApState(intent.getIntExtra("wifi_state", -1),
                    intent.getIntExtra(SystemHotspot.AP_MODE, -1),
                    intent.getStringExtra(SystemHotspot.AP_INTERFACE), localHotspotEnabled);
        } else {
            systemHotspot.onTetherState(
                    intent.getStringArrayListExtra(SystemHotspot.TETHER_INTERFACES),
                    intent.getStringArrayListExtra(SystemHotspot.LOCAL_INTERFACES));
        }
        refreshSystemHotspot();
    }

    private void refreshSystemHotspot() {
        List<LocalHotspotAddressSelector.InterfaceAddress> addresses = snapshotLocalAddresses();
        boolean active = systemHotspot.active(addresses, localHotspotEnabled);
        mainHandler.removeCallbacks(hotspotBindRetry);
        hotspotBindAttempts = HOTSPOT_BIND_ATTEMPTS;
        if (active != systemHotspotActive) {
            systemHotspotActive = active;
            if (active) {
                if (localHotspotEnabled || fixedHotspotClient != null) {
                    boolean resumeDirect = hotspotExperiment.end(true);
                    stopLocalHotspot();
                    if (resumeDirect) setWifiDirectEnabled(true);
                }
                invalidateDirectRequests();
                resetWifiGroupRecovery();
                pendingWifiDirectPeer = "";
                clearNativePeerNegotiationAcceptance();
                clearLostWifiGroup();
                wifiProxyHost = "";
                wifiClientPrefix = "";
                status(getString(R.string.system_hotspot_direct_paused));
            } else {
                closeWifiProxyServer();
                clearGroupInfo();
                wifiProxyHost = "";
                wifiClientPrefix = "";
                systemHotspotGatewayChanged = false;
                retryDirectAfterApprovalWait();
                resetWifiGroupRecovery();
                // SoftAP may have disabled P2P on a single-radio phone. Recheck using the
                // normal P2P path even if its next state broadcast has not arrived yet.
                wifiP2pAvailable = true;
                if (wifiDirectEnabled) {
                    createGroup();
                } else {
                    inspectStartupGroupWhenIdle();
                }
                maybeStartFixedHotspot();
                broadcastSnapshot();
                updateNotification();
            }
        }
        if (active) bindSystemHotspot(addresses);
    }

    private void bindSystemHotspot() {
        if (systemHotspotActive) bindSystemHotspot(snapshotLocalAddresses());
    }

    private void bindSystemHotspot(List<LocalHotspotAddressSelector.InterfaceAddress> addresses) {
        LocalHotspotAddressSelector.InterfaceAddress gateway = systemHotspot.gateway(addresses);
        if (gateway == null) {
            if (!wifiProxyHost.isEmpty()) {
                closeWifiProxyServer();
                wifiProxyHost = "";
                wifiClientPrefix = "";
                groupInterface = "";
                broadcastSnapshot();
                updateNotification();
            }
        } else {
            if (!gateway.address.equals(wifiProxyHost) || !gateway.interfaceName.equals(groupInterface)) {
                closeWifiProxyServer();
                String previous = sharingPrefs.getString(PREF_LAST_SYSTEM_HOTSPOT_GATEWAY, "");
                systemHotspotGatewayChanged |= SystemHotspot.gatewayChanged(previous, gateway.address);
                sharingPrefs.edit().putString(PREF_LAST_SYSTEM_HOTSPOT_GATEWAY, gateway.address).apply();
                wifiProxyHost = gateway.address;
                wifiClientPrefix = LocalHotspotAddressSelector.clientPrefix(gateway.address);
                groupInterface = gateway.interfaceName;
                wireGuard.setEndpoint(gateway.address);
                broadcastSnapshot();
                updateNotification();
            }
            ensureWifiProxyServer();
            if (wifiProxyPort() > 0) return;
        }
        if (--hotspotBindAttempts > 0) {
            mainHandler.postDelayed(hotspotBindRetry, 500);
        }
    }

    private void invalidateDirectRequests() {
        directWatchdog.reset();
        wifiP2pRequestGeneration++;
        wifiGroupOperationInProgress = false;
    }

    private void retryDirectAfterApprovalWait() {
        if (directWatchdog.isWaiting()) invalidateDirectRequests();
    }

    private void onDirectRequestTimeout() {
        wifiP2pRequestGeneration++;
        wifiGroupOperationInProgress = false;
        pendingWifiDirectPeer = "";
        clearNativePeerNegotiationAcceptance();
        resetWifiGroupRecovery();
        if (localHotspotPreparationPending && !systemHotspotActive) {
            finishLocalHotspotExperiment(getString(R.string.direct_approval_waiting));
        }
        if (wifiDirectEnabled && !systemHotspotActive) {
            clearLostWifiGroup();
            wifiProxyHost = "";
            wifiClientPrefix = "";
            status(getString(R.string.direct_approval_waiting));
            updateNotification();
        }
    }

    private void readDirectGroup(WifiP2pManager.Channel channel, WifiP2pManager.GroupInfoListener listener) {
        if (systemHotspotActive || directWatchdog.isWaiting()) return;
        DirectRequestWatchdog.Request pending = directWatchdog.begin();
        try {
            wifiP2pManager.requestGroupInfo(channel, group -> {
                if (pending.finish()) listener.onGroupInfoAvailable(group);
            });
        } catch (RuntimeException error) {
            pending.finish();
            throw error;
        }
    }

    private interface DirectAction {
        void send(WifiP2pManager.ActionListener listener);
    }

    private void sendDirectAction(DirectAction action, WifiP2pManager.ActionListener listener) {
        if (systemHotspotActive || directWatchdog.isWaiting()) return;
        DirectRequestWatchdog.Request pending = directWatchdog.begin();
        try {
            action.send(new WifiP2pManager.ActionListener() {
                @Override public void onSuccess() {
                    if (pending.finish()) listener.onSuccess();
                }

                @Override public void onFailure(int reason) {
                    if (pending.finish()) listener.onFailure(reason);
                }
            });
        } catch (RuntimeException error) {
            pending.finish();
            throw error;
        }
    }

    private void setPrimaryMode(Mode mode) {
        Mode primaryMode = mode == Mode.PRODUCT_USB ? Mode.PRODUCT_USB : Mode.USB;
        productUsbEnabled = primaryMode == Mode.PRODUCT_USB;
        if (currentMode == Mode.PRODUCT_USB && !productUsbEnabled) {
            closeProductUsbBridge(true);
            clearProductUsbPermissionNotification();
        }
        currentMode = primaryMode;
        saveMode(primaryMode);
    }

    private void startUsbProxyServer() {
        setUsbProxyEnabled(true);
        ensureUsbProxyServer();
    }

    private void ensureUsbProxyServer() {
        if (usbProxyServer != null && usbProxyServer.isRunning()) {
            return;
        }
        closeUsbProxyServer();
        usbProxyServer = new HttpProxyServer(
                this,
                USB_HOST,
                "",
                USB_PROXY_CANDIDATE_PORTS,
                host -> networkSelector.openSocket(host.host, host.port),
                this::status,
                "USB",
                this::broadcastSnapshot);
        usbProxyServer.start();
        clearProxyStartupError(usbProxyServer);
        status("USB proxy: " + usbProxySummary());
    }

    private void ensureWifiProxyServer() {
        if ((!systemHotspotActive && ((!wifiDirectEnabled && !localHotspotEnabled)
                || groupSsid.isEmpty()))
                || wifiProxyHost.isEmpty()
                || wifiClientPrefix.isEmpty()
                || (wifiProxyServer != null && wifiProxyServer.isRunning())) {
            return;
        }
        if (wifiProxyServer != null) {
            wifiProxyServer.close();
            wifiProxyServer = null;
        }
        HttpProxyServer server = new HttpProxyServer(
                this,
                wifiProxyHost,
                wifiClientPrefix,
                WIFI_PROXY_CANDIDATE_PORTS,
                host -> networkSelector.openSocket(host.host, host.port),
                this::status,
                wifiTransportLabel(),
                this::broadcastSnapshot);
        wifiProxyServer = server;
        HttpProxyServer.StartResult result = server.start();
        if (result != HttpProxyServer.StartResult.LISTENING) {
            wifiProxyServer = null;
            server.close();
            if (result == HttpProxyServer.StartResult.ADDRESS_NOT_ASSIGNED
                    && wifiDirectEnabled && !localHotspotEnabled && !systemHotspotActive) {
                scheduleWifiDirectBindRetry();
                return;
            }
        }
        clearProxyStartupError(wifiProxyServer);
        status(wifiTransportLabel() + " proxy: " + wifiProxySummary());
    }

    private void ensureWifiDirectProxyServer() {
        if (systemHotspotActive || !wifiDirectEnabled || localHotspotEnabled || !wifiGroupOwned
                || startupWifiGroupCheckPending || wifiGroupOperationInProgress
                || wifiDirectBindRetry != null || groupSsid.isEmpty()
                || !WifiDirectBand.matchesFrequency(requestedWifiBand, groupFrequencyMhz)) {
            return;
        }
        String address = wifiDirectInterfaceAddress();
        if (address.isEmpty()) {
            if (!wifiProxyHost.isEmpty() || wifiProxyServer != null) {
                closeWifiProxyServer();
                wifiProxyHost = "";
                wifiClientPrefix = "";
                status("Wi-Fi Direct group address removed; waiting for assignment");
            }
            scheduleWifiDirectBindRetry();
            return;
        }
        if (!address.equals(wifiProxyHost)) {
            closeWifiProxyServer();
            wifiProxyHost = address;
            wifiClientPrefix = LocalHotspotAddressSelector.clientPrefix(address);
        }
        wireGuard.setEndpoint(address);
        ensureWifiProxyServer();
        if (wifiProxyPort() > 0) {
            wifiDirectBindDelayMs = WIFI_DIRECT_BIND_INITIAL_RETRY_MS;
        }
    }

    private String wifiDirectInterfaceAddress() {
        if (groupInterface.isEmpty()) {
            return "";
        }
        try {
            NetworkInterface networkInterface = NetworkInterface.getByName(groupInterface);
            if (networkInterface != null) {
                for (InetAddress address : Collections.list(networkInterface.getInetAddresses())) {
                    if (address instanceof Inet4Address
                            && !address.isLinkLocalAddress() && !address.isLoopbackAddress()) {
                        return address.getHostAddress();
                    }
                }
            }
        } catch (SocketException ignored) {
            // The interface may disappear between the group notification and address lookup.
        }
        return "";
    }

    private void scheduleWifiDirectBindRetry() {
        if (wifiDirectBindRetry != null) {
            return;
        }
        boolean firstWait = wifiDirectBindDelayMs == WIFI_DIRECT_BIND_INITIAL_RETRY_MS;
        wifiDirectBindRetry = () -> {
            wifiDirectBindRetry = null;
            ensureWifiDirectProxyServer();
        };
        mainHandler.postDelayed(wifiDirectBindRetry, wifiDirectBindDelayMs);
        wifiDirectBindDelayMs = Math.min(
                wifiDirectBindDelayMs * 2, WIFI_DIRECT_BIND_MAX_RETRY_MS);
        if (firstWait) {
            status("Waiting for Wi-Fi Direct group address");
        }
    }

    private void closeUsbProxyServer() {
        HttpProxyServer server = usbProxyServer;
        usbProxyServer = null;
        if (server != null) {
            server.close();
        }
    }

    private void closeWifiProxyServer() {
        wireGuard.setEndpoint("");
        if (wifiDirectBindRetry != null) {
            mainHandler.removeCallbacks(wifiDirectBindRetry);
            wifiDirectBindRetry = null;
        }
        wifiDirectBindDelayMs = WIFI_DIRECT_BIND_INITIAL_RETRY_MS;
        HttpProxyServer server = wifiProxyServer;
        wifiProxyServer = null;
        if (server != null) {
            server.close();
        }
        directAddressesByStation.clear();
        refreshWireGuardOffHint();
    }

    private void setupWifiP2p() {
        if (systemHotspotActive
                || (!wifiDirectEnabled && !localHotspotEnabled && !startupWifiGroupCheckPending)) {
            return;
        }
        if (p2pReceiver == null) {
            registerWifiP2pReceiver();
        }
        if (!wifiP2pAvailable || wifiP2pChannel != null) {
            return;
        }
        wifiP2pManager = (WifiP2pManager) getSystemService(Context.WIFI_P2P_SERVICE);
        if (wifiP2pManager == null) {
            status("Wi-Fi Direct unavailable on this device");
            return;
        }
        int generation = ++wifiP2pChannelGeneration;
        wifiP2pChannel = wifiP2pManager.initialize(this, getMainLooper(),
                () -> {
                    if (generation != wifiP2pChannelGeneration) {
                        return;
                    }
                    wifiP2pChannel = null;
                    invalidateDirectRequests();
                    if (wifiDirectEnabled && !localHotspotEnabled && !systemHotspotActive) {
                        onWifiP2pUnavailable();
                        scheduleWifiGroupRecovery();
                    }
                });
        if (wifiP2pChannel == null) {
            status("Wi-Fi Direct channel initialization failed");
        }
    }

    private void registerWifiP2pReceiver() {
        p2pReceiver = new BroadcastReceiver() {
            @Override
            public void onReceive(Context context, Intent intent) {
                String action = intent.getAction();
                if (Intent.ACTION_SCREEN_ON.equals(action)) {
                    syncDirectKeepAwake();
                    updateNotification();
                    if (wifiDirectStallDeferred) {
                        wifiDirectStallDeferred = false;
                        int generation = wifiClientRecoveryGeneration;
                        // Give clients time to associate normally after waking.
                        mainHandler.postDelayed(() -> confirmWifiDirectStall(generation),
                                WIFI_DIRECT_WAKE_REJOIN_GRACE_MS);
                    }
                } else if (Intent.ACTION_SCREEN_OFF.equals(action)) {
                    syncDirectKeepAwake();
                    updateNotification();
                } else if (WifiP2pManager.WIFI_P2P_STATE_CHANGED_ACTION.equals(action)) {
                    handleWifiP2pState(intent.getIntExtra(WifiP2pManager.EXTRA_WIFI_STATE, -1));
                } else if (WifiP2pManager.WIFI_P2P_CONNECTION_CHANGED_ACTION.equals(action)
                        || WifiP2pManager.WIFI_P2P_THIS_DEVICE_CHANGED_ACTION.equals(action)) {
                    requestGroupInfo();
                } else if (WifiP2pManager.WIFI_P2P_PEERS_CHANGED_ACTION.equals(action)
                        && !pendingWifiDirectPeer.isEmpty()) {
                    requestPendingWifiDirectPeer();
                }
            }
        };
        IntentFilter filter = new IntentFilter();
        filter.addAction(Intent.ACTION_SCREEN_ON);
        filter.addAction(Intent.ACTION_SCREEN_OFF);
        filter.addAction(WifiP2pManager.WIFI_P2P_STATE_CHANGED_ACTION);
        filter.addAction(WifiP2pManager.WIFI_P2P_CONNECTION_CHANGED_ACTION);
        filter.addAction(WifiP2pManager.WIFI_P2P_THIS_DEVICE_CHANGED_ACTION);
        filter.addAction(WifiP2pManager.WIFI_P2P_PEERS_CHANGED_ACTION);
        registerReceiver(p2pReceiver, filter);
    }

    private void handleWifiP2pState(int state) {
        if (state == WifiP2pManager.WIFI_P2P_STATE_DISABLED && wifiP2pAvailable) {
            wifiP2pAvailable = false;
            invalidateDirectRequests();
            resetWifiGroupRecovery();
            if (wifiDirectEnabled && !localHotspotEnabled && !systemHotspotActive) {
                onWifiP2pUnavailable();
            }
        } else if (state == WifiP2pManager.WIFI_P2P_STATE_ENABLED && !wifiP2pAvailable) {
            wifiP2pAvailable = true;
            retryDirectAfterApprovalWait();
            scheduleWifiGroupRecovery();
        }
    }

    private boolean isCurrentP2pRequest(WifiP2pManager.Channel channel, int generation) {
        return channel == wifiP2pChannel && generation == wifiP2pRequestGeneration
                && wifiP2pAvailable && !systemHotspotActive && !directWatchdog.isWaiting();
    }

    private void onWifiP2pUnavailable() {
        pendingWifiDirectPeer = "";
        clearNativePeerNegotiationAcceptance();
        clearLostWifiGroup();
    }

    private void inviteWifiDirectPeer(String address, boolean renegotiate) {
        if (systemHotspotActive) {
            status(getString(R.string.system_hotspot_direct_paused));
            return;
        }
        retryDirectAfterApprovalWait();
        if (!wifiDirectEnabled) {
            status("Cannot invite Wi-Fi Direct peer while the group is stopped");
            return;
        }
        String normalized = WifiDirectPeerAddress.normalize(address);
        if (normalized.isEmpty()) {
            status("Cannot invite Wi-Fi Direct peer; invalid device address");
            return;
        }
        setupWifiP2p();
        if (wifiP2pManager == null || wifiP2pChannel == null) {
            status("Cannot invite Wi-Fi Direct peer; P2P manager unavailable");
            return;
        }
        wifiNativePeerReconnectEnabled = true;
        clearNativePeerNegotiationAcceptance();
        pendingWifiDirectPeer = normalized;
        if (renegotiate) {
            removeOwnedGroupForNativePeerNegotiation();
            return;
        }
        discoverPendingWifiDirectPeer();
    }

    private void removeOwnedGroupForNativePeerNegotiation() {
        try {
            readDirectGroup(wifiP2pChannel, group -> {
                if (group == null) {
                    cancelPendingNativePeerConnection();
                    return;
                }
                if (!isOwnedWifiGroup(group)) {
                    pendingWifiDirectPeer = "";
                    status("Cannot negotiate native peer through an unowned Wi-Fi Direct group");
                    return;
                }
                wifiGroupOperationInProgress = true;
                closeWifiProxyServer();
                status("Removing current Wi-Fi Direct group for native peer negotiation");
                sendDirectAction(listener -> wifiP2pManager.removeGroup(wifiP2pChannel, listener),
                        new WifiP2pManager.ActionListener() {
                            @Override
                            public void onSuccess() {
                                wifiGroupOperationInProgress = false;
                                setWifiGroupOwned(false);
                                wifiGroupCreationAccepted = false;
                                clearGroupInfo();
                                status("Current group removed for native peer negotiation");
                                mainHandler.postDelayed(
                                        ProxyService.this::discoverPendingWifiDirectPeer,
                                        500L);
                            }

                            @Override
                            public void onFailure(int reason) {
                                wifiGroupOperationInProgress = false;
                                pendingWifiDirectPeer = "";
                                status("Cannot remove group for native peer negotiation: "
                                        + p2pReason(reason));
                                requestGroupInfo();
                            }
                        });
            });
        } catch (SecurityException ex) {
            pendingWifiDirectPeer = "";
            status("Cannot prepare native peer negotiation; permission missing");
        } catch (RuntimeException ex) {
            pendingWifiDirectPeer = "";
            status("Cannot prepare native peer negotiation: " + ex.getMessage());
        }
    }

    private void cancelPendingNativePeerConnection() {
        wifiGroupOperationInProgress = true;
        status("Clearing pending Wi-Fi Direct negotiation");
        WifiP2pManager.ActionListener listener = new WifiP2pManager.ActionListener() {
            @Override
            public void onSuccess() {
                finishPendingNativePeerCancellation();
            }

            @Override
            public void onFailure(int reason) {
                status("Pending Wi-Fi Direct negotiation was already clear: "
                        + p2pReason(reason));
                finishPendingNativePeerCancellation();
            }
        };
        try {
            sendDirectAction(result -> wifiP2pManager.cancelConnect(wifiP2pChannel, result), listener);
        } catch (SecurityException ex) {
            wifiGroupOperationInProgress = false;
            pendingWifiDirectPeer = "";
            status("Cannot clear pending Wi-Fi Direct negotiation; permission missing");
        } catch (RuntimeException ex) {
            wifiGroupOperationInProgress = false;
            pendingWifiDirectPeer = "";
            status("Cannot clear pending Wi-Fi Direct negotiation: " + ex.getMessage());
        }
    }

    private void finishPendingNativePeerCancellation() {
        wifiGroupOperationInProgress = false;
        if (!pendingWifiDirectPeer.isEmpty()) {
            mainHandler.postDelayed(
                    ProxyService.this::discoverPendingWifiDirectPeer,
                    500L);
        }
    }

    private void discoverPendingWifiDirectPeer() {
        if (systemHotspotActive || directWatchdog.isWaiting() || pendingWifiDirectPeer.isEmpty()
                || wifiP2pManager == null
                || wifiP2pChannel == null) {
            return;
        }
        String normalized = pendingWifiDirectPeer;
        status("Discovering native Wi-Fi Direct peer " + normalized);
        try {
            sendDirectAction(listener -> wifiP2pManager.discoverPeers(wifiP2pChannel, listener),
                    new WifiP2pManager.ActionListener() {
                @Override
                public void onSuccess() {
                    status("Native Wi-Fi Direct peer discovery accepted");
                    mainHandler.postDelayed(
                            ProxyService.this::requestPendingWifiDirectPeer,
                            1000L);
                }

                @Override
                public void onFailure(int reason) {
                    pendingWifiDirectPeer = "";
                    status("Native Wi-Fi Direct peer discovery rejected: " + p2pReason(reason));
                }
            });
        } catch (SecurityException ex) {
            pendingWifiDirectPeer = "";
            status("Cannot discover native Wi-Fi Direct peer; permission missing");
        } catch (RuntimeException ex) {
            pendingWifiDirectPeer = "";
            status("Cannot discover native Wi-Fi Direct peer: " + ex.getMessage());
        }
    }

    private void requestPendingWifiDirectPeer() {
        if (systemHotspotActive || directWatchdog.isWaiting() || pendingWifiDirectPeer.isEmpty()
                || wifiP2pManager == null
                || wifiP2pChannel == null) {
            return;
        }
        DirectRequestWatchdog.Request pending = directWatchdog.begin();
        try {
            wifiP2pManager.requestPeers(wifiP2pChannel, peers -> {
                if (!pending.finish() || pendingWifiDirectPeer.isEmpty()) {
                    return;
                }
                for (WifiP2pDevice peer : peers.getDeviceList()) {
                    if (WifiDirectPeerAddress.matches(
                            pendingWifiDirectPeer,
                            peer.deviceAddress)) {
                        connectWifiDirectPeer(peer);
                        return;
                    }
                }
                status("Native Wi-Fi Direct peer not visible yet");
            });
        } catch (SecurityException ex) {
            pending.finish();
            pendingWifiDirectPeer = "";
            status("Cannot inspect native Wi-Fi Direct peers; permission missing");
        } catch (RuntimeException ex) {
            pending.finish();
            pendingWifiDirectPeer = "";
            status("Cannot inspect native Wi-Fi Direct peers: " + ex.getMessage());
        }
    }

    private void connectWifiDirectPeer(WifiP2pDevice peer) {
        if (systemHotspotActive || directWatchdog.isWaiting()) return;
        String address = pendingWifiDirectPeer;
        pendingWifiDirectPeer = "";
        WifiP2pConfig config = buildNativePeerConfig(peer.deviceAddress);
        markNativePeerNegotiationAccepted(address);
        status("Inviting native Wi-Fi Direct peer " + address);
        try {
            sendDirectAction(listener -> wifiP2pManager.connect(wifiP2pChannel, config, listener),
                    new WifiP2pManager.ActionListener() {
                @Override
                public void onSuccess() {
                    status("Native Wi-Fi Direct peer invitation accepted");
                }

                @Override
                public void onFailure(int reason) {
                    clearNativePeerNegotiationAcceptance();
                    status("Native Wi-Fi Direct peer invitation rejected: " + p2pReason(reason));
                    scheduleRememberedNativePeerReconnect();
                }
            });
        } catch (SecurityException ex) {
            clearNativePeerNegotiationAcceptance();
            status("Cannot invite native Wi-Fi Direct peer; permission missing");
            scheduleRememberedNativePeerReconnect();
        } catch (RuntimeException ex) {
            clearNativePeerNegotiationAcceptance();
            status("Cannot invite native Wi-Fi Direct peer: " + ex.getMessage());
            scheduleRememberedNativePeerReconnect();
        }
    }

    private WifiP2pConfig buildNativePeerConfig(String deviceAddress) {
        WifiP2pConfig config;
        if (Build.VERSION.SDK_INT >= 29) {
            config = buildModernNativePeerConfig(deviceAddress);
        } else {
            config = new WifiP2pConfig();
            config.deviceAddress = deviceAddress;
        }
        config.groupOwnerIntent = WifiP2pConfig.GROUP_OWNER_INTENT_MAX;
        config.wps.setup = WpsInfo.PBC;
        return config;
    }

    @TargetApi(29)
    private WifiP2pConfig buildModernNativePeerConfig(String deviceAddress) {
        return new WifiP2pConfig.Builder()
                .setDeviceAddress(MacAddress.fromString(deviceAddress))
                .setGroupOperatingBand(WifiDirectBand.toPlatformBand(requestedWifiBand))
                .enablePersistentMode(false)
                .build();
    }

    private void markNativePeerNegotiationAccepted(String address) {
        wifiNativePeerNegotiationAccepted = true;
        wifiNativePeerNegotiationAddress = WifiDirectPeerAddress.normalize(address);
        int generation = ++wifiNativePeerNegotiationGeneration;
        mainHandler.postDelayed(() -> {
            if (generation == wifiNativePeerNegotiationGeneration
                    && wifiNativePeerNegotiationAccepted
                    && !wifiGroupOwned) {
                wifiNativePeerNegotiationAccepted = false;
                wifiNativePeerNegotiationAddress = "";
                if (wifiNativePeerReconnectEnabled
                        && wifiDirectEnabled
                        && !wifiGroupOperationInProgress
                        && pendingWifiDirectPeer.isEmpty()
                        && !loadRememberedNativePeerAddress().isEmpty()) {
                    reconnectRememberedNativePeerOrCreateGroup(false);
                }
            }
        }, WIFI_DIRECT_NATIVE_NEGOTIATION_TIMEOUT_MS);
    }

    private void clearNativePeerNegotiationAcceptance() {
        wifiNativePeerNegotiationAccepted = false;
        wifiNativePeerNegotiationAddress = "";
        wifiNativePeerNegotiationGeneration++;
    }

    private void scheduleRememberedNativePeerReconnect() {
        mainHandler.postDelayed(() -> {
            if (wifiNativePeerReconnectEnabled
                    && wifiDirectEnabled
                    && !wifiGroupOwned
                    && !wifiGroupOperationInProgress
                    && pendingWifiDirectPeer.isEmpty()
                    && !loadRememberedNativePeerAddress().isEmpty()) {
                reconnectRememberedNativePeerOrCreateGroup(false);
            }
        }, 35000L);
    }

    private void clearWifiReceiver() {
        directKeepAwake.stop();
        invalidateDirectRequests();
        wifiP2pChannelGeneration++;
        wifiP2pAvailable = true;
        if (p2pReceiver != null) {
            try {
                unregisterReceiver(p2pReceiver);
            } catch (RuntimeException ignored) {
            }
            p2pReceiver = null;
        }
        wifiP2pChannel = null;
        wifiP2pManager = null;
    }

    private void removeWifiGroupBestEffort() {
        if (systemHotspotActive || !wifiGroupOwned || wifiP2pManager == null || wifiP2pChannel == null) {
            return;
        }
        setWifiGroupOwned(false);
        wifiGroupCreationAccepted = false;
        clearNativePeerNegotiationAcceptance();
        try {
            wifiP2pManager.removeGroup(wifiP2pChannel, new SimpleActionListener("removeGroup"));
        } catch (RuntimeException ignored) {
            // Group removal is best-effort during service shutdown or mode switch.
        }
    }

    private void stopWifiDirect() {
        boolean inspectLeftover = startupWifiGroupCheckPending && !wifiGroupOwned;
        setWifiDirectEnabled(false);
        wifiNativePeerReconnectEnabled = false;
        pendingWifiDirectPeer = "";
        cancelWifiDirectClientDropRecovery();
        if (systemHotspotActive) return;
        wifiGroupOperationInProgress = false;
        removeWifiGroupBestEffort();
        setWifiGroupOwned(false);
        wifiGroupCreationAccepted = false;
        clearNativePeerNegotiationAcceptance();
        clearWifiReceiver();
        closeWifiProxyServer();
        clearGroupInfo();
        wifiProxyHost = "";
        wifiClientPrefix = "";
        startupWifiGroupCheckPending = true;
        if (inspectLeftover) {
            inspectStartupGroupWhenIdle();
        }
    }

    private boolean fixedHotspotRequested() {
        return sharingPrefs.getBoolean(PREF_FIXED_HOTSPOT, false);
    }

    static String fixedHotspotUiPassphrase() {
        return fixedHotspotUiPassphrase;
    }

    private boolean hasLocalHotspotReservation() {
        return localHotspotReservation != null || !fixedHotspotUiPassphrase.isEmpty();
    }

    private void maybeStartFixedHotspot() {
        if (systemHotspotActive || !fixedHotspotRequested() || fixedHotspotClient != null) return;
        switch (FixedHotspotAccess.current()) {
            case UNSUPPORTED:
                failFixedHotspot(R.string.fixed_hotspot_unsupported);
                return;
            case SERVER_MISSING:
                failFixedHotspot(R.string.fixed_hotspot_server_missing);
                return;
            case PERMISSION_REQUIRED:
                failFixedHotspot(R.string.fixed_hotspot_permission_help);
                return;
            case READY:
                break;
        }
        fixedHotspotIssue = 0;
        fixedHotspotClient = new FixedHotspotClient(this, mainHandler, new FixedHotspotClient.Listener() {
            @Override public void onReady() { prepareFixedHotspot(); }

            @Override public void onStarted() {
                localHotspotStartPending = false;
                localHotspotStartAuthorized = false;
                groupSsid = fixedHotspotConfig.ssid;
                fixedHotspotUiPassphrase = fixedHotspotConfig.passphrase;
                wifiSecurity = "WPA2-PSK";
                groupInterface = "discovering";
                wifiGroupClientCount = -1;
                scheduleLocalHotspotAddressDiscovery(localHotspotGeneration, 0);
            }

            @Override public void onFailure(int message) { failFixedHotspot(message); }
        });
        fixedHotspotClient.bind();
    }

    private void prepareFixedHotspot() {
        if (systemHotspotActive || fixedHotspotClient == null || !fixedHotspotRequested()) return;
        if (wifiGroupOperationInProgress || wifiNativePeerNegotiationAccepted
                || !pendingWifiDirectPeer.isEmpty()) {
            mainHandler.postDelayed(prepareFixedHotspotWhenIdle, 500);
            return;
        }
        try {
            fixedHotspotConfig = FixedHotspotCredentials.loadOrCreate(this);
        } catch (Exception e) {
            failFixedHotspot(R.string.fixed_hotspot_credentials_failed);
            return;
        }
        if (localHotspotEnabled) stopLocalHotspot(false);
        hotspotExperiment.select(wifiDirectEnabled);
        localHotspotStartAuthorized = true;
        setLocalHotspotEnabled(true);
        prepareLocalHotspot();
    }

    private void disableFixedHotspot() {
        sharingPrefs.edit().remove(PREF_FIXED_HOTSPOT).apply();
    }

    private void clearFixedHotspotSelection() {
        fixedHotspotIssue = 0;
        if (hotspotExperiment.isSelected()) {
            finishLocalHotspotExperiment(getString(R.string.fixed_hotspot_stopped));
        } else {
            closeFixedHotspotClient();
            broadcastSnapshot();
            updateNotification();
        }
    }

    private void failFixedHotspot(int message) {
        fixedHotspotIssue = message;
        if (hotspotExperiment.isSelected()) {
            finishLocalHotspotExperiment(getString(message));
        } else {
            closeFixedHotspotClient();
            if (!localHotspotEnabled) resumeDirectAfterHotspot();
            status(getString(message));
        }
    }

    private void closeFixedHotspotClient() {
        mainHandler.removeCallbacks(prepareFixedHotspotWhenIdle);
        FixedHotspotClient client = fixedHotspotClient;
        fixedHotspotClient = null;
        fixedHotspotConfig = null;
        fixedHotspotUiPassphrase = "";
        if (client != null) client.close();
    }

    private void prepareLocalHotspot() {
        if (systemHotspotActive || !localHotspotEnabled
                || !localHotspotStartAuthorized
                || localHotspotPreparationPending
                || localHotspotStartPending
                || hasLocalHotspotReservation()) {
            return;
        }
        localHotspotPreparationPending = true;
        int generation = ++localHotspotGeneration;
        setupWifiP2p();
        if (wifiP2pManager == null || wifiP2pChannel == null) {
            localHotspotPreparationPending = false;
            startLocalHotspot();
            return;
        }
        try {
            readDirectGroup(wifiP2pChannel, group -> {
                if (!localHotspotEnabled || generation != localHotspotGeneration) {
                    return;
                }
                if (group == null) {
                    finishWifiDirectCleanupForLocalHotspot();
                    return;
                }
                if (!isOwnedWifiGroup(group)) {
                    rejectUnownedWifiGroup();
                    finishLocalHotspotExperiment(
                            "Local Hotspot unavailable: another app owns the Wi-Fi Direct group");
                    return;
                }
                acceptOwnedWifiGroup(group);
                removeOwnedWifiGroupForLocalHotspot(generation);
            });
        } catch (SecurityException ex) {
            finishLocalHotspotExperiment(
                    "Cannot inspect Wi-Fi Direct before Local Hotspot; permission missing");
        } catch (RuntimeException ex) {
            finishLocalHotspotExperiment("Cannot inspect Wi-Fi Direct before Local Hotspot");
        }
    }

    private void removeOwnedWifiGroupForLocalHotspot(int generation) {
        try {
            sendDirectAction(listener -> wifiP2pManager.removeGroup(wifiP2pChannel, listener),
                    new WifiP2pManager.ActionListener() {
                @Override
                public void onSuccess() {
                    if (generation == localHotspotGeneration) {
                        status("Owned Wi-Fi Direct group removed for Local Hotspot");
                        finishWifiDirectCleanupForLocalHotspot();
                    } else if (wifiDirectEnabled) {
                        requestGroupInfo();
                    }
                }

                @Override
                public void onFailure(int reason) {
                    if (generation == localHotspotGeneration) {
                        finishLocalHotspotExperiment(
                                "Cannot remove owned Wi-Fi Direct group for Local Hotspot: "
                                        + p2pReason(reason));
                    }
                }
            });
        } catch (SecurityException ex) {
            finishLocalHotspotExperiment("Cannot remove owned Wi-Fi Direct group; permission missing");
        } catch (RuntimeException ex) {
            finishLocalHotspotExperiment("Cannot remove owned Wi-Fi Direct group");
        }
    }

    private void finishWifiDirectCleanupForLocalHotspot() {
        setWifiDirectEnabled(false);
        wifiGroupOperationInProgress = false;
        setWifiGroupOwned(false);
        wifiGroupCreationAccepted = false;
        clearNativePeerNegotiationAcceptance();
        clearWifiReceiver();
        closeWifiProxyServer();
        clearGroupInfo();
        wifiProxyHost = "";
        wifiClientPrefix = "";
        localHotspotPreparationPending = false;
        int generation = localHotspotGeneration;
        mainHandler.postDelayed(() -> {
            if (generation == localHotspotGeneration) {
                startLocalHotspot();
            }
        }, 500);
    }

    @TargetApi(26)
    private void startLocalHotspot() {
        if (systemHotspotActive || !localHotspotEnabled
                || !localHotspotStartAuthorized
                || localHotspotStartPending
                || hasLocalHotspotReservation()) {
            return;
        }
        WifiManager wifiManager = (WifiManager) getApplicationContext()
                .getSystemService(Context.WIFI_SERVICE);
        if (wifiManager == null) {
            finishLocalHotspotExperiment("Local Hotspot unavailable on this device");
            return;
        }
        localHotspotBaseline = snapshotLocalAddresses();
        LocalHotspotDebugState.clear();
        wifiProxyHost = "";
        wifiClientPrefix = "";
        closeWifiProxyServer();
        clearGroupInfo();
        int generation = ++localHotspotGeneration;
        localHotspotStartPending = true;
        if (hotspotExperiment.isSelected()) {
            fixedHotspotClient.start(fixedHotspotConfig);
            status(getString(R.string.experimental_hotspot_starting));
            return;
        }
        try {
            wifiManager.startLocalOnlyHotspot(new WifiManager.LocalOnlyHotspotCallback() {
                @Override
                public void onStarted(WifiManager.LocalOnlyHotspotReservation reservation) {
                    if (!localHotspotEnabled || generation != localHotspotGeneration) {
                        reservation.close();
                        return;
                    }
                    localHotspotStartPending = false;
                    localHotspotStartAuthorized = false;
                    localHotspotReservation = reservation;
                    publishLocalHotspotConfiguration(reservation);
                    scheduleLocalHotspotAddressDiscovery(generation, 0);
                }

                @Override
                public void onStopped() {
                    if (generation != localHotspotGeneration) {
                        return;
                    }
                    localHotspotReservation = null;
                    finishLocalHotspotExperiment(hotspotExperiment.isSelected()
                            ? getString(R.string.hotspot_ended) : "Local Hotspot stopped by Android");
                }

                @Override
                public void onFailed(int reason) {
                    if (generation != localHotspotGeneration) {
                        return;
                    }
                    finishLocalHotspotExperiment("Local Hotspot failed: reason " + reason);
                }
            }, mainHandler);
            status("Local Hotspot start requested");
        } catch (SecurityException ex) {
            finishLocalHotspotExperiment("Cannot start Local Hotspot; permission missing");
        } catch (RuntimeException ex) {
            finishLocalHotspotExperiment("Local Hotspot start failed: "
                    + ex.getClass().getSimpleName());
        }
    }

    @TargetApi(26)
    private void publishLocalHotspotConfiguration(
            WifiManager.LocalOnlyHotspotReservation reservation) {
        if (Build.VERSION.SDK_INT >= 30) {
            SoftApConfiguration configuration = reservation.getSoftApConfiguration();
            groupSsid = valueOrEmpty(configuration.getSsid());
            groupPassphrase = valueOrEmpty(configuration.getPassphrase());
            wifiSecurity = softApSecurityLabel(configuration.getSecurityType());
        } else {
            WifiConfiguration configuration = reservation.getWifiConfiguration();
            groupSsid = unquoteWifiValue(configuration == null ? null : configuration.SSID);
            groupPassphrase = unquoteWifiValue(
                    configuration == null ? null : configuration.preSharedKey);
            wifiSecurity = "WPA2-PSK";
        }
        groupInterface = "discovering";
        groupFrequencyMhz = 0;
        wifiGroupClientCount = -1;
        setWifiGroupOwned(false);
        status("Local Hotspot password: available in app summary");
        status("Local Hotspot security: " + wifiSecurity);
    }

    @TargetApi(30)
    private String softApSecurityLabel(int securityType) {
        switch (securityType) {
            case SoftApConfiguration.SECURITY_TYPE_OPEN:
                return "Open";
            case SoftApConfiguration.SECURITY_TYPE_WPA2_PSK:
                return "WPA2-PSK";
            case SoftApConfiguration.SECURITY_TYPE_WPA3_SAE_TRANSITION:
                return "WPA2/WPA3 transition";
            case SoftApConfiguration.SECURITY_TYPE_WPA3_SAE:
                return "WPA3-SAE";
            case SoftApConfiguration.SECURITY_TYPE_WPA3_OWE_TRANSITION:
                return "OWE transition";
            case SoftApConfiguration.SECURITY_TYPE_WPA3_OWE:
                return "OWE";
            default:
                return "type " + securityType;
        }
    }

    private String unquoteWifiValue(String value) {
        String normalized = valueOrEmpty(value);
        if (normalized.length() >= 2
                && normalized.charAt(0) == '"'
                && normalized.charAt(normalized.length() - 1) == '"') {
            return normalized.substring(1, normalized.length() - 1);
        }
        return normalized;
    }

    private void scheduleLocalHotspotAddressDiscovery(int generation, int attempt) {
        if (!localHotspotEnabled
                || !hasLocalHotspotReservation()
                || generation != localHotspotGeneration) {
            return;
        }
        LocalHotspotAddressSelector.InterfaceAddress selected =
                LocalHotspotAddressSelector.select(
                        localHotspotBaseline,
                        snapshotLocalAddresses(),
                        hotspotExperiment.isSelected());
        if (selected != null) {
            boolean addressChanged = !selected.address.equals(wifiProxyHost);
            groupInterface = selected.interfaceName;
            wifiProxyHost = selected.address;
            wifiClientPrefix = LocalHotspotAddressSelector.clientPrefix(selected.address);
            if (addressChanged) {
                LocalHotspotDebugState.clear();
                closeWifiProxyServer();
            }
            ensureWifiProxyServer();
            boolean proxyReady = wifiProxyServer != null && wifiProxyServer.isRunning();
            if (hotspotExperiment.isSelected() && !proxyReady) {
                retryLocalHotspotAddressDiscovery(generation, attempt);
                return;
            }
            wireGuard.setEndpoint(hotspotExperiment.wireGuardEndpoint(wifiProxyHost, proxyReady));
            if (hotspotExperiment.isSelected()) {
                LocalHotspotDebugState.clear();
            } else {
                publishLocalHotspotDebugState();
            }
            status("Local Hotspot interface: " + groupInterface);
            status("Local Hotspot proxy target: " + wifiTarget());
            return;
        }
        retryLocalHotspotAddressDiscovery(generation, attempt);
    }

    private void retryLocalHotspotAddressDiscovery(int generation, int attempt) {
        if (attempt >= 40) {
            String message = "Local Hotspot interface or proxy unavailable after 10 seconds";
            if (hotspotExperiment.isSelected()) {
                finishLocalHotspotExperiment(message);
            } else {
                status(message);
            }
            return;
        }
        mainHandler.postDelayed(
                () -> scheduleLocalHotspotAddressDiscovery(generation, attempt + 1),
                250);
    }

    private List<LocalHotspotAddressSelector.InterfaceAddress> snapshotLocalAddresses() {
        try {
            return LocalHotspotAddressSelector.snapshot();
        } catch (SocketException ex) {
            status("Local Hotspot interface scan failed: " + ex.getMessage());
            return new ArrayList<>();
        }
    }

    private void finishLocalHotspotExperiment(String message) {
        boolean fixed = hotspotExperiment.isSelected();
        boolean resumeDirect = hotspotExperiment.end(true);
        stopLocalHotspot();
        if (fixed && fixedHotspotRequested() && fixedHotspotIssue == 0) {
            fixedHotspotIssue = R.string.fixed_hotspot_failed;
        }
        if (resumeDirect || (fixed && fixedHotspotRequested())) resumeDirectAfterHotspot();
        status(message);
    }

    private void resumeDirectAfterHotspot() {
        if (wifiDirectEnabled) return;
        setWifiDirectEnabled(true);
        startupWifiGroupCheckPending = true;
        mainHandler.postDelayed(() -> {
            if (wifiDirectEnabled && !localHotspotEnabled) {
                setupWifiP2p();
                createGroup();
            }
        }, 1_000);
    }

    private void stopLocalHotspot() {
        stopLocalHotspot(true);
    }

    private void stopLocalHotspot(boolean closeFixedClient) {
        setLocalHotspotEnabled(false);
        closeLocalHotspotReservation(closeFixedClient);
        if (!wifiDirectEnabled && !systemHotspotActive) {
            closeWifiProxyServer();
            clearGroupInfo();
            wifiProxyHost = "";
            wifiClientPrefix = "";
        }
    }

    private void closeLocalHotspotReservation() {
        closeLocalHotspotReservation(true);
    }

    @TargetApi(26)
    private void closeLocalHotspotReservation(boolean closeFixedClient) {
        LocalHotspotDebugState.clear();
        if (closeFixedClient) closeFixedHotspotClient();
        localHotspotStartAuthorized = false;
        localHotspotGeneration++;
        localHotspotStartPending = false;
        localHotspotPreparationPending = false;
        WifiManager.LocalOnlyHotspotReservation reservation = localHotspotReservation;
        localHotspotReservation = null;
        if (reservation != null) reservation.close();
    }

    private void publishLocalHotspotDebugState() {
        int port = wifiProxyPort();
        if (!localHotspotEnabled
                || !hasLocalHotspotReservation()
                || wifiProxyServer == null
                || !wifiProxyServer.isRunning()
                || groupSsid.isEmpty()
                || groupPassphrase.isEmpty()
                || groupInterface.isEmpty()
                || wifiProxyHost.isEmpty()
                || port <= 0) {
            return;
        }
        LocalHotspotDebugState.publish(
                groupSsid,
                groupPassphrase,
                groupInterface,
                wifiProxyHost,
                port,
                wifiSecurity);
    }

    @android.annotation.SuppressLint("UnspecifiedRegisterReceiverFlag")
    private void registerProductUsbReceiver() {
        IntentFilter filter = new IntentFilter(UsbManager.ACTION_USB_ACCESSORY_DETACHED);
        filter.addAction(ACTION_USB_STATE);
        filter.addAction(Intent.ACTION_USER_PRESENT);
        if (Build.VERSION.SDK_INT >= 33) {
            registerReceiver(productUsbReceiver, filter, Context.RECEIVER_NOT_EXPORTED);
        } else {
            registerReceiver(productUsbReceiver, filter);
        }
    }

    // MainActivity and the service share the app's main thread.
    static boolean hasProductUsbBridge() {
        return productUsbBridgeConnected;
    }

    private boolean hasProductUsbAccessory() {
        return ProductUsbBridge.accessory(getSystemService(UsbManager.class)) != null;
    }

    private void reopenAttachedProductUsb(long delayMillis) {
        if (productUsbBridge == null && hasProductUsbAccessory()) {
            productUsbRecovery.accessorySeen();
            productUsbRecovery.resetAttempts();
            scheduleProductUsbReopen(delayMillis, false);
        }
    }

    private void handleProductUsbDetach() {
        if (!productUsbRecovery.detached()) return;
        closeProductUsbBridge(false);
        clearProductUsbPermissionNotification();
        productUsbStatus = "accessory disconnected";
        status("Product USB accessory detached");
        scheduleProductUsbReopen();
    }

    private void startProductUsbBridge() {
        if (!productUsbEnabled || (productUsbBridge != null && productUsbBridge.isRunning())) {
            return;
        }
        closeProductUsbBridge(false);
        HttpProxyServer proxy = usbProxyServer;
        int port = proxy == null ? -1 : proxy.getPort();
        if (port <= 0 || networkSelector == null) {
            productUsbStatus = "proxy unavailable";
            if (productUsbRecovery.shouldLogFailure()) {
                status("Product USB bridge waiting for proxy port");
            }
            scheduleProductUsbReopen();
            return;
        }
        int generation = productUsbGeneration;
        productUsbBridge = new ProductUsbBridge(this, port, networkSelector,
                target -> proxy.observeDirectConnect(target, this::scheduleProductUsbSnapshot),
                line -> mainHandler.post(() -> productUsbBridgeStatus(generation, line)),
                () -> mainHandler.post(() -> productUsbBridgeEnded(generation)));

        ProductUsbBridge.StartResult result = productUsbBridge.start();
        switch (result) {
            case CONNECTED:
                productUsbBridgeConnected = true;
                productUsbRecovery.accessorySeen();
                productUsbRecovery.resetAttempts();
                clearProductUsbPermissionNotification();
                productUsbStatus = "permission granted; bridge connected";
                status("Product USB bridge connected");
                return;
            case PERMISSION_REQUIRED:
                productUsbRecovery.accessorySeen();
                productUsbStatus = "permission missing";
                showProductUsbPermissionNotification();
                break;
            case NOT_CONNECTED:
                productUsbStatus = "accessory disconnected";
                clearProductUsbPermissionNotification();
                break;
            case OPEN_FAILED:
                productUsbRecovery.accessorySeen();
                productUsbStatus = "accessory open failed";
                break;
        }
        closeProductUsbBridge(false);
        if (productUsbRecovery.shouldLogFailure()) {
            status("Product USB " + productUsbStatus);
        }
        // Re-enumeration and Android permission delivery can both outlast
        // the first retry. Never request permission from the background.
        if (result == ProductUsbBridge.StartResult.PERMISSION_REQUIRED) {
            scheduleProductUsbReopen(ProductUsbRecovery.WATCH_DELAY_MS, true);
        } else {
            scheduleProductUsbReopen();
        }
    }

    private void productUsbBridgeStatus(int generation, String line) {
        if (generation != productUsbGeneration) {
            return;
        }
        if (line.startsWith("Product USB host trusted")) {
            productUsbStatus = "trusted; bridge connected";
        } else if (line.startsWith("Product USB host approval required")) {
            productUsbStatus = "host approval required";
        } else if (line.startsWith("Product USB bridge stopped")) {
            productUsbStatus = "bridge disconnected";
        }
        status(line);
    }

    private void scheduleProductUsbSnapshot() {
        if (usbProxyServer != null && productUsbSnapshotPending.compareAndSet(false, true)) {
            mainHandler.postDelayed(productUsbSnapshot, PRODUCT_USB_SNAPSHOT_DELAY_MS);
        }
    }

    private void productUsbBridgeEnded(int generation) {
        if (generation == productUsbGeneration) {
            closeProductUsbBridge(false);
            scheduleProductUsbReopen();
        }
    }

    private void scheduleProductUsbReopen() {
        if (!productUsbEnabled) return;
        ProductUsbRecovery.Retry retry = productUsbRecovery.nextRetry();
        scheduleProductUsbReopen(retry.delayMillis(), retry.watchOnly());
    }

    private void scheduleProductUsbReopen(long delayMillis, boolean watchOnly) {
        cancelProductUsbReopen();
        int generation = productUsbGeneration;
        productUsbReopen = () -> {
            productUsbReopen = null;
            if (!ProductUsbRecovery.canReopen(productUsbEnabled, productUsbBridge != null,
                    productUsbGeneration, generation)) {
                return;
            }
            if (watchOnly) {
                if (!hasProductUsbAccessory()) {
                    clearProductUsbPermissionNotification();
                    scheduleProductUsbReopen(ProductUsbRecovery.WATCH_DELAY_MS, true);
                    return;
                }
                productUsbRecovery.resetAttempts();
            }
            startProductUsbBridge();
        };
        mainHandler.postDelayed(productUsbReopen, delayMillis);
    }

    private void cancelProductUsbReopen() {
        if (productUsbReopen != null) {
            mainHandler.removeCallbacks(productUsbReopen);
            productUsbReopen = null;
        }
    }

    private void closeProductUsbBridge(boolean resetStatus) {
        productUsbGeneration++;
        cancelProductUsbReopen();
        productUsbBridgeConnected = false;
        if (productUsbBridge != null) {
            productUsbBridge.close();
            productUsbBridge = null;
        }
        if (resetStatus) {
            productUsbStatus = "permission missing";
        }
    }

    private void showProductUsbPermissionNotification() {
        NotificationManager manager = getSystemService(NotificationManager.class);
        if ((Build.VERSION.SDK_INT >= 24 && !manager.areNotificationsEnabled())
                || !productUsbRecovery.showPermissionNotice()) {
            return;
        }
        Intent intent = new Intent(this, MainActivity.class)
                .setAction(MainActivity.ACTION_RECONNECT_PRODUCT_USB)
                .addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP | Intent.FLAG_ACTIVITY_SINGLE_TOP);
        PendingIntent openApp = PendingIntent.getActivity(this, 0, intent, PendingIntent.FLAG_IMMUTABLE);
        Notification.Builder notification = Build.VERSION.SDK_INT >= 26
                ? new Notification.Builder(this, CHANNEL_ID)
                : new Notification.Builder(this);
        manager.notify(PRODUCT_USB_PERMISSION_NOTIFICATION_ID, notification
                .setSmallIcon(R.drawable.ic_app)
                .setContentTitle("PdaLink USB")
                .setContentText(getString(R.string.product_usb_reconnect_notification))
                .setContentIntent(openApp)
                .setAutoCancel(true)
                .build());
    }

    private void clearProductUsbPermissionNotification() {
        if (productUsbRecovery.clearPermissionNotice()) {
            getSystemService(NotificationManager.class).cancel(PRODUCT_USB_PERMISSION_NOTIFICATION_ID);
        }
    }

    private void clearGroupInfo() {
        groupSsid = "";
        groupPassphrase = "";
        groupInterface = "";
        wifiSecurity = "";
        groupFrequencyMhz = 0;
        wifiGroupClientCount = 0;
        wifiGroupClientAddress = "";
        lastGroupInfoSummary = "";
    }

    private String valueOrEmpty(String value) {
        return value == null ? "" : value;
    }

    private void inspectStartupGroupWhenIdle() {
        if (systemHotspotActive || !startupWifiGroupCheckPending
                || wifiDirectEnabled || localHotspotEnabled) {
            return;
        }
        SharedPreferences preferences = getSharedPreferences(PREFS_NAME, MODE_PRIVATE);
        if (preferences.contains(PREF_WIFI_DIRECT_SSID)
                || preferences.contains(PREF_WIFI_DIRECT_LEGACY_OWNED_SSID)) {
            createGroup();
        }
    }

    private void completeStartupGroupCheck() {
        startupWifiGroupCheckPending = false;
        if (!wifiDirectEnabled && !localHotspotEnabled) {
            clearWifiReceiver();
        }
    }

    private void createGroup() {
        if (systemHotspotActive || directWatchdog.isWaiting()
                || (!wifiDirectEnabled && !startupWifiGroupCheckPending)
                || !wifiP2pAvailable || wifiGroupOperationInProgress) {
            return;
        }
        if (wifiP2pManager == null || wifiP2pChannel == null) {
            setupWifiP2p();
        }
        if (wifiP2pManager == null || wifiP2pChannel == null) {
            scheduleWifiGroupRecovery();
            return;
        }
        WifiP2pManager.Channel channel = wifiP2pChannel;
        int generation = wifiP2pRequestGeneration;
        try {
            wifiGroupOperationInProgress = true;
            readDirectGroup(channel, group -> {
                if (!isCurrentP2pRequest(channel, generation)) {
                    return;
                }
                wifiGroupOperationInProgress = false;
                if (group != null) {
                    handleExistingGroup(group);
                    return;
                }
                if (wifiGroupOwned) clearLostWifiGroup();
                completeStartupGroupCheck();
                if (wifiDirectEnabled) {
                    reconnectRememberedNativePeerOrCreateGroup(true);
                }
            });
        } catch (SecurityException ex) {
            wifiGroupOperationInProgress = false;
            status("Cannot read group info; permission missing");
        } catch (RuntimeException ex) {
            wifiGroupOperationInProgress = false;
            status("requestGroupInfo failed: " + ex.getMessage());
            scheduleWifiGroupRecovery();
        }
    }

    private void reconnectRememberedNativePeerOrCreateGroup(boolean retryAfterBusy) {
        if (systemHotspotActive || directWatchdog.isWaiting()) return;
        if (!wifiNativePeerReconnectEnabled) {
            createGroupInternal(retryAfterBusy);
            return;
        }
        String rememberedPeer = loadRememberedNativePeerAddress();
        if (rememberedPeer.isEmpty()) {
            createGroupInternal(retryAfterBusy);
            return;
        }
        pendingWifiDirectPeer = rememberedPeer;
        status("Searching for remembered native Wi-Fi Direct peer " + rememberedPeer);
        cancelPendingNativePeerConnection();
    }

    private void createGroupInternal(boolean retryAfterBusy) {
        if (systemHotspotActive || directWatchdog.isWaiting()
                || !wifiDirectEnabled || !wifiP2pAvailable || wifiGroupOperationInProgress
                || wifiP2pManager == null || wifiP2pChannel == null) {
            return;
        }
        WifiP2pManager.Channel channel = wifiP2pChannel;
        int generation = wifiP2pRequestGeneration;
        WifiP2pManager.ActionListener listener = new WifiP2pManager.ActionListener() {
            @Override
            public void onSuccess() {
                if (!wifiDirectEnabled || !isCurrentP2pRequest(channel, generation)) {
                    return;
                }
                wifiGroupOperationInProgress = false;
                wifiGroupCreationAccepted = true;
                status("createGroup accepted for " + WifiDirectBand.label(requestedWifiBand));
                requestGroupInfo();
            }

            @Override
            public void onFailure(int reason) {
                if (!wifiDirectEnabled || !isCurrentP2pRequest(channel, generation)) {
                    return;
                }
                wifiGroupOperationInProgress = false;
                wifiGroupCreationAccepted = false;
                status("createGroup rejected for " + WifiDirectBand.label(requestedWifiBand)
                        + ": " + p2pReason(reason));
                if (retryAfterBusy && reason == WifiP2pManager.BUSY) {
                    recoverBusyP2pGroup();
                } else if (reason != WifiP2pManager.P2P_UNSUPPORTED) {
                    scheduleWifiGroupRecovery();
                }
            }
        };
        try {
            wifiGroupOperationInProgress = true;
            wifiGroupCreationAccepted = false;
            clearNativePeerNegotiationAcceptance();
            if (WifiDirectBand.supportsSelection()) {
                WifiP2pConfig config = buildWifiP2pConfig();
                sendDirectAction(result -> wifiP2pManager.createGroup(channel, config, result), listener);
            } else {
                sendDirectAction(result -> wifiP2pManager.createGroup(channel, result), listener);
            }
        } catch (SecurityException ex) {
            wifiGroupOperationInProgress = false;
            wifiGroupCreationAccepted = false;
            status("Missing Wi-Fi Direct permission: " + ex.getMessage());
        } catch (RuntimeException ex) {
            wifiGroupOperationInProgress = false;
            wifiGroupCreationAccepted = false;
            status("createGroup failed: " + ex.getMessage());
            scheduleWifiGroupRecovery();
        }
    }

    @TargetApi(29)
    private WifiP2pConfig buildWifiP2pConfig() {
        String[] credentials = loadOrCreateGroupCredentials();
        return new WifiP2pConfig.Builder()
                .setNetworkName(credentials[0])
                .setPassphrase(credentials[1])
                .setGroupOperatingBand(WifiDirectBand.toPlatformBand(requestedWifiBand))
                .enablePersistentMode(false)
                .build();
    }

    private void handleExistingGroup(WifiP2pGroup group) {
        if (!isOwnedWifiGroup(group)) {
            completeStartupGroupCheck();
            if (wifiDirectEnabled) {
                rejectUnownedWifiGroup();
            }
            return;
        }
        setWifiGroupOwned(true);
        if (startupWifiGroupCheckPending) {
            recreateWifiDirectGroup("Removing leftover PdaLink Wi-Fi Direct group");
            return;
        }
        int frequencyMhz = groupFrequency(group);
        if (WifiDirectBand.matchesFrequency(requestedWifiBand, frequencyMhz)) {
            publishGroupInfo(group);
            return;
        }
        recreateWifiDirectGroup("Switching Wi-Fi Direct from "
                + WifiDirectBand.frequencyLabel(frequencyMhz)
                + " to " + WifiDirectBand.label(requestedWifiBand));
    }

    private void recreateWifiDirectGroup(String reason) {
        if (systemHotspotActive || directWatchdog.isWaiting() || wifiGroupOperationInProgress) {
            return;
        }
        cancelWifiDirectClientDropRecovery();
        closeWifiProxyServer();
        clearGroupInfo();
        wifiGroupOperationInProgress = true;
        status(reason);
        WifiP2pManager.Channel channel = wifiP2pChannel;
        int generation = wifiP2pRequestGeneration;
        try {
            sendDirectAction(listener -> wifiP2pManager.removeGroup(channel, listener),
                    new WifiP2pManager.ActionListener() {
                @Override
                public void onSuccess() {
                    if (isCurrentP2pRequest(channel, generation)) {
                        setWifiGroupOwned(false);
                        wifiGroupCreationAccepted = false;
                        waitForWifiGroupRemoval(channel, generation, WIFI_DIRECT_REMOVAL_POLLS);
                    }
                }

                @Override
                public void onFailure(int reason) {
                    if (!isCurrentP2pRequest(channel, generation)) {
                        return;
                    }
                    wifiGroupRemovalFailed("Wi-Fi Direct removeGroup rejected: "
                            + p2pReason(reason));
                }
            });
        } catch (RuntimeException ex) {
            wifiGroupRemovalFailed("Wi-Fi Direct removeGroup failed: " + ex.getMessage());
        }
    }

    private void waitForWifiGroupRemoval(
            WifiP2pManager.Channel channel, int generation, int pollsLeft) {
        mainHandler.postDelayed(() -> {
            if (!isCurrentP2pRequest(channel, generation)) {
                return;
            }
            try {
                readDirectGroup(channel, group -> {
                    if (!isCurrentP2pRequest(channel, generation)) {
                        return;
                    }
                    if (group == null) {
                        wifiGroupOperationInProgress = false;
                        completeStartupGroupCheck();
                        status("Previous Wi-Fi Direct group removed");
                        if (wifiDirectEnabled) {
                            reconnectRememberedNativePeerOrCreateGroup(false);
                        }
                    } else if (!isOwnedWifiGroup(group)) {
                        wifiGroupOperationInProgress = false;
                        completeStartupGroupCheck();
                        if (wifiDirectEnabled) {
                            rejectUnownedWifiGroup();
                        }
                    } else if (pollsLeft > 1) {
                        waitForWifiGroupRemoval(channel, generation, pollsLeft - 1);
                    } else {
                        wifiGroupRemovalFailed("Previous Wi-Fi Direct group still present");
                    }
                });
            } catch (RuntimeException ex) {
                wifiGroupRemovalFailed("Cannot confirm Wi-Fi Direct group removal: "
                        + ex.getMessage());
            }
        }, WIFI_DIRECT_REMOVAL_POLL_MS);
    }

    private void wifiGroupRemovalFailed(String message) {
        wifiGroupOperationInProgress = false;
        status(message);
        if (!startupWifiGroupCheckPending) {
            requestGroupInfo();
        } else {
            setWifiGroupOwned(false);
            if (!wifiDirectEnabled && !localHotspotEnabled) {
                clearWifiReceiver();
            } else {
                scheduleWifiGroupRecovery();
            }
        }
    }

    private void recoverBusyP2pGroup() {
        WifiP2pManager.Channel channel = wifiP2pChannel;
        int generation = wifiP2pRequestGeneration;
        try {
            readDirectGroup(channel, group -> {
                if (!wifiDirectEnabled || !isCurrentP2pRequest(channel, generation)) {
                    return;
                }
                if (group != null) {
                    status("Wi-Fi Direct busy; checking existing group band");
                    handleExistingGroup(group);
                    return;
                }
                scheduleWifiGroupRecovery();
            });
        } catch (SecurityException ex) {
            status("Cannot recover Wi-Fi Direct busy state; permission missing");
        } catch (RuntimeException ex) {
            status("requestGroupInfo after busy failed: " + ex.getMessage());
            scheduleWifiGroupRecovery();
        }
    }

    private boolean canRecoverWifiGroup() {
        return !systemHotspotActive && !directWatchdog.isWaiting()
                && wifiDirectEnabled && !localHotspotEnabled && wifiP2pAvailable
                && !wifiGroupOwned && !wifiGroupOperationInProgress
                && !wifiNativePeerNegotiationAccepted && pendingWifiDirectPeer.isEmpty();
    }

    private void scheduleWifiGroupRecovery() {
        int attempts = restoringSharing ? WIFI_DIRECT_GROUP_RECOVERY_DELAYS_MS.length
                : NORMAL_WIFI_DIRECT_RECOVERY_ATTEMPTS;
        if (!canRecoverWifiGroup() || wifiGroupRecovery != null
                || wifiGroupRecoveryAttempt >= attempts) {
            return;
        }
        wifiGroupRecovery = () -> {
            wifiGroupRecovery = null;
            if (canRecoverWifiGroup()) {
                wifiGroupRecoveryAttempt++;
                createGroup();
            }
        };
        mainHandler.postDelayed(wifiGroupRecovery,
                WIFI_DIRECT_GROUP_RECOVERY_DELAYS_MS[wifiGroupRecoveryAttempt]);
    }

    private void resetWifiGroupRecovery() {
        if (wifiGroupRecovery != null) {
            mainHandler.removeCallbacks(wifiGroupRecovery);
            wifiGroupRecovery = null;
        }
        wifiGroupRecoveryAttempt = 0;
    }

    private void requestGroupInfo() {
        if (systemHotspotActive || directWatchdog.isWaiting() || !wifiP2pAvailable) {
            return;
        }
        if (wifiDirectEnabled && startupWifiGroupCheckPending) {
            createGroup();
            return;
        }
        if (wifiP2pManager == null || wifiP2pChannel == null) {
            return;
        }
        WifiP2pManager.Channel channel = wifiP2pChannel;
        int generation = wifiP2pRequestGeneration;
        try {
            readDirectGroup(channel, group -> {
                if (isCurrentP2pRequest(channel, generation)) {
                    publishGroupInfo(group);
                }
            });
        } catch (SecurityException ex) {
            status("Cannot read group info; permission missing");
        } catch (RuntimeException ex) {
            status("requestGroupInfo failed: " + ex.getMessage());
            scheduleWifiGroupRecovery();
        }
    }

    private void publishGroupInfo(WifiP2pGroup group) {
        if (systemHotspotActive || !wifiDirectEnabled || startupWifiGroupCheckPending
                || wifiGroupOperationInProgress || !wifiP2pAvailable || localHotspotEnabled) {
            return;
        }
        if (group == null) {
            if (wifiGroupOwned) {
                clearLostWifiGroup();
            }
            scheduleWifiGroupRecovery();
            return;
        }
        if (!isOwnedWifiGroup(group)) {
            rejectUnownedWifiGroup();
            return;
        }
        acceptOwnedWifiGroup(group);
        groupSsid = valueOrEmpty(group.getNetworkName());
        groupPassphrase = valueOrEmpty(group.getPassphrase());
        String interfaceName = valueOrEmpty(group.getInterface());
        if (!interfaceName.equals(groupInterface)) {
            closeWifiProxyServer();
            groupInterface = interfaceName;
        }
        wifiSecurity = "WPA2-PSK";
        groupFrequencyMhz = groupFrequency(group);
        if (groupSsid.isEmpty()) {
            closeWifiProxyServer();
            status("Wi-Fi Direct group missing network name");
            return;
        }
        if (!WifiDirectBand.matchesFrequency(requestedWifiBand, groupFrequencyMhz)) {
            closeWifiProxyServer();
            status("Wi-Fi Direct group used " + WifiDirectBand.frequencyLabel(groupFrequencyMhz)
                    + " instead of requested " + WifiDirectBand.label(requestedWifiBand));
            return;
        }
        ensureWifiDirectProxyServer();
        noteWireGuardHintDepartures(group);
        String summary = groupSsid + "|" + groupInterface + "|" + groupFrequencyMhz + "|"
                + wifiGroupClientCount + "|" + wifiGroupClientAddress + "|" + wifiTarget();
        if (summary.equals(lastGroupInfoSummary)) {
            // Several platform events can report the same group snapshot.
            return;
        }
        lastGroupInfoSummary = summary;
        status("Group password: available in app summary");
        status("Group interface: " + groupInterface);
        status("Group band: " + WifiDirectBand.frequencyLabel(groupFrequencyMhz)
                + " (requested " + WifiDirectBand.label(requestedWifiBand) + ")"
                + "; clients " + wifiGroupClientCount);
        status("Group client address: "
                + (wifiGroupClientAddress.isEmpty()
                ? "not reported; Zero probe fallback enabled"
                : wifiGroupClientAddress));
        status("Wi-Fi Direct proxy target: " + wifiTarget());
        updateNotification();
    }

    private void noteWireGuardHintDepartures(WifiP2pGroup group) {
        HttpProxyServer server = wifiProxyServer;
        if (server == null || server.wireGuardOffHint == null || group.getClientList() == null) {
            return;
        }
        if (group.getClientList().isEmpty() && !directAddressesByStation.isEmpty()) {
            server.wireGuardOffHint.clear();
            directAddressesByStation.clear();
            refreshWireGuardOffHint();
        } else if (Build.VERSION.SDK_INT >= 35) {
            noteWireGuardHintDeparturesApi35(group, server.wireGuardOffHint);
        }
    }

    @TargetApi(35)
    private void noteWireGuardHintDeparturesApi35(WifiP2pGroup group, WireGuardOffHint tracker) {
        Set<String> stations = new HashSet<>();
        for (WifiP2pDevice device : group.getClientList()) {
            if (device.deviceAddress == null || device.deviceAddress.isEmpty()
                    || "02:00:00:00:00:00".equals(device.deviceAddress)) {
                continue;
            }
            stations.add(device.deviceAddress);
            InetAddress ip = device.getIpAddress();
            if (ip instanceof Inet4Address) {
                directAddressesByStation.put(device.deviceAddress, ip.getHostAddress());
            }
        }
        Set<String> departed = new HashSet<>();
        Iterator<Map.Entry<String, String>> knownStations = directAddressesByStation.entrySet().iterator();
        while (knownStations.hasNext()) {
            Map.Entry<String, String> station = knownStations.next();
            if (!stations.contains(station.getKey())) {
                departed.add(station.getValue());
                knownStations.remove();
            }
        }
        departed.removeAll(directAddressesByStation.values());
        if (!departed.isEmpty()) {
            tracker.forget(departed);
            refreshWireGuardOffHint();
        }
    }

    private void clearLostWifiGroup() {
        boolean groupWasOwned = wifiGroupOwned;
        closeWifiProxyServer();
        setWifiGroupOwned(false);
        wifiGroupCreationAccepted = false;
        cancelWifiDirectClientDropRecovery();
        clearGroupInfo();
        if (groupWasOwned) {
            status("Wi-Fi Direct group lost");
        }
    }

    private int groupFrequency(WifiP2pGroup group) {
        return Build.VERSION.SDK_INT >= 29 ? group.getFrequency() : 0;
    }

    private boolean isOwnedWifiGroup(WifiP2pGroup group) {
        if (group == null) {
            return false;
        }
        String[] credentials = loadOrCreateGroupCredentials();
        return WifiDirectGroupOwnership.isOwned(
                group.isGroupOwner(),
                valueOrEmpty(group.getNetworkName()),
                valueOrEmpty(group.getPassphrase()),
                WifiDirectBand.supportsSelection(),
                credentials[0],
                credentials[1],
                wifiGroupCreationAccepted,
                wifiNativePeerNegotiationAccepted,
                loadLegacyOwnedGroupSsid());
    }

    private void acceptOwnedWifiGroup(WifiP2pGroup group) {
        boolean nativePeerNegotiated = wifiNativePeerNegotiationAccepted;
        String nativePeerAddress = wifiNativePeerNegotiationAddress;
        setWifiGroupOwned(true);
        restoringSharing = false;
        resetWifiGroupRecovery();
        int previousClientCount = wifiGroupClientCount;
        int currentClientCount =
                group.getClientList() == null ? 0 : group.getClientList().size();
        wifiGroupClientCount = currentClientCount;
        syncDirectKeepAwake();
        wifiGroupClientAddress = groupClientAddress(group);
        if (currentClientCount > 0) {
            cancelWifiDirectClientDropRecovery();
        } else if (!directKeepAwakeEnabled() && WifiDirectClientRecovery.shouldSchedule(
                previousClientCount,
                currentClientCount,
                wifiDirectEnabled,
                wifiGroupOperationInProgress)) {
            scheduleWifiDirectClientDropRecovery();
        }
        if ((!WifiDirectBand.supportsSelection() && wifiGroupCreationAccepted)
                || nativePeerNegotiated) {
            rememberLegacyOwnedGroupSsid(valueOrEmpty(group.getNetworkName()));
        }
        if (nativePeerNegotiated) {
            rememberNativePeerAddress(nativePeerAddress);
        }
        wifiGroupCreationAccepted = false;
        clearNativePeerNegotiationAcceptance();
        if (lastError.startsWith("Cannot use active Wi-Fi Direct group because PdaLink does not own it")
                || lastError.startsWith("Group client address: unavailable")) {
            lastError = "";
        }
    }

    private String groupClientAddress(WifiP2pGroup group) {
        if (Build.VERSION.SDK_INT < 35 || group.getClientList() == null) {
            return "";
        }
        return groupClientAddressApi35(group);
    }

    @TargetApi(35)
    private String groupClientAddressApi35(WifiP2pGroup group) {
        for (WifiP2pDevice client : group.getClientList()) {
            InetAddress address = client.getIpAddress();
            if (address instanceof Inet4Address) {
                return address.getHostAddress();
            }
        }
        return "";
    }

    private void scheduleWifiDirectClientDropRecovery() {
        int generation = ++wifiClientRecoveryGeneration;
        mainHandler.postDelayed(() -> {
            if (waitingForDirectClient(generation)) {
                requestGroupInfo();
            }
        }, WIFI_DIRECT_CLIENT_DROP_RECOVERY_DELAY_MS);
        if (WifiDirectBand.supportsSelection() && !wifiNativePeerReconnectEnabled) {
            mainHandler.postDelayed(() -> confirmWifiDirectStall(generation),
                    WIFI_DIRECT_STALL_DELAY_MS);
        }
    }

    private boolean waitingForDirectClient(int generation) {
        return !systemHotspotActive && !directWatchdog.isWaiting()
                && generation == wifiClientRecoveryGeneration && wifiDirectEnabled
                && !wifiGroupOperationInProgress && wifiGroupOwned
                && wifiGroupClientCount == 0 && wifiP2pAvailable;
    }

    private void confirmWifiDirectStall(int generation) {
        if (!waitingForDirectClient(generation) || wifiNativePeerReconnectEnabled
                || wifiP2pManager == null || wifiP2pChannel == null
                || android.os.SystemClock.elapsedRealtime() - wifiLastStallRecovery
                        < WIFI_DIRECT_STALL_COOLDOWN_MS
                || deferWifiDirectStallWhileAsleep()) {
            return;
        }
        WifiP2pManager.Channel channel = wifiP2pChannel;
        int requestGeneration = wifiP2pRequestGeneration;
        try {
            readDirectGroup(channel, group -> {
                if (!waitingForDirectClient(generation) || wifiNativePeerReconnectEnabled
                        || !isCurrentP2pRequest(channel, requestGeneration)) {
                    return;
                }
                if (group == null || !isOwnedWifiGroup(group) || group.getClientList() == null
                        || !group.getClientList().isEmpty()) {
                    publishGroupInfo(group);
                    return;
                }
                // The screen may have turned off while the group info request was pending.
                if (deferWifiDirectStallWhileAsleep()) {
                    return;
                }
                // Android exposes associated members, but no pre-association WPA failures.
                // A previously attached client followed by a sustained empty group is our hint.
                wifiLastStallRecovery = android.os.SystemClock.elapsedRealtime();
                recreateWifiDirectGroup("Wi-Fi Direct stall heuristic: no clients for 180 seconds"
                        + " after last departure; recreating saved group once");
            });
        } catch (RuntimeException error) {
            Log.w(TAG, "Wi-Fi Direct stall recheck unavailable: "
                    + error.getClass().getSimpleName());
        }
    }

    private boolean deferWifiDirectStallWhileAsleep() {
        if (getSystemService(PowerManager.class).isInteractive()) {
            return false;
        }
        wifiDirectStallDeferred = true;
        Log.i(TAG, "Wi-Fi Direct stall check deferred until screen on");
        return true;
    }

    private void cancelWifiDirectClientDropRecovery() {
        wifiClientRecoveryGeneration++;
        wifiDirectStallDeferred = false;
    }

    private void rejectUnownedWifiGroup() {
        closeWifiProxyServer();
        setWifiGroupOwned(false);
        wifiGroupCreationAccepted = false;
        clearNativePeerNegotiationAcceptance();
        clearGroupInfo();
        status("Cannot use active Wi-Fi Direct group because PdaLink does not own it; left untouched");
        updateNotification();
    }

    private String loadLegacyOwnedGroupSsid() {
        return valueOrEmpty(getSharedPreferences(PREFS_NAME, MODE_PRIVATE)
                .getString(PREF_WIFI_DIRECT_LEGACY_OWNED_SSID, ""));
    }

    private void rememberLegacyOwnedGroupSsid(String ssid) {
        if (ssid.isEmpty()) {
            return;
        }
        getSharedPreferences(PREFS_NAME, MODE_PRIVATE)
                .edit()
                .putString(PREF_WIFI_DIRECT_LEGACY_OWNED_SSID, ssid)
                .apply();
    }

    private String loadRememberedNativePeerAddress() {
        return WifiDirectPeerAddress.normalize(
                valueOrEmpty(getSharedPreferences(PREFS_NAME, MODE_PRIVATE)
                        .getString(PREF_WIFI_DIRECT_NATIVE_PEER, "")));
    }

    private void rememberNativePeerAddress(String address) {
        String normalized = WifiDirectPeerAddress.normalize(address);
        if (normalized.isEmpty()) {
            return;
        }
        getSharedPreferences(PREFS_NAME, MODE_PRIVATE)
                .edit()
                .putString(PREF_WIFI_DIRECT_NATIVE_PEER, normalized)
                .apply();
    }

    private String[] loadOrCreateGroupCredentials() {
        SharedPreferences preferences = getSharedPreferences(PREFS_NAME, MODE_PRIVATE);
        String ssid = valueOrEmpty(preferences.getString(PREF_WIFI_DIRECT_SSID, ""));
        String passphrase = valueOrEmpty(preferences.getString(PREF_WIFI_DIRECT_PASSPHRASE, ""));
        if (validGroupCredentials(ssid, passphrase)) {
            return new String[]{ssid, passphrase};
        }
        String[] generated = WifiDirectCredentials.create(new SecureRandom());
        ssid = generated[0];
        passphrase = generated[1];
        preferences.edit()
                .putString(PREF_WIFI_DIRECT_SSID, ssid)
                .putString(PREF_WIFI_DIRECT_PASSPHRASE, passphrase)
                .commit();
        return new String[]{ssid, passphrase};
    }

    private boolean validGroupCredentials(String ssid, String passphrase) {
        return WifiDirectCredentials.valid(ssid, passphrase);
    }

    private final NotificationGate notificationGate = new NotificationGate();
    private final Runnable notificationUpdate = () -> startForegroundCompat(buildNotificationText());

    private void updateNotification() {
        // All service state and notification decisions are serialized on main.
        mainHandler.removeCallbacks(notificationUpdate);
        mainHandler.post(notificationUpdate);
    }

    // Called on main via the WireGuard stats observer and on group changes.
    private void refreshWireGuardOffHint() {
        HttpProxyServer server = wifiProxyServer;
        WireGuardServer.Snapshot vpn = wireGuard.snapshot();
        List<String> lines = new ArrayList<>();
        if (server != null && server.wireGuardOffHint != null
                && vpn.status == WireGuardServer.Status.READY) {
            for (String ip : server.wireGuardOffHint.warnedClients(SystemClock.elapsedRealtime(),
                    !vpn.peers.isEmpty(), vpn.recentHandshakeEndpoints)) {
                lines.add(getString(R.string.wireguard_off_hint, ip));
            }
        }
        String hint = android.text.TextUtils.join("\n", lines);
        if (!wireGuardOffHint.equals(hint)) {
            wireGuardOffHint = hint;
            broadcastSnapshot();
            updateNotification();
        }
    }

    private String buildNotificationText() {
        String text = modeLabel() + ": " + proxySummary() + " egress " + egressSummary();
        if (fixedHotspotIssue != 0) text = getString(fixedHotspotIssue) + "\n" + text;
        WireGuardServer.Snapshot vpn = wireGuard.snapshot();
        if ((wifiDirectEnabled || systemHotspotActive || hotspotExperiment.isSelected())
                && vpn.status == WireGuardServer.Status.READY) {
            text += " · " + getString(R.string.wireguard_notification,
                    vpn.peers.size(), android.text.format.Formatter.formatShortFileSize(this, vpn.traffic));
        }
        if (wifiDirectEnabled && !systemHotspotActive) {
            text += "\n" + wifiDirectLockStatus();
        }
        int directStatus = directStatusMessage();
        if (directStatus != 0) text = getString(directStatus) + "\n" + text;
        if (!wireGuardOffHint.isEmpty()) {
            text = wireGuardOffHint + "\n" + text;
        }
        if (wifiDirectEnabled && wifiGroupOwned && !groupInterface.isEmpty()
                && wifiGroupClientCount == 0 && !getSystemService(PowerManager.class).isInteractive()) {
            return getString(R.string.direct_screen_off_join_notification) + "\n" + text;
        }
        return text;
    }

    private int directStatusMessage() {
        if (systemHotspotActive) return R.string.system_hotspot_direct_paused;
        if (directWatchdog.isWaiting() && wifiDirectEnabled) return R.string.direct_approval_waiting;
        return 0;
    }

    private String egressSummary() {
        if (networkSelector == null) {
            return "unknown";
        }
        return networkSelector.getEgress();
    }

    private void status(String line) {
        recordStatusLine(line);
        Log.i(TAG, line);
        Intent intent = new Intent(ProxyActions.ACTION_STATUS);
        intent.setPackage(getPackageName());
        intent.putExtra(ProxyActions.EXTRA_STATUS, line);
        putSnapshotExtras(intent);
        sendBroadcast(intent);
        updateNotification();
    }

    private void broadcastStoppedStatus() {
        String line = "All transports stopped";
        recordStatusLine(line);
        Log.i(TAG, line);
        Intent intent = new Intent(ProxyActions.ACTION_STATUS);
        intent.setPackage(getPackageName());
        intent.putExtra(ProxyActions.EXTRA_STATUS, line);
        putSnapshotExtras(intent);
        sendBroadcast(intent);
    }

    private void broadcastSnapshot() {
        Intent intent = new Intent(ProxyActions.ACTION_STATUS);
        intent.setPackage(getPackageName());
        putSnapshotExtras(intent);
        sendBroadcast(intent);
    }

    private void recordStatusLine(String line) {
        if (line.startsWith("CONNECT ") || line.matches("[A-Z]+ http://.*")) {
            lastRequest = line;
        }
        String lower = line.toLowerCase(Locale.US);
        if (lower.contains("failed")
                || lower.contains("rejected")
                || lower.contains("unavailable")
                || lower.contains("missing")
                || lower.contains("cannot")
                || lower.contains("no proxy")) {
            lastError = line;
        }
    }

    private void clearProxyStartupError(HttpProxyServer server) {
        if (server == null || !server.isRunning()) {
            return;
        }
        if (lastError.startsWith("Port ") || "No proxy port available".equals(lastError)) {
            lastError = "";
        }
    }

    private void putSnapshotExtras(Intent intent) {
        intent.putExtra(ProxyActions.EXTRA_MODE, modeLabel());
        intent.putExtra(ProxyActions.EXTRA_SYSTEM_HOTSPOT_ACTIVE, systemHotspotActive);
        intent.putExtra(ProxyActions.EXTRA_SYSTEM_HOTSPOT_GATEWAY,
                systemHotspotActive ? wifiProxyHost : "");
        intent.putExtra(ProxyActions.EXTRA_SYSTEM_HOTSPOT_GATEWAY_CHANGED, systemHotspotGatewayChanged);
        intent.putExtra(ProxyActions.EXTRA_DIRECT_STATUS, directStatusMessage());
        intent.putExtra(ProxyActions.EXTRA_WIREGUARD_OFF_HINT, wireGuardOffHint);
        intent.putExtra(ProxyActions.EXTRA_PROXY_STATUS, proxySummary());
        intent.putExtra(ProxyActions.EXTRA_PROXY_PORT, usbProxyPort());
        intent.putExtra(ProxyActions.EXTRA_USB_PROXY_STATUS, usbProxySummary());
        intent.putExtra(ProxyActions.EXTRA_WIFI_PROXY_STATUS, wifiProxySummary());
        intent.putExtra(ProxyActions.EXTRA_EGRESS, egressSummary());
        intent.putExtra(ProxyActions.EXTRA_GROUP_SSID, groupSsid);
        intent.putExtra(ProxyActions.EXTRA_GROUP_PASSPHRASE, groupPassphrase);
        intent.putExtra(ProxyActions.EXTRA_FIXED_HOTSPOT_ACTIVE, hotspotExperiment.isSelected());
        if (fixedHotspotIssue != 0) {
            intent.putExtra(ProxyActions.EXTRA_FIXED_HOTSPOT_ISSUE, getString(fixedHotspotIssue));
        }
        intent.putExtra(ProxyActions.EXTRA_GROUP_INTERFACE, groupInterface);
        intent.putExtra(ProxyActions.EXTRA_WIFI_GROUP_OWNED, wifiGroupOwned);
        intent.putExtra(ProxyActions.EXTRA_WIFI_DIRECT_LOCK_STATUS, wifiDirectLockStatus());
        intent.putExtra(ProxyActions.EXTRA_WIFI_GROUP_CLIENT_COUNT, wifiGroupClientCount);
        intent.putExtra(
                ProxyActions.EXTRA_WIFI_GROUP_CLIENT_ADDRESS,
                wifiGroupClientAddress);
        intent.putExtra(ProxyActions.EXTRA_WIFI_TRANSPORT, wifiTransportLabel());
        intent.putExtra(ProxyActions.EXTRA_WIFI_SECURITY, wifiSecurity);
        intent.putExtra(ProxyActions.EXTRA_WIFI_BAND, requestedWifiBand);
        intent.putExtra(ProxyActions.EXTRA_WIFI_FREQUENCY_MHZ, groupFrequencyMhz);
        intent.putExtra(ProxyActions.EXTRA_LINUX_TARGET, linuxTarget());
        intent.putExtra(ProxyActions.EXTRA_USB_TARGET, usbTarget());
        intent.putExtra(ProxyActions.EXTRA_WIFI_TARGET, wifiTarget());
        intent.putExtra(ProxyActions.EXTRA_LAST_REQUEST, latestRequest());
        intent.putExtra(ProxyActions.EXTRA_LAST_ERROR, lastError);
        intent.putExtra(ProxyActions.EXTRA_PRODUCT_USB_STATUS, productUsbStatus);
        intent.putExtra(ProxyActions.EXTRA_CLIENT_COUNT,
                clientCount(usbProxyServer) + clientCount(wifiProxyServer));
        intent.putExtra(ProxyActions.EXTRA_TRAFFIC_UP_BYTES,
                upstreamBytes(usbProxyServer) + upstreamBytes(wifiProxyServer));
        intent.putExtra(ProxyActions.EXTRA_TRAFFIC_DOWN_BYTES,
                downstreamBytes(usbProxyServer) + downstreamBytes(wifiProxyServer));
        putSessionSnapshotExtras(intent);
    }

    private void putSessionSnapshotExtras(Intent intent) {
        List<ProxySessionSnapshot> allSessions = allSessionSnapshots();
        List<ProxySessionSnapshot> sessions = selectSessionSnapshots(allSessions);
        ArrayList<String> transports = new ArrayList<>(sessions.size());
        ArrayList<String> clientAddresses = new ArrayList<>(sessions.size());
        ArrayList<String> methods = new ArrayList<>(sessions.size());
        ArrayList<String> destinations = new ArrayList<>(sessions.size());
        long[] startedAt = new long[sessions.size()];
        long[] endedAt = new long[sessions.size()];
        long[] upBytes = new long[sessions.size()];
        long[] downBytes = new long[sessions.size()];
        for (int index = 0; index < sessions.size(); index++) {
            ProxySessionSnapshot session = sessions.get(index);
            transports.add(session.transport);
            clientAddresses.add(session.clientAddress);
            methods.add(session.method);
            destinations.add(session.destination);
            startedAt[index] = session.startedAtMillis;
            endedAt[index] = session.endedAtMillis;
            upBytes[index] = session.upstreamBytes;
            downBytes[index] = session.downstreamBytes;
        }
        intent.putStringArrayListExtra(ProxyActions.EXTRA_SESSION_TRANSPORTS, transports);
        intent.putStringArrayListExtra(ProxyActions.EXTRA_SESSION_CLIENT_ADDRESSES, clientAddresses);
        intent.putStringArrayListExtra(ProxyActions.EXTRA_SESSION_METHODS, methods);
        intent.putStringArrayListExtra(ProxyActions.EXTRA_SESSION_DESTINATIONS, destinations);
        intent.putExtra(ProxyActions.EXTRA_SESSION_STARTED_AT, startedAt);
        intent.putExtra(ProxyActions.EXTRA_SESSION_ENDED_AT, endedAt);
        intent.putExtra(ProxyActions.EXTRA_SESSION_UP_BYTES, upBytes);
        intent.putExtra(ProxyActions.EXTRA_SESSION_DOWN_BYTES, downBytes);
        intent.putExtra(ProxyActions.EXTRA_SESSIONS_TRUNCATED,
                allSessions.size() > sessions.size());
    }

    private List<ProxySessionSnapshot> allSessionSnapshots() {
        List<ProxySessionSnapshot> sessions = new ArrayList<>();
        addSessionSnapshots(sessions, usbProxyServer);
        addSessionSnapshots(sessions, wifiProxyServer);
        return sessions;
    }

    private List<ProxySessionSnapshot> selectSessionSnapshots(
            List<ProxySessionSnapshot> allSessions) {
        List<ProxySessionSnapshot> active = new ArrayList<>();
        List<ProxySessionSnapshot> recent = new ArrayList<>();
        for (ProxySessionSnapshot session : allSessions) {
            (session.isActive() ? active : recent).add(session);
        }
        Comparator<ProxySessionSnapshot> activeOrder = (left, right) ->
                Long.compare(right.startedAtMillis, left.startedAtMillis);
        Comparator<ProxySessionSnapshot> recentOrder = (left, right) ->
                Long.compare(right.endedAtMillis, left.endedAtMillis);
        Collections.sort(active, activeOrder);
        Collections.sort(recent, recentOrder);

        List<ProxySessionSnapshot> result = new ArrayList<>();
        int activeLimit = Math.min(active.size(), MAX_BROADCAST_SESSIONS);
        result.addAll(active.subList(0, activeLimit));
        int remaining = MAX_BROADCAST_SESSIONS - result.size();
        int recentLimit = Math.min(recent.size(), Math.min(remaining, MAX_BROADCAST_RECENT_SESSIONS));
        result.addAll(recent.subList(0, recentLimit));
        return result;
    }

    private void addSessionSnapshots(List<ProxySessionSnapshot> sessions, HttpProxyServer server) {
        if (server == null) {
            return;
        }
        sessions.addAll(server.getSessionSnapshots());
    }

    private String proxySummary() {
        return "USB " + usbProxySummary() + "; " + wifiTransportLabel()
                + " " + wifiProxySummary();
    }

    private String usbProxySummary() {
        HttpProxyServer server = usbProxyServer;
        return server == null ? "not running" : server.listenSummary();
    }

    private String wifiProxySummary() {
        HttpProxyServer server = wifiProxyServer;
        return server == null ? "not running" : server.listenSummary();
    }

    private int usbProxyPort() {
        HttpProxyServer server = usbProxyServer;
        return server == null ? -1 : server.getPort();
    }

    private int wifiProxyPort() {
        HttpProxyServer server = wifiProxyServer;
        return server == null ? -1 : server.getPort();
    }

    private String modeLabel() {
        String primaryMode;
        if (currentMode == Mode.PRODUCT_USB) {
            primaryMode = ProxyActions.MODE_PRODUCT_USB;
        } else {
            primaryMode = ProxyActions.MODE_USB;
        }
        if (systemHotspotActive || directWatchdog.isWaiting()) {
            return usbProxyEnabled ? primaryMode + " + " + wifiTransportLabel() : wifiTransportLabel();
        }
        if (!wifiDirectEnabled && !localHotspotEnabled) {
            return primaryMode;
        }
        String wifiMode = wifiTransportLabel();
        if (!usbProxyEnabled) {
            return wifiMode;
        }
        if (currentMode == Mode.PRODUCT_USB) {
            return primaryMode + " + " + wifiMode;
        }
        return localHotspotEnabled
                ? ProxyActions.MODE_USB_LOCAL_HOTSPOT
                : ProxyActions.MODE_USB_WIFI_DIRECT;
    }

    private String wifiTransportLabel() {
        if (systemHotspotActive) return getString(R.string.system_hotspot_title);
        if (directWatchdog.isWaiting() && wifiDirectEnabled) return "Wi-Fi";
        if (localHotspotEnabled) {
            return ProxyActions.MODE_LOCAL_HOTSPOT;
        }
        if (wifiDirectEnabled) {
            return ProxyActions.MODE_WIFI_DIRECT;
        }
        return "Wi-Fi";
    }

    private String linuxTarget() {
        if (!systemHotspotActive && !directWatchdog.isWaiting()
                && (wifiDirectEnabled || localHotspotEnabled)) {
            return wifiTarget();
        }
        if (currentMode == Mode.PRODUCT_USB) {
            return "product-usb://proxy";
        }
        return usbTarget();
    }

    private String usbTarget() {
        int port = usbProxyPort();
        return port <= 0 ? "not ready" : "http://" + USB_HOST + ":" + port;
    }

    private String wifiTarget() {
        int port = wifiProxyPort();
        return port <= 0 || wifiProxyHost.isEmpty()
                ? "not ready"
                : "http://" + wifiProxyHost + ":" + port;
    }

    private String latestRequest() {
        if (!lastRequest.isEmpty()) {
            return lastRequest;
        }
        HttpProxyServer wifiServer = wifiProxyServer;
        String wifiRequest = wifiServer == null ? "" : wifiServer.getLastRequest();
        if (!wifiRequest.isEmpty()) {
            return wifiRequest;
        }
        HttpProxyServer usbServer = usbProxyServer;
        return usbServer == null ? "" : usbServer.getLastRequest();
    }

    private int clientCount(HttpProxyServer server) {
        return server == null ? 0 : server.getClientCount();
    }

    private long upstreamBytes(HttpProxyServer server) {
        return server == null ? 0L : server.getUpstreamBytes();
    }

    private long downstreamBytes(HttpProxyServer server) {
        return server == null ? 0L : server.getDownstreamBytes();
    }

    private Mode parseMode(String action) {
        if (ProxyActions.ACTION_START_WIFI_DIRECT.equals(action)) {
            return Mode.WIFI_DIRECT;
        }
        if (ProxyActions.ACTION_START_LOCAL_HOTSPOT.equals(action)) {
            return Mode.LOCAL_HOTSPOT;
        }
        if (ProxyActions.ACTION_START_PRODUCT_USB.equals(action)) {
            return Mode.PRODUCT_USB;
        }
        if (ProxyActions.ACTION_START_USB.equals(action) || ProxyActions.ACTION_START.equals(action)) {
            return Mode.USB;
        }
        return null;
    }

    private Mode loadSavedMode() {
        SharedPreferences preferences = getSharedPreferences(PREFS_NAME, MODE_PRIVATE);
        String value = preferences.getString(PREF_MODE, Mode.USB.name());
        try {
            return Mode.valueOf(value == null ? Mode.USB.name() : value);
        } catch (IllegalArgumentException ex) {
            return Mode.USB;
        }
    }

    private void saveMode(Mode mode) {
        getSharedPreferences(PREFS_NAME, MODE_PRIVATE)
                .edit()
                .putString(PREF_MODE, mode.name())
                .apply();
    }

    static boolean savedDirectEnabled(SharedPreferences prefs, String mode) {
        return Mode.WIFI_DIRECT.name().equals(mode)
                || prefs.getBoolean(PREF_WIFI_DIRECT_ENABLED, false);
    }

    static boolean savedUsbEnabled(SharedPreferences prefs, String mode) {
        return prefs.getBoolean(PREF_USB_PROXY_ENABLED,
                savedDirectEnabled(prefs, mode) || Mode.PRODUCT_USB.name().equals(mode));
    }

    private void setUsbProxyEnabled(boolean enabled) {
        SharedPreferences prefs = getSharedPreferences(PREFS_NAME, MODE_PRIVATE);
        if (usbProxyEnabled != enabled || !prefs.contains(PREF_USB_PROXY_ENABLED)) {
            usbProxyEnabled = enabled;
            prefs.edit().putBoolean(PREF_USB_PROXY_ENABLED, enabled).commit();
        }
    }

    @SuppressWarnings("deprecation")
    private WifiDirectLocks createWifiDirectLocks() {
        WifiManager manager = getApplicationContext().getSystemService(WifiManager.class);
        return new WifiDirectLocks(
                wifiLock(manager, WifiManager.WIFI_MODE_FULL_HIGH_PERF, "PdaLink:DirectHighPerf"),
                Build.VERSION.SDK_INT >= 29
                        ? wifiLock(manager, WifiManager.WIFI_MODE_FULL_LOW_LATENCY,
                                "PdaLink:DirectLowLatency")
                        : null);
    }

    private static WifiDirectLocks.Lock wifiLock(WifiManager manager, int mode, String tag) {
        if (manager == null) {
            return null;
        }
        return new WifiDirectLocks.Lock() {
            private WifiManager.WifiLock lock;

            @Override
            public void setHeld(boolean held) {
                try {
                    if (held && lock == null) {
                        lock = manager.createWifiLock(mode, tag);
                        lock.setReferenceCounted(false);
                    }
                    if (held && !isHeld()) {
                        lock.acquire();
                    } else if (!held && isHeld()) {
                        lock.release();
                    }
                } catch (RuntimeException error) {
                    Log.w(TAG, tag + " update failed: " + error.getClass().getSimpleName());
                }
            }

            @Override
            public boolean isHeld() {
                return lock != null && lock.isHeld();
            }
        };
    }

    private WifiDirectKeepAwake createDirectKeepAwake() {
        AlarmManager alarms = getSystemService(AlarmManager.class);
        return new WifiDirectKeepAwake(new WifiDirectKeepAwake.Scheduler() {
            private AlarmManager.OnAlarmListener alarm;
            private Runnable handlerCallback;

            @Override
            public void set(Runnable callback, long delayMillis) {
                alarm = callback::run;
                try {
                    alarms.setExact(AlarmManager.ELAPSED_REALTIME_WAKEUP,
                            SystemClock.elapsedRealtime() + delayMillis,
                            DIRECT_KEEP_AWAKE_TAG, alarm, mainHandler);
                } catch (RuntimeException exception) {
                    alarm = null;
                    handlerCallback = callback;
                    mainHandler.postDelayed(handlerCallback, delayMillis);
                }
            }

            @Override
            public void cancel() {
                if (alarm != null) {
                    alarms.cancel(alarm);
                    alarm = null;
                }
                if (handlerCallback != null) {
                    mainHandler.removeCallbacks(handlerCallback);
                    handlerCallback = null;
                }
            }
        }, new WifiDirectKeepAwake.Radio() {
            @Override
            public void checkAndListen() {
                checkAndStartDirectListen();
            }

            @Override
            public void stopListening() {
                stopDirectListen();
            }
        });
    }

    private boolean directKeepAwakeEnabled() {
        return Build.VERSION.SDK_INT >= 33
                && sharingPrefs.getBoolean(PREF_DIRECT_KEEP_AWAKE, false);
    }

    private boolean directKeepAwakeGroupReady() {
        return !systemHotspotActive && !directWatchdog.isWaiting()
                && wifiDirectEnabled && wifiGroupOwned && wifiP2pChannel != null
                && wifiP2pAvailable && !localHotspotEnabled
                && !wifiGroupOperationInProgress && !wifiNativePeerNegotiationAccepted
                && pendingWifiDirectPeer.isEmpty();
    }

    private void syncDirectKeepAwake() {
        directKeepAwake.update(directKeepAwakeEnabled(), directKeepAwakeGroupReady(),
                getSystemService(PowerManager.class).isInteractive(), wifiGroupClientCount,
                sharingPrefs.getInt(PREF_DIRECT_KEEP_AWAKE_SECONDS,
                        WifiDirectKeepAwake.DEFAULT_SECONDS));
    }

    private boolean canStartDirectListen() {
        return directKeepAwakeEnabled() && directKeepAwakeGroupReady()
                && wifiGroupClientCount == 0 && !getSystemService(PowerManager.class).isInteractive();
    }

    @TargetApi(33)
    private void checkAndStartDirectListen() {
        if (!canStartDirectListen() || directListenLock != null) {
            syncDirectKeepAwake();
            return;
        }
        WifiP2pManager.Channel channel = wifiP2pChannel;
        int generation = ++directListenGeneration;
        PowerManager power = getSystemService(PowerManager.class);
        directListenLock = power.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, DIRECT_KEEP_AWAKE_TAG);
        directListenLock.setReferenceCounted(false);
        directListenLock.acquire(4_000);
        mainHandler.postDelayed(directListenTimeout, 1_000);
        try {
            readDirectGroup(channel, group -> {
                if (generation != directListenGeneration || channel != wifiP2pChannel) {
                    return;
                }
                if (!canStartDirectListen() || group == null || !isOwnedWifiGroup(group)
                        || group.getClientList() == null || !group.getClientList().isEmpty()) {
                    stopDirectListen();
                    return;
                }
                startDirectListen(channel, generation);
            });
        } catch (RuntimeException exception) {
            stopDirectListen();
        }
    }

    @TargetApi(33)
    private void startDirectListen(WifiP2pManager.Channel channel, int generation) {
        mainHandler.removeCallbacks(directListenTimeout);
        mainHandler.postDelayed(directListenTimeout, WifiDirectKeepAwake.LISTEN_MILLIS);
        directListenTicks++;
        try {
            sendDirectAction(listener -> wifiP2pManager.startListening(channel, listener),
                    new WifiP2pManager.ActionListener() {
                @Override
                public void onSuccess() {
                    directListenAccepted++;
                }

                @Override
                public void onFailure(int reason) {
                    directListenRejected++;
                    if (generation == directListenGeneration) {
                        directListenChannel = null;
                        stopDirectListen();
                    }
                }
            });
            directListenChannel = channel;
        } catch (RuntimeException exception) {
            directListenRejected++;
            stopDirectListen();
        }
    }

    private void stopDirectListen() {
        directListenGeneration++;
        mainHandler.removeCallbacks(directListenTimeout);
        WifiP2pManager.Channel channel = directListenChannel;
        directListenChannel = null;
        if (!systemHotspotActive && !directWatchdog.isWaiting() && Build.VERSION.SDK_INT >= 33
                && channel != null && channel == wifiP2pChannel) {
            try {
                wifiP2pManager.stopListening(channel, new SimpleActionListener("Direct keep-awake stop"));
            } catch (RuntimeException exception) {
                Log.w(TAG, "Direct keep-awake listen stop unavailable");
            }
        }
        if (directListenLock != null) {
            if (directListenLock.isHeld()) {
                directListenLock.release();
            }
            directListenLock = null;
        }
    }

    private boolean screenOffJoinEnabled() {
        return sharingPrefs.getBoolean(PREF_SCREEN_OFF_JOIN, DEFAULT_SCREEN_OFF_JOIN);
    }

    private void syncWifiDirectLocks() {
        wifiDirectLocks.update(wifiDirectEnabled && wifiGroupOwned, screenOffJoinEnabled());
    }

    private String wifiDirectLockStatus() {
        return getString(R.string.detail_wifi_direct_locks,
                getString(screenOffJoinEnabled() ? R.string.wifi_lock_on : R.string.wifi_lock_off),
                getString(wifiDirectLocks.isHighPerfHeld() ? R.string.wifi_lock_held
                        : R.string.wifi_lock_not_held),
                getString(wifiDirectLocks.isLowLatencyHeld() ? R.string.wifi_lock_held
                        : R.string.wifi_lock_not_held));
    }

    private void setWifiGroupOwned(boolean owned) {
        if (wifiGroupOwned != owned) {
            wifiGroupOwned = owned;
            syncWifiDirectLocks();
            syncDirectKeepAwake();
        }
    }

    private void setWifiDirectEnabled(boolean enabled) {
        wifiDirectEnabled = enabled;
        syncWifiDirectLocks();
        syncDirectKeepAwake();
        if (!enabled) {
            resetWifiGroupRecovery();
        }
        if (enabled || !hotspotExperiment.preservesSavedDirect()) {
            saveWifiDirectEnabled(enabled);
        }
    }

    private void saveWifiDirectEnabled(boolean enabled) {
        getSharedPreferences(PREFS_NAME, MODE_PRIVATE)
                .edit()
                .putBoolean(PREF_WIFI_DIRECT_ENABLED, enabled)
                .commit();
    }

    private void setLocalHotspotEnabled(boolean enabled) {
        localHotspotEnabled = enabled;
        syncDirectKeepAwake();
        if (!enabled) {
            localHotspotStartAuthorized = false;
        }
    }

    private void createNotificationChannel() {
        if (Build.VERSION.SDK_INT < 26) {
            return;
        }
        NotificationChannel channel = new NotificationChannel(
                CHANNEL_ID,
                "PdaLink proxy",
                NotificationManager.IMPORTANCE_LOW);
        NotificationManager manager = getSystemService(NotificationManager.class);
        manager.createNotificationChannel(channel);
    }

    private void startForegroundCompat(String text) {
        long now = android.os.SystemClock.elapsedRealtime();
        long delay = notificationGate.delayMillis(text, now);
        if (delay < 0) return;
        if (delay > 0) {
            mainHandler.removeCallbacks(notificationUpdate);
            mainHandler.postDelayed(notificationUpdate, delay);
            return;
        }
        notificationGate.didPost(text, now);
        Intent intent = new Intent(this, MainActivity.class);
        PendingIntent pendingIntent = PendingIntent.getActivity(
                this,
                0,
                intent,
                Build.VERSION.SDK_INT >= 23 ? PendingIntent.FLAG_IMMUTABLE : 0);

        Notification.Builder builder = Build.VERSION.SDK_INT >= 26
                ? new Notification.Builder(this, CHANNEL_ID)
                : new Notification.Builder(this);
        String title = "PdaLink Prototype";
        builder.setContentTitle(title)
                .setContentText(text)
                .setSmallIcon(android.R.drawable.stat_sys_upload)
                .setContentIntent(pendingIntent)
                .setOngoing(true);
        if (wifiDirectEnabled) {
            builder.setStyle(new Notification.BigTextStyle().bigText(text));
            Intent clientlessIntent = new Intent(this, MainActivity.class)
                    .setAction(MainActivity.ACTION_SHOW_CLIENTLESS)
                    .addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP | Intent.FLAG_ACTIVITY_SINGLE_TOP);
            PendingIntent clientlessAction = PendingIntent.getActivity(
                    this, 1, clientlessIntent, PendingIntent.FLAG_IMMUTABLE);
            builder.addAction(new Notification.Action.Builder(
                    0, getString(R.string.clientless_title), clientlessAction).build());
        }
        Notification notification = builder.build();

        if (Build.VERSION.SDK_INT >= 29) {
            startForeground(
                    NOTIFICATION_ID,
                    notification,
                    ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE);
        } else {
            startForeground(NOTIFICATION_ID, notification);
        }
    }

    private class SimpleActionListener implements WifiP2pManager.ActionListener {
        private final String name;

        SimpleActionListener(String name) {
            this.name = name;
        }

        @Override
        public void onSuccess() {
            status(name + " accepted");
        }

        @Override
        public void onFailure(int reason) {
            status(name + " rejected: " + p2pReason(reason));
        }
    }

    private String p2pReason(int reason) {
        switch (reason) {
            case WifiP2pManager.ERROR:
                return "ERROR(0)";
            case WifiP2pManager.P2P_UNSUPPORTED:
                return "P2P_UNSUPPORTED(1)";
            case WifiP2pManager.BUSY:
                return "BUSY(2)";
            case WifiP2pManager.NO_SERVICE_REQUESTS:
                return "NO_SERVICE_REQUESTS(3)";
            default:
                return "UNKNOWN(" + reason + ")";
        }
    }
}
