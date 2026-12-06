package dev.pdalink.prototype;

oneway interface IFixedHotspotCallback {
    void started();
    void failed(int reason);
}
