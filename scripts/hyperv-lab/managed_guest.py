"""Paired VM operations. No proxy credentials, arbitrary commands or executable paths."""
import hashlib
import os
import platform
import tempfile
from pathlib import Path
import pwd
import re
import subprocess
import time
import traceback

import guest as lab
import kernel
import login_guest
from wire import HOST, VM, DNS, INGRESS

ORIGINAL = lab.request
UID = 61077
SIGNATURE = None
MANAGED = False
JOB = None


def execute_probe(action, arg):
    if not isinstance(arg, str) or len(arg) > 253:
        raise ValueError("invalid argument")
    try:
        p = subprocess.run(["/usr/bin/python3", "-I", "/opt/hv0/managed_probe.py", action, arg],
                           user=UID, group=UID, extra_groups=[], cwd="/", timeout=23,
                           env={"PATH": "/usr/bin:/bin", "LC_ALL": "C"}, capture_output=True,
                           text=True)
        if p.returncode or len(p.stdout) > 512:
            return {"ok": False, "code": "probe_failed"}
        return {"ok": True, "value": p.stdout.strip()}
    except subprocess.TimeoutExpired:
        return {"ok": False, "code": "probe_timeout"}


def fingerprint():
    nft = lab.run("nft", "-s", "list", "table", "inet", lab.TABLE, check=False)
    return hashlib.sha256(nft.encode()).hexdigest() if nft else None


def network():
    dev = lab.interface().name
    lab.network()
    # Only the isolated host is a gateway. The switch ACL, not forwarding
    # on Windows, is the independent outer guard when the guest table is gone.
    lab.run("ip", "-4", "route", "add", "default", "via", HOST, "dev", dev)
    lab.run("resolvectl", "domain", dev, "~.")
    lab.run("resolvectl", "default-route", dev, "yes")
    lab.run("resolvectl", "flush-caches")
    if not safe_network():
        raise RuntimeError("wrong network")
    return True


def safe_network():
    dev = lab.interface()
    return ((dev / "carrier").read_text().strip() == "1"
            and f"inet {VM}/30 " in lab.run("ip", "-4", "-o", "addr", "show", "dev", dev.name)
            and lab.run("ip", "-4", "route", "show", "default").splitlines()
            == [f"default via {HOST} dev {dev.name}"]
            and not lab.run("ip", "-6", "route", "show", "default")
            and lab.run("resolvectl", "dns", dev.name).split(": ", 1)[-1] == DNS)


def apply(mark, ready):
    global SIGNATURE
    if type(mark) is not int or not 0 < mark <= 0xffffffff or not safe_network():
        raise ValueError("invalid plan")
    if ready and not intact(mark):
        raise ValueError("prior rules lost")
    dns_uid = pwd.getpwnam("systemd-resolve").pw_uid
    user = "" if ready else f"meta skuid {{ {UID}, {dns_uid} }} "
    table = lab.TABLE
    # Never redirect loopback, the host subnet, multicast, or alternative DNS.
    # NAT and output filtering change together. A new mark rejects old tuples.
    text = f"""delete table inet {table}
table inet {table} {{
 chain vm_redirect {{
  type nat hook output priority dstnat; policy accept;
  oifname "lo" return
  ip daddr {{ 0.0.0.0/8, 10.203.254.0/30, 127.0.0.0/8, 169.254.0.0/16, 224.0.0.0/4, 240.0.0.0/4 }} return
  ip daddr != {DNS} tcp dport 53 return
  ip daddr != {DNS} udp dport 53 return
  ip saddr {VM} {user}meta l4proto tcp counter ct mark set {mark} dnat ip to {HOST}:{INGRESS}
  ip saddr {VM} {user}meta l4proto udp counter ct mark set {mark} dnat ip to {HOST}:{INGRESS}
 }}
 chain vm_guard {{
  type filter hook output priority filter; policy drop;
  oifname "lo" accept
  ip daddr {HOST} tcp dport {INGRESS} ct mark {mark} counter accept
  ip daddr {HOST} udp dport {INGRESS} ct mark {mark} counter accept
  counter drop
 }}
 chain forward_guard {{ type filter hook forward priority filter; policy drop; }}
}}
"""
    try:
        lab.run("nft", "-f", "-", data=text)
    except RuntimeError:
        traceback.print_exc()
        raise
    lab.MARK = mark
    lab.MODE = "active" if ready else "probing"
    SIGNATURE = fingerprint()
    if not SIGNATURE:
        raise RuntimeError("missing table")
    return True


def intact(mark):
    return (lab.MODE in ("active", "probing") and mark == lab.MARK and SIGNATURE
            and fingerprint() == SIGNATURE)


def origins(mark, queries):
    if not intact(mark) or not 1 <= len(queries) <= 16:
        raise RuntimeError("lost protection")
    prepared = kernel.Ownership({"guest": VM, "ingress": f"{HOST}:{INGRESS}",
                                 "cookie": mark, "system_dns": DNS, "origins": []})
    ct = kernel.Conntrack()
    try:
        return kernel.exact_queries(prepared, ct, queries)
    finally:
        ct.close()


def timezone(zone, etc=Path("/etc"), zones=Path("/usr/share/zoneinfo")):
    if (not re.fullmatch(r"[a-zA-Z0-9_+/-]{1,100}", zone)
            or not all(zone.split("/")) or zone in ("localtime", "posixrules")):
        raise ValueError("invalid timezone")
    target = (zones / zone).resolve(strict=True)
    if not target.is_relative_to(zones) or not target.is_file():
        raise ValueError("invalid zone path")
    current = etc / "localtime"
    if not current.exists() or not current.samefile(target):
        lab.run("timedatectl", "set-timezone", zone)
    if not current.samefile(target):
        return False
    # Some Ubuntu applications still consult the legacy text file. Do not
    # introduce it on systems which use only /etc/localtime.
    legacy = etc / "timezone"
    if legacy.is_file() and not legacy.is_symlink() and legacy.read_bytes().strip() != zone.encode():
        with tempfile.NamedTemporaryFile(dir=etc, delete=False) as f:
            tmp = Path(f.name)
        try:
            tmp.write_bytes(zone.encode("ascii") + b"\n")
            tmp.chmod(0o644)
            tmp.replace(legacy)
        finally:
            tmp.unlink(missing_ok=True)
    time.tzset()
    return True


def guest_system():
    info = {"kernel": os.uname().release, "architecture": os.uname().machine}
    try:
        info["distribution"] = platform.freedesktop_os_release().get("PRETTY_NAME")
    except OSError:
        pass
    try:
        info["local_zone"] = str(Path("/etc/localtime").resolve(strict=True)
                                 .relative_to("/usr/share/zoneinfo"))
    except (OSError, ValueError):
        pass
    return info


def command(q):
    global MANAGED, JOB
    op = q[0]
    if op == "hello":
        MANAGED = True
        lab.rules("drop")
        dev = lab.interface()
        return {"version": 3, "boot": lab.BOOT, **guest_system(),
                "down": (dev / "operstate").read_text().strip() != "up",
                "protected": "policy drop" in lab.run("nft", "list", "table", "inet", lab.TABLE)}
    if not MANAGED:
        return ORIGINAL(q)
    if op == "heartbeat":
        return True
    if op == "isolated":
        return (lab.MODE == "drop" and
                (lab.interface() / "operstate").read_text().strip() != "up" and
                not lab.run("ip", "route", "show", "default") and
                "policy drop" in lab.run("nft", "list", "table", "inet", lab.TABLE))
    if op == "network":
        return network()
    if op == "login" and lab.MODE == "drop" and len(q) == 4:
        return login_guest.configure(*q[1:])
    if op == "timezone":
        return timezone(q[1])
    if op == "prepare":
        return apply(q[1], False)
    if op == "activate":
        return apply(q[1], True)
    if op == "healthy":
        return bool(intact(q[1]) and safe_network())
    if op == "origins":
        return origins(*q[1:])
    if op == "guard":
        lab.rules("drop")
        return True
    if op == "remove_test_rules" and lab.MODE == "active":
        lab.rules("bare")
        return fingerprint() is None
    if op == "probe" and JOB is None:
        JOB = lab.POOL.submit(execute_probe, q[1], q[2])
        return True
    if op == "poll" and JOB is not None:
        if JOB.done():
            job, JOB = JOB, None
            return job.result()
        return None
    raise ValueError("unsupported request")


if __name__ == "__main__":
    lab.request = command
    lab.rules("drop")
    while True:
        try:
            lab.serve()
        except Exception:
            traceback.print_exc()
        finally:
            MANAGED, SIGNATURE, JOB = False, None, None
            lab.rules("drop")
        time.sleep(2)
