package dev.pdalink.prototype;

import android.content.Context;
import android.net.ConnectivityManager;
import android.net.Network;
import android.net.NetworkCapabilities;
import android.net.NetworkRequest;
import android.net.LinkProperties;
import android.os.Build;

import java.io.Closeable;
import java.io.IOException;
import java.net.ConnectException;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.net.SocketTimeoutException;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;

final class NetworkSelector implements Closeable {
    interface StatusSink {
        void status(String line);
    }

    /**
     * Kept below the Linux/Windows TUN CONNECT timeout (10 s) so a phone-side
     * socket never outlives the client that is waiting for it.
     */
    private static final int CONNECT_TIMEOUT_MS = 8_000;

    private final ConnectivityManager connectivityManager;
    private final StatusSink statusSink;
    private ConnectivityManager.NetworkCallback callback;
    private ConnectivityManager.NetworkCallback defaultCallback;
    private ConnectivityManager.NetworkCallback dunCallback;
    private final Set<Network> visibleDun = ConcurrentHashMap.newKeySet();
    private volatile Network cellularNetwork;
    private volatile String proxyUpstream = "unused";

    NetworkSelector(Context context, StatusSink statusSink) {
        this.connectivityManager = (ConnectivityManager) context.getSystemService(Context.CONNECTIVITY_SERVICE);
        this.statusSink = statusSink;
    }

    void start(Runnable networkChanged) {
        if (Build.VERSION.SDK_INT >= 24) {
            defaultCallback = new ConnectivityManager.NetworkCallback() {
                @Override public void onLinkPropertiesChanged(Network network, LinkProperties links) {
                    networkChanged.run();
                }

                @Override public void onLost(Network network) {
                    networkChanged.run();
                }
            };
            try {
                connectivityManager.registerDefaultNetworkCallback(defaultCallback);
            } catch (RuntimeException ignored) {
                defaultCallback = null;
            }
        }
        dunCallback = new ConnectivityManager.NetworkCallback() {
            @Override public void onAvailable(Network network) {
                visibleDun.add(network);
            }

            @Override public void onLost(Network network) {
                visibleDun.remove(network);
            }
        };
        try {
            // A listen observes matching networks. It does not request a DUN connection.
            connectivityManager.registerNetworkCallback(new NetworkRequest.Builder()
                    .addTransportType(NetworkCapabilities.TRANSPORT_CELLULAR)
                    .removeCapability(NetworkCapabilities.NET_CAPABILITY_NOT_RESTRICTED)
                    .addCapability(NetworkCapabilities.NET_CAPABILITY_DUN)
                    .build(), dunCallback);
        } catch (RuntimeException ignored) {
            dunCallback = null;
        }

        NetworkRequest request = new NetworkRequest.Builder()
                .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
                .addTransportType(NetworkCapabilities.TRANSPORT_CELLULAR)
                .build();
        callback = new ConnectivityManager.NetworkCallback() {
            @Override
            public void onAvailable(Network network) {
                cellularNetwork = network;
                statusSink.status("Cellular network available for outbound proxy sockets");
            }

            @Override
            public void onLost(Network network) {
                if (network.equals(cellularNetwork)) {
                    cellularNetwork = null;
                    statusSink.status("Cellular network lost; falling back to default network");
                }
            }
        };
        try {
            connectivityManager.requestNetwork(request, callback);
            statusSink.status("Requested cellular network for proxy egress");
        } catch (RuntimeException ex) {
            statusSink.status("Cellular request failed; using default network: " + ex.getMessage());
        }
    }

    Socket openSocket(String host, int port) throws IOException {
        if (DestinationPolicy.isLocalOnlyLiteral(host)) {
            throw new DestinationPolicy.BlockedDestinationException(host);
        }
        Network network = cellularNetwork;
        try {
            Socket socket = openWithNetwork(network, host, port);
            proxyUpstream = "cellular";
            return socket;
        } catch (IOException ex) {
            if (network != null && !shouldRetryOnDefaultNetwork(ex)) {
                // The cellular path is up and the target itself refused or did
                // not answer. Retrying on another network would only double
                // the time a dead destination holds this proxy session.
                throw ex;
            }
            statusSink.status("Cellular egress failed; using default network: " + ex.getMessage());
        }
        if (cellularNetwork == null) {
            statusSink.status("No active cellular network; using default egress");
        }
        String fallback = defaultTransport();
        Socket socket = openWithDefaultNetwork(host, port);
        proxyUpstream = fallback;
        return socket;
    }

    static boolean shouldRetryOnDefaultNetwork(IOException ex) {
        return !(ex instanceof DestinationPolicy.BlockedDestinationException
                || ex instanceof SocketTimeoutException
                || ex instanceof ConnectException);
    }

    String getEgress() {
        return "unused".equals(proxyUpstream)
                ? (cellularNetwork == null ? "default fallback" : "cellular")
                : proxyUpstream;
    }

    String proxyUpstream() {
        return proxyUpstream;
    }

    String dunVisibility() {
        if (dunCallback == null) return "unavailable";
        return visibleDun.isEmpty() ? "not_observed" : "present";
    }

    String defaultTransport() {
        Network network = connectivityManager.getActiveNetwork();
        if (network == null) return "none";
        NetworkCapabilities caps = connectivityManager.getNetworkCapabilities(network);
        if (caps == null) return "none";
        if (caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN)) return "vpn";
        if (caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)) return "wifi";
        if (caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR)) return "cellular";
        if (caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)) return "ethernet";
        return "other";
    }

    private Socket openWithNetwork(Network network, String host, int port) throws IOException {
        if (network == null) {
            throw new IOException("No active cellular network");
        }
        InetAddress[] addresses = network.getAllByName(host);
        IOException last = null;
        boolean blocked = false;
        for (InetAddress address : addresses) {
            if (DestinationPolicy.isLocalOnly(address)) {
                blocked = true;
                continue;
            }
            Socket socket = network.getSocketFactory().createSocket();
            try {
                socket.connect(new InetSocketAddress(address, port), CONNECT_TIMEOUT_MS);
                return socket;
            } catch (IOException ex) {
                last = ex;
                try {
                    socket.close();
                } catch (IOException ignored) {
                }
            }
        }
        if (last == null && blocked) {
            throw new DestinationPolicy.BlockedDestinationException(host);
        }
        throw last == null ? new IOException("No resolved address for " + host) : last;
    }

    private Socket openWithDefaultNetwork(String host, int port) throws IOException {
        IOException last = null;
        InetAddress[] addresses = InetAddress.getAllByName(host);
        boolean blocked = false;
        for (InetAddress address : addresses) {
            if (DestinationPolicy.isLocalOnly(address)) {
                blocked = true;
                continue;
            }
            Socket socket = new Socket();
            try {
                socket.connect(new InetSocketAddress(address, port), CONNECT_TIMEOUT_MS);
                return socket;
            } catch (IOException ex) {
                last = ex;
                try {
                    socket.close();
                } catch (IOException ignored) {
                }
            }
        }
        if (last != null) {
            throw last;
        }
        if (blocked) {
            throw new DestinationPolicy.BlockedDestinationException(host);
        }
        throw new IOException("No resolved address for " + host);
    }

    @Override
    public void close() {
        unregister(callback);
        unregister(defaultCallback);
        unregister(dunCallback);
        callback = null;
        defaultCallback = null;
        dunCallback = null;
    }

    private void unregister(ConnectivityManager.NetworkCallback registered) {
        if (registered == null) return;
        try {
            connectivityManager.unregisterNetworkCallback(registered);
        } catch (RuntimeException ignored) {
        }
    }
}
