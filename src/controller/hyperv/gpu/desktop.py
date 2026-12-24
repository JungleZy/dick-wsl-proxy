"""Shared by offline GPU preparation and online Ubuntu optimization."""
from pathlib import Path
import os
import re
import tempfile


GPU_ENVIRONMENT = "/etc/systemd/user-environment-generators/80-wpl-gpu"
GPU_BOOT = "grep -Eq '(^|[[:space:]])wpl_gpu=1([[:space:]]|$)' /proc/cmdline && [ -c /dev/dxg ]"

# On this Mesa D3D12 path the compositor can self-deadlock while uploading a
# Wayland texture. The RDP handover also needs software EGL. Keep the override
# local to these services, never in the session's environment generator.
GPU_UNITS = f"""#!/bin/sh
set -eu
{GPU_BOOT} || exit 0
for unit in gnome-remote-desktop-handover.service org.gnome.Shell@.service; do
    dir="$1/$unit.d"
    mkdir -p "$dir"
    cat >"$dir/80-wpl-gpu.conf" <<'WPL'
[Service]
Environment=GALLIUM_DRIVER=llvmpipe LIBGL_ALWAYS_SOFTWARE=1
UnsetEnvironment=MESA_D3D12_DEFAULT_ADAPTER_NAME LD_LIBRARY_PATH
WPL
done
if [ -x /usr/local/libexec/wpl-gpu-launch ]; then
    echo 'Environment=GIO_LAUNCH_DESKTOP=/usr/local/libexec/wpl-gpu-launch' >>"$1/org.gnome.Shell@.service.d/80-wpl-gpu.conf"
fi
"""

# Direct GIO launches inherit the compositor environment. D-Bus/systemd
# activations already inherit D3D12. Use the installed generator for the
# exact Intel driver directory, without evaluating its output as shell code.
GPU_APP_ENV = f"""#!/bin/sh
gpu_environment() {{
    {GPU_BOOT} || return 1
    gen={GPU_ENVIRONMENT}
    [ -x "$gen" ] && settings=$("$gen") || return 1
    while IFS= read -r entry; do
        case "$entry" in
            GALLIUM_DRIVER=d3d12)
                unset LIBGL_ALWAYS_SOFTWARE
                export GALLIUM_DRIVER=d3d12 ;;
            MESA_D3D12_DEFAULT_ADAPTER_NAME=Intel|LD_LIBRARY_PATH=/usr/lib/wsl/*)
                export "$entry" ;;
        esac
    done <<WPL
$settings
WPL
}}
"""

GPU_LAUNCH = GPU_APP_ENV + """gpu_environment
unset GIO_LAUNCH_DESKTOP
gio=/usr/lib/x86_64-linux-gnu/glib-2.0/gio-launch-desktop
if [ -x "$gio" ]; then
    exec "$gio" "$@"
fi
exec "$@"
"""

GPU_CHROME = GPU_APP_ENV + """if gpu_environment && [ -n "$DISPLAY" ] && [ -n "$WAYLAND_DISPLAY" ]; then
    set -- --ozone-platform=x11 "$@"
fi
exec /usr/bin/google-chrome-stable "$@"
"""


def gpu_write(path, data, mode=0o755):
    path = Path(path)
    if path.is_symlink():
        raise RuntimeError("refusing to replace a linked GPU file")
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as out:
        out.write(data.encode())
    try:
        os.chmod(out.name, mode)
        os.replace(out.name, path)
    finally:
        Path(out.name).unlink(missing_ok=True)


def gpu_desktop(root=Path("/")):
    # Publish the entry points before the generator can reference them.
    generator = root / GPU_ENVIRONMENT.lstrip("/")
    if not generator.is_file() or not os.access(generator, os.X_OK):
        raise RuntimeError("GPU-P environment generator missing")
    gpu_write(root / "usr/local/libexec/wpl-gpu-launch", GPU_LAUNCH)
    gpu_write(root / "usr/local/libexec/wpl-gpu-chrome", GPU_CHROME)
    gpu_write(root / "etc/systemd/user-generators/80-wpl-gpu", GPU_UNITS)
    gpu_chrome(root)


def gpu_chrome(root=Path("/")):
    # Preserve vendor upgrades, the normal desktop ID, links, and actions.
    # Admin-provided desktop entries and the user's own overrides take priority.
    vendor = root / "usr/share/applications/google-chrome.desktop"
    target = root / "usr/local/share/applications/google-chrome.desktop"
    launcher = root / "usr/local/libexec/wpl-gpu-chrome"
    if not launcher.is_file() or not vendor.is_file() or target.is_symlink():
        return
    stamp = "# Managed by WPL GPU-P\n"
    if target.exists() and not target.read_text().startswith(stamp):
        return
    text, count = re.subn(r"^Exec=/usr/bin/google-chrome-stable(?= |$)",
                          "Exec=/usr/local/libexec/wpl-gpu-chrome",
                          vendor.read_text(), flags=re.MULTILINE)
    if not count or not text.startswith("[Desktop Entry]\n"):
        return
    if "\nTryExec=" not in text:
        text = text.replace("[Desktop Entry]\n",
                            "[Desktop Entry]\nTryExec=/usr/bin/google-chrome-stable\n", 1)
    gpu_write(target, stamp + text, 0o644)
