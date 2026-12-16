"""Pure tests for the explicit kernel preparation helper.

These run without WSL: they cover the fixed module contract, the parsing of
kernel evidence, and the preparation flow with simulated guest commands.
"""

import io
import json
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from unittest.mock import patch

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import kernel_env


class BuiltinModules(unittest.TestCase):
    def test_reads_module_names_from_paths(self):
        text = (
            "kernel/net/netfilter/xt_cgroup.ko\n"
            "kernel/net/ipv4/netfilter/nf_nat.ko\n"
            "kernel/net/netfilter/xt_cgroup.modinfo\n"
            "\n"
        )
        self.assertEqual(
            kernel_env.builtin_names(text),
            {"xt_cgroup", "nf_nat"},
        )

    def test_normalizes_hyphenated_module_files(self):
        self.assertEqual(kernel_env.builtin_names("x/y/xt_foo-bar.ko\n"), {"xt_foo_bar"})


class TableNames(unittest.TestCase):
    def test_returns_sorted_valid_names_only(self):
        with tempfile.NamedTemporaryFile("w", delete=False, encoding="ascii") as handle:
            handle.write("nat\nfilter\nbad name\n\n")
            path = handle.name
        try:
            self.assertEqual(kernel_env.table_names(path), ["filter", "nat"])
        finally:
            os.unlink(path)

    def test_missing_proc_file_is_empty(self):
        self.assertEqual(kernel_env.table_names("/proc/does-not-exist-for-test"), [])


class Autoload(unittest.TestCase):
    def test_content_lists_the_proven_modules_under_a_header(self):
        text = kernel_env.autoload_content(["ip_tables", "xt_cgroup"])
        self.assertTrue(text.startswith("#"))
        self.assertIn("\nip_tables\nxt_cgroup\n", text)
        self.assertEqual(text.count("wsl-proxyctl"), 1)

    def test_rewriting_a_different_file_leaves_no_backup(self):
        # Decision 15: only the two files and the enable link, never a
        # .bak copy beside them.
        with tempfile.TemporaryDirectory() as directory:
            path = os.path.join(directory, "modules-load.d", "wsl-proxy.conf")
            os.makedirs(os.path.dirname(path))
            with open(path, "w", encoding="ascii") as handle:
                handle.write("# older content\nnf_nat\n")
            with patch.object(kernel_env, "AUTOLOAD", path):
                result = kernel_env.write_autoload(["xt_cgroup", "nf_nat"])
            self.assertTrue(result["written"])
            self.assertIsNone(result["backup"])
            self.assertEqual(os.listdir(os.path.dirname(path)), ["wsl-proxy.conf"])
            with open(path, encoding="ascii") as handle:
                self.assertEqual(handle.read(), kernel_env.autoload_content(["xt_cgroup", "nf_nat"]))

    def test_the_persistent_path_is_fixed(self):
        self.assertEqual(
            kernel_env.AUTOLOAD,
            "/etc/modules-load.d/wsl-proxy.conf",
        )

    def test_the_boot_unit_initializes_tables_without_output(self):
        self.assertEqual(
            kernel_env.BOOT_UNIT,
            "/etc/systemd/system/wsl-proxy-tables.service",
        )
        text = kernel_env.BOOT_UNIT_CONTENT
        self.assertIn("WantedBy=sysinit.target", text)
        self.assertIn("iptables-legacy -t nat -S", text)
        self.assertIn("StandardOutput=null", text)
        self.assertIn("StandardError=null", text)


class ModuleState(unittest.TestCase):
    def test_builtin_module_does_not_need_sysfs(self):
        self.assertEqual(
            kernel_env.module_state("xt_cgroup", {"xt_cgroup"}),
            "builtin",
        )
        self.assertIsNone(kernel_env.module_state("xt_cgroup", set()))


class NftCompat(unittest.TestCase):
    def prepare(self, *, present=False, builtin=False, available=True):
        # Only nft_compat may need loading. Do not touch the host kernel or files.
        loaded = set(kernel_env.MODULES)
        if not present:
            loaded.remove("nft_compat")
        commands = []

        def run(argv):
            commands.append(argv)
            if not available:
                return 1, "module missing"
            if argv == ["modprobe", "nft_compat"]:
                loaded.add("nft_compat")
            return 0, ""

        def read(path):
            if path.endswith("/osrelease"):
                return "test-kernel"
            if path.endswith("/modules.builtin") and builtin:
                return "kernel/net/netfilter/nft_compat.ko\n"
            if path.endswith("_tables_names"):
                return "filter\nnat\n"
            return ""

        output = io.StringIO()
        with (
            patch.object(kernel_env.os, "geteuid", return_value=0, create=True),
            patch.object(kernel_env.os, "readlink", return_value="net:[123]"),
            patch.object(kernel_env.os.path, "isdir", side_effect=lambda path: path.rsplit("/", 1)[-1] in loaded),
            patch.object(kernel_env.shutil, "which", return_value="modprobe"),
            patch.object(kernel_env, "read_text", side_effect=read),
            patch.object(kernel_env, "run", side_effect=run),
            patch.object(kernel_env, "write_autoload", side_effect=lambda modules: {"modules": modules}),
            patch.object(kernel_env, "write_boot_unit", return_value={}),
            redirect_stdout(output),
        ):
            kernel_env.main()
        return json.loads(output.getvalue()), commands

    def test_cold_module_is_checked_loaded_and_persisted(self):
        result, commands = self.prepare()
        self.assertEqual(commands, [["modprobe", "-n", "nft_compat"], ["modprobe", "nft_compat"]])
        self.assertEqual(result["modules_added"], ["nft_compat"])
        self.assertFalse(result["modules_failed"])
        self.assertIn("nft_compat", result["autoload"]["modules"])

    def test_unavailable_module_is_reported_and_not_persisted(self):
        result, commands = self.prepare(available=False)
        self.assertEqual(commands, [["modprobe", "-n", "nft_compat"]])
        self.assertEqual(result["modules_failed"], [
            {"module": "nft_compat", "reason": "not_available:module missing"}
        ])
        self.assertNotIn("nft_compat", result["autoload"]["modules"])

    def test_builtin_or_loaded_module_is_not_loaded_again(self):
        for state in ("present", "builtin"):
            with self.subTest(state=state):
                result, commands = self.prepare(**{state: True})
                self.assertEqual(commands, [])
                self.assertIn("nft_compat", result["modules_before"])
                self.assertFalse(result["modules_failed"])


class Reasons(unittest.TestCase):
    def test_reasons_are_bounded_and_single_line(self):
        self.assertEqual(kernel_env.printable("a\nb\tc"), "a b c")
        self.assertEqual(len(kernel_env.printable("x" * 400)), 160)
        self.assertNotIn("\x00", kernel_env.printable("a\x00b"))

    def test_empty_reason_is_empty(self):
        self.assertEqual(kernel_env.printable(""), "")


class Contract(unittest.TestCase):
    def test_module_contract_is_fixed_and_ordered(self):
        # `src/kernel_env.rs` rejects a response whose required modules differ,
        # so this list and order is a boundary, not an implementation detail.
        self.assertEqual(kernel_env.MODULES, (
            "ip_tables",
            "iptable_filter",
            "iptable_nat",
            "ip6_tables",
            "ip6table_filter",
            "ip6table_nat",
            "nft_compat",
            "xt_cgroup",
            "xt_connmark",
            "xt_conntrack",
            "xt_comment",
            "xt_mark",
            "xt_nat",
            "ipt_REJECT",
            "ip6t_REJECT",
        ))

    def test_only_filter_and_nat_are_registered(self):
        self.assertEqual(
            [(family, tables) for family, _, _, tables in kernel_env.TABLES],
            [("v4", ("filter", "nat")), ("v6", ("filter", "nat"))],
        )


if __name__ == "__main__":
    unittest.main()
