package dev.pdalink.prototype;

import android.annotation.TargetApi;
import android.net.DnsResolver;
import android.os.CancellationSignal;

import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicReference;

final class WireGuardNative {
    static {
        System.loadLibrary("pdalink_wireguard");
    }

    private WireGuardNative() {}

    static native byte[] publicKey(byte[] privateKey);
    static native long start(String bindIpv4, byte[] privateKey);
    static native boolean setPeer(long server, byte[] publicKey, int addressSuffix);
    // Implemented only by the opt-in WireGuard performance build.
    static native boolean addTestPeer(long server, byte[] publicKey, int addressSuffix, long ttlMs);
    static native boolean removeTestPeer(long server, int addressSuffix);

    static native void removePeer(long server, int addressSuffix);
    static native long[] transportStats(long server);
    // Epoch timestamp, RX bytes, TX bytes, packed IPv4 endpoint, monotonic handshake age (-1 if absent).
    static native long[] peerStats(long server, int addressSuffix);
    static native void stop(long server);

    // Invoked by a bounded pool of native DNS workers. Android uses the default network
    // and its Private DNS settings for a null network.
    @TargetApi(29)
    static byte[] resolveDns(byte[] request) {
        CancellationSignal cancellation = new CancellationSignal();
        AtomicReference<byte[]> response = new AtomicReference<>();
        CountDownLatch complete = new CountDownLatch(1);
        try {
            DnsResolver.getInstance().rawQuery(null, request, 0, Runnable::run, cancellation,
                    new DnsResolver.Callback<byte[]>() {
                        @Override
                        public void onAnswer(byte[] answer, int rcode) {
                            response.set(answer);
                            complete.countDown();
                        }

                        @Override
                        public void onError(DnsResolver.DnsException error) {
                            complete.countDown();
                        }
                    });
            if (complete.await(4, TimeUnit.SECONDS)) {
                return response.get();
            }
        } catch (InterruptedException interrupted) {
            Thread.currentThread().interrupt();
        } catch (RuntimeException ignored) {
            // The native responder returns SERVFAIL.
        }
        cancellation.cancel();
        return null;
    }
}
