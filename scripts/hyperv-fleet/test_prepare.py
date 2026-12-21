"""Offline checks for the new-machine installer, without opening Hyper-V."""
import importlib.util
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("fleet_media", Path(__file__).with_name("prepare.py"))
media = importlib.util.module_from_spec(spec)
spec.loader.exec_module(media)


class InstallationTests(unittest.TestCase):
    def test_offline_desktop_has_no_reusable_credentials(self):
        cfg = media.autoinstall("wpl-02")
        self.assertEqual(cfg["source"]["id"], "ubuntu-desktop")
        self.assertEqual(cfg["storage"]["layout"]["name"], "direct")
        self.assertEqual(cfg["shutdown"], "poweroff")
        self.assertEqual(cfg["user-data"]["users"], [])
        self.assertTrue(cfg["user-data"]["disable_root"])
        self.assertFalse(cfg["ssh"]["allow-pw"])
        self.assertFalse(cfg["user-data"]["ssh_pwauth"])
        nic = cfg["network"]["ethernets"]["lab"]
        self.assertFalse(nic["dhcp4"] or nic["dhcp6"] or nic["accept-ra"] or nic["link-local"])
        self.assertEqual(cfg["late-commands"][-2:], ["sync", "echo WPL-INSTALL-OK >/dev/ttyS0"])

    def test_reject_untrusted_image_without_modifying_input_or_reusing_copy(self):
        with TemporaryDirectory() as temp, patch.object(media, "ROOT", Path(temp)):
            source = Path(temp) / "input.iso"
            source.write_bytes(b"not a supported release")
            # These rejection paths do not need an ISO reader or a real ISO.
            with patch.dict("sys.modules", {"pycdlib": object()}):
                with self.assertRaisesRegex(ValueError, "unsupported Ubuntu image"):
                    media.private_boot_copy(source)
                source.write_bytes(b"another input")
                with self.assertRaises(FileExistsError):
                    media.private_boot_copy(source)
            self.assertEqual(source.read_bytes(), b"another input")
            self.assertEqual((Path(temp) / "install.iso").read_bytes(), b"not a supported release")


if __name__ == "__main__":
    unittest.main()
