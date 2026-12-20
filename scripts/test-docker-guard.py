#!/usr/bin/env python3
"""Windows: python scripts/test-docker-guard.py --distro <running WSL2 distro>

Exercise the generated persistent guard with no redirect table and no proxy.
The lab, its temporary files and its dummy uplink live in private namespaces.
Requires Python 3.12+, iproute2, unshare and nft in the guest. No Docker daemon.
"""
import argparse
import concurrent.futures
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import threading
import time

BRIDGES = ("br-known", "br-fresh", "cold-custom")
SOURCES = (*BRIDGES, "host")
DESTINATIONS = (("192.0.2.8", "ip"), ("2001:db8:ffff::8", "ip6"))
PROBES = (("tcp", 443), ("tcp", 53), ("udp", 53), ("udp", 443))


def windows():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--distro", required=True)
    args = parser.parse_args()
    script = Path(__file__).resolve()
    # Render in the guest, where the kernel module probes see the actual
    # WSL kernel. Use the host checkout, including uncommitted edits.
    kernel = (script.parents[1] / "src" / "guest" / "kernel.py").read_text(encoding="utf-8")
    payload = f"KERNEL = {kernel!r}\n" + script.read_text(encoding="utf-8")
    return subprocess.run([
        "wsl.exe", "-d", args.distro, "-u", "root", "--exec",
        "/usr/bin/unshare", "--net", "--mount", "--propagation", "private",
        "/usr/bin/python3", "-I", "-u", "-",
    ], input=payload.encode(), timeout=90).returncode


def run(*args, data=None):
    return subprocess.run(args, text=True, input=data, check=True, timeout=10, stdout=subprocess.PIPE).stdout


def setup():
    # Refuse to run unless unshare actually gave us a fresh network stack.
    for kind in ("net", "mnt"):
        if os.path.samefile(f"/proc/self/ns/{kind}", f"/proc/1/ns/{kind}"):
            raise RuntimeError(f"Missing private {kind} namespace")
    if socket.if_nameindex() != [(1, "lo")]:
        raise RuntimeError("Unexpected network interfaces")
    os.environ["PATH"] = "/usr/sbin:/usr/bin:/sbin:/bin"
    run("mount", "-t", "sysfs", "sysfs", "/sys")
    run("mount", "-t", "tmpfs", "tmpfs", "/run")
    Path("/proc/sys/net/ipv4/ip_forward").write_text("1")
    Path("/proc/sys/net/ipv6/conf/all/forwarding").write_text("1")
    run("ip", "-batch", "-", data="""link set lo up
link add eth0 type dummy
link set eth0 up
addr add 192.0.2.2/24 dev eth0
addr add 2001:db8:ffff::2/64 dev eth0 nodad
""")
    for i, bridge in enumerate(BRIDGES, 1):
        run("ip", "netns", "add", bridge)
        run("ip", "-batch", "-", data=f"""link add {bridge} type bridge
link set {bridge} up
addr add 10.88.{i}.1/24 dev {bridge}
addr add fd88:{i}::1/64 dev {bridge} nodad
link add port{i} type veth peer name eth0 netns {bridge}
link set port{i} master {bridge} up
""")
        run("ip", "-n", bridge, "-batch", "-", data=f"""link set eth0 up
addr add 10.88.{i}.2/24 dev eth0
addr add fd88:{i}::2/64 dev eth0 nodad
route add default via 10.88.{i}.1
route add default via fd88:{i}::1
""")
    # Count packets on both sides of the guard. No rules change verdicts.
    rules = ["add table inet lab"]
    for phase, priority in (("before", -310), ("after", 310)):
        for hook in ("output", "forward"):
            rules.append(f"add chain inet lab {phase}_{hook} {{ type filter hook {hook} priority {priority}; }}")
        for source in SOURCES:
            chain = f"{phase}_output" if source == "host" else f"{phase}_forward"
            match = "" if source == "host" else f'iifname "{source}" '
            for address, family in DESTINATIONS:
                for protocol, port in PROBES:
                    label = f"{source}/{family}/{protocol}/{port}"
                    rules.append(f'add rule inet lab {chain} {match}oifname "eth0" {family} daddr {address} '
                                 f'{protocol} dport {port} counter comment "{label}"')
    run("nft", "-f", "-", data="\n".join(rules) + "\n")


def send(source, stop):
    if source != "host":
        with open("/run/netns/" + source, "rb") as namespace:
            os.setns(namespace.fileno(), os.CLONE_NEWNET)
    while not stop.is_set():
        for address, family in DESTINATIONS:
            af = socket.AF_INET if family == "ip" else socket.AF_INET6
            for protocol, port in PROBES:
                kind = socket.SOCK_STREAM if protocol == "tcp" else socket.SOCK_DGRAM
                with socket.socket(af, kind) as sock:
                    sock.setblocking(False)
                    if kind == socket.SOCK_STREAM:
                        sock.connect_ex((address, port))
                    else:
                        try:
                            sock.sendto(b"test", (address, port))
                        except PermissionError:
                            # A local OUTPUT drop returns EPERM to the sender.
                            # Both nft counters, not the errno, decide success.
                            if source != "host":
                                raise
        stop.wait(0.002)


def counters():
    result = {"before": {}, "after": {}}
    for item in json.loads(run("nft", "-j", "list", "table", "inet", "lab"))["nftables"]:
        if "rule" in item:
            rule = item["rule"]
            phase = rule["chain"].split("_")[0]
            result[phase][rule["comment"]] = rule["expr"][-1]["counter"]["packets"]
    return result


def measure(name, action, blocked):
    initial = counters()
    action()
    current = counters()
    for phase in current:
        totals = {k: v - initial[phase][k] for k, v in current[phase].items()}
        print(f"{name} {phase}: {len(totals)} paths, {sum(totals.values())} packets")
        if len(totals) != len(SOURCES) * len(DESTINATIONS) * len(PROBES):
            raise RuntimeError("Missing test counters")
        if blocked and phase == "after":
            return {k: v for k, v in totals.items() if v}
        missing = [k for k, v in totals.items() if v <= 0]
        if missing:
            raise RuntimeError(f"{name} {phase}: no traffic on {missing}")


def guest(kernel_source):
    setup()
    # A stand-in for existing Docker hooks. The guard must leave both
    # their contents and their relative order intact during churn.
    for tool in ("iptables-nft-restore", "ip6tables-nft-restore"):
        run(tool, "--noflush", data="""*filter
:DOCKER-USER - [0:0]
:DOCKER-FORWARD - [0:0]
-A FORWARD -j DOCKER-USER
-A FORWARD -j DOCKER-FORWARD
-A DOCKER-USER -j RETURN
COMMIT
""")

    def docker_hooks():
        for tool in ("iptables-nft-save", "ip6tables-nft-save"):
            lines = [line for line in run(tool, "-t", "filter").splitlines()
                     if line.startswith("-A ") and "DOCKER-" in line]
            if lines != ["-A FORWARD -j DOCKER-USER", "-A FORWARD -j DOCKER-FORWARD", "-A DOCKER-USER -j RETURN"]:
                raise RuntimeError(f"Unexpected Docker hooks in {tool}: {lines}")

    Path("/run/kernel.py").write_text(kernel_source, encoding="utf-8")
    sys.path.insert(0, "/run")
    import kernel

    plan = {"cookie": 0x12345678, "ingress": "192.0.2.1:43771", "system_dns": "10.255.255.254"}
    networks = {BRIDGES[0]: {"v4": ["10.88.1.0/24"], "v6": ["fd88:1::/64"]}}
    # Simulate a bridge that vanished before its route was withdrawn from
    # the controller's snapshot. Its subnet must never authorize eth0.
    stale = {"br-old": {"v4": ["192.0.2.0/24"], "v6": ["2001:db8:ffff::/64"]}}
    versions = [kernel.killswitch_script(plan, networks | extra) for extra in ({}, stale)]
    script = Path("/run/killswitch.sh")

    def apply(text):
        temp = script.with_suffix(".tmp")
        temp.write_text(text, encoding="ascii")
        temp.chmod(0o700)
        temp.replace(script)
        run(script, "--once")

    def refresh(sequence):
        for version in sequence:
            apply(versions[version])

    stop = threading.Event()
    with concurrent.futures.ThreadPoolExecutor(max_workers=len(SOURCES)) as pool:
        jobs = [pool.submit(send, src, stop) for src in SOURCES]
        try:
            measure("unprotected", lambda: time.sleep(0.5), False)
            apply(versions[0])
            cases = {
                "guard only": lambda: time.sleep(0.2),
                "unchanged refresh x5": lambda: refresh([0] * 5),
                "bridge add/remove x5": lambda: refresh([1, 0] * 5),
                "service rebind": lambda: run(script, "--rebind"),
                "after withdrawal": lambda: time.sleep(0.2),
            }
            failures = {}
            for name, action in cases.items():
                leaks = measure(name, action, True)
                run(script, "--check")
                docker_hooks()
                if leaks:
                    failures[name] = leaks
            run(script, "--remove")
            docker_hooks()
            if "WPLK" in run("nft", "list", "ruleset"):
                raise RuntimeError("Residual guard rules after removal")
            measure("removed", lambda: time.sleep(0.2), False)
        finally:
            stop.set()
            for job in jobs:
                job.result()
    if failures:
        raise RuntimeError(f"Packets reached the dummy uplink: {failures}")
    print("PASS: no direct packets while protected")


if __name__ == "__main__":
    if os.name == "nt":
        sys.exit(windows())
    if "KERNEL" not in globals():
        sys.exit("Run from Windows Python with --distro")
    guest(KERNEL)
