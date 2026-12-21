"""Subiquity late install hook. Only the mounted target of this new machine."""
import base64
import json
from pathlib import Path
import subprocess

base = Path("/target")
if not (base / "etc/os-release").exists() or not (base / "usr/sbin/sshd").is_file():
    raise RuntimeError("missing system or OpenSSH server")
data = json.loads(Path("/run/wpl-media/payload.json").read_text())
for item in data["files"]:
    name = item["path"]
    if not name.startswith(("/opt/hv0/", "/etc/systemd/system/hv0")) or ".." in Path(name).parts:
        raise ValueError("invalid guest payload")
    dest = base / name.lstrip("/")
    dest.parent.mkdir(parents=True, exist_ok=True)
    value = item["content"]
    dest.write_bytes(base64.b64decode(value) if item.get("encoding") == "b64" else value.encode())
    dest.chmod(int(item["permissions"], 8))
(base / "etc/hostname").write_text(data["host"] + "\n")
(base / "etc/cloud/cloud-init.disabled").touch()
(base / "etc/modules-load.d/hv0.conf").write_text("hv_sock\n")
for path in ("ssh.socket", "ssh.service"):
    unit = base / "etc/systemd/system" / path
    unit.unlink(missing_ok=True)
    unit.symlink_to("/dev/null")
generators = base / "etc/systemd/system-generators"
generators.mkdir(exist_ok=True)
(generators / "systemd-ssh-generator").symlink_to("/dev/null")
# Only the paired guest agent configures the synthetic adapter.
netplan = base / "etc/netplan"
for path in netplan.glob("*.yaml"):
    path.rename(path.with_suffix(".installer"))
conf = netplan / "70-wpl.yaml"
conf.write_text("""network:
  version: 2
  renderer: networkd
  ethernets:
    lab:
      match: {name: "e*"}
      optional: true
      dhcp4: false
      dhcp6: false
      accept-ra: false
      link-local: []
""")
conf.chmod(0o600)
nm = base / "etc/NetworkManager/conf.d"
nm.mkdir(parents=True, exist_ok=True)
(nm / "90-wpl.conf").write_text("[keyfile]\nunmanaged-devices=interface-name:e*\n")
gdm = base / "etc/gdm3/custom.conf"
if gdm.exists():
    gdm.write_text(gdm.read_text().replace("[daemon]", "[daemon]\nInitialSetupEnable=false", 1))
subprocess.run(["chroot", "/target", "ssh-keygen", "-A"], check=True)
subprocess.run(["systemctl", "--root=/target", "enable", "hv0.service",
                "systemd-networkd.service", "systemd-resolved.service"], check=True)
(base / "etc/wpl-installed").write_text("ubuntu-26.04.1-desktop\n")
