"""Only for the disposable offline Ubuntu guest. No remote shell or public listener."""
import concurrent.futures
import os
from pathlib import Path
import secrets
import socket
import struct
import subprocess
import time
import traceback

import kernel
from wire import ANSWER, Channel, DNS, HOST, INGRESS, PORT, TARGETS, VM, WITNESS

BOOT = Path("/proc/sys/kernel/random/boot_id").read_text().strip()
KEY = Path("/opt/hv0/key").read_bytes()
TABLE = "hv0_lab"
MODE = "offline"
MARK = 0
POOL = concurrent.futures.ThreadPoolExecutor(max_workers=1)
JOB = None
HELD = {}


def run(*args, data=None, check=True):
    p = subprocess.run(args, input=data, capture_output=True, text=True, timeout=6)
    if check and p.returncode:
        raise RuntimeError(f"{args[0]} failed {p.returncode} {p.stderr[:450]}")
    return p.stdout.strip()


def interface():
    items = [p for p in Path("/sys/class/net").iterdir() if p.name != "lo"]
    if len(items) != 1 or not items[0].name.startswith("e"):
        raise RuntimeError("expected exactly one synthetic NIC")
    return items[0]


def status():
    nic = interface()
    return {"boot": BOOT, "kernel": os.uname().release, "nic": nic.name,
            "link": (nic / "operstate").read_text().strip(), "mode": MODE,
            "route": run("ip", "-4", "route"), "route6": run("ip", "-6", "route"),
            "rules": run("nft", "list", "table", "inet", TABLE, check=False)[:1800]}


def rules(mode):
    global MARK, MODE
    if mode not in {"bare", "drop", "live"}:
        raise ValueError("unknown mode")
    # Build one transaction and never touch a different table.
    old = run("nft", "list", "table", "inet", TABLE, check=False)
    script = f"delete table inet {TABLE}\n" if old else ""
    mark = secrets.randbelow(2**31-1) + 1
    if mode != "bare":
        script += f"table inet {TABLE} {{\n"
        if mode == "live":
            script += " chain redirect_lab { type nat hook output priority dstnat; policy accept;\n"
            for kind, (ip, port) in TARGETS.items():
                proto = kind.split("-")[-1]
                script += (f" ip daddr {ip} {proto} dport {port} counter ct mark set {mark} "
                           f"dnat ip to {HOST}:{INGRESS}\n")
            script += " }\n"
        script += ' chain filter_lab { type filter hook output priority filter; policy drop;\n oifname "lo" accept\n'
        if mode == "live":
            for proto in ("tcp", "udp"):
                script += f" ip daddr {HOST} {proto} dport {INGRESS} ct mark {mark} counter accept\n"
        script += " counter drop\n }\n chain no_forward { type filter hook forward priority filter; policy drop; }\n}\n"
    if script:
        run("nft", "-f", "-", data=script)
    MODE, MARK = mode, mark
    return mode


def network():
    dev = interface().name
    rules("drop")
    run("ip", "link", "set", dev, "up")
    for _ in range(50):
        if (interface() / "carrier").read_text().strip() == "1":
            break
        time.sleep(.08)
    else:
        raise RuntimeError("no carrier")
    run("ip", "-4", "address", "replace", VM + "/30", "dev", dev)
    # Route only the documentation networks to the lab, never a public default.
    for prefix in ("198.51.100.0/24", "192.0.2.0/24"):
        run("ip", "-4", "route", "replace", prefix, "via", HOST, "dev", dev)
    if run("ip", "-4", "route", "show", "default") or run("ip", "-6", "route", "show", "default"):
        raise RuntimeError("unexpected default route")
    run("resolvectl", "dns", dev, DNS)
    run("resolvectl", "domain", dev, "~example.com")
    run("resolvectl", "default-route", dev, "no")
    run("modprobe", "nf_conntrack_netlink")
    return status()


def lookup(proto, port):
    if proto not in {"tcp", "udp"} or type(port) is not int or not 0 < port <= 65535:
        raise ValueError("invalid lookup")
    if MODE != "live" or not run("nft", "list", "table", "inet", TABLE, check=False):
        return None
    own = kernel.Ownership({"guest": VM, "ingress": f"{HOST}:{INGRESS}",
                            "cookie": MARK, "system_dns": DNS, "origins": []})
    ct = kernel.Conntrack()
    try:
        return kernel.exact_queries(own, ct, [(proto, f"{VM}:{port}")])[0]
    finally:
        ct.close()


def recv_n(sock, count):
    buf = bytearray()
    while len(buf) < count:
        piece = sock.recv(count - len(buf))
        if not piece:
            raise ConnectionError("closed")
        buf.extend(piece)
    return bytes(buf)


def probe(kind):
    token = secrets.token_hex(6)
    if kind == "resolver":
        p = subprocess.run(["getent", "ahostsv4", token + ".example.com."],
                           capture_output=True, text=True, timeout=7)
        return {"ok": p.returncode == 0 and p.stdout.split()[:1] == [ANSWER],
                "via": "system", "code": p.returncode}
    operation, _, proto = kind.rpartition("-")
    if proto not in {"tcp", "udp"}:
        raise ValueError("bad protocol")
    if operation in {"direct", "witness"}:
        address = HOST, INGRESS if operation == "direct" else WITNESS
    elif operation == "otherdns":
        address = "192.0.2.54", 53
    else:
        address = TARGETS[kind if operation == "dns" else proto]
    message = b"HV0:" + token.encode()
    if operation in {"dns", "otherdns"}:
        tx = secrets.token_bytes(2)
        message = (tx + b"\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x0c" + token.encode()
                   + b"\x07example\x03com\x00\x00\x01\x00\x01")
    s = HELD.pop(proto, None) if operation == "reuse" else None
    if operation == "reuse" and s is None:
        raise ValueError("missing live flow")
    stream = proto == "tcp"
    result = {"ok": False, "connected": False, "received": 0}
    try:
        if s is None:
            s = socket.socket(socket.AF_INET, socket.SOCK_STREAM if stream else socket.SOCK_DGRAM)
            s.settimeout(2)
            s.connect(address)
        result.update(connected=True, port=s.getsockname()[1])
        if stream:
            s.sendall(struct.pack("!H", len(message)) + message)
            n = struct.unpack("!H", recv_n(s, 2))[0]
            data = recv_n(s, n)
        else:
            s.send(message)
            data = s.recv(1024)
        result["received"] = len(data)
        if operation in {"dns", "otherdns"}:
            result["ok"] = data[:2] == tx and data[2] & 128 != 0 and data[-4:] == socket.inet_aton(ANSWER)
        else:
            result["ok"] = data == b"lab:" + message
        if operation == "hold" and result["ok"]:
            HELD[proto] = s
            s = None
    except OSError as e:
        result["error"] = type(e).__name__
    finally:
        if s:
            s.close()
    return result


def request(q):
    global JOB
    op = q[0]
    if op == "status":
        return status()
    if op == "network":
        return network()
    if op == "rules":
        return rules(q[1])
    if op == "lookup":
        return lookup(*q[1:])
    if op == "probe" and JOB is None:
        JOB = POOL.submit(probe, q[1])
        return True
    if op == "poll" and JOB is not None:
        if not JOB.done():
            return None
        job, JOB = JOB, None
        return job.result()
    if op == "shutdown":
        rules("drop")
        run("systemctl", "--no-block", "poweroff")
        return True
    raise ValueError("unsupported request")


def serve():
    global JOB
    with socket.socket(socket.AF_VSOCK, socket.SOCK_STREAM) as sock:
        sock.settimeout(15)
        sock.connect((socket.VMADDR_CID_HOST, PORT))
        channel = Channel(sock, KEY, host=False)
        try:
            while True:
                q = channel.receive()
                try:
                    channel.send({"result": request(q)})
                except Exception as exc:
                    channel.send({"error": f"{type(exc).__name__}: {exc}"[:720]})
        finally:
            channel.close()
            for item in HELD.values():
                item.close()
            HELD.clear()
            JOB = None
            rules("drop")


if __name__ == "__main__":
    rules("drop")
    while True:
        try:
            serve()
        except Exception:
            traceback.print_exc()
            time.sleep(2)
