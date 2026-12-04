"""Offline Wi-Fi Direct registration and reconnect contracts."""
import argparse
from contextlib import redirect_stdout
import io
import os
from pathlib import Path
import stat
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "linux"))
import pdalink_lite as client


class FixedGroupReconnectTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.registration_path = Path(directory.name) / "registration.json"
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

    def test_concurrency_per_combination_obeys_channel_and_shared_role_limits(self):
        iw = """
        valid interface combinations:
          * #{ managed, P2P-client } <= 1, #{ P2P-device } <= 1,
            total <= 3, #channels <= 2
          * #{ managed } <= 1, #{ P2P-client } <= 1, #{ P2P-device } <= 1,
            total <= 2, #channels <= 2
          * #{ managed } <= 1, #{ AP, P2P-client, P2P-GO } <= 1, #{ P2P-device } <= 1,
            total <= 3, #channels <= 1
        Supported commands:
          * #{ managed } <= 1, #{ P2P-client } <= 1, total <= 2, #channels <= 2
        """
        self.assertEqual(client.parse_iw_concurrency(iw), 1)
        self.assertEqual(client.parse_iw_concurrency(iw.split("          *")[0] +
                         "          * #{ managed, P2P-client } <= 1, total <= 2, #channels <= 1"), 0)
        self.assertIsNone(client.parse_iw_concurrency("failed to query PHY"))

    def test_registered_profiles_are_local_only_and_only_native_autoconnects(self):
        for native in (False, True):
            profile = client.replace(self.registration, native=native)
            with self.subTest(native=native), mock.patch.object(client, "authorized_wifi_command",
                    return_value=client.CommandResult(0)) as run:
                client.add_registered_wifi_direct_profile(profile, "7a:46:d4:b5:8b:39")
                command = run.call_args.args[0]
                self.assertNotIn(self.bundle.password, " ".join(command))
                self.assertEqual(command[command.index("type") + 1], "wifi-p2p" if native else "wifi")
                for key, value in {
                    "connection.autoconnect": "no", "ipv4.never-default": "yes",
                    "ipv4.ignore-auto-dns": "yes", "ipv6.method": "disabled",
                    "ipv6.never-default": "yes", "ipv6.ignore-auto-dns": "yes",
                }.items():
                    self.assertEqual(command[command.index(key) + 1], value)
                run.reset_mock()
                self.assertTrue(client.set_registered_wifi_autoconnect(profile, True))
                if native:
                    self.assertIn("yes", run.call_args.args[0])
                else:
                    run.assert_not_called()

    def test_native_migration_disables_only_same_legacy_managed_profile(self):
        nmcli = "one:pdalink-wifi-direct:802-11-wireless\ntwo:pdalink-wifi-direct:802-11-wireless\nthree:home:802-11-wireless"
        responses = [
            client.CommandResult(0, nmcli),
            client.CommandResult(0, self.bundle.ssid + "\nyes\nyes\nyes\n"),
            client.CommandResult(0, "DIRECT-other\nyes\nyes\nyes\n"),
        ]
        with (
            mock.patch.dict(os.environ, clear=True),
            mock.patch.object(client, "run_command", side_effect=responses),
            mock.patch.object(client, "authorized_wifi_command", return_value=client.CommandResult(0)) as update,
        ):
            client.disable_legacy_managed_wifi_autoconnect(self.bundle.ssid)
        update.assert_called_once_with([
            "nmcli", "connection", "modify", "uuid", "one", "connection.autoconnect", "no",
        ])

    def test_registration_is_private_and_stop_persists_across_watcher_restart(self):
        client.save_wifi_direct_registration(self.registration)
        self.assertEqual(stat.S_IMODE(self.registration_path.stat().st_mode), 0o600)
        self.assertEqual(client.load_wifi_direct_registration(), self.registration)
        with (
            mock.patch.object(client, "deactivate_registered_wifi") as down,
            mock.patch.object(client, "set_registered_wifi_autoconnect", return_value=True) as auto
        ):
            self.assertTrue(client.disable_registered_wifi_direct())
        self.assertFalse(client.load_wifi_direct_registration().enabled)
        auto.assert_called_once_with(self.registration, False)
        down.assert_called_once_with(self.registration, strict=True, wait_for_restore=True)

    def test_disconnect_retries_as_root_if_registered_uuid_stays_active(self):
        profile_uuid = self.registration.uuid
        show = ["nmcli", "-t", "-f", "UUID", "connection", "show", "--active"]
        down = ["nmcli", "--wait", "5", "connection", "down", "uuid", profile_uuid]
        other_wifi = "8d27fe28-5d2c-41c6-98d6-65ceba342d06\n"
        active = client.CommandResult(0, profile_uuid + "\n" + other_wifi)
        inactive = client.CommandResult(0, other_wifi)
        for final_state in (inactive, active):
            with (
                self.subTest(final_state=final_state),
                mock.patch.object(client.os, "geteuid", return_value=1000),
                mock.patch.object(client, "run_command", side_effect=[
                    active, client.CommandResult(0), active, client.CommandResult(0), final_state,
                ]) as run,
            ):
                if final_state == inactive:
                    client.deactivate_registered_wifi(self.registration, strict=True)
                else:
                    with self.assertRaisesRegex(client.WifiDirectError, "Could not disconnect"):
                        client.deactivate_registered_wifi(self.registration, strict=True)
            self.assertEqual([call.args[0] for call in run.call_args_list],
                             [show, down, show, ["sudo", "-n", *down], show])

        with mock.patch.object(client, "run_command", return_value=inactive) as run:
            client.deactivate_registered_wifi(self.registration, strict=True)
        run.assert_called_once_with(show, 3.0)

    def test_managed_disconnect_can_queue_home_without_waiting_for_dhcp(self):
        home = "04bb8ecc-3c09-4fd7-a030-dc890db2011b"
        registration = client.replace(self.registration, native=False, previous_uuid=home)
        for wait, timeout in (("0", 5.0), ("15", 17.0)):
            with (
                self.subTest(wait=wait),
                mock.patch.object(client, "run_command", return_value=client.CommandResult(0)),
                mock.patch.object(client, "wifi_device_active_uuid", return_value=""),
                mock.patch.object(client, "wifi_device_activating", return_value=False),
                mock.patch.object(client, "authorized_wifi_command", return_value=client.CommandResult(0)) as command,
            ):
                self.assertTrue(client.deactivate_registered_wifi(registration, strict=True, wait_for_restore=wait != "0"))
                command.assert_called_once_with(
                    ["nmcli", "--wait", wait, "connection", "up", "uuid", home, "ifname", registration.iface],
                    timeout,
                )

    def test_missing_home_does_not_block_managed_watcher(self):
        registration = client.replace(self.registration, native=False,
                                      previous_uuid="04bb8ecc-3c09-4fd7-a030-dc890db2011b")
        with (
            mock.patch.object(client, "run_command", return_value=client.CommandResult(0)),
            mock.patch.object(client, "wifi_device_active_uuid", return_value=""),
            mock.patch.object(client, "wifi_device_activating", return_value=False),
            mock.patch.object(client, "authorized_wifi_command", return_value=client.CommandResult(1)),
        ):
            self.assertFalse(client.deactivate_registered_wifi(registration, strict=True, wait_for_restore=False))
            with self.assertRaisesRegex(client.WifiDirectError, "Could not restore"):
                client.deactivate_registered_wifi(registration, strict=True)

    def test_peer_is_matched_by_group_ssid_and_device_address(self):
        outputs = {
            ("p2p_peers", "discovered"): "11:22:33:44:55:66\n7a:46:d4:b5:8b:39\n",
            ("p2p_peer", "11:22:33:44:55:66"): "oper_ssid=DIRECT-OTHER\noper_freq=5180",
            ("p2p_peer", "7a:46:d4:b5:8b:39"): (
                "oper_ssid=DIRECT-PD-PdaLink-ABC123\noper_freq=2462\ninterface_addr=7a:46:d4:b5:0b:39"),
        }
        calls = []

        def control(_, *args, **_kwargs):
            calls.append(args)
            if len(calls) == 1:
                return client.CommandResult(255)
            return client.CommandResult(0, outputs.get(args, "OK"))

        with mock.patch.object(client, "wifi_direct_control", side_effect=control):
            self.assertEqual(client.discover_wifi_direct_peer("wlp1s0", self.bundle.ssid),
                             ("7a:46:d4:b5:8b:39", 2462))
        self.assertEqual(calls[1][0], "p2p_find")
        self.assertEqual(calls[-1], ("p2p_stop_find",))

    def test_peer_without_operating_frequency_uses_exact_group_bss(self):
        peer = "7a:46:d4:b5:8b:39"
        outputs = {
            ("p2p_peers", "discovered"): peer,
            ("p2p_peer", peer): (
                "oper_ssid=DIRECT-PD-PdaLink-ABC123\noper_freq=0\ninterface_addr=7a:46:d4:b5:0b:39"),
            ("scan_results",): (
                "00:00:00:00:00:01\t5180\t-50\t[WPA2-PSK][P2P]\tDIRECT-PD-PdaLink-ABC123\n"
                "7a:46:d4:b5:0b:39\t2462\t-55\t[WPA2-PSK][P2P]\tDIRECT-PD-PdaLink-ABC123"),
        }
        with mock.patch.object(client, "wifi_direct_control",
                               side_effect=lambda _, *args, **_kwargs: client.CommandResult(0, outputs[args])):
            self.assertEqual(client.discover_wifi_direct_peer("wlp1s0", self.bundle.ssid), (peer, 2462))

    def test_native_discovery_rejects_same_ssid_at_unregistered_address(self):
        other_peer = "11:22:33:44:55:66"
        pinned_peer = "7a:46:d4:b5:8b:39"

        def control(_iface, operation, *args, **_kwargs):
            if operation == "p2p_peers":
                return client.CommandResult(0, other_peer + "\n" + pinned_peer)
            if operation == "p2p_peer":
                self.assertEqual(args, (pinned_peer,))
                return client.CommandResult(0, f"oper_ssid={self.bundle.ssid}\noper_freq=2462")
            self.fail(f"Unexpected P2P command: {operation}")

        with mock.patch.object(client, "wifi_direct_control", side_effect=control):
            self.assertEqual(client.discover_wifi_direct_peer("wlp1s0", self.bundle.ssid,
                                                              go_address=pinned_peer), (pinned_peer, 2462))

    def test_managed_scan_matches_exact_ssid_and_ignores_stale_ap(self):
        path = "/org/freedesktop/NetworkManager/AccessPoint/"
        rows = [
            (r"00\:11\:22\:33\:44\:55", "DIRECT-other", path + "1"),
            (r"10\:22\:33\:44\:55\:66", self.bundle.ssid, path + "2"),
            (r"10\:22\:33\:44\:55\:77", self.bundle.ssid, path + "3"),
        ]
        result = "\n".join(":".join(row) for row in rows)
        registration = client.replace(self.registration, native=False)
        with (
            mock.patch.object(client.time, "clock_gettime", return_value=400),
            mock.patch.object(client.shutil, "which", return_value="/usr/bin/busctl"),
            mock.patch.object(client, "run_wifi_command", side_effect=[
                client.CommandResult(0, result), client.CommandResult(0, "i 330\n"),
                client.CommandResult(0, "i 401\n")
            ]) as commands,
        ):
            self.assertEqual(client.find_managed_wifi_direct(registration), "10:22:33:44:55:77")
        self.assertIn("--rescan", commands.call_args_list[0].args[0])
        self.assertIn(path + "2", commands.call_args_list[1].args[0])
        self.assertIn(path + "3", commands.call_args_list[2].args[0])

    def test_managed_scan_absent_never_switches_home_profile(self):
        registration = client.replace(self.registration, native=False)
        with (
            mock.patch.object(client, "wifi_direct_registered_link", return_value=False),
            mock.patch.object(client, "find_managed_wifi_direct",
                              side_effect=client.WifiDirectError("registered group was not found")),
            mock.patch.object(client, "deactivate_registered_wifi"),
            mock.patch.object(client, "activate_connection_with_secret") as activate,
        ):
            with self.assertRaisesRegex(client.WifiDirectError, "registered group was not found"):
                client.join_registered_wifi_direct(registration)
        activate.assert_not_called()

    def test_cancelled_wifi_command_never_spawns(self):
        with mock.patch.object(client.subprocess, "Popen") as spawn:
            with self.assertRaises(client.WifiDirectCancelled):
                client.run_wifi_command(["nmcli", "device"], 30.0, lambda: True)
        spawn.assert_not_called()

    def test_active_managed_home_profile_is_saved_for_restore(self):
        registration = client.replace(self.registration, native=False)
        client.save_wifi_direct_registration(registration)
        home_uuid = "04bb8ecc-3c09-4fd7-a030-dc890db2011b"
        with mock.patch.object(client, "wifi_device_active_uuid", return_value=home_uuid):
            updated = client.remember_registered_wifi_home(registration)
        self.assertEqual(updated.previous_uuid, home_uuid)
        self.assertEqual(client.load_wifi_direct_registration(), updated)
        self.assertEqual(client.current_wifi_direct_registration(registration), updated)

    def test_native_join_configures_nm_before_group_add_psk_never_in_argv(self):
        events = []
        group = "/fi/w1/wpa_supplicant1/Interfaces/1/PersistentGroups/0"
        peer = "7a:46:d4:b5:8b:39"

        def nm(command, *args, **kwargs):
            self.assertNotIn(self.bundle.password, " ".join(command))
            if "up" in command:
                self.assertIn(self.registration.uuid, command)
                self.assertIn("p2p-dev-wlp1s0", command)
                events.append("nm-up")
            return client.CommandResult(0, peer + "\n")

        def wpa(command, incoming, timeout):
            self.assertNotIn(self.bundle.password, " ".join(command))
            request = client.json.loads(incoming)
            stage = request["operation"]
            events.append(stage)
            if stage == "prepare":
                self.assertEqual(request["password"], self.bundle.password)
                return client.CommandResult(0, group + "\n")
            self.assertNotIn("password", request)
            return client.CommandResult(0)

        def device_state(device):
            if "join" in events:
                return 100
            if "nm-up" in events:
                events.append("nm-configuring")
                return 50
            return 30

        with (
            mock.patch.object(client, "authorized_wifi_command", side_effect=nm),
            mock.patch.object(client, "wifi_direct_profile_device",
                side_effect=lambda _uuid: "p2p-dev-wlp1s0" if "nm-up" in events else ""),
            mock.patch.object(client, "wifi_device_active_uuid", return_value=""),
            mock.patch.object(client, "wifi_direct_device_state", side_effect=device_state),
            mock.patch.object(client, "wifi_direct_registered_link", side_effect=lambda _: "join" in events),
            mock.patch.object(client, "run_command_with_input", side_effect=wpa)
        ):
            client.join_registered_wifi_direct(self.registration, peer_info=(peer, 2462))
        self.assertEqual(events, ["prepare", "nm-up", "nm-configuring", "join", "remove"])

    def test_native_join_failures_never_switch_managed_wifi(self):
        with (
            mock.patch.object(client, "wifi_direct_registered_link", return_value=False),
            mock.patch.object(client, "join_native_wifi_direct", side_effect=client.WifiDirectError("setup/WPS")),
            mock.patch.object(client, "deactivate_registered_wifi"),
            mock.patch.object(client, "activate_connection_with_secret") as managed
        ):
            with self.assertRaisesRegex(client.WifiDirectError, "setup/WPS"):
                client.join_registered_wifi_direct(self.registration)
        managed.assert_not_called()

    def test_qr_import_verifies_before_persisting_pac(self):
        args = argparse.Namespace(uri=client.build_connection_uri(self.bundle), image="", camera=False,
                                  iface=None, verify_timeout=1, no_connect=False, internet=True,
                                  state_file=str(self.registration_path.parent / "proxy.json"))
        events = []

        def register(*_):
            client.save_wifi_direct_registration(self.registration)
            return self.registration

        with (
            mock.patch.object(client, "register_wifi_direct", side_effect=register),
            mock.patch.object(client, "join_registered_wifi_direct",
                side_effect=lambda *a: events.append("join")),
            mock.patch.object(client, "verify_after_connect",
                side_effect=lambda *a, **kw: events.append("verify") or 0) as verify,
            mock.patch.object(client, "set_registered_wifi_autoconnect", return_value=True),
            mock.patch.object(client, "enable_gnome_wifi_proxy",
                side_effect=lambda **kw: events.append("pac")) as enable,
            redirect_stdout(io.StringIO()) as output
        ):
            self.assertEqual(client.connection_import(args), 0)
        self.assertEqual(events, ["join", "verify", "pac"])
        self.assertTrue(verify.call_args.kwargs["require_https"])
        self.assertFalse(enable.call_args.kwargs["disconnect_on_stop"])
        self.assertNotIn(self.bundle.password, output.getvalue())

    def test_qr_import_never_applies_proxy_after_failed_verification(self):
        args = argparse.Namespace(uri=client.build_connection_uri(self.bundle), image="", camera=False,
                                  iface=None, verify_timeout=1, no_connect=False, internet=True)
        with (
            mock.patch.object(client, "connect_registered_wifi", return_value=(1, self.registration)),
            mock.patch.object(client, "enable_gnome_wifi_proxy") as enable,
            redirect_stdout(io.StringIO())
        ):
            self.assertEqual(client.connection_import(args), 1)
        enable.assert_not_called()

    def test_https_probe_disables_ambient_proxy_bypass_and_rejects_pac_only(self):
        with (
            mock.patch.object(client.shutil, "which", return_value="curl"),
            mock.patch.object(client, "run_command",
                return_value=client.CommandResult(0, "000 200 0.2")) as run
        ):
            self.assertFalse(client.check_wifi_proxy_https(self.bundle.host, self.bundle.port).ok)
        argv = run.call_args.args[0]
        self.assertEqual(argv[argv.index("--noproxy") + 1], "")
        self.assertIn(self.bundle.proxy_url, argv)

    def test_native_auto_desktop_proxy_records_registered_uuid_without_a_managed_ap(self):
        state_path = self.registration_path.parent / "proxy.json"
        args = argparse.Namespace(host=self.bundle.host, ports="8000", iface=self.registration.iface,
                                  ssid_pattern="DIRECT-", ssid="", password=None, verify_timeout=1)
        other_profile = client.replace(self.registration, uuid="04bb8ecc-3c09-4fd7-a030-dc890db2011b")
        for previous, should_disconnect in ((None, True), (self.registration, False), (other_profile, True)):
            with (
                self.subTest(previous=previous),
                mock.patch.object(client, "load_wifi_direct_registration",
                                  side_effect=(previous, self.registration)),
                mock.patch.object(client, "wifi_direct_registered_link", return_value=True),
                mock.patch.object(client, "active_wifi_direct_network_from_nmcli", return_value=None),
                mock.patch.object(client, "connect_auto", return_value=0),
                mock.patch.object(client, "first_verified_pdalink_port", return_value=self.bundle.port) as verify,
                mock.patch.object(client, "enable_gnome_wifi_proxy") as enable,
                redirect_stdout(io.StringIO()),
            ):
                self.assertEqual(client.wifi_internet_start_locked(args, state_path), 0)
            verify.assert_called_once_with(self.bundle.host, (self.bundle.port,))
            self.assertEqual(enable.call_args.kwargs["profile_name"], self.registration.uuid)
            self.assertEqual(enable.call_args.kwargs["disconnect_on_stop"], should_disconnect)
