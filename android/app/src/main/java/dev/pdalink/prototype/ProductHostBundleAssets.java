package dev.pdalink.prototype;

import android.content.res.AssetFileDescriptor;
import android.content.res.AssetManager;

import org.json.JSONException;

import java.io.IOException;
import java.io.InputStream;

final class ProductHostBundleAssets {
    private ProductHostBundleAssets() {}

    static ProductHostBundle load(AssetManager assets) {
        String root = ProductHostBundle.ASSET_ROOT;
        String binaryPath = root + ProductHostBundle.BINARY;
        try (InputStream manifest = assets.open(root + ProductHostBundle.MANIFEST);
                InputStream signature = assets.open(root + ProductHostBundle.SIGNATURE);
                AssetFileDescriptor binary = assets.openFd(binaryPath)) {
            return ProductHostBundle.read(manifest, signature, binary.getLength(), (offset, bytes) -> {
                // The binary is stored uncompressed so skip can seek within the APK asset.
                try (AssetFileDescriptor descriptor = assets.openFd(binaryPath);
                        InputStream input = descriptor.createInputStream()) {
                    ProductHostBundle.readRange(input, offset, bytes);
                }
            });
        } catch (IOException | JSONException ex) {
            // Development builds can omit the generated bundle.
            return null;
        }
    }
}
