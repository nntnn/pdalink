"""Run the production updater guard with a mock systemd and an isolated pilot."""

import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import tempfile
import unittest


BINARY = os.environ.get("PDALINK_TEST_GUARD_BINARY")
DROP_IN = (Path(__file__).resolve().parents[1] / "desktop/pdalink-linux/systemd"
           / "90-phone-host-autoupdate.conf")


@unittest.skipUnless(BINARY and os.geteuid() != 0, "requires a built guard and an unprivileged user")
class HostUpdateServiceTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.home = Path(temp.name)
        install = self.home / ".local/opt/pdalink-rust"
        install.mkdir(parents=True)
        self.pilot = install / "pdalink-aoa"
        self.prev = install / "pdalink-aoa.prev"
        self.journal = install / "pdalink-aoa.update.json"
        shutil.copy2(BINARY, install / "pdalink-aoa-guard")
        self.prev.write_text("#!/bin/sh\nexit 0\n")
        self.pilot.write_text("#!/bin/sh\nexit 1\n")
        for binary in (self.prev, self.pilot):
            binary.chmod(0o700)
        self.commands = dict(line.split("=", 1) for line in DROP_IN.read_text().splitlines()
                             if line.startswith(("ExecStartPre=", "ExecStartPost=")))
        self.write_pending()

    def write_pending(self, attempts=0, deadline=None):
        def identity(path):
            metadata = path.stat()
            return {"device": metadata.st_dev, "inode": metadata.st_ino}

        self.journal.write_text(json.dumps({"pending": {
            "version": "99.0.0", "candidate": identity(self.pilot),
            "previous": identity(self.prev), "attempts": attempts, "deadline": deadline,
        }}))

    def mock_systemd(self, phase):
        command = shlex.split(self.commands[phase].replace("%h", str(self.home)))
        return subprocess.run(command, capture_output=True, text=True, timeout=10)

    def assert_rolled_back(self):
        journal = json.loads(self.journal.read_text())
        self.assertIsNone(journal["pending"])
        self.assertIn("99.0.0", journal["blocked"])
        self.assertTrue(self.pilot.samefile(self.prev))

    def test_two_crashes_recover_before_third_start(self):
        for attempt in (1, 2):
            result = self.mock_systemd("ExecStartPre")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(subprocess.run([self.pilot], timeout=2).returncode, 1)
            self.assertEqual(json.loads(self.journal.read_text())["pending"]["attempts"], attempt)
        result = self.mock_systemd("ExecStartPre")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_rolled_back()
        self.assertEqual(subprocess.run([self.pilot], timeout=2).returncode, 0)

    def test_watchdog_timeout_fails_start_and_restores_previous_file(self):
        self.write_pending(attempts=1, deadline={
            "boot_id": Path("/proc/sys/kernel/random/boot_id").read_text().strip(),
            "seconds": 0, "nanos": 0,
        })
        result = self.mock_systemd("ExecStartPost")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("Restored previous host", result.stderr)
        self.assert_rolled_back()


if __name__ == "__main__":
    unittest.main()
