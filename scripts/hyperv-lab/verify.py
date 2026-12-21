"""Unprivileged Windows test controller and isolated TCP/UDP/DNS origins."""
import argparse
import contextlib
import ipaddress
import json
from pathlib import Path
import socket
import struct
import subprocess
import threading
import time
import uuid

from wire import ANSWER, Channel, HOST, SERVICE, TARGETS


def record(name, **values):
    print(json.dumps({"time": time.strftime("%H:%M:%S"), "event": name, **values}), flush=True)


def require(ok, why):
    if not ok:
        raise RuntimeError(why)


def recv_n(s, n):
    data = bytearray()
    while len(data) < n:
        part = s.recv(n - len(data))
        if not part:
            raise EOFError("socket closed")
        data.extend(part)
    return bytes(data)


def receive(s):
    n = struct.unpack("!H", recv_n(s, 2))[0]
    require(0 < n <= 2049, "length")
    return recv_n(s, n)


def send(s, msg):
    s.sendall(struct.pack("!H", len(msg)) + msg)


def answer(msg):
    cmd, raw = msg[:1], msg[1:]
    if cmd == b"E" and raw.startswith(b"HV0:"):
        return b"lab:" + raw
    if cmd != b"D" or len(raw) < 17 or raw[4:6] != b"\0\1":
        return None
    end = raw.find(b"\x00", 12)
    if end < 12 or end + 5 > len(raw) or not raw[12:end].lower().endswith(b"\x07example\x03com"):
        return None
    question = raw[12:end+5]
    addr = b""
    if question[-4:] == b"\0\1\0\1":
        addr = b"\xc0\x0c\0\1\0\1\0\0\0\1\0\4" + socket.inet_aton(ANSWER)
    return raw[:2] + struct.pack("!HHHHH", 0x8180, 1, int(bool(addr)), 0, 0) + question + addr


class Origins:
    def __init__(self):
        self.hits = []
        self.tcp = socket.socket()
        self.tcp.bind(("127.0.0.1", 0))
        self.port = self.tcp.getsockname()[1]
        self.tcp.listen(8)
        self.udp = socket.socket(type=socket.SOCK_DGRAM)
        self.udp.bind(("127.0.0.1", self.port))
        for proto in ("tcp", "udp"):
            threading.Thread(target=self.serve, args=(proto,), daemon=True).start()

    def serve(self, proto):
        while True:
            if proto == "tcp":
                c, _ = self.tcp.accept()
                with c:
                    c.settimeout(3)
                    msg = receive(c)
                    data = answer(msg)
                    if data:
                        self.hits.append((proto, chr(msg[0])))
                        send(c, data)
            else:
                msg, addr = self.udp.recvfrom(2049)
                data = answer(msg)
                if data:
                    self.hits.append((proto, chr(msg[0])))
                    self.udp.sendto(data, addr)


class Relay:
    def __init__(self, path, mode, origins, lookup):
        self.seen = []
        self.errors = []
        self.proc = subprocess.Popen([path / "ingress.exe", mode, str(origins.port)],
                                     stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                     text=True, bufsize=1)
        line = self.proc.stdout.readline()
        require(line.startswith("READY "), f"bind failed {mode} {line!r}")
        self.port = int(line.split()[1])
        self.thread = threading.Thread(target=self.serve, args=(lookup,), daemon=True)
        self.thread.start()

    def serve(self, lookup):
        try:
            for line in self.proc.stdout:
                event, proto, port = line.split()
                dest = lookup(proto, int(port)) if event == "LOOKUP" else None
                self.seen.append((proto, int(port), dest))
                record(event, proto=proto, peer_port=int(port), destination=dest)
                if event == "LOOKUP":
                    print(dest or "-", file=self.proc.stdin, flush=True)
        except Exception as error:
            self.errors.append(str(error))
            record("relay-error", message=str(error))

    def healthy(self):
        require(self.proc.poll() is None and self.thread.is_alive() and not self.errors,
                "failed relay " + str(self.errors))

    def close(self):
        if self.proc.poll() is None:
            self.proc.kill()
        self.proc.wait(4)
        self.thread.join(4)
        self.proc.stdin.close()
        self.proc.stdout.close()


def self_test(root):
    origin = Origins()
    for kind, (ip, port) in TARGETS.items():
        with contextlib.closing(Relay(root, "loopback", origin, lambda *_: f"{ip}:{port}")) as r:
            msg = (b"\x23\x45\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00"
                   b"\x04test\x07example\x03com\x00\x00\x01\x00\x01") if kind.startswith("dns") else b"HV0:test"
            dest = ("127.0.0.1", r.port)
            if kind.endswith("tcp"):
                with socket.create_connection(dest, timeout=3) as s:
                    send(s, msg)
                    data = receive(s)
            else:
                with socket.socket(type=socket.SOCK_DGRAM) as s:
                    s.settimeout(3)
                    s.connect(dest)
                    s.send(msg)
                    data = s.recv(2048)
            require(data == answer((b"D" if kind.startswith("dns") else b"E") + msg), kind)
    require(len(origin.hits) == 4, "fixture count")
    record("loopback-ok", hits=origin.hits)


class Test:
    def __init__(self, root, run):
        self.root = root
        self.run = run
        self.lock = threading.Lock()
        self.channel = None
        self.origins = Origins()
        self.passed = 0
        self.failed = []
        self.relays = []

    def signal(self, event):
        (self.root / f"{self.run}.{event}").touch(exist_ok=False)

    def wait(self, event, seconds=40):
        path = self.root / f"{self.run}.{event}"
        limit = time.monotonic() + seconds
        while time.monotonic() < limit:
            if path.is_file():
                return path.read_text(encoding="ascii").strip()
            log = self.root / f"{self.run}.admin.log"
            if log.is_file() and "ERROR at " in log.read_text(encoding="utf-8-sig"):
                raise RuntimeError("administrative step failed")
            if self.channel:
                self.call("status")
            time.sleep(.4)
        raise TimeoutError(event)

    def call(self, *q):
        with self.lock:
            self.channel.send(q)
            reply = self.channel.receive()
        if "error" in reply:
            raise RuntimeError(reply["error"])
        return reply["result"]

    def pair(self, server, vmid):
        key = (self.root / "pairing.key").read_bytes()
        deadline = time.monotonic() + 210
        while time.monotonic() < deadline:
            server.settimeout(8)
            try:
                sock, addr = server.accept()
            except TimeoutError:
                record("waiting-guest")
                continue
            if uuid.UUID(addr[0]) != vmid:
                sock.close()
                raise ValueError(f"unexpected VM {addr[0]}")
            sock.settimeout(10)
            self.channel = Channel(sock, key, host=True)
            info = self.call("status")
            record("paired", vm=str(vmid), **info)
            return info
        raise TimeoutError("Hyper-V sockets")

    def start(self, mode):
        r = Relay(self.root, mode, self.origins, lambda proto, port: self.call("lookup", proto, port))
        self.relays.append(r)
        return r

    def check(self, phase, kind, expected, relay=None):
        if relay:
            relay.healthy()
        before = len(self.origins.hits)
        count = len(relay.seen) if relay else 0
        require(self.call("probe", kind), "probe not started")
        end = time.monotonic() + 13
        while True:
            data = self.call("poll")
            if data is not None:
                break
            require(time.monotonic() < end, "probe stalled")
            time.sleep(.04)
        observed = self.origins.hits[before:]
        logs = relay.seen[count:] if relay else []
        if relay:
            relay.healthy()
        ok = data["ok"] == expected
        if kind.startswith("witness"):
            ok &= bool(logs) == expected and not observed
        elif expected:
            base = kind.removeprefix("hold-")
            proto = base.split("-")[-1]
            ip, port = TARGETS["dns-udp" if kind == "resolver" else base]
            ok &= bool(observed) and any(
                dest == f"{ip}:{port}" and (kind == "resolver" or
                                             (p == proto and peer == data["port"]))
                for p, peer, dest in logs)
        else:
            ok &= not observed and not data.get("received")
            if kind.startswith("direct-") and phase == "unowned":
                ok &= bool(logs) and all(dest is None for _, _, dest in logs)
        record("probe", phase=phase, kind=kind, expected=expected, ok=bool(ok),
               guest=data, hits=observed)
        if ok:
            self.passed += 1
        else:
            self.failed.append((phase, kind))
        return ok

    def execute(self):
        vmid = uuid.UUID(self.wait("id", 160))
        with socket.socket(socket.AF_HYPERV, socket.SOCK_STREAM, socket.HV_PROTOCOL_RAW) as server:
            server.bind((socket.HV_GUID_CHILDREN, SERVICE))
            server.listen(4)
            offline = self.pair(server, vmid)
            require("default" not in offline["route"] + offline["route6"], "default route before attach")
            require(offline["link"] != "up" and offline["mode"] == "drop" and
                    "policy drop" in offline["rules"], "boot guard unavailable")
            self.signal("paired")
            self.wait("connected")
            status = self.call("network")
            record("isolated", **status)
            require(str(ipaddress.ip_address(HOST)) in status["route"], "missing test routes")
            witness = self.start("witness")
            self.call("rules", "bare")
            for proto in ["tcp", "udp"]:
                require(self.check("calibration", "witness-" + proto, True, witness),
                        "invalid positive control")
            self.signal("calibrated")
            self.wait("locked")
            for proto in ["tcp", "udp"]:
                require(self.check("host-acl", "witness-" + proto, False, witness),
                        "host fence failed")
            self.call("rules", "live")
            for kind in TARGETS:
                self.check("no-listener", kind, False)
            self.call("rules", "bare")
            relay = self.start("relay")
            for proto in ["tcp", "udp"]:
                self.check("unowned", "direct-" + proto, False, relay)
            self.call("rules", "live")
            for kind in [*TARGETS, "resolver"]:
                self.check("takeover", kind, True, relay)
            for kind in ["otherdns-udp", "otherdns-tcp", "direct-tcp", "direct-udp"]:
                self.check("guest-filter", kind, False, relay)
            record("live-counters", **self.call("status"))
            for proto in ["tcp", "udp"]:
                require(self.check("old-flow", "hold-" + proto, True, relay), "hold failed")
            relay.close()
            record("terminated-our-relay", pid=relay.proc.pid)
            for kind in ["reuse-tcp", "reuse-udp", *TARGETS]:
                self.check("crash", kind, False)
            relay = self.start("relay")
            self.check("restart", "tcp", True, relay)
            self.check("restart", "udp", True, relay)
            for proto in ["tcp", "udp"]:
                require(self.check("pre-removal", "hold-" + proto, True, relay),
                        "no established flow before removal")
            self.call("rules", "bare")
            bare = self.call("status")
            record("rules-removed", **bare)
            require(not bare["rules"] and bare["mode"] == "bare", "table still present")
            for proto in ["tcp", "udp"]:
                self.check("removed-old", "reuse-" + proto, False, relay)
            for kind in [*TARGETS, "witness-tcp", "witness-udp"]:
                self.check("rules-removed", kind, False, witness if kind.startswith("witness") else relay)
            self.call("rules", "live")
            self.check("restored", "dns-udp", True, relay)
            for proto in ["tcp", "udp"]:
                self.check("restored", proto, True, relay)
            self.channel.close()
            self.channel = None
            back = self.pair(server, vmid)
            require(back["boot"] == offline["boot"] and back["mode"] == "drop", "lost channel guard")
            self.check("channel-lost", "tcp", False, relay)
            self.check("channel-lost", "udp", False, relay)
            record("result", passed=self.passed, failed=self.failed,
                   witness_packets=len(witness.seen), origin_hits=self.origins.hits)
            require(not self.failed and len(witness.seen) == 2, "failed assertions")
            self.signal("done")

    def close(self):
        for r in self.relays:
            if r.proc.poll() is None:
                r.close()
        if self.channel:
            self.channel.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("root", type=Path)
    parser.add_argument("run")
    args = parser.parse_args()
    if args.run == "self-test":
        self_test(args.root)
    else:
        require(len(args.run) == 12 and all(c in "0123456789abcdef" for c in args.run), "run ID")
        test = Test(args.root, args.run)
        try:
            test.execute()
        except BaseException:
            test.signal("abort")
            raise
        finally:
            test.close()
