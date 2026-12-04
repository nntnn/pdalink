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
        verify = mock.patch.object(client, "verify_registered_wifi_autoconnect")
        verify.start()
        self.addCleanup(verify.stop)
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
            clock.return_value = 2
            join.side_effect = None
            self.assertEqual(instance.reconcile(), 0)
            self.assertEqual(instance.state.mode, "ready")
            https.assert_called_once_with(self.bundle.host, self.bundle.port, cancelled=mock.ANY)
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

        def join(_registration, cancelled, **_kwargs):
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

        def cancel(_registration, cancelled, **_kwargs):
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
            for _ in range(2):
                self.assertEqual(instance.reconcile(), 1)
            down.assert_called_once_with(self.registration, wait_for_restore=False)


    def test_retry_backoff_caps_and_never_expires(self):
        retry = watcher.DirectRetry()
        now = 10.0
        self.assertTrue(retry.ready(now))
        for expected in (2, 5, 10, 15, 30, *([45] * 100)):
            retry.failed(now)
            self.assertEqual(retry.due_at, now + expected)
            self.assertFalse(retry.ready(now + expected - 0.001))
            now += expected
            self.assertTrue(retry.ready(now))

    def test_default_desktop_can_enable_and_disable_registered_wifi(self):
        client.save_wifi_direct_registration(client.replace(self.registration, enabled=False))
        config = watcher.WatchConfig(
            adb="fake-adb", state_file=self.watch_state, no_system_service=True,
            config_file=self.watch_state.with_name("config.json"),
        )
        instance = watcher.PdaLinkWatcher(config, stdout=io.StringIO())
        self.addCleanup(instance.release_direct_retry)
        instance.enqueue_action("enable-auto-connect")
        with (
            mock.patch.object(instance, "list_devices", return_value=([], watcher.CommandResult(0))),
            mock.patch.object(client, "wifi_direct_registered_link", return_value=True),
            mock.patch.object(client, "expected_pdalink_pac_status", return_value=("active", "PAC")),
            mock.patch.object(client, "check_wifi_proxy_https",
                              return_value=client.WifiHttpsCheck(200, 200, "0.2", True)),
            mock.patch.object(client, "deactivate_registered_wifi"),
            mock.patch.object(client, "set_registered_wifi_autoconnect", return_value=True),
        ):
            instance.reconcile()
            self.assertEqual(instance.reconcile(), 0)
            self.assertTrue(client.load_wifi_direct_registration().enabled)
            self.assertEqual(instance.state.health["transport"], "wifi-direct")
            instance.enqueue_action("disconnect")
            self.assertEqual(instance.reconcile(), 1)
            self.assertFalse(client.load_wifi_direct_registration().enabled)
            self.assertEqual(instance.state.mode, "auto-connect-off")

    def test_only_one_watcher_owns_scans_for_a_registration(self):
        client.save_wifi_direct_registration(self.registration)
        config = watcher.WatchConfig(adb="fake-adb", state_file=self.watch_state,
                                     transport="wifi-direct", no_system_service=True)
        first = watcher.PdaLinkWatcher(config, stdout=io.StringIO())
        second = watcher.PdaLinkWatcher(
            client.replace(config, state_file=self.watch_state.with_name("second.json")), stdout=io.StringIO())
        self.addCleanup(first.release_direct_retry)
        self.addCleanup(second.release_direct_retry)
        with (
            mock.patch.object(client, "wifi_direct_registered_link", return_value=False),
            mock.patch.object(client, "join_registered_wifi_direct",
                              side_effect=client.WifiDirectError("registered group not found")) as join,
        ):
            self.assertEqual(first.reconcile(), 1)
            self.assertEqual(second.reconcile(), 1)
            join.assert_called_once()
            first.release_direct_retry()
            self.assertEqual(second.reconcile(), 1)
            self.assertEqual(join.call_count, 2)

    def test_system_service_parks_before_scan_and_waits_for_verified_https(self):
        client.save_wifi_direct_registration(self.registration)
        config = watcher.WatchConfig(adb="fake-adb", state_file=self.watch_state, transport="wifi-direct")
        instance = watcher.PdaLinkWatcher(config, stdout=io.StringIO())
        self.addCleanup(instance.release_direct_retry)
        instance.active_proxy_url = self.bundle.proxy_url
        instance.state.service_owned = True
        events = []

        def park():
            instance.state.service_owned = False
            events.append("park")

        def https(*args, **kwargs):
            events.append("https")
            return client.WifiHttpsCheck(200, 200, "0.2", True)

        with (
            mock.patch.object(client, "wifi_direct_registered_link", return_value=False),
            mock.patch.object(client, "join_registered_wifi_direct", side_effect=lambda *args, **kwargs: events.append("scan")),
            mock.patch.object(client, "expected_pdalink_pac_status", return_value=("active", "PAC")),
            mock.patch.object(client, "check_wifi_proxy_https", side_effect=https),
            mock.patch.object(instance, "stop_service", side_effect=park),
            mock.patch.object(instance, "start_service", side_effect=lambda **kwargs: events.append("resume") or (True, "")),
        ):
            self.assertEqual(instance.reconcile(), 0)
        self.assertEqual(events, ["park", "scan", "https", "resume"])

    def test_managed_loss_does_not_wait_for_home_before_publishing_dbus_disable(self):
        managed = client.replace(self.registration, native=False,
                                 previous_uuid="04bb8ecc-3c09-4fd7-a030-dc890db2011b")
        client.save_wifi_direct_registration(managed)
        config = watcher.WatchConfig(adb="fake-adb", state_file=self.watch_state,
                                     transport="wifi-direct", no_system_service=True)
        instance = watcher.PdaLinkWatcher(config, stdout=io.StringIO())
        self.addCleanup(instance.release_direct_retry)
        with (
            mock.patch.object(client, "wifi_direct_registered_link", return_value=True),
            mock.patch.object(client, "expected_pdalink_pac_status", return_value=("unreachable", "timeout")),
            mock.patch.object(client, "deactivate_registered_wifi", return_value=True) as deactivate,
        ):
            self.assertEqual(instance.reconcile(), 1)
            instance.enqueue_action("disconnect")
            self.assertEqual(instance.reconcile(), 0)
            self.assertEqual(instance.state.mode, "auto-connect-off")
            self.assertFalse(client.load_wifi_direct_registration().enabled)
        self.assertEqual(deactivate.call_args_list, [
            mock.call(managed, wait_for_restore=False), mock.call(managed, strict=True, wait_for_restore=False),
        ])

    def test_managed_waits_for_home_until_activation_ends_or_deadline(self):
        for activating_at_retry in (False, True):
            with self.subTest(activating_at_retry=activating_at_retry):
                managed = client.replace(self.registration, native=False,
                                         previous_uuid="04bb8ecc-3c09-4fd7-a030-dc890db2011b")
                client.save_wifi_direct_registration(managed)
                config = watcher.WatchConfig(adb="fake-adb", state_file=self.watch_state,
                                             transport="wifi-direct", no_system_service=True)
                clock = mock.Mock(return_value=0.0)
                instance = watcher.PdaLinkWatcher(config, boot_clock=clock, stdout=io.StringIO())
                try:
                    with (
                        mock.patch.object(client, "wifi_direct_registered_link", return_value=False),
                        mock.patch.object(client, "deactivate_registered_wifi", side_effect=[True, False, False]),
                        mock.patch.object(client, "wifi_device_activating", return_value=True) as activating,
                        mock.patch.object(client, "join_registered_wifi_direct") as join,
                        mock.patch.object(client, "expected_pdalink_pac_status", return_value=("active", "PAC")),
                        mock.patch.object(client, "check_wifi_proxy_https",
                                          return_value=client.WifiHttpsCheck(200, 200, "0.2", True)),
                    ):
                        self.assertEqual(instance.reconcile(), 1)
                        join.assert_not_called()
                        clock.return_value = 2.0
                        activating.return_value = activating_at_retry
                        if activating_at_retry:
                            self.assertEqual(instance.reconcile(), 1)
                            join.assert_not_called()
                            clock.return_value = 15.0
                        self.assertEqual(instance.reconcile(), 0)
                        join.assert_called_once_with(managed, mock.ANY, wait_for_restore=False)
                finally:
                    instance.release_direct_retry()

    def test_standalone_wifi_direct_system_mode_opt_in(self):
        parser = watcher.build_parser()
        proxy = parser.parse_args(["run", "--transport", "wifi-direct"])
        system = parser.parse_args(["run", "--transport", "wifi-direct", "--system-service"])
        self.assertTrue(watcher.config_from_args(proxy).no_system_service)
        self.assertFalse(watcher.config_from_args(system).no_system_service)
