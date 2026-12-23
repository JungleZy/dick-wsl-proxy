"""Executed as root only in a paired Ubuntu VM, after network activation."""
import ast
import json
import os
import pwd
import shutil
import subprocess
import sys
import tempfile
import traceback
from concurrent.futures import ThreadPoolExecutor, wait
from pathlib import Path

# The controller prepends the helper and its C source for isolated execution
# from stdin. Local tests import the same helper from this directory.
if "gpu_chrome" not in globals():
    from gpu.desktop import gpu_chrome
if "UbuntuDisplay" not in globals():
    from ubuntu_display import UbuntuDisplay


GOOGLE_SIGNER = "EB4C1BFD4F042F6DDDCCEC917721F63BD38B4796"
CHROME = "google-chrome-stable"
CHROME_ID = "google-chrome.desktop"
GHOSTTY_ID = "com.mitchellh.ghostty.desktop"
GHOSTTY_CONFIG = """font-family = JetBrains Mono
font-size = 13
window-padding-x = 10
window-padding-y = 8
window-padding-balance = true
scrollback-limit = 33554432
shell-integration = detect
"""
APT = [
    "apt-get", "-y", "-o", "DPkg::Lock::Timeout=180",
    "-o", "Acquire::Retries=2", "-o", "Acquire::http::Timeout=30",
    "-o", "Acquire::https::Timeout=30", "-o", "APT::Update::Error-Mode=any",
    "-o", "Dpkg::Options::=--force-confold",
]


def run(*args, capture=False, check=True, **kwargs):
    # Keep stdout exclusively for a small, fixed progress protocol.
    return subprocess.run(
        args, stdin=subprocess.DEVNULL, text=True, check=check,
        stdout=subprocess.PIPE if capture else sys.stderr, **kwargs
    )


def installed(package):
    result = run("dpkg-query", "-W", "-f=${db:Status-Status}", package,
                 capture=True, check=False)
    return result.returncode == 0 and result.stdout.strip() == "installed"


def install(*names):
    missing = [name for name in names if not installed(name)]
    if missing:
        run(*APT, "--no-remove", "--no-install-recommends", "install", *missing)


def edition():
    # A system service runs without DISPLAY even on a logged-in GNOME desktop.
    for directory in ("/usr/share/wayland-sessions", "/usr/share/xsessions"):
        if any(entry.is_file() for entry in Path(directory).glob("*.desktop")):
            return "desktop"
    if installed("ubuntu-desktop") or installed("ubuntu-desktop-minimal"):
        return "desktop"
    return "headless"


def login():
    if (os.geteuid() != 0 or not Path("/sys/bus/vmbus/devices").is_dir()
            or "wsl" in os.uname().release.lower()
            or not any(line in ("ID=ubuntu", 'ID="ubuntu"')
                       for line in Path("/etc/os-release").read_text().splitlines())):
        raise RuntimeError("expected a Hyper-V Ubuntu guest")
    account = json.loads(Path("/etc/hv0-login/account").read_text())
    user = pwd.getpwnam(account["user"])
    home = Path(user.pw_dir)
    if (not 1000 <= user.pw_uid < 60000 or account["uid"] != user.pw_uid
            or home != Path("/home") / user.pw_name
            or home.is_symlink() or home.stat().st_uid != user.pw_uid):
        raise RuntimeError("managed login changed")
    return user


def install_integration_tools(tools, channels):
    # On first installation these devices predate the systemd tags supplied by
    # the package. Its own postinst waits for the corresponding .device jobs,
    # so refresh just those devices as soon as dpkg has unpacked the rules.
    packages = ["linux-cloud-tools-common", *tools]
    if not channels or installed(packages[0]):
        install(*packages)
        return
    rules = [Path(f"/usr/lib/udev/rules.d/60-hv-{name}-daemon.rules") for name in channels]
    with ThreadPoolExecutor(max_workers=1) as pool:
        task = pool.submit(install, *packages)
        while not all(rule.is_file() for rule in rules):
            if wait([task], timeout=1).done:
                break
        if all(rule.is_file() for rule in rules):
            refresh_channels(channels)
        task.result()


def refresh_channels(channels):
    run("udevadm", "control", "--reload")
    for name in channels:
        device = f"/sys/devices/virtual/misc/vmbus!hv_{name}"
        run("udevadm", "trigger", "--action=add", "--settle", device)


def integrate():
    # Ubuntu supplies the synthetic NIC, disk, framebuffer and VMBus drivers
    # with its kernel. Do not unload them, replace the kernel or change routes.
    release = os.uname().release
    tools = []
    for base in ("linux-cloud-tools", "linux-tools"):
        exact = f"{base}-{release}"
        if installed(exact) or run("apt-cache", "show", exact, capture=True,
                                   check=False).returncode == 0:
            tools.append(exact)
        else:
            tools.append(f"{base}-virtual")
    # The kernel exposes only the integration channels enabled by the host.
    channels = [name for name in ("kvp", "vss")
                if Path(f"/dev/vmbus/hv_{name}").exists()]
    install_integration_tools(tools, channels)
    for name in channels:
        unit = f"hv-{name}-daemon.service"
        if run("systemctl", "is-active", "--quiet", unit, check=False).returncode:
            refresh_channels([name])
            run("systemctl", "start", unit)
            run("systemctl", "is-active", "--quiet", unit)


def as_login(user, configure):
    # Never follow links in the user's home with elevated privileges.
    pid = os.fork()
    if pid == 0:
        try:
            os.setgroups([])
            os.setgid(user.pw_gid)
            os.setuid(user.pw_uid)
            os.environ.update(HOME=user.pw_dir, USER=user.pw_name,
                              LOGNAME=user.pw_name, XDG_CONFIG_HOME=user.pw_dir + "/.config")
            os.chdir(user.pw_dir)
            configure()
        except Exception:
            traceback.print_exc()
            os._exit(1)
        os._exit(0)
    if os.waitpid(pid, 0)[1] != 0:
        raise RuntimeError("user configuration failed")


def write_new(path, contents):
    try:
        with path.open("x", encoding="utf-8") as output:
            output.write(contents)
    except FileExistsError:
        pass


def configure_terminal():
    if not Path("/usr/share/applications", GHOSTTY_ID).is_file():
        raise RuntimeError("Ghostty desktop entry missing")
    base = Path.home() / ".config"
    folder = base / "ghostty"
    folder.mkdir(parents=True, exist_ok=True)
    if not os.path.lexists(folder / "config"):
        write_new(folder / "config.ghostty", GHOSTTY_CONFIG)
    write_new(base / "xdg-terminals.list", GHOSTTY_ID + "\n")


def add_pinyin(value):
    # gsettings prints a typed empty list before the user's first GNOME login.
    sources = ast.literal_eval(value.strip().removeprefix("@a(ss) "))
    if not isinstance(sources, list) or not all(
            isinstance(item, tuple) and len(item) == 2
            and all(isinstance(part, str) for part in item) for item in sources):
        raise ValueError("unexpected GNOME input sources")
    pinyin = ("ibus", "libpinyin")
    if pinyin in sources:
        return None
    return (sources or [("xkb", "us")]) + [pinyin]


def configure_pinyin():
    # Write the login user's dconf database even when setup precedes GDM login.
    # Respect GNOME's active input method and shortcut preferences.
    runtime = Path("/run/user") / str(os.getuid())
    bus = runtime / "bus"
    prefix = []
    if bus.is_socket():
        os.environ.update(XDG_RUNTIME_DIR=str(runtime),
                          DBUS_SESSION_BUS_ADDRESS=f"unix:path={bus}")
    else:
        prefix = ["dbus-run-session", "--"]
    key = ["org.gnome.desktop.input-sources", "sources"]
    desired = add_pinyin(run("gsettings", "get", *key, capture=True).stdout)
    if desired is None:
        return
    run(*prefix, "gsettings", "set", *key, repr(desired))
    saved = run("gsettings", "get", *key, capture=True).stdout
    if ast.literal_eval(saved.strip().removeprefix("@a(ss) ")) != desired:
        raise RuntimeError("GNOME did not save the input sources")


def install_chrome():
    if installed(CHROME):
        return
    if run("dpkg", "--print-architecture", capture=True).stdout.strip() != "amd64":
        raise RuntimeError("Chrome requires amd64")
    install("gpg")
    # Restrict the initial download to Google's signed index. Do not add a
    # second permanent source alongside the one managed by the Chrome package.
    with tempfile.TemporaryDirectory(prefix="wpl-chrome-", dir="/var/tmp") as work:
        folder = Path(work)
        folder.chmod(0o755)
        home = folder / "gpg"
        home.mkdir(mode=0o700)
        key = folder / "signing-key.pub"
        run("curl", "--fail", "--silent", "--show-error", "--max-time", "90",
            "--retry", "2", "--proto", "=https", "-o", key,
            "https://dl.google.com/linux/linux_signing_key.pub")
        gpg = ["gpg", "--batch", "--homedir", home, "--no-auto-key-retrieve"]
        run(*gpg, "--import", key)
        ring = folder / "google.gpg"
        run(*gpg, "--output", ring, "--export", GOOGLE_SIGNER)
        if not ring.stat().st_size:
            raise RuntimeError("Google signing key not present")
        ring.chmod(0o644)
        source = folder / "chrome.list"
        source.write_text(f"deb [arch=amd64 signed-by={ring}] "
                          "https://dl.google.com/linux/chrome/deb/ stable main\n")
        source.chmod(0o644)
        options = [*APT, "-o", f"Dir::Etc::sourcelist={source}",
                   "-o", "Dir::Etc::sourceparts=-", "-o", "APT::Get::List-Cleanup=0"]
        run(*options, "update")
        run(*options, "download", CHROME, cwd=folder)
        package, = folder.glob("google-chrome-stable_*_amd64.deb")
        run(*APT, "--no-remove", "--no-install-recommends", "install", package)
    if not installed(CHROME):
        raise RuntimeError("Chrome installation incomplete")


def configure_browser():
    version = run("/usr/bin/google-chrome-stable", "--version", capture=True).stdout
    if not version.startswith("Google Chrome ") or not Path(
            "/usr/share/applications", CHROME_ID).is_file():
        raise RuntimeError("Chrome is not available")
    # GIO can update this user's associations without DISPLAY or a session bus.
    for mime in ("text/html", "application/xhtml+xml", "x-scheme-handler/http",
                 "x-scheme-handler/https"):
        run("gio", "mime", mime, CHROME_ID)
        default = run("gio", "mime", mime, capture=True).stdout.splitlines()
        if not default or not default[0].rstrip().endswith(CHROME_ID):
            raise RuntimeError(f"could not set {mime} default")


def remove_firefox():
    if run("pgrep", "-x", "firefox|firefox-bin", capture=True, check=False).returncode != 1:
        raise RuntimeError("close Firefox and retry")
    if shutil.which("snap"):
        snaps = run("snap", "list", capture=True).stdout.splitlines()
        if any(line.split()[:1] == ["firefox"] for line in snaps):
            # Preserve the profile even when automatic snap snapshots are disabled.
            run("snap", "save", "firefox")
            run("snap", "remove", "firefox")
    if installed("firefox"):
        # No autoremove, purge or removal of reverse dependencies.
        run("dpkg", "--remove", "firefox")


def main():
    os.environ.clear()
    os.environ.update(PATH="/usr/sbin:/usr/bin:/sbin:/bin", HOME="/root",
                      LC_ALL="C.UTF-8", DEBIAN_FRONTEND="noninteractive",
                      NEEDRESTART_MODE="l")
    os.umask(0o022)
    log = os.open("/var/log/wpl-ubuntu-setup.log",
                  os.O_WRONLY | os.O_CREAT | os.O_APPEND | os.O_NOFOLLOW, 0o600)
    os.dup2(log, 2)
    os.close(log)
    user = login()
    kind = edition()
    failed = []

    def stage(name):
        print(kind, name, flush=True)
        print(f"\n[{kind} {name}]", file=sys.stderr, flush=True)

    stage("packages")
    run(*APT, "update")
    install("ca-certificates", "curl", "git", "bash-completion", "tmux", "unzip")
    stage("integration")
    try:
        integrate()
    except Exception:
        traceback.print_exc()
        failed.append("integration")

    if kind == "desktop":
        if UbuntuDisplay.supported():
            stage("display")
            try:
                UbuntuDisplay(run, install, APT).setup()
                stage("display_ready")
            except Exception:
                traceback.print_exc()
                failed.append("display")

        stage("terminal")
        try:
            install("libgl1-mesa-dri", "fonts-jetbrains-mono", "fonts-noto-color-emoji",
                    "ghostty", "xdg-terminal-exec")
            as_login(user, configure_terminal)
        except Exception:
            traceback.print_exc()
            failed.append("terminal")

        stage("pinyin")
        try:
            install("ibus", "ibus-libpinyin", "ibus-gtk3", "ibus-gtk4",
                    "libglib2.0-bin", "gsettings-desktop-schemas", "dbus-daemon")
            as_login(user, configure_pinyin)
        except Exception:
            traceback.print_exc()
            failed.append("pinyin")

        stage("chrome")
        install("libglib2.0-bin", "procps")
        install_chrome()
        gpu_chrome()
        stage("defaults")
        as_login(user, configure_browser)
        stage("firefox")
        remove_firefox()

    if failed:
        stage(failed[0])
        sys.exit(1)
    stage("complete")


if __name__ == "__main__":
    main()
