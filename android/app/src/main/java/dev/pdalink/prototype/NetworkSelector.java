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
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.nio.channels.SocketChannel;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;

final class NetworkSelector implements Closeable {
    interface StatusSink {
        void status(String line);
    }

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
        DestinationPolicy.checkLiteral(host);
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
        return DestinationPolicy.shouldRetryOnDefaultNetwork(ex);
    }

    ProductUsbNio.Egress usbEgress() {
        Network preferred = cellularNetwork;
        return new ProductUsbNio.Egress() {
            @Override
            public boolean hasPreferredNetwork() {
                return preferred != null;
            }

            @Override
            public InetAddress[] resolve(String host, boolean fallback) throws IOException {
                return fallback ? InetAddress.getAllByName(host) : preferred.getAllByName(host);
            }

            @Override
            public void bind(SocketChannel channel, boolean fallback) throws IOException {
                if (!fallback) {
                    // Network binds the channel's actual socket before connect.
                    preferred.bindSocket(channel.socket());
                }
            }

            @Override
            public void connected(boolean fallback) {
                proxyUpstream = fallback ? defaultTransport() : "cellular";
            }
        };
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
        return connectAddresses(host, port, network.getAllByName(host),
                () -> network.getSocketFactory().createSocket());
    }

    private Socket openWithDefaultNetwork(String host, int port) throws IOException {
        return connectAddresses(host, port, InetAddress.getAllByName(host), Socket::new);
    }

    private interface SocketFactory {
        Socket create() throws IOException;
    }

    private Socket connectAddresses(String host, int port, InetAddress[] resolved, SocketFactory sockets)
            throws IOException {
        IOException last = null;
        for (InetAddress address : DestinationPolicy.publicAddresses(host, resolved)) {
            Socket socket = sockets.create();
            try {
                socket.connect(new InetSocketAddress(address, port), ConnectTarget.CONNECT_TIMEOUT_MS);
                return socket;
            } catch (IOException ex) {
                last = ex;
                try {
                    socket.close();
                } catch (IOException ignored) {
                }
            }
        }
        throw last;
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
