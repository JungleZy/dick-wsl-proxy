"""Controller-supplied installer and post-restart check, run via stdin."""
import os
from pathlib import Path
import shutil
import stat
import tempfile
import time

BIN = Path("/usr/local/bin")
HANDLER = Path("/usr/local/lib/wsl-proxy-time-query")
MARKER = b"#!/usr/bin/python3 -IS\n# wsl-proxyctl time-query v1\n"
NAMES = ("tzutil.exe", "cmd.exe", "powershell.exe", "pwsh.exe")


def require(condition, reason):
    if not condition:
        raise SystemExit(reason)


def managed_link(link):
    return link.is_symlink() and os.readlink(link) == str(HANDLER)


def commands(verify=False):
    # Only add names with an actual Windows executable behind them.
    search = os.pathsep.join(d for d in os.get_exec_path() if Path(d) != BIN)
    for name in NAMES:
        link = BIN / name
        if verify and managed_link(link):
            require(shutil.which(name) == str(link), "timezone_command_shadowed")
            yield link
            continue
        real = shutil.which(name, path=search)
        if not real:
            continue
        with open(real, "rb") as program:
            if program.read(2) != b"MZ":
                continue
        require(not os.path.lexists(link) or managed_link(link), "timezone_command_conflict")
        require(not verify, "timezone_command_missing")
        yield link


def trusted_directory(directory):
    # Never follow a redirected /usr/local directory onto a shared drive.
    for item in reversed((directory, *directory.parents)):
        if not os.path.lexists(item):
            item.mkdir(mode=0o755)
        info = item.lstat()
        require(stat.S_ISDIR(info.st_mode) and info.st_uid == 0 and not info.st_mode & 0o022
                and info.st_dev == os.stat("/").st_dev, "timezone_unsafe_directory")


def install(source, links):
    if not links and not os.path.lexists(HANDLER):
        return
    trusted_directory(BIN)
    trusted_directory(HANDLER.parent)
    if os.path.lexists(HANDLER):
        info = HANDLER.lstat()
        require(stat.S_ISREG(info.st_mode) and info.st_uid == 0 and not info.st_mode & 0o022,
                "timezone_command_conflict")
        with HANDLER.open("rb") as f:
            require(f.read(len(MARKER)) == MARKER, "timezone_command_conflict")
    # All links share a single atomic update. Leave foreign files alone,
    # including one created after the collision check.
    compile(source, str(HANDLER), "exec")
    created = []
    temp = None
    try:
        with tempfile.NamedTemporaryFile(dir=HANDLER.parent, delete=False) as f:
            temp = Path(f.name)
            f.write(source)
            os.fchmod(f.fileno(), 0o755)
        for link in links:
            if not managed_link(link):
                link.symlink_to(HANDLER)
                created.append(link)
        temp.replace(HANDLER)
        temp = None
    finally:
        if temp:
            for link in created:
                if managed_link(link):
                    link.unlink()
            temp.unlink()


def check(zone, source, links):
    require(os.path.samefile("/etc/localtime", "/usr/share/zoneinfo/" + zone)
            and Path("/etc/timezone").read_text().strip() == zone,
            "timezone_files_mismatch")
    # Two different zones may share today's offset. Check explicit TZ as well.
    require(os.environ.get("TZ", zone) in (zone, ":" + zone, ":/etc/localtime", "/etc/localtime"),
            "timezone_override")
    now = int(time.time())
    samples = (now, now + 182 * 86400)
    actual = [time.localtime(t).tm_gmtoff for t in samples]
    os.environ.pop("TZDIR", None)
    os.environ["TZ"] = ":/usr/share/zoneinfo/" + zone
    time.tzset()
    require(actual == [time.localtime(t).tm_gmtoff for t in samples], "timezone_offset_mismatch")
    if links:
        require(HANDLER.read_bytes() == source, "timezone_handler_changed")


def configure(zone, win_id, template, verify):
    path = Path("/usr/share/zoneinfo") / zone
    require(path.is_file() and Path("/usr/share/zoneinfo") in path.resolve().parents,
            "timezone_not_in_target")
    with path.open("rb") as f:
        require(f.read(4) == b"TZif", "timezone_not_in_target")
    source = template.replace("ZONES = None", "ZONES = " + repr((zone, win_id)), 1).encode()
    links = list(commands(verify))
    if links:
        require(win_id, "timezone_windows_mapping_missing")
    if verify:
        check(zone, source, links)
    else:
        install(source, links)
