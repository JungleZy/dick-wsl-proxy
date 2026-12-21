"""Prepare the disposable Hyper-V lab disk and offline NoCloud DVD on Windows."""
import argparse
import base64
import hashlib
import io
import json
import os
from pathlib import Path
import secrets
import shutil
import struct
import time
import uuid

SOURCE = Path(__file__).resolve().parent
KERNEL = SOURCE.parents[1] / "src/guest/kernel.py"
# Canonical release 20261213, ubuntu-24.04-server-cloudimg-amd64.img
IMAGE_HASH = "ce8aacfc51dca2628edf87901336f21d0443bb9961d8523e727f33d76c2c77e2"


def disk(root):
    from dissect.hypervisor.disk.qcow2 import QCow2

    with (root / "noble.img").open("rb") as infile:
        if hashlib.file_digest(infile, "sha256").hexdigest() != IMAGE_HASH:
            raise ValueError("unexpected Ubuntu cloud image")
        infile.seek(0)
        image = QCow2(infile)
        if image.size != 3584 * 1024 * 1024:
            raise ValueError("unexpected disk size")
        raw = image.open()
        raw.seek(512)
        if raw.read(8) != b"EFI PART":
            raise ValueError("missing GPT")
        raw.seek(0)
        # A fixed VHD is the unmodified disk plus a 512-byte big-endian footer.
        # Align to full 16-head cylinders and MiB before Convert-VHD. The guest
        # expands the GPT and root partition at first boot.
        unit = 63 * 1024 * 1024
        size = ((image.size + unit - 1) // unit) * unit
        stamp = int(time.time()) - 946684800
        footer = bytearray(512)
        struct.pack_into(">8sIIQI4sI4sQQHBBII16s", footer, 0,
                         b"conectix", 2, 0x10000, 2**64-1, stamp, b"WPL0", 0x10000,
                         b"Wi2k", size, size, size // (512 * 16 * 63), 16, 63,
                         2, 0, uuid.uuid4().bytes)
        struct.pack_into(">I", footer, 64, ~sum(footer) & 0xffffffff)
        with (root / "source.vhd").open("xb") as out:
            shutil.copyfileobj(raw, out, 4 * 1024**2)
            if out.tell() != image.size:
                raise ValueError("truncated image")
            out.seek(size)
            out.write(footer)
    print("verified image and prepared fixed VHD", size)


def seed(root, managed=False):
    import pycdlib

    key_file = root / "pairing.key"
    if managed and not key_file.is_file():
        raise ValueError("keep the existing VM pairing key")
    if not key_file.exists():
        with key_file.open("xb") as out:
            out.write(secrets.token_bytes(32))
    if key_file.stat().st_size != 32:
        raise ValueError("invalid pairing key")
    iso = root / ("managed.iso" if managed else "seed.iso")
    if iso.exists():
        raise FileExistsError("seed image already exists")
    files = []
    for name, data in [
        ("key", key_file.read_bytes()),
        ("guest.py", (SOURCE / "guest.py").read_bytes()),
        ("wire.py", (SOURCE / "wire.py").read_bytes()),
        ("kernel.py", KERNEL.read_bytes()),
    ]:
        if name.endswith(".py"):
            compile(data, name, "exec")
        files.append({"path": "/opt/hv0/" + name, "permissions": "0600",
                      "encoding": "b64", "content": base64.b64encode(data).decode()})
    files.append({"path": "/etc/systemd/system/hv0.service", "permissions": "0644",
                  "content": """[Unit]
Description=Hyper-V offline network lab
After=local-fs.target
[Service]
Type=simple
WorkingDirectory=/opt/hv0
ExecStartPre=-/usr/sbin/modprobe hv_sock
ExecStart=/usr/bin/python3 -u /opt/hv0/guest.py
Restart=on-failure
RestartSec=3
[Install]
WantedBy=multi-user.target
"""})
    if managed:
        import login_guest

        files[-1]["content"] = files[-1]["content"].replace("/opt/hv0/guest.py", "/opt/hv0/managed_guest.py")
        for name, path in [
            ("login_guest.py", SOURCE / "login_guest.py"),
            ("managed_guest.py", SOURCE / "managed_guest.py"),
            ("managed_probe.py", SOURCE / "managed_probe.py"),
            ("https_probe.py", KERNEL.with_name("https_probe.py")),
            ("dns_probe.py", KERNEL.with_name("dns_probe.py")),
        ]:
            raw = path.read_bytes()
            compile(raw, name, "exec")
            files.append({"path": "/opt/hv0/" + name, "permissions": "0644",
                          "encoding": "b64", "content": base64.b64encode(raw).decode()})
        for name, unit in login_guest.UNITS.items():
            files.append({"path": "/etc/systemd/system/" + name,
                          "permissions": "0644", "content": unit})
    # No account secrets on the seed. The paired controller supplies the user
    # key and a password hash before allowing any application traffic.
    data = {"users": [], "disable_root": True, "ssh_pwauth": False,
            "package_update": False, "package_upgrade": False, "write_files": files,
            "runcmd": [["systemctl", "daemon-reload"], ["systemctl", "enable", "hv0.service"],
                       ["systemctl", "restart", "hv0.service"]]}
    if managed:
        data["ssh_deletekeys"] = False
        data["runcmd"][1:1] = [
            ["systemctl", "mask", "--now", "ssh.socket", "ssh.service"],
        ]
    metadata = {"instance-id": "hv0-" + uuid.uuid4().hex, "local-hostname": "hv0-lab"}
    network = {"version": 2, "ethernets": {"lab": {
        "match": {"name": "e*"}, "dhcp4": False, "dhcp6": False,
        "accept-ra": False, "link-local": [], "optional": True}}}
    cd = pycdlib.PyCdlib()
    cd.new(interchange_level=3, joliet=3, rock_ridge="1.09", vol_ident="CIDATA")
    contents = {"user-data": "#cloud-config\n" + json.dumps(data),
                "meta-data": json.dumps(metadata), "network-config": json.dumps(network)}
    for name, content in contents.items():
        raw = content.encode()
        cd.add_fp(io.BytesIO(raw), len(raw), iso_path="/" + name.replace("-", "_").upper() + ".;1",
                  rr_name=name, joliet_path="/" + name)
    cd.write(os.fspath(iso))
    cd.close()
    cd.open(os.fspath(iso))
    for name, content in contents.items():
        check = io.BytesIO()
        cd.get_file_from_iso_fp(check, rr_path="/" + name)
        if check.getvalue() != content.encode():
            raise ValueError("seed readback failed")
    cd.close()
    print("NoCloud ISO round-trip OK")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("root", type=Path)
    parser.add_argument("mode", choices=("disk", "seed", "managed"))
    args = parser.parse_args()
    root = args.root.resolve(strict=True)
    if args.mode == "disk":
        disk(root)
    else:
        seed(root, args.mode == "managed")
