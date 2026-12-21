"""One unprivileged test per process. Do not inherit any proxy setting."""
import http.client
import ipaddress
import json
import os
from pathlib import Path
import re
import runpy
import socket
import ssl
import struct
import sys

DNS = "192.0.2.53"
BASE = Path(__file__).resolve().parent


def exit_address(host):
    paths = {"my.ippure.com": "/v1/info", "api.ipify.org": "/?format=json"}
    conn = http.client.HTTPSConnection(host, timeout=12, context=ssl.create_default_context())
    try:
        conn.connect()
        peer = conn.sock.getpeername()[0]
        conn.request("GET", paths[host], headers={"Connection": "close"})
        response = conn.getresponse()
        if response.status != 200:
            raise ValueError("exit status")
        address = ipaddress.IPv4Address(json.loads(response.read(32768))["ip"])
        print(peer, address)
    finally:
        conn.close()


STUN_COOKIE = 0x2112A442


def stun_request():
    return struct.pack("!HHI", 1, 0, STUN_COOKIE) + os.urandom(12)


def stun():
    request = stun_request()
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
        s.settimeout(5)
        s.connect(("stun.cloudflare.com", 3478))
        peer = s.getpeername()[0]
        s.send(request)
        packet = s.recv(2048)
    kind, size, magic = struct.unpack("!HHI", packet[:8])
    if (kind, size, magic, packet[8:20]) != (0x101, len(packet)-20, STUN_COOKIE, request[8:20]):
        raise ValueError("invalid response")
    p = 20
    while p + 4 <= len(packet):
        key, length = struct.unpack_from("!HH", packet, p)
        p += 4
        if key == 0x20 and length == 8 and packet[p:p+2] == b"\0\1":
            print(peer, ipaddress.IPv4Address(struct.unpack_from("!I", packet, p+4)[0] ^ STUN_COOKIE))
            return
        p += (length + 3) & ~3
    raise ValueError("no mapped IPv4")


def main():
    action, arg = sys.argv[1:3]
    if action in ("dns_tcp", "dns_udp"):
        if not re.fullmatch(r"wpl-[a-f0-9]{8}-(?:tcp|udp)\.example\.com", arg):
            raise ValueError("invalid test name")
        runpy.run_path(str(BASE / "dns_probe.py"),
                       init_globals={"server": DNS, "name": arg, "tcp": action == "dns_tcp"})
    elif action == "https":
        if not re.fullmatch(r"[a-zA-Z0-9.-]{1,253}", arg):
            raise ValueError("invalid host")
        runpy.run_path(str(BASE / "https_probe.py"), init_globals={"name": arg})
    elif action == "exit":
        exit_address(arg)
    elif action == "stun":
        stun()
    elif action in ("raw_tcp", "raw_udp", "witness_tcp", "witness_udp", "alt_dns"):
        # Reuse the last positive probe's destination without a DNS lookup.
        # This distinguishes loss of the transport from mere DNS failure.
        tcp = action.endswith("tcp")
        if action.startswith("witness"):
            dest = ("10.203.254.1", 46740)
        elif action == "alt_dns":
            dest = ("192.0.2.54", 53)
        else:
            ip = ipaddress.IPv4Address(arg)
            if not (ip.is_global or ip in ipaddress.ip_network("198.18.0.0/15")):
                raise ValueError("invalid address")
            dest = (str(ip), 443 if tcp else 3478)
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM if tcp else socket.SOCK_DGRAM) as s:
            s.settimeout(2)
            try:
                s.connect(dest)
                if not tcp:
                    s.send(stun_request() if action == "raw_udp" else b"hv-check")
                    s.recv(64)
                print("reached")
            except OSError:
                print("blocked")
    else:
        raise ValueError("unsupported probe")


if __name__ == "__main__":
    main()
