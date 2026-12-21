"""Run via SSH on the test guest. Never include an address in the report."""

import hashlib
import ipaddress
import json
import os
import socket
import struct
import subprocess
import time
import urllib.request


def exact(stream, count):
    data = bytearray()
    while len(data) < count:
        chunk = stream.recv(count - len(data))
        if not chunk:
            raise EOFError()
        data.extend(chunk)
    return bytes(data)


def dns(protocol):
    name = f"wpl-{os.urandom(4).hex()}-{protocol}.example.com"
    labels = [s.encode() for s in name.split(".")]
    question = b"".join(bytes([len(s)]) + s for s in labels) + b"\0\0\1\0\1"
    ident = os.urandom(2)
    query = ident + struct.pack("!5H", 256, 1, 0, 0, 0) + question
    tcp = protocol == "tcp"
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM if tcp else socket.SOCK_DGRAM) as stream:
        stream.settimeout(12)
        stream.connect(("192.0.2.53", 53))
        if tcp:
            stream.sendall(struct.pack("!H", len(query)) + query)
            data = exact(stream, int.from_bytes(exact(stream, 2), "big"))
        else:
            stream.send(query)
            data = stream.recv(65535)
    if not (
        len(data) >= len(query)
        and data[:2] == ident
        and data[2] & 0xFA == 0x80
        and data[3] & 15 in (0, 3)
        and data[4:6] == b"\0\1"
        and data[12:len(query)].lower() == question
    ):
        raise ValueError("invalid DNS response")
    return data[3] & 15


def https():
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open("https://api.ipify.org", timeout=12) as response:
        if response.status != 200:
            raise ValueError("HTTPS")
        ip = ipaddress.IPv4Address(response.read(64).decode().strip())
    return hashlib.sha256(ip.packed).hexdigest()


def ordinary_udp():
    peer = socket.gethostbyname("stun.cloudflare.com")
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.settimeout(4)
        sock.connect((peer, 3478))
        sock.send(struct.pack("!HHI", 1, 0, 0x2112A442) + os.urandom(12))
        try:
            sock.recv(2048)
        except (TimeoutError, ConnectionRefusedError, ConnectionResetError, PermissionError):
            return "blocked"
    return "received"


def main():
    result = {}
    for key, operation in [
        ("dns_tcp", lambda: dns("tcp")),
        ("dns_udp", lambda: dns("udp")),
        ("system_dns", lambda: bool(socket.gethostbyname("api.ipify.org"))),
        ("exit_digest", https),
        ("udp", ordinary_udp),
        ("zone", lambda: subprocess.check_output(
            ["timedatectl", "show", "-p", "Timezone", "--value"], text=True, timeout=5
        ).strip()),
    ]:
        start = time.monotonic()
        try:
            result[key] = operation()
        except Exception as exc:
            result[key + "_error"] = type(exc).__name__
        result[key + "_ms"] = round(1000 * (time.monotonic() - start))
    print(json.dumps(result))


if __name__ == "__main__":
    main()
