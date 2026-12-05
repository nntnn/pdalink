package dev.pdalink.prototype;

import android.content.Context;
import android.security.keystore.KeyGenParameterSpec;
import android.security.keystore.KeyProperties;
import android.util.AtomicFile;
import android.util.Base64;

import org.json.JSONArray;
import org.json.JSONObject;

import java.io.File;
import java.io.FileOutputStream;
import java.nio.charset.StandardCharsets;
import java.security.GeneralSecurityException;
import java.security.KeyStore;
import java.security.SecureRandom;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashSet;
import java.util.List;
import java.util.Set;
import java.util.UUID;

import javax.crypto.Cipher;
import javax.crypto.KeyGenerator;
import javax.crypto.SecretKey;
import javax.crypto.spec.GCMParameterSpec;

final class WireGuardStore {
    static final int MAX_PEERS = 16;
    private static final String KEY_ALIAS = "pdalink.wireguard.aes.v1";
    private static final String SERVER_ID = "server";
    private static final int KEY_BYTES = 32;
    private static final int IV_BYTES = 12;
    private static final SecureRandom RANDOM = new SecureRandom();

    static final class Peer {
        final String id;
        final String name;
        final int suffix;
        final long created;
        final byte[] publicKey;
        final String sealedKey;
        long handshake;
        long received;
        long sent;

        Peer(String id, String name, int suffix, long created, byte[] publicKey, String sealedKey) {
            this.id = id;
            this.name = name;
            this.suffix = suffix;
            this.created = created;
            this.publicKey = publicKey;
            this.sealedKey = sealedKey;
        }
    }

    final List<Peer> peers = new ArrayList<>();
    private final AtomicFile file;
    private final SecretKey encryptionKey;
    private final String serverSealedKey;

    WireGuardStore(Context context) throws Exception {
        File path = path(context);
        file = new AtomicFile(path);
        boolean existing = exists(context);
        KeyStore keyStore = KeyStore.getInstance("AndroidKeyStore");
        keyStore.load(null);
        if (!keyStore.containsAlias(KEY_ALIAS)) {
            if (existing) {
                throw new GeneralSecurityException("WireGuard key unavailable");
            }
            KeyGenerator generator = KeyGenerator.getInstance(
                    KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore");
            generator.init(new KeyGenParameterSpec.Builder(KEY_ALIAS,
                    KeyProperties.PURPOSE_ENCRYPT | KeyProperties.PURPOSE_DECRYPT)
                    .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                    .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                    .setKeySize(256)
                    .build());
            generator.generateKey();
        }
        encryptionKey = (SecretKey) keyStore.getKey(KEY_ALIAS, null);
        if (!existing) {
            byte[] key = newPrivateKey();
            try {
                serverSealedKey = seal(SERVER_ID, key);
                save();
            } finally {
                Arrays.fill(key, (byte) 0);
            }
            return;
        }

        JSONObject data = new JSONObject(new String(file.readFully(), StandardCharsets.UTF_8));
        serverSealedKey = data.getString("server");
        JSONArray list = data.getJSONArray("peers");
        if (list.length() > MAX_PEERS) {
            throw new GeneralSecurityException("Too many WireGuard peers");
        }
        Set<Integer> addresses = new HashSet<>();
        Set<String> ids = new HashSet<>();
        for (int index = 0; index < list.length(); index++) {
            JSONObject item = list.getJSONObject(index);
            byte[] publicKey = Base64.decode(item.getString("public"), Base64.DEFAULT);
            String id = item.getString("id");
            int suffix = item.getInt("address");
            if (publicKey.length != KEY_BYTES || suffix < 2 || suffix > 254
                    || !addresses.add(suffix) || !ids.add(id)) {
                throw new GeneralSecurityException("Invalid WireGuard peer");
            }
            Peer peer = new Peer(id, item.getString("name"), suffix, item.getLong("created"),
                    publicKey, item.getString("key"));
            peer.handshake = item.optLong("handshake");
            peer.received = item.optLong("received");
            peer.sent = item.optLong("sent");
            peers.add(peer);
        }
    }

    static boolean exists(Context context) {
        File file = path(context);
        return file.exists() || new File(file.getPath() + ".bak").exists();
    }

    private static File path(Context context) {
        return new File(context.getNoBackupFilesDir(), "wireguard.json");
    }

    byte[] serverPrivateKey() throws GeneralSecurityException {
        return unseal(SERVER_ID, serverSealedKey);
    }

    byte[] peerPrivateKey(Peer peer) throws GeneralSecurityException {
        return unseal(peer.id, peer.sealedKey);
    }

    Peer newPeer(String name, int suffix) throws GeneralSecurityException {
        String id = UUID.randomUUID().toString();
        byte[] secret = newPrivateKey();
        try {
            byte[] publicKey = WireGuardNative.publicKey(secret);
            if (publicKey == null || publicKey.length != KEY_BYTES) {
                throw new GeneralSecurityException("WireGuard key generation failed");
            }
            return new Peer(id, name, suffix, System.currentTimeMillis(), publicKey, seal(id, secret));
        } finally {
            Arrays.fill(secret, (byte) 0);
        }
    }

    void save() throws Exception {
        JSONArray list = new JSONArray();
        for (Peer peer : peers) {
            list.put(new JSONObject()
                    .put("id", peer.id)
                    .put("name", peer.name)
                    .put("address", peer.suffix)
                    .put("created", peer.created)
                    .put("handshake", peer.handshake)
                    .put("received", peer.received)
                    .put("sent", peer.sent)
                    .put("public", Base64.encodeToString(peer.publicKey, Base64.NO_WRAP))
                    .put("key", peer.sealedKey));
        }
        byte[] data = new JSONObject().put("server", serverSealedKey).put("peers", list)
                .toString().getBytes(StandardCharsets.UTF_8);
        FileOutputStream stream = file.startWrite();
        try {
            stream.write(data);
            stream.getFD().sync();
        } catch (Exception error) {
            file.failWrite(stream);
            throw error;
        }
        file.finishWrite(stream);
        if (!Arrays.equals(data, file.readFully())) {
            throw new java.io.IOException("WireGuard storage commit failed");
        }
    }

    private String seal(String id, byte[] key) throws GeneralSecurityException {
        Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
        cipher.init(Cipher.ENCRYPT_MODE, encryptionKey);
        cipher.updateAAD(id.getBytes(StandardCharsets.UTF_8));
        byte[] sealed = new byte[IV_BYTES + KEY_BYTES + 16];
        byte[] iv = cipher.getIV();
        if (iv.length != IV_BYTES) {
            throw new GeneralSecurityException("Invalid WireGuard encryption nonce");
        }
        byte[] encrypted = cipher.doFinal(key);
        System.arraycopy(iv, 0, sealed, 0, IV_BYTES);
        System.arraycopy(encrypted, 0, sealed, IV_BYTES, encrypted.length);
        return Base64.encodeToString(sealed, Base64.NO_WRAP);
    }

    private byte[] unseal(String id, String value) throws GeneralSecurityException {
        byte[] sealed = Base64.decode(value, Base64.DEFAULT);
        if (sealed.length != IV_BYTES + KEY_BYTES + 16) {
            throw new GeneralSecurityException("Invalid encrypted WireGuard key");
        }
        Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
        cipher.init(Cipher.DECRYPT_MODE, encryptionKey, new GCMParameterSpec(128, sealed, 0, IV_BYTES));
        cipher.updateAAD(id.getBytes(StandardCharsets.UTF_8));
        return cipher.doFinal(sealed, IV_BYTES, sealed.length - IV_BYTES);
    }

    private static byte[] newPrivateKey() {
        byte[] key = new byte[KEY_BYTES];
        RANDOM.nextBytes(key);
        key[0] &= (byte) 248;
        key[31] &= (byte) 127;
        key[31] |= (byte) 64;
        return key;
    }
}
