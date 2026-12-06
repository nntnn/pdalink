package dev.pdalink.prototype;

/** Tracks the foreground-only opt-in and the Direct transport to resume afterward. */
final class LocalHotspotExperiment {
    private boolean selected;
    private boolean resumeDirect;

    boolean isSelected() {
        return selected;
    }

    void select(boolean directWasEnabled) {
        if (!selected) {
            selected = true;
            resumeDirect = directWasEnabled;
        }
    }

    boolean preservesSavedDirect() {
        return selected && resumeDirect;
    }

    String wireGuardEndpoint(String localAddress, boolean proxyReady) {
        return selected && proxyReady ? localAddress : "";
    }

    boolean end(boolean restore) {
        boolean shouldResume = restore && preservesSavedDirect();
        selected = false;
        resumeDirect = false;
        return shouldResume;
    }
}
