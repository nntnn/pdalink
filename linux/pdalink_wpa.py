"""The narrow wpa_supplicant D-Bus operations used for a Wi-Fi Direct client."""

import json
import sys


SERVICE = "fi.w1.wpa_supplicant1"
ROOT = "/fi/w1/wpa_supplicant1"
P2P = SERVICE + ".Interface.P2PDevice"


def main():
    # Called with a fixed argv, optionally under sudo. All group configuration
    # travels through stdin and D-Bus and never gets echoed back.
    try:
        import dbus
    except ImportError:
        print("Wi-Fi Direct needs python3-dbus", file=sys.stderr)
        return 1
    try:
        request = json.load(sys.stdin)
        bus = dbus.SystemBus()
        root = dbus.Interface(bus.get_object(SERVICE, ROOT, introspect=False), SERVICE)
        path = root.GetInterface(request["iface"], signature="s", timeout=3)
        device = dbus.Interface(bus.get_object(SERVICE, path, introspect=False), P2P)
        operation = request["operation"]
        if operation == "prepare":
            group = device.AddPersistentGroup({
                "mode": dbus.Int32(0),
                "bssid": request["peer"],
                "ssid": request["ssid"],
                "psk": request["password"],
            }, signature="a{sv}", timeout=3)
            print(group)
        elif operation == "join":
            device.GroupAdd({
                "persistent_group_object": dbus.ObjectPath(request["group"]),
                "frequency": dbus.Int32(request["frequency"]),
            }, signature="a{sv}", timeout=3)
        elif operation == "remove":
            device.RemovePersistentGroup(request["group"], signature="o", timeout=3)
        else:
            return 1
    except dbus.DBusException as exc:
        # The D-Bus error message can quote a supplied property or argument.
        name = exc.get_dbus_name()
        print(f"wpa_supplicant D-Bus request failed ({name})", file=sys.stderr)
        return 77 if name in ("org.freedesktop.DBus.Error.AccessDenied",
                              "org.freedesktop.DBus.Error.AuthFailed") else 1
    except (KeyError, UnicodeError, ValueError):
        print("Invalid Wi-Fi Direct group configuration", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
