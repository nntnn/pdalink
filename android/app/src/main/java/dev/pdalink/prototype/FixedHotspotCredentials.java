package dev.pdalink.prototype;

import android.content.Context;
import android.content.SharedPreferences;
import android.security.keystore.KeyGenParameterSpec;
import android.security.keystore.KeyProperties;
import android.util.Base64;

import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.security.GeneralSecurityException;
import java.security.KeyStore;
import java.security.SecureRandom;
import java.util.Arrays;

import javax.crypto.Cipher;
import javax.crypto.KeyGenerator;
import javax.crypto.SecretKey;
import javax.crypto.spec.GCMParameterSpec;

final class FixedHotspotCredentials {
    private static final String ALIAS = "pdalink.fixed-hotspot.aes.v1";
    private static final String RECORD = "credentials";
    private static final int IV_BYTES = 12;

    private FixedHotspotCredentials() {}

    static synchronized FixedHotspotConfig loadOrCreate(Context context)
            throws GeneralSecurityException, IOException {
        SharedPreferences store = context.getSharedPreferences(
                "pdalink_fixed_hotspot", Context.MODE_PRIVATE);
        String sealed = store.getString(RECORD, null);
        KeyStore keys = KeyStore.getInstance("AndroidKeyStore");
        keys.load(null);
        if (!keys.containsAlias(ALIAS)) {
            if (sealed != null) throw new GeneralSecurityException("Hotspot key unavailable");
            KeyGenerator generator = KeyGenerator.getInstance("AES", "AndroidKeyStore");
            generator.init(new KeyGenParameterSpec.Builder(ALIAS,
                    KeyProperties.PURPOSE_ENCRYPT | KeyProperties.PURPOSE_DECRYPT)
                    .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                    .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                    .setKeySize(256)
                    .build());
            generator.generateKey();
        }
        SecretKey key = (SecretKey) keys.getKey(ALIAS, null);
        Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
        if (sealed != null) {
            byte[] bytes = Base64.decode(sealed, Base64.NO_WRAP);
            if (bytes.length <= IV_BYTES) throw new GeneralSecurityException("Invalid hotspot envelope");
            cipher.init(Cipher.DECRYPT_MODE, key, new GCMParameterSpec(128, bytes, 0, IV_BYTES));
            byte[] plain = cipher.doFinal(bytes, IV_BYTES, bytes.length - IV_BYTES);
            try {
                String[] parts = new String(plain, StandardCharsets.US_ASCII).split("\n", -1);
                if (parts.length != 2) throw new GeneralSecurityException("Invalid hotspot record");
                return new FixedHotspotConfig(parts[0], parts[1]);
            } finally {
                Arrays.fill(plain, (byte) 0);
            }
        }

        FixedHotspotConfig result = FixedHotspotConfig.generate(new SecureRandom());
        byte[] plain = (result.ssid + "\n" + result.passphrase).getBytes(StandardCharsets.US_ASCII);
        try {
            cipher.init(Cipher.ENCRYPT_MODE, key);
            byte[] iv = cipher.getIV();
            if (iv.length != IV_BYTES) throw new GeneralSecurityException("Invalid hotspot IV");
            byte[] encrypted = cipher.doFinal(plain);
            byte[] envelope = Arrays.copyOf(iv, IV_BYTES + encrypted.length);
            System.arraycopy(encrypted, 0, envelope, IV_BYTES, encrypted.length);
            if (!store.edit().putString(RECORD, Base64.encodeToString(envelope, Base64.NO_WRAP)).commit()) {
                throw new IOException("Cannot save hotspot credentials");
            }
            return result;
        } finally {
            Arrays.fill(plain, (byte) 0);
        }
    }
}
