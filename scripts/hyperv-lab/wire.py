"""One isolated HV0 guest, a paired controller and a bounded request protocol."""
import hashlib
import hmac
import json
import secrets

PORT = 0xb694
SERVICE = f"{PORT:08x}-facb-11e6-bd58-64006a7986d3"
HOST = "10.203.254.1"
VM = "10.203.254.2"
INGRESS = 46739
WITNESS = 46740
DNS = "192.0.2.53"
TARGETS = {
    "tcp": ("198.51.100.21", 18081),
    "udp": ("198.51.100.22", 18082),
    "dns-tcp": (DNS, 53),
    "dns-udp": (DNS, 53),
}
ANSWER = "203.0.113.17"


class Channel:
    def __init__(self, sock, key, *, host):
        self.sock = sock
        self.reader = sock.makefile("rb")
        self.key = key
        self.seq = 0
        self.local, self.remote = (b"H", b"G") if host else (b"G", b"H")
        new = secrets.token_hex(32)
        if host:
            self.send(new)
            a, b = new, self.receive()
        else:
            a, b = self.receive(), new
            self.send(new)
        if not all(isinstance(v, str) and len(v) == 64 for v in (a, b)):
            raise ValueError("bad handshake")
        self.key = hmac.digest(key, b"HV0" + (a + b).encode(), hashlib.sha256)

    def mac(self, direction, raw):
        return hmac.digest(self.key, direction + self.seq.to_bytes(8, "big") + raw, "sha256").hex().encode()

    def send(self, data):
        raw = json.dumps(data, separators=(",", ":"), ensure_ascii=True).encode()
        if len(raw) > 8192:
            raise ValueError("oversize message")
        self.sock.sendall(self.mac(self.local, raw) + b" " + raw + b"\n")
        self.seq += 1

    def receive(self):
        packet = self.reader.readline(8260)
        if not packet.endswith(b"\n"):
            raise ConnectionError("lost lab channel")
        tag, raw = packet[:-1].split(b" ", 1)
        if not hmac.compare_digest(tag, self.mac(self.remote, raw)):
            raise ValueError("bad lab authentication")
        self.seq += 1
        return json.loads(raw)

    def close(self):
        self.reader.close()
        self.sock.close()
