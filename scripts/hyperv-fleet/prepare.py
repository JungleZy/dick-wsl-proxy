"""Prepare a private boot copy and NoCloud seed from the local Ubuntu Desktop ISO."""
import hashlib
import io
import json
from pathlib import Path
import secrets
import sys
import uuid

ROOT = Path(__file__).resolve().parent
KIT = ROOT / "kit" / "scripts" / "hyperv-lab"
ISO_HASH = "601e30fbf5d97759367c632e2c33630665039b7e2158fd068403da3ccf1bda1f"


def contents(disc, name):
    b = io.BytesIO()
    disc.get_file_from_iso_fp(b, rr_path="/" + name)
    return b.getvalue()


def private_boot_copy(source):
    import pycdlib

    copy = ROOT / "install.iso"
    if source.is_symlink() or not source.is_file() or source.suffix.lower() != ".iso":
        raise ValueError("local ISO required")
    h = hashlib.sha256()
    with source.open("rb") as original, copy.open("xb") as out:
        while chunk := original.read(4 * 1024 * 1024):
            h.update(chunk)
            out.write(chunk)
    if h.hexdigest() != ISO_HASH:
        raise ValueError("unsupported Ubuntu image")
    disc = pycdlib.PyCdlib()
    disc.open(str(copy))
    try:
        if not contents(disc, ".disk/info").startswith(b"Ubuntu 26.04.1 LTS"):
            raise ValueError("unexpected release")
        cfg = "boot/grub/grub.cfg"
        sums = "md5sum.txt"
        old = contents(disc, cfg)
        checks = contents(disc, sums)
        # Keep the original signed boot binaries and every ISO extent intact.
        # The ISO's own integrity check uses MD5 for the GRUB menu.
        menu = (b'set timeout=0\nset default=0\nmenuentry "Install Ubuntu Desktop" {\n'
                b' set gfxpayload=keep\n'
                b' linux /casper/vmlinuz autoinstall noprompt console=ttyS0,115200n8 console=tty0 ---\n'
                b' initrd /casper/initrd\n}\n')
        menu = menu.ljust(len(old), b"\n")
        md5 = lambda b: hashlib.md5(b, usedforsecurity=False).hexdigest().encode()
        marker = md5(old) + b"  ./" + cfg.encode()
        if checks.count(marker) != 1 or len(menu) != len(old):
            raise ValueError("unexpected boot layout")
        updated = checks.replace(marker, md5(menu) + marker[32:])
        offsets = [(disc.get_record(rr_path="/" + name).extent_location() * 2048, a, b)
                   for name, a, b in ((cfg, old, menu), (sums, checks, updated))]
    finally:
        disc.close()
    with copy.open("r+b") as out:
        for offset, before, after in offsets:
            out.seek(offset)
            if out.read(len(before)) != before:
                raise ValueError("unexpected ISO extent")
            out.seek(offset)
            out.write(after)


def autoinstall(hostname):
    # The only disk on this new VM is an empty dynamic VHDX. The adapter is
    # disconnected and the installer uses the desktop source and local debs.
    return {"version": 1, "locale": "en_US.UTF-8",
            "keyboard": {"layout": "us"},
            "refresh-installer": {"update": False},
            "source": {"id": "ubuntu-desktop", "search_drivers": False},
            "apt": {"geoip": False, "fallback": "offline-install"},
            "storage": {"layout": {"name": "direct"}},
            "network": {"version": 2, "ethernets": {"lab": {
                "match": {"name": "e*"}, "dhcp4": False, "dhcp6": False,
                "accept-ra": False, "optional": True, "link-local": []}}},
            "ssh": {"install-server": True, "allow-pw": False},
            "user-data": {"hostname": hostname, "users": [], "disable_root": True,
                          "ssh_pwauth": False},
            "early-commands": ["echo WPL-INSTALL-BEGIN >/dev/ttyS0"],
            "late-commands": [
                "echo WPL-INSTALL-LATE >/dev/ttyS0",
                "mkdir -p /run/wpl-media",
                "mount -o ro /dev/disk/by-label/CIDATA /run/wpl-media",
                "python3 /run/wpl-media/setup.py",
                "umount /run/wpl-media",
                "sync",
                "echo WPL-INSTALL-OK >/dev/ttyS0"],
            "error-commands": [
                "echo WPL-INSTALL-FAILED >/dev/ttyS0",
                "tail -n 26 /var/log/installer/subiquity-server-debug.log >/dev/ttyS0 || true",
                "sync", "poweroff"],
            "shutdown": "poweroff"}


def create_seed(slot):
    import pycdlib
    import prepare

    with (ROOT / "pairing.key").open("xb") as out:
        out.write(secrets.token_bytes(32))
    prepare.seed(ROOT, managed=True)
    disc = pycdlib.PyCdlib()
    disc.open(str(ROOT / "managed.iso"))
    payload = json.loads(contents(disc, "user-data").partition(b"\n")[2])["write_files"]
    disc.close()
    host = f"wpl-{slot:02}"
    media = {
        "meta-data": json.dumps({"instance-id": "install-" + uuid.uuid4().hex, "local-hostname": host}).encode(),
        "user-data": ("#cloud-config\n" + json.dumps({"autoinstall": autoinstall(host)})).encode(),
        "setup.py": (ROOT / "setup.py").read_bytes(),
        "payload.json": json.dumps({"files": payload, "host": host}).encode(),
    }
    seed = pycdlib.PyCdlib()
    seed.new(interchange_level=3, joliet=3, rock_ridge="1.09", vol_ident="CIDATA")
    for i, (name, body) in enumerate(media.items()):
        seed.add_fp(io.BytesIO(body), len(body), iso_path=f"/FILE{i}.;1",
                    rr_name=name, joliet_path="/" + name)
    seed.write(str(ROOT / "answers.iso"))
    seed.close()


if __name__ == "__main__":
    # A VM's parent may be on any local volume. Only use the controller's
    # per-user tools directory, never a tools folder beside a custom VM.
    sys.path[:0] = [str(KIT), sys.argv[3]]
    try:
        import pycdlib
        private_boot_copy(Path(sys.argv[1]))
        create_seed(int(sys.argv[2]))
    except ImportError:
        sys.exit(11)
    except ValueError:
        sys.exit(12)
    except OSError:
        sys.exit(13)
