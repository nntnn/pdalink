"""Offline tests for registered Wi-Fi Direct watcher recovery."""
import io
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "linux"))
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tools"))
import pdalink_lite as client
import pdalink_watch as watcher


class WifiDirectWatchTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.registration_path = Path(directory.name) / "registration.json"
        self.watch_state = Path(directory.name) / "watch.json"
        environment = mock.patch.dict(os.environ, {
            "PDALINK_WIFI_DIRECT_REGISTRATION": str(self.registration_path),
        })
        environment.start()
        self.addCleanup(environment.stop)
        self.bundle = client.ConnectionBundle(
            "wifi-direct", "DIRECT-PD-PdaLink-ABC123", "wpa2-psk", "dummy-password",
            "http://192.168.49.1:8001", "192.168.49.1", 8001,
        )
        self.registration = client.WifiDirectRegistration(
            self.bundle, "98368aff-40dd-47a5-9b4c-f47907dc84e7", "wlp1s0", True,
        )

    def test_registered_watcher_attempts_uuid_then_backs_off_until_https_and_cancels(self):
        client.save_wifi_direct_registration(self.registration)
        clock = mock.Mock(return_value=0)
        output = io.StringIO()
        config = watcher.WatchConfig(adb="fake-adb", state_file=self.watch_state, transport="wifi-direct",
                                     no_system_service=True, enable_dbus=False)
        instance = watcher.PdaLinkWatcher(config, boot_clock=clock, stdout=output)
        with (
            mock.patch.object(instance, "list_devices") as adb,
            mock.patch.object(client, "wifi_direct_registered_link", return_value=False),
            mock.patch.object(client, "join_registered_wifi_direct",
                side_effect=client.WifiDirectError("Wi-Fi disabled")) as join,
            mock.patch.object(client, "expected_pdalink_pac_status", return_value=("active", "PAC")),
            mock.patch.object(client, "check_wifi_proxy_https",
                return_value=client.WifiHttpsCheck(200, 200, "0.2", True)) as https,
            mock.patch.object(client, "verify_registered_wifi_autoconnect") as autoconnect,
        ):
            self.assertEqual(instance.reconcile(), 1)
            self.assertEqual(instance.reconcile(), 1)
            self.assertEqual(join.call_count, 1)
            https.assert_not_called()
            self.assertEqual(join.call_args.args[0].uuid, self.registration.uuid)
            clock.return_value = 16
            join.side_effect = None
            self.assertEqual(instance.reconcile(), 0)
            self.assertEqual(instance.state.mode, "ready")
            https.assert_called_once_with(self.bundle.host, self.bundle.port)
            autoconnect.assert_called_once_with(self.registration)
            client.save_wifi_direct_registration(client.replace(self.registration, enabled=False))
            self.assertEqual(instance.reconcile(), 0)
            self.assertEqual(join.call_count, 2)
            self.assertNotEqual(instance.state.mode, "ready")
            adb.assert_not_called()
        self.assertIn("CONNECT=200 HTTPS=200", output.getvalue())

    def test_same_tick_rejoin_publishes_outage_and_refreshes_last_success(self):
        client.save_wifi_direct_registration(self.registration)
        config = watcher.WatchConfig(adb="fake-adb", state_file=self.watch_state,
                                     transport="wifi-direct", no_system_service=True)
        instance = watcher.PdaLinkWatcher(config, stdout=io.StringIO())
        instance.save_state("ready", health={"wifi_link": "ready", "internet": "ready"})
        previous_success = instance.state.last_success_at

        def join(_registration, cancelled):
            self.assertFalse(cancelled())
            pending = watcher.WatchState.load(self.watch_state)
            self.assertEqual(pending.mode, "recovering-wifi-direct")
            self.assertEqual(pending.health["wifi_link"], "down")
            self.assertEqual(pending.last_success_at, previous_success)

        with (
            mock.patch.object(client, "wifi_direct_registered_link", return_value=False),
            mock.patch.object(client, "join_registered_wifi_direct", side_effect=join),
            mock.patch.object(client, "expected_pdalink_pac_status", return_value=("active", "PAC")),
            mock.patch.object(client, "check_wifi_proxy_https",
                              return_value=client.WifiHttpsCheck(200, 200, "0.2", True)),
            mock.patch.object(client, "verify_registered_wifi_autoconnect"),
        ):
            self.assertEqual(instance.reconcile(), 0)
        recovered = watcher.WatchState.load(self.watch_state)
        self.assertEqual(recovered.mode, "ready")
        self.assertEqual(recovered.health["internet"], "ready")
        self.assertGreater(recovered.last_success_at, previous_success)

    def test_watcher_stop_action_marks_inflight_join_as_cancelled(self):
        client.save_wifi_direct_registration(self.registration)
        config = watcher.WatchConfig(adb="fake-adb", state_file=self.watch_state,
                                     transport="wifi-direct", no_system_service=True)
        instance = watcher.PdaLinkWatcher(config, stdout=io.StringIO())

        def cancel(_registration, cancelled):
            instance.enqueue_action("disconnect")
            self.assertTrue(cancelled())
            raise client.WifiDirectError("Wi-Fi Direct connection cancelled")

        with (
            mock.patch.object(client, "wifi_direct_registered_link", return_value=False),
            mock.patch.object(client, "join_registered_wifi_direct", side_effect=cancel) as join,
            mock.patch.object(client, "set_registered_wifi_autoconnect", return_value=True),
            mock.patch.object(client, "deactivate_registered_wifi")
        ):
            self.assertEqual(instance.reconcile(), 1)
            self.assertEqual(instance.reconcile(), 0)
            self.assertFalse(client.load_wifi_direct_registration().enabled)
            join.assert_called_once()

    def test_registered_watcher_recycles_stale_link_without_bouncing_upstream_failure(self):
        client.save_wifi_direct_registration(self.registration)
        config = watcher.WatchConfig(adb="fake-adb", state_file=self.watch_state,
                                     transport="wifi-direct", no_system_service=True)
        instance = watcher.PdaLinkWatcher(config, stdout=io.StringIO())
        with (
            mock.patch.object(client, "wifi_direct_registered_link", return_value=True),
            mock.patch.object(client, "expected_pdalink_pac_status",
                              return_value=("active", "PAC")) as pac,
            mock.patch.object(client, "check_wifi_proxy_https",
                              return_value=client.WifiHttpsCheck(502, 0, "0.2", False)),
            mock.patch.object(client, "deactivate_registered_wifi") as down,
        ):
            for _ in range(3):
                self.assertEqual(instance.reconcile(), 1)
            down.assert_not_called()
            pac.return_value = ("unreachable", "timed out")
            for _ in range(3):
                self.assertEqual(instance.reconcile(), 1)
            down.assert_called_once_with(self.registration)
