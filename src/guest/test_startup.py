"""Offline startup-guard tests. Every guest command is simulated."""

import contextlib
import json
import os
from pathlib import Path
import shlex
import stat
import tempfile
import types
import unittest
from unittest.mock import Mock, patch

if os.name == "nt":
    from test_windows_compat import prepare_import

    prepare_import()

import kernel
import startup


def plan():
    return {
        "target": {"id": "{01234567-89ab-cdef-0123-456789abcdef}", "name": "test-target",
                   "base_path": "D:\\WSL\\Target", "version": 2},
        "cgroup_ns": "cgroup:[4026534269]",
        "cgroup_root": "25:386884",
        "boot_id": "01234567-89ab-cdef-0123-456789abcdef",
        "guest": "172.28.83.138",
        "ingress": "172.28.80.1:43771",
        "origins": [],
        "system_dns": "10.255.255.254",
        "cookie": 0x12345678,
    }


class StartupTests(unittest.TestCase):
    def setUp(self):
        self.p = plan()
        self.k = vars(kernel)
        stack = contextlib.ExitStack()
        self.addCleanup(stack.close)
        base = Path(stack.enter_context(tempfile.TemporaryDirectory()))
        self.script = base / "guard" / "killswitch.sh"
        self.unit = base / "units" / startup.SERVICE
        self.commands = []
        self.tables = {False: {}, True: {}}
        self.enabled = False
        self.active = False
        self.dropins = ""
        self.fail_step = None
        self.unsafe = None
        self.guard = Mock()
        self.write = Mock(side_effect=self.write_file)
        self.private = Mock(return_value=None)
        stack.enter_context(patch.dict(os.environ, WSL_DISTRO_NAME="test-target"))
        stack.enter_context(patch.multiple(
            kernel, KILLSWITCH_DIRECTORY=str(self.script.parent), KILLSWITCH_SCRIPT=str(self.script),
            KILLSWITCH_UNIT=str(self.unit), guard=self.guard, guest_lock=contextlib.nullcontext,
            run=self.run_guest, write_owned_file=self.write, nft_json=self.private,
            shared_firewall=lambda ipv6: self.tables[ipv6]))
        self.path = Mock(wraps=os.path)
        self.path.islink.side_effect = lambda path: self.enabled and ".requires" in path
        self.path.samefile.side_effect = lambda link, unit: Path(unit) == self.unit
        stack.enter_context(patch.object(startup, "os", types.SimpleNamespace(
            path=self.path, lstat=self.lstat, environ=os.environ, replace=os.replace, unlink=os.unlink)))

    def lstat(self, path):
        info = os.lstat(path)
        mode = stat.S_IFDIR | 0o755 if stat.S_ISDIR(info.st_mode) else (
            stat.S_IFREG | (0o755 if Path(path) == self.script else 0o644))
        if Path(path) == self.unsafe:
            mode = stat.S_IFLNK | 0o777
        return types.SimpleNamespace(st_mode=mode, st_uid=0, st_size=info.st_size, st_nlink=1)

    def write_file(self, path, content, mode):
        Path(path).parent.mkdir(exist_ok=True)
        if str(path).startswith(f"{self.fail_step}.startup-"):
            Path(path + ".tmp").write_bytes(b"partial")
            raise OSError("write interrupted")
        Path(path).write_bytes(content.encode("ascii"))

    def apply_policy(self):
        policy = json.loads(self.script.read_text().splitlines()[2][2:])
        for tool, tables in policy.items():
            for table, spec in tables.items():
                self.tables[tool.startswith("ip6")][table] = {
                    "chains": dict.fromkeys(spec["chains"], "-"),
                    "rules": [shlex.split(line) for line in spec["hooks"]] + [
                        ["-A", name, *shlex.split(rule)]
                        for name, rules in spec["chains"].items() for rule in rules],
                }

    def run_guest(self, args):
        self.commands.append(args)
        command = args[1]
        if command == self.fail_step:
            raise kernel.Failure("simulated failure")
        if args[0] == "systemctl":
            if command == "show":
                return f"LoadState=loaded\nFragmentPath={self.unit}\nDropInPaths={self.dropins}\n"
            if command == "is-enabled":
                return "enabled\n" if self.enabled else "disabled\n"
            if command == "is-active":
                kernel.require(self.active, "inactive")
            elif command in ("enable", "disable"):
                self.active = self.enabled = command == "enable"
            else:
                self.assertIn(command, ("daemon-reload", "list-unit-files"))
        else:
            self.assertEqual(args[0], str(self.script))
            if command in ("--rebind", "--once"):
                self.apply_policy()
            elif command == "--remove":
                self.assertFalse(self.active)
                self.tables = {False: {}, True: {}}
            elif command == "--check":
                self.assertTrue(all(self.tables.values()))
            else:
                self.fail("unexpected command")
        return ""

    def test_drop_only_dual_stack_before_network_and_timesync(self):
        startup.arm(self.k, self.p)
        source = self.script.read_text()
        self.assertTrue(kernel.killswitch_owned(self.p))
        self.assertTrue(source.endswith(kernel.KILLSWITCH_RUNNER))
        policy = json.loads(source.splitlines()[2][2:])
        self.assertEqual(set(policy), {"iptables-nft", "ip6tables-nft"})
        for tool, tables in policy.items():
            ipv6 = tool.startswith("ip6")
            chain = kernel.killswitch_chain(self.p, ipv6)
            loopback = "::1/128" if ipv6 else "127.0.0.0/8"
            self.assertEqual(tables["filter"]["chains"][chain],
                             [f"-d {loopback} -o lo -j RETURN", "-j DROP"])
            self.assertEqual(tables["filter"]["chains"][chain + "F"], ["-j DROP"])
            self.assertEqual(tables["mangle"]["chains"][chain + "M"], ["-j DROP"])
            self.assertIn("-A FORWARD ! -i eth0 ", tables["mangle"]["hooks"][0])
            self.assertIn("-A OUTPUT -m cgroup --path / ", tables["filter"]["hooks"][0])
        self.assertNotIn("DNAT", str(policy))
        self.assertNotIn("REPLY", str(policy))
        unit = self.unit.read_text()
        self.assertIn(f"ExecStartPre={self.script} --rebind", unit)
        self.assertIn("DefaultDependencies=no", unit)
        for key in ("Before=", "RequiredBy="):
            line = next(line for line in unit.splitlines() if line.startswith(key))
            for name in ("sysinit.target", "network-pre.target", "docker.service", "systemd-timesyncd.service"):
                self.assertIn(name, line)
        self.assertTrue(self.enabled and self.active)

    def test_real_runner_rebinds_and_replaces_startup_policy_atomically(self):
        startup.arm(self.k, self.p)
        runner = {"__name__": "test_boot"}
        exec(compile(self.script.read_bytes(), str(self.script), "exec"), runner)
        transaction = runner["transaction"]
        for tool, tables in startup._policy(self.k, self.p).items():
            permanent = kernel.killswitch_tables(self.p, {}, tool.startswith("ip6"))
            for table, spec in tables.items():
                saved = "\n".join([f":{name} - [0:0]" for name in spec["chains"]]
                                  + spec["hooks"] + [f"-A {name} {rule}"
                                    for name, rules in spec["chains"].items() for rule in rules])
                self.assertEqual(transaction(table, spec, saved), "")
                if table == "filter":
                    rebind = transaction(table, spec, saved, rebind=True)
                    self.assertIn("-D OUTPUT", rebind)
                    self.assertIn("-I OUTPUT 1", rebind)
                    self.assertEqual(rebind.count("COMMIT"), 1)
                update = transaction(table, permanent[table], saved)
                self.assertEqual(update.count("COMMIT"), 1)
                self.assertNotIn("-D OUTPUT", update)
                self.assertIn("-j DROP", update)

    def test_controller_can_install_permanent_guard_without_an_unprotected_remove(self):
        startup.arm(self.k, self.p)
        startup.arm(self.k, self.p)
        self.assertEqual(self.write.call_count, 2)
        new = dict(self.p, cgroup_root="25:44523", cgroup_ns="cgroup:[4026534300]",
                   guest="172.28.83.139", ingress="172.28.80.1:43981",
                   ipv6={"guest": "2001:db8:1::2", "ingress": "[fe80::1%2]:43771"})
        startup.verify(self.k, new)
        self.guard.assert_called_with(new)
        self.assertEqual([cmd[1] for cmd in self.commands[-3:]], ["--check", "--rebind", "--check"])
        kernel.install_killswitch(new)
        self.assertTrue(self.active)
        self.assertTrue(kernel.killswitch_owned(new))
        self.assertIn("DNAT", self.script.read_text())
        self.assertFalse(any(args[1] in ("--remove", "disable") for args in self.commands))
        with self.assertRaises(kernel.Failure):
            startup.disarm(self.k, self.p)
        self.assertTrue(self.active)

    def test_verify_checks_new_identity_and_service_before_rebind(self):
        startup.arm(self.k, self.p)
        self.commands.clear()
        self.guard.side_effect = kernel.Failure("cgroup_root_changed")
        with self.assertRaisesRegex(kernel.Failure, "cgroup_root_changed"):
            startup.verify(self.k, self.p)
        self.guard.side_effect = None
        for field, value in (("active", False), ("enabled", False), ("dropins", "foreign.conf"),
                             ("fail_step", "--check")):
            with self.subTest(field=field), patch.object(self, field, value):
                with self.assertRaises(kernel.Failure):
                    startup.verify(self.k, self.p)
        self.path.islink.side_effect = lambda path: "sysinit.target.requires" not in path
        with self.assertRaisesRegex(kernel.Failure, "missing_dependency"):
            startup.verify(self.k, self.p)
        self.assertNotIn([str(self.script), "--rebind"], self.commands)

    def test_explicit_stop_of_old_plan_and_repeated_stop(self):
        startup.arm(self.k, self.p)
        self.guard.side_effect = kernel.Failure("boot_changed")
        with patch.dict(os.environ, WSL_DISTRO_NAME="renamed-target"):
            with self.assertRaisesRegex(kernel.Failure, "distribution_name_changed"):
                startup.verify(self.k, self.p)
            startup.disarm(self.k, self.p)
        startup.disarm(self.k, self.p)
        self.assertFalse(self.script.exists() or self.unit.exists() or self.active)
        self.assertEqual(self.commands.count([str(self.script), "--remove"]), 1)

    def test_interrupted_writes_and_partial_arm_are_recoverable(self):
        for step in (str(self.script), str(self.unit), "daemon-reload", "--rebind", "enable", "--check"):
            with self.subTest(step=step):
                with patch.object(self, "fail_step", step), self.assertRaises((kernel.Failure, OSError)):
                    startup.arm(self.k, self.p)
                startup.disarm(self.k, self.p)
                self.assertFalse(self.active or self.script.exists() or self.unit.exists())
                self.assertFalse(list(self.unit.parent.parent.rglob("*.startup-*")))
        startup.arm(self.k, self.p)
        with patch.object(self, "fail_step", "--remove"), self.assertRaises(kernel.Failure):
            startup.disarm(self.k, self.p)
        self.assertTrue(self.unit.exists() and self.script.exists())
        startup.disarm(self.k, self.p)

    def test_foreign_owner_symlink_or_modified_script_is_never_executed(self):
        startup.arm(self.k, self.p)
        self.commands.clear()
        for action in (startup.arm, startup.verify, startup.disarm):
            for other in (dict(self.p, cookie=9),
                          dict(self.p, target=dict(self.p["target"], base_path="D:\\Other"))):
                with self.assertRaises(kernel.Failure):
                    action(self.k, other)
            for path in (self.script.parent, self.script, self.unit):
                with patch.object(self, "unsafe", path), self.assertRaises(kernel.Failure):
                    action(self.k, self.p)
        self.script.write_bytes(self.script.read_bytes().replace(b"DROP", b"PASS", 1))
        with self.assertRaises(kernel.Failure):
            startup.disarm(self.k, self.p)
        self.assertTrue(self.active)
        self.assertEqual(self.commands, [])

    def test_foreign_rules_and_active_private_table_are_never_removed(self):
        name = kernel.killswitch_chain(self.p)
        self.tables[False]["filter"] = {"chains": {name: "-"}, "rules": []}
        with self.assertRaisesRegex(kernel.Failure, "collision"):
            startup.arm(self.k, self.p)
        self.tables[False].clear()
        startup.arm(self.k, self.p)
        self.commands.clear()
        self.private.return_value = []
        with self.assertRaisesRegex(kernel.Failure, "private_rules_present"):
            startup.disarm(self.k, self.p)
        self.private.return_value = None
        self.tables[False]["filter"]["rules"].append(["-A", name, "-j", "ACCEPT"])
        with self.assertRaisesRegex(kernel.Failure, "chain_drift"):
            startup.disarm(self.k, self.p)
        self.assertEqual(self.commands, [])

    def test_scoped_or_wrong_distribution_cannot_arm(self):
        scoped = dict(self.p, origins=["172.28.80.1:43772"])
        del scoped["system_dns"]
        with self.assertRaisesRegex(kernel.Failure, "managed_mode"):
            startup.arm(self.k, scoped)
        with patch.dict(os.environ, WSL_DISTRO_NAME="another-target"), self.assertRaises(kernel.Failure):
            startup.arm(self.k, self.p)
        self.assertFalse(self.write.called)


if __name__ == "__main__":
    unittest.main()
