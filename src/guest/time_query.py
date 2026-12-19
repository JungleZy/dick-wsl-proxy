#!/usr/bin/python3 -IS
# wsl-proxyctl time-query v1
"""Answer standalone time queries made via the guest's PATH."""
import datetime
import os
import re
import shlex
import sys
import time
from zoneinfo import ZoneInfo

# Replaced with two string literals by the installer.
ZONES = None


def original(name):
    # Use the caller's own PATH. Skip every occurrence of this script.
    for directory in os.get_exec_path():
        candidate = os.path.join(directory, name)
        if os.path.isfile(candidate) and os.access(candidate, os.X_OK):
            if not os.path.samefile(candidate, __file__):
                return candidate
    return None


def guest_now():
    zone, windows_id = ZONES
    # A stale Windows ID must never be combined with a different local zone.
    if not windows_id or not os.path.samefile("/etc/localtime", "/usr/share/zoneinfo/" + zone):
        raise ValueError("timezone changed")
    os.environ.pop("TZ", None)
    os.environ.pop("TZDIR", None)
    time.tzset()
    return datetime.datetime.now().astimezone(), windows_id


def cmd_query(args):
    while args and args[0].lower() in ("/d", "/s", "/q"):
        args = args[1:]
    if not args or args[0].lower() != "/c":
        return None
    command = " ".join(" ".join(args[1:]).lower().split())
    if command in ("tzutil /g", "tzutil.exe /g"):
        return guest_now()[1]
    formats = {
        "time /t": "%H:%M", "date /t": "%Y-%m-%d",
        "echo %time%": "%H:%M:%S.%f", "echo %date%": "%Y-%m-%d",
        "echo %date% %time%": "%Y-%m-%d %H:%M:%S.%f",
    }
    pattern = formats.get(command)
    if not pattern:
        return None
    result = guest_now()[0].strftime(pattern)
    return result[:-4] if pattern.endswith("%f") else result


def _offset_text(offset, colon=True):
    minutes = int(offset.total_seconds() / 60)
    sign = "+" if minutes >= 0 else "-"
    minutes = abs(minutes)
    hours, minutes = divmod(minutes, 60)
    return f"{sign}{hours:02d}{minutes:02d}" if not colon else f"{sign}{hours:02d}:{minutes:02d}"


def _format_dotnet_date(now, pattern):
    """Format the small, invariant DateTime subset accepted by the shim."""
    if pattern.lower() == "o":
        return now.strftime("%Y-%m-%dT%H:%M:%S.") + f"{now.microsecond:06d}0" + _offset_text(now.utcoffset())
    # The documented format is the only one that needs a .NET-specific token
    # translation. Keep the accepted alphabet intentionally narrow.
    if pattern == "yyyy-MM-dd HH:mm:ss zzz":
        return now.strftime("%Y-%m-%d %H:%M:%S ") + _offset_text(now.utcoffset())
    translated = pattern
    for source, target in (
        ("yyyy", "%Y"), ("MM", "%m"), ("dd", "%d"),
        ("HH", "%H"), ("mm", "%M"), ("ss", "%S"),
    ):
        translated = translated.replace(source, target)
    if "zzz" in translated:
        translated = translated.replace("zzz", _offset_text(now.utcoffset()))
    if any(token in translated for token in ("yyyy", "MM", "dd", "HH", "mm", "ss", "zzz")):
        return None
    try:
        return now.strftime(translated)
    except (ValueError, TypeError):
        return None


def _timezone_property(prop):
    now, windows_id = guest_now()
    if not prop or prop.lower() in ("id", "standardname", "daylightname"):
        return windows_id
    if prop.lower() == "displayname":
        return f"(UTC{_offset_text(now.utcoffset())}) {windows_id}"
    if prop.lower() == "baseutcoffset":
        offset = now.utcoffset()
        minutes = int(offset.total_seconds() / 60)
        sign = "-" if minutes < 0 else ""
        hours, remainder = divmod(abs(minutes), 60)
        return f"{sign}{hours:02d}:{remainder:02d}:00"
    if prop.lower() == "supportsdaylightsavingtime":
        try:
            zone = ZoneInfo(ZONES[0])
            first = datetime.datetime.now(zone)
            second = (first + datetime.timedelta(days=370)).utcoffset()
            first = first.utcoffset()
            return "True" if first != second else "False"
        except (KeyError, TypeError, ValueError):
            return "False"
    return None


def powershell_query(args):
    """Return output for a complete read-only time query.

    The answer is generated in the guest. This function deliberately never
    returns a PowerShell expression because executing the host interpreter
    would provide a direct network escape hatch.
    """
    while args and args[0].lower() in (
        "-noprofile", "-nop", "-nologo", "-nol", "-noninteractive", "-noni",
    ):
        args = args[1:]
    if args and args[0].lower() in ("-command", "-c"):
        args = args[1:]
    text = " ".join(args).strip()
    if not text or len(text) > 512:
        return None
    # The calling shell may already have removed the quotes around a format.
    if (len(args) == 3 and args[0].lower() == "get-date" and args[1].lower() == "-format"
            and re.fullmatch(r"[a-zA-Z0-9 _.:/+%-]+", args[2])):
        text = "Get-Date -Format '" + args[2] + "'"
    prop = r"(Id|DisplayName|StandardName|DaylightName|BaseUtcOffset|SupportsDaylightSavingTime)"
    zone = re.fullmatch(
        r"(?:Get-TimeZone|\(Get-TimeZone\)|\[(?:System\.)?TimeZoneInfo\]::Local)"
        r"(?:(?:\.|\s*\|\s*Select(?:-Object)?\s+-Expand(?:Property)?\s+)" + prop + r")?",
        text, re.I | re.ASCII,
    )
    if re.fullmatch(r"tzutil(?:\.exe)?\s+/g", text, re.I | re.ASCII):
        return guest_now()[1]
    elif zone:
        return _timezone_property(zone[1])
    elif offset := re.fullmatch(
        r"(?:\[(?:System\.)?DateTimeOffset\]::Now\.Offset|"
        r"(?:\(Get-TimeZone\)|\[(?:System\.)?TimeZoneInfo\]::Local)\.GetUtcOffset\("
        r"(?:\(Get-Date\)|\[(?:System\.)?DateTime\]::(?:Utc)?Now)\))"
        r"(\.(?:TotalHours|TotalMinutes))?", text, re.I | re.ASCII,
    ):
        minutes = int(guest_now()[0].utcoffset().total_seconds() / 60)
        value = minutes / 60 if offset[1] and offset[1].lower().endswith("hours") else minutes
        return f"{value:g}"
    else:
        date = re.fullmatch(
            r"(?:Get-Date|\(Get-Date\)|\[(?:System\.)?DateTime(?:Offset)?\]::Now)"
            r"(?:\s+-Format\s+(?:([a-z0-9_.:/+%-]+)|(['\"])([a-z0-9 _.:/+%-]+)\2)"
            r"|\.ToString\((['\"])([a-z0-9 _.:/+%-]+)\4\))?",
            text, re.I | re.ASCII,
        )
        if not date:
            return None
        now, _ = guest_now()
        pattern = date[1] or date[3] or date[5]
        if pattern:
            return _format_dotnet_date(now, pattern)
        elif "datetimeoffset" in text.lower():
            return _format_dotnet_date(now, "o")
        else:
            return now.strftime("%Y-%m-%d %H:%M:%S")


def cmd_powershell_args(args):
    """Return (program, args) when cmd /c directly launches PowerShell."""
    while args and args[0].lower() in ("/d", "/s", "/q"):
        args = args[1:]
    if not args or args[0].lower() != "/c" or len(args) < 2:
        return None
    command = args[1:]
    # Do not let cmd.exe become an indirect PowerShell launcher. The wrapper
    # only supports the fixed read-only queries below, so a mention anywhere
    # in the command line is rejected before the original cmd.exe is started.
    lowered = " ".join(command).lower()
    if "powershell" in lowered or re.search(r"(?<![a-z])pwsh(?![a-z])", lowered):
        direct = True
    else:
        direct = False
    if len(command) == 1:
        text = command[0].strip()
        if len(text) >= 2 and text[0] == text[-1] and text[0] in "\"'":
            text = text[1:-1].strip()
        match = re.fullmatch(
            r"[\"']?(powershell(?:\.exe)?|pwsh(?:\.exe)?)[\"']?(?:\s+(.*))?",
            text, re.I | re.S,
        )
        if not match:
            return ("powershell.exe", None) if direct else None
        rest = match[2] or ""
        if any(char in rest for char in "&|<>\n\r"):
            return (match[1], None)
        try:
            command = [match[1], *shlex.split(rest, posix=False)]
        except ValueError:
            return (match[1], None)
    if command[0].lower() not in ("powershell.exe", "powershell", "pwsh.exe", "pwsh"):
        return ("powershell.exe", None) if direct else None
    return command[0], command[1:]


def main(name, args):
    if name == "wsl-proxy-time-query" and args == ["--remove"]:
        if os.geteuid() != 0 or __file__ != "/usr/local/lib/wsl-proxy-time-query":
            return 1
        for program in ("tzutil.exe", "cmd.exe", "powershell.exe", "pwsh.exe"):
            link = "/usr/local/bin/" + program
            if os.path.islink(link) and os.readlink(link) == __file__:
                os.unlink(link)
        os.unlink(__file__)
        return 0
    program = original(name)
    if program is None:
        print(f"{name}: command not found", file=sys.stderr)
        return 127
    answer = None
    if name == "tzutil.exe" and len(args) == 1 and args[0].lower() == "/g":
        answer = guest_now()[1]
    elif name == "cmd.exe":
        answer = cmd_query(args)
        if answer is None:
            powershell = cmd_powershell_args(args)
            if powershell is not None:
                command, powershell_args = powershell
                if powershell_args is None:
                    print("wsl-proxyctl: unsupported PowerShell command", file=sys.stderr)
                    return 126
                answer = powershell_query(powershell_args)
                if answer is None:
                    print("wsl-proxyctl: unsupported PowerShell command", file=sys.stderr)
                    return 126
    elif name in ("powershell.exe", "pwsh.exe"):
        answer = powershell_query(args)
        if answer is None:
            print("wsl-proxyctl: unsupported PowerShell command", file=sys.stderr)
            return 126
    if answer is not None:
        sys.stdout.write(answer + ("" if name == "tzutil.exe" else "\r\n"))
        return 0
    # Preserve the Windows program's streams, argument boundaries and exit code.
    os.execv(program, [program, *args])


if __name__ == "__main__":
    try:
        sys.exit(main(os.path.basename(sys.argv[0]), sys.argv[1:]))
    except (OSError, ValueError):
        print("wsl-proxyctl: cannot confirm guest time zone or start Windows program", file=sys.stderr)
        sys.exit(1)
