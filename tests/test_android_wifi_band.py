import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
JAVA = ROOT / "android/app/src/main/java/dev/pdalink/prototype"


class AndroidWifiBandContractTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.activity = (JAVA / "MainActivity.java").read_text(encoding="utf-8")
        cls.actions = (JAVA / "ProxyActions.java").read_text(encoding="utf-8")
        cls.band = (JAVA / "WifiDirectBand.java").read_text(encoding="utf-8")
        cls.service = (JAVA / "ProxyService.java").read_text(encoding="utf-8")
        cls.layout = (ROOT / "android/app/src/main/res/layout/activity_main.xml").read_text(encoding="utf-8")
        cls.strings = (ROOT / "android/app/src/main/res/values/strings.xml").read_text(encoding="utf-8")

    def test_activity_exposes_and_saves_all_band_choices(self):
        self.assertIn('android:id="@+id/wifi_band_automatic"', self.layout)
        self.assertIn('android:id="@+id/wifi_band_24"', self.layout)
        self.assertIn('android:id="@+id/wifi_band_5"', self.layout)
        self.assertIn("WifiDirectBand.save(this, selectedWifiBand)", self.activity)
        self.assertNotIn("intent.putExtra(ProxyActions.EXTRA_WIFI_BAND, selectedWifiBand)", self.activity)
        self.assertIn("WifiDirectBand.supportsSelection()", self.activity)
        self.assertNotIn("selectWifiBandInUi", self.activity)

    def test_legacy_automatic_default_and_trial_preference(self):
        self.assertIn("getString(PREF_WIFI_DIRECT_BAND, BAND_2_GHZ)", self.band)
        self.assertIn("!preferences.getBoolean(PREF_USER_SELECTED_BAND, false)", self.band)
        self.assertIn(".putBoolean(PREF_USER_SELECTED_BAND, true)", self.band)
        self.assertIn("WifiDirectBand.normalize(intent.getStringExtra(ProxyActions.EXTRA_WIFI_BAND))", self.service)
        self.assertIn(": WifiDirectBand.load(this)", self.service)
        self.assertNotIn("WifiDirectBand.save(", self.service)

    def test_service_builds_configured_group_without_silent_band_fallback(self):
        self.assertIn("new WifiP2pConfig.Builder()", self.service)
        self.assertIn(".setNetworkName(credentials[0])", self.service)
        self.assertIn(".setPassphrase(credentials[1])", self.service)
        self.assertIn(".setGroupOperatingBand(WifiDirectBand.toPlatformBand(requestedWifiBand))", self.service)
        self.assertIn(".enablePersistentMode(false)", self.service)
        failure_block = self.service[
            self.service.index("public void onFailure(int reason)")
            :self.service.index("private WifiP2pConfig buildWifiP2pConfig()")
        ]
        self.assertNotIn("WifiDirectBand.AUTO", failure_block)

    def test_service_preserves_owned_credentials_when_switching_bands(self):
        self.assertIn("isOwnedWifiGroup(group)", self.service)
        self.assertIn("rejectUnownedWifiGroup()", self.service)
        self.assertIn("loadOrCreateGroupCredentials()", self.service)
        self.assertIn("PREF_WIFI_DIRECT_SSID", self.service)
        self.assertIn("PREF_WIFI_DIRECT_PASSPHRASE", self.service)
        self.assertIn('^DIRECT-PD-PdaLink-', (JAVA / 'WifiDirectCredentials.java').read_text())
        self.assertIn('WifiDirectCredentials.valid(ssid, passphrase)', self.service)
        self.assertIn("WifiDirectBand.matchesFrequency(requestedWifiBand, frequencyMhz)", self.service)
        self.assertIn('recreateWifiDirectGroup("Switching Wi-Fi Direct from "', self.service)

    def test_shutdown_removes_owned_group_before_forgetting_ownership(self):
        shutdown = self.service[self.service.index("public void onDestroy()"):
                                self.service.index("public IBinder onBind")]
        self.assertLess(shutdown.index("removeWifiGroupBestEffort()"),
                        shutdown.index("setWifiGroupOwned(false)"))

    def test_requested_and_actual_band_are_reported(self):
        self.assertIn("EXTRA_WIFI_BAND", self.actions)
        self.assertIn("EXTRA_WIFI_FREQUENCY_MHZ", self.actions)
        self.assertIn("group.getFrequency()", self.service)
        self.assertIn('band = "requested " + WifiDirectBand.label(state.requestedBand)', self.activity)
        self.assertIn("WifiDirectBand.frequencyLabel(state.frequencyMhz)", self.activity)

    def test_pre_android_10_falls_back_to_automatic_only(self):
        self.assertIn("Build.VERSION.SDK_INT >= 29", self.band)
        self.assertIn("return supportsSelection() ? normalized : AUTO", self.band)
        self.assertIn("Android 9 or earlier supports Automatic selection only.", self.strings)


if __name__ == "__main__":
    unittest.main()
