"""Offline installer. The controller supplies all bytes via the paired SSH relay."""
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

os.environ.update(PATH="/usr/sbin:/usr/bin:/sbin:/bin", LC_ALL="C")
os.umask(0o022)


def run(*cmd):
    return subprocess.check_output(cmd, stdin=subprocess.DEVNULL,
                                   stderr=subprocess.DEVNULL, text=True).strip()


def require(ok):
    if not ok:
        raise RuntimeError("unsupported GPU-P configuration")


def write(path, data, mode=0o755):
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as f:
        f.write(data.encode())
        os.fchmod(f.fileno(), mode)
    os.replace(f.name, path)


def receive(stream, directory, files):
    for name, size, _ in files:
        require(name in ("kernel", "artifacts.vhd") or
                re.fullmatch(r"lib[a-zA-Z0-9_.+-]+\.so(?:\.\d+)*", name))
        require(0 < size <= 1024**3)
        with (directory / name).open("xb") as output:
            while size:
                chunk = stream.read(min(1024 * 1024, size))
                require(chunk)
                output.write(chunk)
                size -= len(chunk)


def install_modules(tmp, version):
    source = tmp / "modules"
    source.mkdir()
    run("mount", "-t", "ext4", "-o", "loop,ro,noload,nodev,nosuid,noexec",
        tmp / "artifacts.vhd", source)
    try:
        tree = source / version / "modules"
        require((tree / "modules.builtin").is_file())
        dest = Path("/lib/modules") / version
        require(not dest.is_symlink())
        if not dest.exists():
            shutil.copytree(tree, tmp / "tree", symlinks=True)
            os.rename(tmp / "tree", dest)
        run("depmod", "-a", version)
        for mod in ("nf_conntrack_netlink", "nft_fib_inet", "bridge", "br_netfilter",
                    "hv_sock", "hyperv_fb", "hv_balloon", "overlay"):
            run("modprobe", "-S", version, "-n", mod)
    finally:
        run("umount", source)


def desktop_integration():
    write("/etc/systemd/user-generators/80-wpl-gpu", """#!/bin/sh
# GNOME Remote Desktop 50.2 crashes on its EGL thread when forced onto D3D12.
# Keep the compositor and clients on the GPU. Only the RDP bridge uses Mesa software.
grep -qw wpl_gpu=1 /proc/cmdline || exit 0
dir="$1/gnome-remote-desktop-handover.service.d"
mkdir -p "$dir" || exit 1
cat >"$dir/80-wpl-gpu.conf" <<'WPL'
[Service]
Environment=GALLIUM_DRIVER=llvmpipe LIBGL_ALWAYS_SOFTWARE=1
UnsetEnvironment=MESA_D3D12_DEFAULT_ADAPTER_NAME LD_LIBRARY_PATH
WPL
""")
    write("/usr/local/libexec/wpl-gpu-chrome", """#!/bin/sh
if [ -n "$DISPLAY" ] && [ -n "$WAYLAND_DISPLAY" ] && [ -c /dev/dxg ] &&
    grep -qw wpl_gpu=1 /proc/cmdline; then
    set -- --ozone-platform=x11 "$@"
fi
exec /usr/bin/google-chrome-stable "$@"
""")
    gpu_chrome()


def graphics(tmp, driver, version):
    base = Path("/usr/lib/wsl")
    for directory in (base, base / "lib", base / "drivers", base / "drivers" / driver):
        require(not directory.is_symlink())
        directory.mkdir(exist_ok=True)
    for file in tmp.glob("lib*.so*"):
        target = "lib" if file.name in ("libd3d12.so", "libd3d12core.so", "libdxcore.so") else "drivers/" + driver
        os.replace(file, base / target / file.name)
    # Neither native Ubuntu nor a machine copied from this disk inherits GPU
    # environment variables. GDM and GNOME start their own user managers.
    write("/etc/systemd/user-environment-generators/80-wpl-gpu", f"""#!/bin/sh
grep -qw wpl_gpu=1 /proc/cmdline && [ -c /dev/dxg ] || exit 0
echo GALLIUM_DRIVER=d3d12
echo MESA_D3D12_DEFAULT_ADAPTER_NAME=Intel
echo LD_LIBRARY_PATH=/usr/lib/wsl/lib:/usr/lib/wsl/drivers/{driver}
""")
    desktop_integration()
    write("/usr/local/libexec/wpl-gpu-check", f"""#!/bin/sh
set -eu
grep -qw wpl_gpu=1 /proc/cmdline || exit 0
[ "$(uname -r)" = "{version}" ]
modprobe nf_conntrack_netlink
modprobe nft_fib_inet
modprobe hyperv_fb || :
for n in $(seq 1 50); do [ -c /dev/dxg ] && exit 0; sleep .1; done
exit 1
""")
    write("/etc/systemd/system/hv0.service.d/80-wpl-gpu.conf",
          "[Service]\nExecStartPre=/usr/local/libexec/wpl-gpu-check\n", 0o644)


def boot(tmp, version, part, fsid):
    # The stock GRUB default, vmlinuz and initrd symlinks are never replaced.
    # Storage, GPT and ext4 are built into this WSL kernel. No initrd or
    # package-manager kernel hooks are needed for this direct ext4 layout.
    bootdir = Path("/boot/wpl-gpu")
    bootdir.mkdir(exist_ok=True)
    require(not bootdir.is_symlink())
    os.replace(tmp / "kernel", bootdir / version)
    script = Path("/etc/grub.d/09_wpl_gpu")
    text = f"""#!/bin/sh
cat <<'WPL'
if [ -f (cd0)/wpl-gpu ]; then
  set default=wpl-gpu
  set timeout_style=menu
  set timeout=3
  menuentry 'Ubuntu (GPU-P)' --id wpl-gpu {{
    search --no-floppy --fs-uuid --set=root {fsid}
    linux /boot/wpl-gpu/{version} root=PARTUUID={part} ro rootwait=30 security=apparmor apparmor=1 wpl_gpu=1
  }}
fi
WPL
"""
    old = script.read_bytes() if script.is_file() else None
    write(script, text)
    try:
        config = tmp / "grub.cfg"
        run("grub-mkconfig", "-o", config)
        run("grub-script-check", config)
        data = config.read_text()
        require("wpl-gpu/" + version in data and "/boot/vmlinuz-" in data)
        os.chmod(config, 0o600)
        os.replace(config, "/boot/grub/grub.cfg")
    except Exception:
        if old is None:
            script.unlink()
        else:
            write(script, old.decode())
        raise


def install(stream):
    global step
    info = json.loads(stream.readline(65536))
    version, driver = info["version"], info["driver"]
    require(re.fullmatch(r"[0-9a-zA-Z._-]+-microsoft-standard-WSL2", version))
    require(re.fullmatch(r"[a-zA-Z0-9_-]+\.inf_amd64_[a-fA-F0-9]+", driver))
    require(run("findmnt", "-no", "FSTYPE", "/") == "ext4")
    require(Path("/boot").stat().st_dev == Path("/").stat().st_dev)
    part = run("findmnt", "-no", "PARTUUID", "/")
    require(re.fullmatch(r"[a-f0-9-]{36}", part))
    fsid = run("findmnt", "-no", "UUID", "/")
    require(re.fullmatch(r"[a-f0-9-]{36}", fsid))
    require(Path("/etc/systemd/system/hv0.service").is_file())
    require(Path("/usr/lib/x86_64-linux-gnu/dri/d3d12_dri.so").is_file())
    require(shutil.disk_usage("/").free > 2 * 1024**3)
    with tempfile.TemporaryDirectory(dir="/var/tmp", prefix="wpl-gpu-") as folder:
        tmp = Path(folder)
        step = "transfer"
        receive(stream, tmp, info["files"])
        step = "modules"
        install_modules(tmp, version)
        step = "graphics"
        graphics(tmp, driver, version)
        step = "grub"
        boot(tmp, version, part, fsid)
        os.sync()


if __name__ == "__main__":
    step = "layout"
    try:
        install(sys.stdin.buffer)
    except Exception:
        print("failed " + step, flush=True)
        sys.exit(1)
    print("installed", flush=True)
