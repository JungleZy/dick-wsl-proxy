"""Offline tests for the account setup contract. Run on Windows without starting a VM."""
import base64
import json
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import login_guest as login
import login_proxy
import prepare

PUBLIC = "ssh-ed25519 " + base64.b64encode(
    b"\0\0\0\x0bssh-ed25519\0\0\0\x20" + bytes(range(32))).decode()
VERIFIER = "$6$rounds=200000$0123456789abcdef$" + "." * 86


class LoginTests(unittest.TestCase):
    def test_login_is_one_name_and_one_verifier(self):
        login.validate("developer", VERIFIER, PUBLIC)
        for name in ["root", "nobody", "", "-u", "../dev", "dev\n", "a" * 33]:
            with self.assertRaises(ValueError):
                login.validate(name, VERIFIER, PUBLIC)
        for verifier in ["", "text", VERIFIER + "\nroot:!", VERIFIER.replace("200000", "1")]:
            with self.assertRaises(ValueError):
                login.validate("dev", verifier, PUBLIC)
        for pub in [PUBLIC + "\n" + PUBLIC, "ssh-ed25519 " + "A" * 68, "", None]:
            self.assertFalse(login.valid_key(pub))

    def test_existing_user_or_group_is_never_adopted(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            pub = root / "host.pub"
            pub.write_text(PUBLIC, encoding="ascii")
            accounts = SimpleNamespace(getpwall=lambda: [SimpleNamespace(pw_name="taken")])
            groups = SimpleNamespace(getgrall=lambda: [SimpleNamespace(gr_name="staff")])
            class State(type(root)):
                def stat(self, *args, **kwargs):
                    if self != root:
                        return super().stat(*args, **kwargs)
                    return SimpleNamespace(st_uid=0, st_mode=0o40755)

                def is_symlink(self):
                    return False

            with (patch.dict(sys.modules, pwd=accounts, grp=groups),
                  patch.object(login, "HOST_PUB", pub), patch.object(login, "STATE", State(root)),
                  patch.object(login, "HOME", root), patch.object(login, "run") as run):
                # The Windows tmpdir mode bits are not Linux ownership metadata.
                for name in ["taken", "staff"]:
                    with self.assertRaises(ValueError):
                        login.configure(name, VERIFIER, PUBLIC)
                run.assert_not_called()

    def test_service_only_listens_on_vsock(self):
        listen = [line for unit in login.UNITS.values() for line in unit.splitlines()
                  if line.startswith("Listen")]
        self.assertEqual(listen, [f"ListenStream=vsock::{login.PORT}"])
        self.assertIn("StandardInput=socket", login.UNITS["hv0-ssh@.service"])
        self.assertNotEqual(login.PORT, 46739)
        self.assertNotEqual(login.PORT, 0xb694)

    def test_managed_seed_has_no_user_credentials(self):
        import io
        import pycdlib

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "pairing.key").write_bytes(b"X" * 32)
            prepare.seed(root, managed=True)
            disk = pycdlib.PyCdlib()
            disk.open(str(root / "managed.iso"))
            output = io.BytesIO()
            disk.get_file_from_iso_fp(output, rr_path="/user-data")
            disk.close()
            config = json.loads(output.getvalue().partition(b"\n")[2])
            self.assertEqual(config["users"], [])
            self.assertFalse(config["ssh_pwauth"])
            self.assertFalse(config["ssh_deletekeys"])
            self.assertIn(["systemctl", "mask", "--now", "ssh.socket", "ssh.service"], config["runcmd"])
            paths = {item["path"] for item in config["write_files"]}
            self.assertIn("/opt/hv0/login_guest.py", paths)
            self.assertFalse(any(p.startswith("/home/") for p in paths))

    def test_reject_session_path_before_opening_pipe(self):
        with patch.object(sys, "argv", ["proxy", "00000000-0000-0000-0000-000000000001", "../invalid"]):
            with self.assertRaises(SystemExit):
                login_proxy.main()


if __name__ == "__main__":
    unittest.main()
