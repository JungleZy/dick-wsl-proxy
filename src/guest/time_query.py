#!/usr/bin/python3 -IS
# wsl-proxyctl time-query v1
"""Answer standalone time queries made via the guest's PATH."""
import datetime
import os
import re
import sys
import time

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


def powershell_query(args):
    """Build a fixed native expression only for a complete read-only query."""
    flags = []
    while args and args[0].lower() in (
        "-noprofile", "-nop", "-nologo", "-nol", "-noninteractive", "-noni",
    ):
        flags.append(args[0])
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
        expression = "'" + guest_now()[1].replace("'", "''") + "'"
    elif zone:
        # Retain Windows localization for the zone's names and standard offset.
        identifier = guest_now()[1].replace("'", "''")
        expression = "[TimeZoneInfo]::FindSystemTimeZoneById('" + identifier + "')"
        if zone[1]:
            expression += "." + zone[1]
    elif offset := re.fullmatch(
        r"(?:\[(?:System\.)?DateTimeOffset\]::Now\.Offset|"
        r"(?:\(Get-TimeZone\)|\[(?:System\.)?TimeZoneInfo\]::Local)\.GetUtcOffset\("
        r"(?:\(Get-Date\)|\[(?:System\.)?DateTime\]::(?:Utc)?Now)\))"
        r"(\.(?:TotalHours|TotalMinutes))?", text, re.I | re.ASCII,
    ):
        minutes = int(guest_now()[0].utcoffset().total_seconds() / 60)
        expression = f"[TimeSpan]::FromMinutes({minutes})" + (offset[1] or "")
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
        minutes = int(now.utcoffset().total_seconds() / 60)
        millis = int(now.timestamp() * 1000)
        expression = (f"[DateTimeOffset]::FromUnixTimeMilliseconds({millis})"
                      f".ToOffset([TimeSpan]::FromMinutes({minutes}))")
        pattern = date[1] or date[3] or date[5]
        if pattern:
            expression += ".ToString('" + pattern + "')"
        elif "datetimeoffset" in text.lower():
            # The default view includes LocalDateTime in the Windows host zone.
            expression += ".ToString('o')"
        else:
            expression += ".DateTime"
    return flags + ["-Command", expression]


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
    elif name in ("powershell.exe", "pwsh.exe"):
        args = powershell_query(args) or args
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
