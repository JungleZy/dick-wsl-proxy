"""Shared by offline GPU preparation and the later Chrome installation."""
from pathlib import Path
import os
import re
import tempfile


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
    target.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=target.parent, delete=False) as out:
        out.write((stamp + text).encode())
    os.chmod(out.name, 0o644)
    os.replace(out.name, target)
