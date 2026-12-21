"""Test the guest time zone contract on Windows with a private zoneinfo tree."""

import importlib.util
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch


def guest():
    spec = importlib.util.spec_from_file_location(
        "test_guest_zone", Path(__file__).with_name("managed_guest.py"))
    module = importlib.util.module_from_spec(spec)
    # Never load the real paired service, access a VM or set the host clock.
    stubs = {"guest": SimpleNamespace(request=None, run=Mock()), "kernel": SimpleNamespace(),
             "pwd": SimpleNamespace(), "login_guest": SimpleNamespace()}
    with patch.dict(sys.modules, stubs):
        spec.loader.exec_module(module)
    module.time = SimpleNamespace(tzset=Mock())
    return module


class ZoneTests(unittest.TestCase):
    def setUp(self):
        self.guest = guest()
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.etc = Path(tmp.name) / "etc"
        self.etc.mkdir()
        self.zones = Path(tmp.name) / "zoneinfo"
        self.file = self.zones / "Asia" / "Tokyo"
        self.file.parent.mkdir(parents=True)
        self.file.write_bytes(b"fixture")
        self.current = self.etc / "localtime"
        self.current.write_bytes(b"UTC")

    def apply(self, value="Asia/Tokyo"):
        return self.guest.timezone(value, self.etc, self.zones)

    def test_effective_zone_legacy_file_and_recheck(self):
        text = self.etc / "timezone"
        text.write_bytes(b"Etc/UTC\n")

        def set_zone(*args):
            self.assertEqual(args, ("timedatectl", "set-timezone", "Asia/Tokyo"))
            self.current.unlink()
            self.current.hardlink_to(self.file)

        self.guest.lab.run.side_effect = set_zone
        self.assertTrue(self.apply())
        self.assertEqual(text.read_bytes(), b"Asia/Tokyo\n")
        self.assertTrue(self.apply())
        self.guest.lab.run.assert_called_once()
        self.current.unlink()
        self.current.write_bytes(b"changed")
        self.assertTrue(self.apply())
        self.assertEqual(self.guest.lab.run.call_count, 2)

    def test_unconfirmed_change_does_not_claim_success(self):
        self.assertFalse(self.apply())
        self.assertFalse((self.etc / "timezone").exists())
        self.guest.time.tzset.assert_not_called()

    def test_reject_invalid_or_missing_zone_before_running_anything(self):
        for zone in ("", "/etc/passwd", "../UTC", "localtime", "Asia//Tokyo",
                     "America/Unknown", "UTC;echo"):
            with self.subTest(zone=zone), self.assertRaises((ValueError, FileNotFoundError)):
                self.apply(zone)
        self.guest.lab.run.assert_not_called()


if __name__ == "__main__":
    unittest.main()
