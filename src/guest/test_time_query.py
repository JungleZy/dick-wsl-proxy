"""Offline checks of the guest installer and query handling."""
import datetime
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import time_config as config
import time_query as query


class QueryTests(unittest.TestCase):
    def setUp(self):
        self.now = datetime.datetime(
            2026, 7, 1, 0, 1, 2, 345678,
            tzinfo=datetime.timezone(datetime.timedelta(hours=5, minutes=45)),
        )
        clock = patch.object(query, "guest_now", return_value=(self.now, "Nepal Standard Time"))
        self.clock = clock.start()
        self.addCleanup(clock.stop)

    def test_cmd_preserves_local_date_and_centiseconds(self):
        for args, expected in [
            (["/d", "/s", "/C", "tzutil /G"], "Nepal Standard Time"),
            (["/c", "time", "/T"], "00:01"),
            (["/c", "date /t"], "2026-07-01"),
            (["/c", "echo", "%TIME%"], "00:01:02.34"),
            (["/c", "echo %date% %time%"], "2026-07-01 00:01:02.34"),
        ]:
            self.assertEqual(query.cmd_query(args), expected)

    def test_powershell_reads_a_named_zone(self):
        flags = ["-NoProfile", "-NonInteractive"]
        for expression in [
            "(Get-TimeZone).Id", "[System.TimeZoneInfo]::Local.Id",
            "Get-TimeZone | Select-Object -ExpandProperty Id", "Get-TimeZone | Select -Expand Id",
        ]:
            args = query.powershell_query(flags + ["-c", expression])
            self.assertEqual(args[:-1], flags + ["-Command"])
            self.assertEqual(args[-1], "[TimeZoneInfo]::FindSystemTimeZoneById('Nepal Standard Time').Id")
        self.assertTrue(query.powershell_query(["Get-TimeZone"])[-1].endswith("Time')"))
        self.assertEqual(query.powershell_query(["-c", "tzutil /g"])[-1], "'Nepal Standard Time'")

    def test_datetimeoffset_avoids_the_native_localdatetime_field(self):
        expr = query.powershell_query(["-c", "[DateTimeOffset]::Now"])[-1]
        self.assertIn(f"FromUnixTimeMilliseconds({int(self.now.timestamp() * 1000)})", expr)
        self.assertTrue(expr.endswith(".ToString('o')"))
        self.assertEqual(
            query.powershell_query(["-c", "Get-Date", "-Format", "yyyy-MM-dd HH:mm:ss zzz"]),
            query.powershell_query(["-c", "Get-Date -Format 'yyyy-MM-dd HH:mm:ss zzz'"]),
        )

    def test_each_query_recomputes_offset_including_dst_and_partial_hours(self):
        for minutes in [345, -480, -420, 0]:
            now = self.now.astimezone(datetime.timezone(datetime.timedelta(minutes=minutes)))
            self.clock.return_value = (now, "Test")
            for text in ["[DateTimeOffset]::Now.Offset.TotalMinutes",
                         "(Get-TimeZone).GetUtcOffset((Get-Date)).TotalMinutes",
                         "[TimeZoneInfo]::Local.GetUtcOffset([DateTime]::Now).TotalMinutes"]:
                self.assertEqual(query.powershell_query([text])[-1],
                                 f"[TimeSpan]::FromMinutes({minutes}).TotalMinutes")
            for text in ["Get-Date -Format o", "(Get-Date).ToString('o')",
                         'Get-Date -Format "yyyy-MM-dd HH:mm:ss zzz"']:
                expr = query.powershell_query(["-Command", text])[-1]
                self.assertIn(f"FromMinutes({minutes})", expr)
                self.assertIn(".ToString(", expr)
                self.assertNotIn(".DateTime.", expr)

    def test_scripts_operators_and_unrelated_invocations_pass_through(self):
        for args in [[], ["-"], ["-File", "Get-Date"], ["-EncodedCommand", "Get-Date"],
                     ["Get-Date -Format o -AsUTC"], ["Get-TimeZone -ListAvailable"],
                     ["Get-TimeZone; Get-Date"], ["Get-Date | Write-Host"],
                     ["Get-Date -Format 'o'; exit 7"], ['Get-Date -Format "$env:TZ"'],
                     ["-Command", "Get-Date > log"], ["Get-Date", "-Date", "2026-01-01"]]:
            self.assertIsNone(query.powershell_query(args), args)
        for args in [[], ["/k", "time /t"], ["/c", "echo %time% & echo hi"],
                     ["/c", "tzutil /s UTC"], ["/c", "time 10:30"]]:
            self.assertIsNone(query.cmd_query(args), args)
        self.clock.assert_not_called()

    def test_other_calls_exec_the_original_with_arguments_unchanged(self):
        for name, args in [
            ("powershell.exe", ["-File", "a b.ps1", ""]),
            ("pwsh.exe", ["-Command", "Write-Output 'Get-Date'"]),
            ("tzutil.exe", ["/?"]), ("cmd.exe", ["/c", "echo", "a b"]),
        ]:
            real = "/real/" + name
            with patch.object(query, "original", return_value=real), \
                    patch.object(query.os, "execv") as execute:
                query.main(name, args)
                execute.assert_called_once_with(real, [real, *args])
        self.clock.assert_not_called()

    def test_recognized_query_never_falls_through_on_a_changed_zone(self):
        self.clock.side_effect = ValueError("changed")
        with patch.object(query, "original", return_value="/real/program"), \
                patch.object(query.os, "execv") as execute:
            for name, args in [("cmd.exe", ["/c", "time /t"]), ("tzutil.exe", ["/g"]),
                               ("powershell.exe", ["Get-Date"])]:
                with self.assertRaises(ValueError):
                    query.main(name, args)
            execute.assert_not_called()


class InstallTests(unittest.TestCase):
    def test_verification_rejects_process_overrides_even_at_the_same_offset(self):
        with patch.object(config.os.path, "samefile", return_value=True), \
                patch.object(config.Path, "read_text", return_value="Etc/UTC\n"), \
                patch.dict(os.environ, TZ="Etc/GMT"):
            with self.assertRaisesRegex(SystemExit, "timezone_override"):
                config.check("Etc/UTC", b"", [])

    def test_shadowed_managed_command_is_detected_after_restart(self):
        with patch.object(config, "managed_link", return_value=True), \
                patch.object(config.shutil, "which", return_value="/elsewhere/tzutil.exe"):
            with self.assertRaisesRegex(SystemExit, "timezone_command_shadowed"):
                list(config.commands(verify=True))

    def test_unowned_file_is_untouched_even_if_other_names_are_available(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for name in ("tzutil.exe", "powershell.exe"):
                (root / name).write_bytes(b"MZ")
            local = root / "local"
            local.mkdir()
            owned_by_user = local / "powershell.exe"
            owned_by_user.write_bytes(b"original")
            with patch.object(config, "BIN", local), \
                    patch.object(config.shutil, "which",
                                 side_effect=lambda name, path: str(root / name) if (root / name).exists() else None):
                with self.assertRaisesRegex(SystemExit, "timezone_command_conflict"):
                    list(config.commands())
            self.assertEqual(owned_by_user.read_bytes(), b"original")
            self.assertEqual(list(local.iterdir()), [owned_by_user])

    def test_existing_command_is_found_after_all_copies_of_this_script(self):
        with patch.object(os, "get_exec_path", return_value=["first", "first", "second"]), \
                patch.object(os.path, "isfile", return_value=True), \
                patch.object(os, "access", return_value=True), \
                patch.object(os.path, "samefile", side_effect=lambda p, _: p.startswith("first")):
            self.assertEqual(query.original("cmd.exe"), os.path.join("second", "cmd.exe"))


if __name__ == "__main__":
    unittest.main()
