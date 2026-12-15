import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
JAVA = ROOT / "android/app/src/main/java/dev/pdalink/prototype"


class AndroidWifiGroupContractTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.service = (JAVA / "ProxyService.java").read_text(encoding="utf-8")
        cls.proxy = (JAVA / "HttpProxyServer.java").read_text(encoding="utf-8")
        cls.actions = (JAVA / "ProxyActions.java").read_text(encoding="utf-8")
        cls.activity = (JAVA / "MainActivity.java").read_text(encoding="utf-8")

    def test_unowned_group_is_rejected_without_removal(self):
        conflict = self.service[
            self.service.index("private void rejectUnownedWifiGroup()")
            :self.service.index("private String loadLegacyOwnedGroupSsid()")
        ]
        self.assertIn("closeWifiProxyServer()", conflict)
        self.assertIn("setWifiGroupOwned(false)", conflict)
        self.assertIn("left untouched", conflict)
        self.assertNotIn("removeGroup", conflict)

    def test_only_owned_group_is_removed(self):
        removal = self.service[
            self.service.index("private void removeWifiGroupBestEffort()")
            :self.service.index("private void stopWifiDirect()")
        ]
        self.assertIn("!wifiGroupOwned", removal)
        self.assertIn("wifiP2pManager.removeGroup", removal)

    def test_direct_listener_waits_for_ipv4_on_group_interface_and_retries(self):
        startup = self.service[
            self.service.index("private void ensureWifiDirectProxyServer()")
            :self.service.index("private void closeUsbProxyServer()")
        ]
        self.assertIn("NetworkInterface.getByName(groupInterface)", startup)
        self.assertIn("address instanceof Inet4Address", startup)
        missing = startup[startup.index("if (address.isEmpty())"):]
        self.assertLess(missing.index("scheduleWifiDirectBindRetry()"),
                        missing.index("ensureWifiProxyServer()"))
        self.assertIn("wifiDirectBindDelayMs * 2, WIFI_DIRECT_BIND_MAX_RETRY_MS", startup)
        self.assertIn("removeCallbacks(wifiDirectBindRetry)", self.service)

        listener = self.proxy[
            self.proxy.index("synchronized StartResult start()")
            :self.proxy.index("String listenSummary()")
        ]
        self.assertIn("OsConstants.EADDRNOTAVAIL", listener)
        self.assertLess(listener.index("listener.bind("), listener.index("running = true"))
        self.assertIn("port = listener.getLocalPort()", listener)
        self.assertIn("return running ? port : -1", listener)
        self.assertIn("result == HttpProxyServer.StartResult.ADDRESS_NOT_ASSIGNED", self.service)

    def test_service_start_removes_only_owned_leftover_before_listening(self):
        guard = self.service[
            self.service.index("private void handleExistingGroup(")
            :self.service.index("private void recreateWifiDirectGroup(")
        ]
        self.assertLess(guard.index("if (!isOwnedWifiGroup(group))"),
                        guard.index("if (startupWifiGroupCheckPending)"))
        self.assertIn('recreateWifiDirectGroup("Removing leftover PdaLink Wi-Fi Direct group")',
                      guard)
        self.assertIn("!wifiDirectEnabled || startupWifiGroupCheckPending", self.service)
        self.assertIn("inspectStartupGroupWhenIdle();", self.service)
        self.assertLess(guard.index("setWifiGroupOwned(true)"),
                        guard.index("if (startupWifiGroupCheckPending)"))
        removal = self.service[
            self.service.index("private void waitForWifiGroupRemoval(")
            :self.service.index("private void wifiGroupRemovalFailed(")
        ]
        self.assertLess(removal.index("if (group == null)"),
                        removal.index("reconnectRememberedNativePeerOrCreateGroup(false)"))

    def test_wireless_pac_advertises_the_bound_endpoint(self):
        endpoint = self.proxy[
            self.proxy.index("private String pacProxyEndpoint(")
            :self.proxy.index("private String validPacEndpoint(")
        ]
        self.assertIn('if ("127.0.0.1".equals(bindAddress))', endpoint)
        self.assertIn('return pacHost() + ":" + port', endpoint)

    def test_group_membership_is_distinct_from_proxy_connections(self):
        self.assertIn("group.getClientList()", self.service)
        self.assertIn("EXTRA_WIFI_GROUP_CLIENT_COUNT", self.actions)
        self.assertIn("EXTRA_WIFI_GROUP_OWNED", self.actions)
        self.assertIn("state.wifiClientSummary()", self.activity)
        self.assertIn("R.string.detail_wifi_clients", self.activity)
        self.assertIn("R.string.detail_proxy_connections", self.activity)

    def test_busy_recovery_does_not_remove_unknown_group(self):
        recovery = self.service[
            self.service.index("private void recoverBusyP2pGroup()")
            :self.service.index("private boolean canRecoverWifiGroup()")
        ]
        self.assertIn("scheduleWifiGroupRecovery()", recovery)
        self.assertNotIn("removeGroup(", recovery)

    def test_normal_start_uses_an_autonomous_group_even_with_a_remembered_peer(self):
        start = self.service[
            self.service.index("if (ProxyActions.ACTION_START_WIFI_DIRECT.equals(action)) {")
            :self.service.index(
                "if (ProxyActions.ACTION_INVITE_WIFI_DIRECT_PEER.equals(action)) {"
            )
        ]
        self.assertIn("wifiNativePeerReconnectEnabled = false", start)
        self.assertIn('pendingWifiDirectPeer = ""', start)
        self.assertIn("cancelWifiDirectClientDropRecovery()", start)
        self.assertIn("createGroup()", start)

        selection = self.service[
            self.service.index(
                "private void reconnectRememberedNativePeerOrCreateGroup"
            )
            :self.service.index("private void createGroupInternal")
        ]
        self.assertIn("if (!wifiNativePeerReconnectEnabled)", selection)
        self.assertLess(
            selection.index("createGroupInternal(retryAfterBusy)"),
            selection.index("loadRememberedNativePeerAddress()"),
        )

    def test_native_peer_reconnect_requires_an_explicit_invite_session(self):
        invite = self.service[
            self.service.index("private void inviteWifiDirectPeer")
            :self.service.index("private void removeOwnedGroupForNativePeerNegotiation")
        ]
        self.assertIn("wifiNativePeerReconnectEnabled = true", invite)

        stop = self.service[
            self.service.index("private void stopWifiDirect()")
            :self.service.index("private void prepareLocalHotspot()")
        ]
        self.assertIn("wifiNativePeerReconnectEnabled = false", stop)

    def test_last_client_drop_has_a_recheck_and_one_guarded_stall_recovery(self):
        self.assertIn(
            "WIFI_DIRECT_CLIENT_DROP_RECOVERY_DELAY_MS = 45000L",
            self.service,
        )

        acceptance = self.service[
            self.service.index("private void acceptOwnedWifiGroup")
            :self.service.index("private String groupClientAddress")
        ]
        self.assertLess(acceptance.index("WifiDirectClientRecovery.shouldSchedule("),
                        acceptance.index("scheduleWifiDirectClientDropRecovery();"))

        recovery = self.service[
            self.service.index("private void scheduleWifiDirectClientDropRecovery")
            :self.service.index("private void confirmWifiDirectStall")
        ]
        self.assertIn("WIFI_DIRECT_CLIENT_DROP_RECOVERY_DELAY_MS", recovery)
        self.assertIn("WIFI_DIRECT_STALL_DELAY_MS", recovery)
        self.assertIn("requestGroupInfo()", recovery)
        self.assertNotIn("recreateWifiDirectGroup", recovery)

        stall = self.service[
            self.service.index("private void confirmWifiDirectStall")
            :self.service.index("private void cancelWifiDirectClientDropRecovery")
        ]
        self.assertIn("WIFI_DIRECT_STALL_COOLDOWN_MS", stall)
        self.assertIn("!isCurrentP2pRequest(channel, requestGeneration)", stall)
        self.assertIn("!isOwnedWifiGroup(group)", stall)
        self.assertIn("!group.getClientList().isEmpty()", stall)
        self.assertLess(stall.index("wifiLastStallRecovery = android.os.SystemClock.elapsedRealtime()"),
                        stall.index("recreateWifiDirectGroup("))
        recreation = self.service[
            self.service.index("private void recreateWifiDirectGroup(")
            :self.service.index("private void waitForWifiGroupRemoval(")
        ]
        self.assertLess(recreation.index("cancelWifiDirectClientDropRecovery()"),
                        recreation.index("wifiP2pManager.removeGroup("))

    def test_missing_group_starts_bounded_retries_without_periodic_polling(self):
        recovery = self.service[
            self.service.index("private boolean canRecoverWifiGroup()")
            :self.service.index("private void requestGroupInfo()")
        ]
        self.assertIn("wifiDirectEnabled && !localHotspotEnabled && wifiP2pAvailable", recovery)
        self.assertIn("restoringSharing ? WIFI_DIRECT_GROUP_RECOVERY_DELAYS_MS.length", recovery)
        self.assertIn("NORMAL_WIFI_DIRECT_RECOVERY_ATTEMPTS", recovery)
        self.assertIn("wifiGroupRecoveryAttempt >= attempts", recovery)
        self.assertIn("wifiGroupRecoveryAttempt++", recovery)
        self.assertIn("removeCallbacks(wifiGroupRecovery)", recovery)
        self.assertNotIn("groupWatchdog", self.service)

        publication = self.service[
            self.service.index("private void publishGroupInfo")
            :self.service.index("private void clearLostWifiGroup()")
        ]
        missing = publication[publication.index("if (group == null)"):
                              publication.index("if (!isOwnedWifiGroup(group))")]
        self.assertIn("clearLostWifiGroup()", missing)
        self.assertIn("scheduleWifiGroupRecovery()", missing)


if __name__ == "__main__":
    unittest.main()
