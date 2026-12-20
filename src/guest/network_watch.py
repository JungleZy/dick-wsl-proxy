"""One managed session's Docker link notifications. The host owns stdin."""

import errno
import json
import os
import select
import signal
import socket
import sys
import time


def bridges():
    # WSL shares the network namespace. A link (even a br-* link) is only
    # a wakeup, never evidence that Docker in this distribution owns it.
    return {name: index for index, name in socket.if_nameindex()
            if os.path.isdir("/sys/class/net/" + name + "/bridge")}


class Changes:
    # RTM_NEWLINK can precede publication in Docker's /networks response.
    # Bound probes of foreign bridges, including bridges in sibling distros.
    RETRY = (0.015, 0.035, 0.075, 0.15, 0.30, 0.60)

    def __init__(self, installed):
        self.installed = set(installed)
        self.links = {}
        self.snapshot = None
        self.replaced = False
        self.due = 0
        self.attempt = 0

    def observe(self, links, now):
        if self.links == links:
            return
        self.replaced = any(name in self.links and self.links[name] != index
                            for name, index in links.items())
        self.links = links
        self.attempt = 0
        self.due = now

    def reconcile(self, kernel, request, stopped):
        self.due = None
        try:
            networks = kernel["docker_networks"]()
        except kernel["Failure"]:
            # A transient error reading Docker is never an empty inventory.
            # Let the independent host protection check decide about loss.
            networks = None
        if networks is not None:
            if set(networks) != self.installed or (self.snapshot is not None and networks != self.snapshot):
                if stopped():
                    return
                # execute re-reads the owner, firewall and Docker inventory
                # under guest_lock. No event data is used to render rules.
                result = kernel["execute"](request, revoked=stopped)
                self.installed = set(result["synced"]["current"])
                self.replaced = False
            self.snapshot = networks
        # A custom name can be reused with a new subnet while the daemon
        # still reports the previous inventory for that name.
        caught_up = networks is not None and self.installed == self.links.keys() and not self.replaced
        if caught_up or self.attempt == len(self.RETRY):
            return
        self.due = time.monotonic() + self.RETRY[self.attempt]
        self.attempt += 1


def listen(links, kernel, request, changes):
    # A close or any further input revokes this one-shot bootstrap. Never
    # wait for a link while holding a guest lock or an open Docker request.
    def stopped():
        return bool(select.select([0], [], [], 0)[0])

    while True:
        wait = None if changes.due is None else max(0, changes.due - time.monotonic())
        ready = select.select([0, links], [], [], wait)[0]
        if 0 in ready:
            return
        if links in ready:
            try:
                # Coalesce the veth, master and state notifications for a
                # single change. Even on overflow, rescan actual interfaces.
                for _ in range(64):
                    links.recv(65536, socket.MSG_DONTWAIT)
            except OSError as error:
                if error.errno not in (errno.EAGAIN, errno.ENOBUFS):
                    raise
        if links in ready or changes.due is not None:
            changes.observe(bridges(), time.monotonic())
        if changes.due is not None and changes.due <= time.monotonic():
            changes.reconcile(kernel, request, stopped)


def main():
    signal.alarm(30)
    line = sys.stdin.buffer.readline(256 * 1024)
    if not line.endswith(b"\n"):
        return
    initial = json.loads(line)
    kernel = {"__name__": "wsl_proxy_network_watch"}
    exec(compile(initial["kernel"], "<embedded-kernel>", "exec"), kernel)
    request = dict(operation="sync_networks", plan=initial["plan"], protocol=None, peer=None)
    plan = kernel["validate"](request)
    kernel["require"](plan.get("system_dns") is not None, "networks_need_managed_mode")
    kernel["guard"](plan)
    changes = Changes(initial["installed"])
    with socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, socket.NETLINK_ROUTE) as links:
        links.bind((0, 1))  # RTMGRP_LINK. Subscribe before the first snapshot.
        signal.alarm(0)
        listen(links, kernel, request, changes)


if __name__ == "__main__":
    main()
