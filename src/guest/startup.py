"""Temporary deny-only policy for the target's timezone restart."""

import json
import os
import secrets
import shlex
import stat


SERVICE = "wsl-proxyctl-killswitch.service"
DEPENDENTS = "sysinit.target network-pre.target docker.service docker.socket systemd-timesyncd.service"


def _policy(kernel, plan):
    # Share chain names, hooks, and the watchdog with the permanent guard.
    # The transition then replaces chain contents in place. Even a previous
    # DNAT using this cookie must fail until Windows installs the new policy.
    policy = {}
    for ipv6, tool in ((False, "iptables-nft"), (True, "ip6tables-nft")):
        tables = kernel["killswitch_tables"](plan, {}, ipv6)
        for spec in tables.values():
            for name in spec["chains"]:
                spec["chains"][name] = ["-j DROP"]
        loopback = "::1/128" if ipv6 else "127.0.0.0/8"
        output = kernel["killswitch_chain"](plan, ipv6)
        tables["filter"]["chains"][output].insert(0, f"-d {loopback} -o lo -j RETURN")
        policy[tool] = tables
    return policy


def _files(kernel, plan, policy):
    marker = kernel["killswitch_id"](plan)
    # The registered target and cookie survive a WSL restart. The boot ID,
    # cgroup, guest IP, resolver and Windows ingress need not survive it.
    owner = kernel["plan_digest"]({"target": plan["target"], "cookie": plan["cookie"]})
    script = kernel["KILLSWITCH_SCRIPT"]
    source = ("#!/usr/bin/python3 -I\n"
              f"MARKER = {marker!r}\n"
              f"# {json.dumps(policy, separators=(',', ':'))}\n"
              f"# startup {owner}\n" + kernel["KILLSWITCH_RUNNER"])
    # Before= orders the rebind. RequiredBy= also fails the dependent jobs
    # if the pre-start command cannot establish both packet filters.
    unit = f"""# {marker}
# startup {owner}
[Unit]
Description=WSL proxy startup network guard
DefaultDependencies=no
After=local-fs.target systemd-modules-load.service
Before={DEPENDENTS} network.target shutdown.target
Conflicts=shutdown.target

[Service]
Type=simple
ExecStartPre={script} --rebind
ExecStart={script}
Restart=always
RestartSec=1

[Install]
RequiredBy={DEPENDENTS}
"""
    return [(script, source, 0o755), (kernel["KILLSWITCH_UNIT"], unit, 0o644)]


def _inventory(kernel, files):
    """Authenticate both files before writing, executing, or deleting either."""
    require = kernel["require"]
    found = set()
    for path, expected, mode in files:
        directory = os.path.dirname(path)
        while directory:
            if os.path.lexists(directory):
                info = os.lstat(directory)
                require(stat.S_ISDIR(info.st_mode) and info.st_uid == 0 and not info.st_mode & 0o022,
                        "startup_unsafe_directory")
            parent = os.path.dirname(directory)
            if parent == directory:
                break
            directory = parent
        if not os.path.lexists(path):
            continue
        info = os.lstat(path)
        require(stat.S_ISREG(info.st_mode) and info.st_uid == 0 and info.st_nlink == 1
                and stat.S_IMODE(info.st_mode) == mode and info.st_size == len(expected),
                "startup_guard_owner_mismatch")
        with open(path, "rb") as handle:
            require(handle.read(len(expected) + 1) == expected.encode("ascii"),
                    "startup_guard_owner_mismatch")
        found.add(path)
    return found


def _check_chains(kernel, plan, policy, owned):
    # These tables are shared by WSL distributions. A matching name alone
    # never authorizes flushing somebody else's chain, even on a retry.
    reserved = kernel["killswitch_chains"](f"{plan['cookie']:08x}")
    require = kernel["require"]
    for tool, tables in policy.items():
        ipv6 = tool == "ip6tables-nft"
        require(kernel["nft_json"](kernel["private_family"](ipv6), kernel["private_name"](plan)) is None,
                "startup_private_rules_present")
        for table, view in kernel["shared_firewall"](ipv6).items():
            spec = tables.get(table, {}) if owned else {}
            chains = spec.get("chains", {})
            for name in reserved.intersection(view["chains"]):
                require(name in chains and view["chains"][name] == "-", "startup_guard_chain_collision")
                require([rule[2:] for rule in view["rules"] if rule[1] == name]
                        == [shlex.split(line) for line in chains[name]], "startup_guard_chain_drift")
            hooks = [shlex.split(line) for line in spec.get("hooks", [])]
            for rule in view["rules"]:
                if rule[1] not in chains and reserved.intersection(rule):
                    require(rule in hooks, "startup_guard_hook_collision")


def _service(kernel, active):
    run = kernel["run"]
    result = run(["systemctl", "show", "--all", "--property=LoadState,FragmentPath,DropInPaths",
                  SERVICE])
    properties = dict(line.split("=", 1) for line in result.splitlines() if "=" in line)
    kernel["require"](properties.get("LoadState") == "loaded"
                      and properties.get("FragmentPath") == kernel["KILLSWITCH_UNIT"]
                      and properties.get("DropInPaths") == "", "startup_unexpected_service")
    if active:
        kernel["require"](run(["systemctl", "is-enabled", SERVICE]).strip() == "enabled",
                          "startup_guard_not_enabled")
        # A single surviving symlink is enough for is-enabled, even if the
        # sysinit dependency needed for early boot was removed.
        unit = kernel["KILLSWITCH_UNIT"]
        for name in DEPENDENTS.split():
            link = os.path.join(os.path.dirname(unit), name + ".requires", SERVICE)
            kernel["require"](os.path.islink(link) and os.path.samefile(link, unit),
                              "startup_guard_missing_dependency")
        run(["systemctl", "is-active", "--quiet", SERVICE])


def _prepare(kernel, plan, current=True):
    kernel["validate"](dict(operation="precheck", plan=plan, protocol=None, peer=None))
    kernel["require"](plan.get("system_dns") is not None, "startup_needs_managed_mode")
    if current:
        kernel["require"](os.environ.get("WSL_DISTRO_NAME") == plan["target"]["name"],
                          "distribution_name_changed")
        kernel["guard"](plan)
    policy = _policy(kernel, plan)
    files = _files(kernel, plan, policy)
    found = _inventory(kernel, files)
    _check_chains(kernel, plan, policy, bool(found))
    return files, found


def _write_missing(kernel, files, found):
    for path, contents, mode in files:
        if path not in found:
            # A killed arm must not strand the fixed .tmp path also used by
            # the permanent installer. A unique staging name can never be
            # executed as the service, even if the process is killed mid-write.
            kernel["require"](not os.path.lexists(path + ".tmp"), "startup_guard_staging_collision")
            staging = path + ".startup-" + secrets.token_hex(16)
            try:
                kernel["write_owned_file"](staging, contents, mode)
                kernel["require"](not os.path.lexists(path), "startup_guard_owner_mismatch")
                os.replace(staging, path)
            finally:
                for leftover in (staging, staging + ".tmp"):
                    try:
                        os.unlink(leftover)
                    except FileNotFoundError:
                        pass
    kernel["require"](len(_inventory(kernel, files)) == len(files), "startup_guard_incomplete")


def arm(kernel, plan):
    """Called after the host has durably recorded this pending takeover."""
    with kernel["guest_lock"]():
        files, found = _prepare(kernel, plan)
        run = kernel["run"]
        if kernel["KILLSWITCH_UNIT"] not in found:
            listed = run(["systemctl", "list-unit-files", "--type=service", "--no-legend", "--no-pager"])
            kernel["require"](not any(line.split()[:1] == [SERVICE] for line in listed.splitlines()),
                              "startup_unexpected_service")
        _write_missing(kernel, files, found)
        run(["systemctl", "daemon-reload"])
        _service(kernel, False)
        run([kernel["KILLSWITCH_SCRIPT"], "--rebind"])
        run(["systemctl", "enable", "--now", SERVICE])
        _service(kernel, True)
        run([kernel["KILLSWITCH_SCRIPT"], "--check"])


def verify(kernel, plan):
    """Use the new precheck's plan. Never trust the old cgroup after restart."""
    with kernel["guest_lock"]():
        files, found = _prepare(kernel, plan)
        kernel["require"](len(found) == len(files), "startup_guard_incomplete")
        _service(kernel, True)
        run, script = kernel["run"], kernel["KILLSWITCH_SCRIPT"]
        run([script, "--check"])
        # iptables-save prints --path / even if the old cgroup is gone.
        run([script, "--rebind"])
        run([script, "--check"])


def disarm(kernel, plan):
    """Explicit stop of a pending restart. Never remove a live takeover."""
    with kernel["guest_lock"]():
        files, found = _prepare(kernel, plan, current=False)
        if not found:
            return
        if kernel["KILLSWITCH_UNIT"] in found:
            kernel["run"](["systemctl", "daemon-reload"])
            _service(kernel, False)
        # A missing runner can be recreated from a proven startup unit.
        # A script-only interrupted arm needs no unit to remove its rules.
        if kernel["KILLSWITCH_SCRIPT"] not in found:
            _write_missing(kernel, files[:1], found)
        kernel["remove_killswitch"](plan)
        kernel["require"](not _inventory(kernel, files), "startup_guard_residual")
        _check_chains(kernel, plan, _policy(kernel, plan), False)
