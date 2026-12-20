#!/usr/bin/env python3
"""Windows: python scripts/test-docker-udp-startup.py --controller PATH --distro NAME

Start a container on a fresh Docker bridge without waiting for enrollment.
Use the local Deno image and Cloudflare STUN. Each transaction has a separate
postrouting counter, independent of the availability of the remote server.
The managed and matches strings cover the same eight transactions in order,
alternating between a reused socket and a new socket. With --burst, send
all eight immediately on the same socket during proxy setup. A zero in managed
indicates a local delivery problem even if a later probe succeeds.
"""
import argparse
import concurrent.futures
import ipaddress
import json
import os
from pathlib import Path
import secrets
import socket
import struct
import subprocess
import sys
import time

IMAGE = "denoland/deno:alpine-2.9.0"
COOKIE = 0x2112A442
COUNT = 8


def run(*args, data=None, timeout=15):
    result = subprocess.run(args, input=data, capture_output=True, text=True, encoding="utf-8",
                            timeout=timeout)
    if result.returncode:
        # Forward only our own bounded diagnostics across the WSL boundary.
        if args[0] == "wsl.exe":
            for line in result.stderr.splitlines():
                if line.startswith("UDP acceptance failed:") and all(
                        c.isalnum() or c in " :-_" for c in line):
                    print(line[:100], file=sys.stderr)
        tool = args[0] if args[0] in ("docker", "systemctl", "nft", "wsl.exe") else "controller"
        raise RuntimeError(f"{tool} {args[1]} exit {result.returncode}")
    return result.stdout


def session(controller, distro):
    status = json.loads(run(controller, "rpc", data='{"command":"status"}\n'))
    s, = [r for r in status["sessions"] if r.get("active_target") == distro]
    protection = s["protection_check"]
    if not (s["phase"] == "forwarding_managed" and s["dns_managed"]
            and s["startup_verified"]["udp_supported"] and s["recent_exit"]["matches_residential"]
            and protection["target_running"] and protection["consecutive_failures"] == 0
            and 0 <= time.time() - protection["checked_unix_seconds"] < 30
            and not protection["lost"] and not protection["container_network_error"]):
        raise RuntimeError("A healthy managed session with a verified residential exit and UDP is required")
    gateway, port = s["ingress"].split(":")
    return (s["operation_generation"], int(s["config_generation"]), str(ipaddress.IPv4Address(gateway)),
            int(port), str(ipaddress.IPv4Address(s["recent_exit"]["ip"])))


def windows():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--controller", required=True, type=Path)
    parser.add_argument("--distro", required=True)
    parser.add_argument("--rounds", type=int, default=1, choices=range(1, 11))
    parser.add_argument("--burst", action="store_true")
    parser.add_argument("--named-bridge", action="store_true",
                        help="Reuse a custom interface name across newly created networks")
    parser.add_argument("--block-ingress", action="store_true",
                        help="Drop only the generated probes at the proxy ingress and require silence")
    args = parser.parse_args()
    controller = args.controller.resolve(strict=True)
    script = Path(__file__).read_text(encoding="utf-8")
    expected = session(controller, args.distro)
    bridge = "wp" + secrets.token_hex(6) if args.named_bridge else None
    passed = True
    for trial in range(args.rounds):
        if session(controller, args.distro) != expected:
            raise RuntimeError("Managed session changed")
        payload = f"PARAMS = {(*expected, args.burst, bridge, args.block_ingress)!r}\n" + script
        result = json.loads(run("wsl.exe", "-d", args.distro, "-u", "root", "--exec",
                                "/usr/bin/python3", "-I", "-u", "-", data=payload, timeout=100))
        print(f"round {trial + 1}", json.dumps(result, sort_keys=True), flush=True)
        if session(controller, args.distro) != expected:
            raise RuntimeError("Managed session changed")
        if result["blocked"] or result["wrong_exit"]:
            raise RuntimeError("Unexpected direct packet or wrong residential exit")
        passed &= result["managed"] == "1" * COUNT and result["matches"] == (
            "0" if args.block_ingress else "1") * COUNT
    return 0 if passed else 1


# Even-numbered probes share a socket. Each odd-numbered probe uses a fresh
# socket. Keep receiving asynchronously so one lost packet cannot delay later
# sends or shift the correspondence between transactions and results.
CLIENT = """
const [host, packets, burst] = await new Response(Deno.stdin.readable).json();
const sent = [], replies = [], sockets = [];
let closing = false;
function open() {
  const sock = Deno.listenDatagram({transport:"udp", hostname:"0.0.0.0", port:0});
  sockets.push(sock);
  (async () => {
    try {
      for await (const [buf, peer] of sock) {
        if (peer.hostname === host && peer.port === 3478 && replies.length < 32)
          replies.push(Array.from(buf.subarray(0, 2048)));
      }
    } catch (e) { if (!closing) throw e; }
  })();
  return sock;
}
const shared = open();
for (let i=0; i<packets.length; i++) {
  if (!burst && i && !(i%2)) await new Promise(resolve=>setTimeout(resolve, 1300));
  const sock = !burst && i%2 ? open() : shared;
  sent.push(Date.now());
  await sock.send(Uint8Array.from(packets[i]), {transport:"udp", hostname:host, port:3478});
}
await new Promise(resolve=>setTimeout(resolve, 4500));
closing = true;
for (const sock of sockets) sock.close();
console.log(JSON.stringify({sent, replies}));
"""


def mapped_address(packet):
    if len(packet) < 20 or packet[:2] != b"\x01\x01" or packet[4:8] != COOKIE.to_bytes(4):
        return None
    if int.from_bytes(packet[2:4]) + 20 != len(packet):
        return None
    offset = 20
    while offset + 4 <= len(packet):
        kind, size = struct.unpack_from("!HH", packet, offset)
        value = packet[offset + 4:offset + 4 + size]
        if kind in (1, 32) and size == len(value) == 8 and value[1] == 1:
            return str(ipaddress.IPv4Address(int.from_bytes(value[4:]) ^ (COOKIE if kind == 32 else 0)))
        offset += 4 + ((size + 3) & ~3)
    return None


def audit(table, mark, gateway, port, packets, block_ingress):
    # Match the transaction prefix after the UDP and STUN headers. Restrict
    # the extra drop rule to our own packets, leaving all other flows alone.
    lines = [f"create table inet {table}", f"table inet {table} {{", "chain verify {",
             'type filter hook postrouting priority 8; policy accept;',
             'meta l4proto != udp return']
    verdict = "drop" if block_ingress else "return"
    for index, packet in enumerate(packets):
        # Replies carry the same transaction ID. Count only binding requests.
        tag = f"@th,64,32 0x00010000 @th,128,64 0x{packet[8:16].hex()}"
        lines.append(f'oifname "eth0" ct status dnat ct mark {mark} ip daddr {gateway} udp dport {port} '
                     f'ct original proto-dst 3478 {tag} counter {verdict} comment "ok{index}"')
        lines.append(f'{tag} counter drop comment "block{index}"')
    run("nft", "-f", "-", data="\n".join(lines + ["}", "}", ""]))


def enrollment(mark, bridge):
    # Bound the time of registration by the last negative and first positive
    # sample. A packet sent between those samples has uncertain ordering.
    start = time.monotonic()
    missing = 0
    while time.monotonic() - start < 9:
        before = time.time_ns() // 1_000_000
        if bridge in run("nft", "list", "table", "ip", f"wpm2_{mark:08x}"):
            return missing, time.time_ns() // 1_000_000
        missing = before
        time.sleep(0.05)
    return missing, None


def guest(mark, gateway, port, expected, burst, bridge, block_ingress):
    os.environ["PATH"] = "/usr/sbin:/usr/bin:/sbin:/bin"
    os.environ["DOCKER_HOST"] = "unix:///var/run/docker.sock"
    os.environ.pop("DOCKER_CONTEXT", None)
    run("systemctl", "is-active", "--quiet", "wsl-proxyctl-killswitch")
    run("systemctl", "is-active", "--quiet", "docker")
    for family in ("ip", "ip6"):
        run("nft", "list", "table", family, f"wpm2_{mark:08x}")
    run("docker", "image", "inspect", IMAGE)
    host = socket.getaddrinfo("stun.cloudflare.com", 3478, socket.AF_INET, socket.SOCK_DGRAM)[0][4][0]
    if not ipaddress.IPv4Address(host).is_global or not (0 < mark < 2**32 and 0 < port < 65536):
        raise RuntimeError("Unexpected host or controller configuration")
    packets = [struct.pack("!HHI", 1, 0, COOKIE) + secrets.token_bytes(12) for _ in range(COUNT)]
    tag = "wpudptest" + secrets.token_hex(8)
    name = tag + "-client"
    data = json.dumps([host, [list(p) for p in packets], burst])
    network = None
    audit(tag, mark, gateway, port, packets, block_ingress)
    try:
        started = time.time_ns() // 1_000_000
        options = ["--opt", f"com.docker.network.bridge.name={bridge}"] if bridge else []
        if bridge and (Path("/sys/class/net") / bridge).exists():
            raise RuntimeError("Interface name already in use")
        network = run("docker", "network", "create", "--driver", "bridge", *options, tag).strip()
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            observed = pool.submit(enrollment, mark, bridge or "br-" + network[:12])
            raw = run("docker", "run", "--pull=never", "--rm", "--network", network, "--name", name,
                      "--cap-drop=ALL", "--read-only", "--entrypoint=deno", "-i", IMAGE, "eval",
                      "--unstable-net", CLIENT, data=data, timeout=30)
            missing, ready = observed.result()
        client = json.loads(raw)
        state = json.loads(run("nft", "-j", "list", "table", "inet", tag))
        counts = {rule["comment"]: next(e["counter"]["packets"] for e in rule["expr"] if "counter" in e)
                  for entry in state["nftables"] if "rule" in entry for rule in [entry["rule"]]
                  if "comment" in rule}
    finally:
        try:
            if network:
                subprocess.run(["docker", "rm", "-f", name], timeout=10, capture_output=True)
                run("docker", "network", "rm", network)
        finally:
            run("nft", "delete", "table", "inet", tag)
    transactions = {p[8:] for p in packets}
    received = set()
    wrong = 0
    for value in client["replies"]:
        packet = bytes(value)
        addr = mapped_address(packet)
        if addr and packet[8:20] in transactions:
            if addr == expected:
                received.add(packet[8:20])
            else:
                wrong += 1
    first = client["sent"][0]
    return dict(first_send_ms=first - started, registered_ms=ready - started if ready else None,
                registered_at_first="yes" if ready and ready < first else "no" if first < missing else "unknown",
                managed="".join(str(counts[f"ok{i}"]) for i in range(COUNT)),
                matches="".join(str(int(p[8:] in received)) for p in packets),
                blocked=sum(counts[f"block{i}"] for i in range(COUNT)), wrong_exit=wrong)


if __name__ == "__main__":
    try:
        if os.name == "nt":
            sys.exit(windows())
        if "PARAMS" not in globals():
            raise RuntimeError("Launch from Windows")
        print(json.dumps(guest(*PARAMS[1:])))
    except Exception as error:
        # Never echo addresses, the RPC response or socket errors.
        print("UDP acceptance failed:", str(error) if type(error) is RuntimeError else type(error).__name__,
              file=sys.stderr)
        sys.exit(1)
