"""Configure one local Ubuntu user, reachable from the paired machine over VSOCK."""
import base64
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess

HOME = Path("/home")
STATE = Path("/etc/hv0-login")
HOST_PUB = Path("/etc/ssh/ssh_host_ed25519_key.pub")
SOCKET = "hv0-ssh.socket"
PORT = 0xb698
UNITS = {
    SOCKET: f"""[Unit]
Description=Local Hyper-V terminal
After=systemd-modules-load.service
[Socket]
ListenStream=vsock::{PORT}
Accept=yes
MaxConnections=32
[Install]
WantedBy=sockets.target
""",
    "hv0-ssh@.service": """[Unit]
Description=Interactive session on this VM
After=systemd-user-sessions.service
[Service]
ExecStart=/usr/sbin/sshd -i -e -f /etc/hv0-login/sshd_config
StandardInput=socket
StandardOutput=socket
StandardError=journal
RuntimeDirectory=sshd
RuntimeDirectoryPreserve=yes
""",
}


def valid_key(key):
    if not isinstance(key, str) or not re.fullmatch(r"ssh-ed25519 [a-zA-Z0-9+/]{68}", key):
        return False
    blob = base64.b64decode(key.split()[1], validate=True)
    return len(blob) == 51 and blob[:19] == b"\0\0\0\x0bssh-ed25519\0\0\0\x20"


def validate(user, crypt, public):
    if (not isinstance(user, str) or not re.fullmatch("[a-z_][a-z0-9_-]{0,31}", user)
            or user in ("root", "nobody", "sudo", "admin", "daemon", "bin", "sys")
            or not isinstance(crypt, str)
            or not re.fullmatch(r"\$6\$rounds=200000\$[a-f0-9]{16}\$[./A-Za-z0-9]{86}", crypt)
            or not valid_key(public)):
        raise ValueError("invalid login profile")


def run(*args, data=None):
    # Never put the password or its hash in argv, diagnostics, or cloud-init data.
    return subprocess.run(args, input=data, capture_output=True, check=True, text=True,
                          timeout=6, env={"PATH": "/usr/sbin:/usr/bin:/sbin:/bin", "LC_ALL": "C"})


def publish(name, value, mode=0o644):
    dest = STATE / name
    temp = dest.with_suffix(".tmp")
    temp.write_text(value, encoding="ascii")
    temp.chmod(mode)
    os.replace(temp, dest)


def configure(user, crypt, public):
    import grp
    import pwd

    validate(user, crypt, public)
    host = " ".join(HOST_PUB.read_text().split()[:2])
    if not valid_key(host):
        raise RuntimeError("bad host key")
    STATE.mkdir(mode=0o755, exist_ok=True)
    if STATE.is_symlink() or STATE.stat().st_uid or STATE.stat().st_mode & 0o022:
        raise RuntimeError("unsafe login directory")
    stamp = STATE / "account"
    old = json.loads(stamp.read_text()) if stamp.exists() else None
    home = HOME / user
    if old is None:
        # Never claim an existing account, group or home. The user starts locked.
        if (user in {p.pw_name for p in pwd.getpwall()}
                or user in {g.gr_name for g in grp.getgrall()} or os.path.lexists(home)):
            raise ValueError("login already exists")
        run("useradd", "--create-home", "--user-group", "--shell", "/bin/bash", user)
        account = pwd.getpwnam(user)
        old = {"user": user, "uid": account.pw_uid}
        publish("account", json.dumps(old), 0o600)
    if old["user"] != user:
        raise ValueError("login mismatch")
    account = pwd.getpwnam(user)
    if (not 1000 <= account.pw_uid < 60000 or account.pw_uid != old["uid"]
            or account.pw_dir != str(home) or home.is_symlink()
            or home.stat().st_uid != account.pw_uid or account.pw_shell != "/bin/bash"):
        raise RuntimeError("user identity mismatch")
    update = hashlib.sha256(crypt.encode("ascii")).hexdigest()
    if old.get("update") != update:
        run("chpasswd", "--encrypted", data=f"{user}:{crypt}\n")
        old["update"] = update
        publish("account", json.dumps(old), 0o600)
    if user not in grp.getgrnam("sudo").gr_mem:
        run("usermod", "--append", "--groups", "sudo", user)
    publish("authorized_keys", public + "\n")
    publish("sshd_config", f"""HostKey /etc/ssh/ssh_host_ed25519_key
AllowUsers {user}
AuthorizedKeysFile /etc/hv0-login/authorized_keys
PubkeyAuthentication yes
AuthenticationMethods publickey
PasswordAuthentication no
KbdInteractiveAuthentication no
PermitRootLogin no
DisableForwarding yes
PermitTunnel no
UsePAM yes
PrintMotd no
AcceptEnv LANG LC_*
Subsystem sftp internal-sftp
""")
    Path("/run/sshd").mkdir(mode=0o755, exist_ok=True)
    run("/usr/sbin/sshd", "-t", "-f", "/etc/hv0-login/sshd_config")
    run("systemctl", "start", SOCKET)
    run("systemctl", "is-active", "--quiet", SOCKET)
    return host
