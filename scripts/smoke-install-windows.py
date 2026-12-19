#!/usr/bin/env python3
"""Smoke-test the native Rust installer in a fresh private Windows directory."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import zipfile


def private_directory(path: Path):
    path.mkdir(parents=True)
    account = subprocess.check_output(["whoami"], text=True).strip()
    subprocess.run(
        ["icacls", str(path), "/inheritance:r", "/grant:r", f"{account}:F", "SYSTEM:F", "Administrators:F"],
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.STDOUT,
    )


def snapshot(path: Path):
    result = []
    for item in sorted(path.rglob("*")):
        if item.is_file():
            stat = item.stat()
            result.append((str(item.relative_to(path)).lower(), hashlib.sha256(item.read_bytes()).hexdigest(), stat.st_mtime_ns))
    return result


def invoke(installer: Path, command: str, source: Path, app: Path):
    return subprocess.run(
        [str(installer), command, "--source", str(source), "--install-dir", str(app)],
        text=True,
        encoding="utf-8",
        errors="replace",
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--zip", type=Path, required=True)
    parser.add_argument("--version", required=True)
    parser.add_argument("--work-dir", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    report = {"passed": False, "installed_version": None, "installed_files": 0, "reinstall_unchanged": False, "tampered_refused": False, "uninstall_clean": False, "error": None}
    try:
        if args.work_dir.exists():
            raise RuntimeError(f"WorkDir must not exist yet: {args.work_dir}")
        private_directory(args.work_dir)
        package = args.work_dir / "package"
        app = args.work_dir / "app"
        with zipfile.ZipFile(args.zip) as archive:
            archive.extractall(package)
        installer = package / "wsl-proxy-installer.exe"
        result = invoke(installer, "install", package, app)
        if result.returncode:
            raise RuntimeError(f"Fresh install failed ({result.returncode}): {result.stdout}")
        reported = subprocess.check_output([str(app / "wsl-proxyctl.exe"), "--version"], text=True, encoding="utf-8", errors="replace").strip()
        expected = f"wsl-proxyctl {args.version}"
        if reported != expected:
            raise RuntimeError(f"Installed backend reports {reported!r}, expected {expected!r}")
        report["installed_version"] = reported
        report["installed_files"] = sum(1 for item in app.rglob("*") if item.is_file())
        before = snapshot(app)
        result = invoke(installer, "install", package, app)
        if result.returncode or "没有修改文件" not in result.stdout:
            raise RuntimeError(f"same-package reinstall was not a no-op: {result.stdout}")
        if snapshot(app) != before:
            raise RuntimeError("reinstall changed installed files")
        report["reinstall_unchanged"] = True
        tampered = args.work_dir / "package-tampered"
        shutil.copytree(package, tampered)
        with (tampered / "USAGE.txt").open("a", encoding="utf-8") as stream:
            stream.write("modified\n")
        result = invoke(tampered / "wsl-proxy-installer.exe", "install", tampered, app)
        if result.returncode == 0 or "已修改" not in result.stdout:
            raise RuntimeError(f"tampered package was not refused: {result.stdout}")
        if snapshot(app) != before:
            raise RuntimeError("refused package changed installed files")
        report["tampered_refused"] = True
        result = invoke(installer, "uninstall", package, app)
        if result.returncode:
            raise RuntimeError(f"uninstall failed ({result.returncode}): {result.stdout}")
        if app.exists() and any(app.rglob("*")):
            raise RuntimeError("uninstall left files behind")
        if any(item.name.startswith(".wsl-proxy-") for item in args.work_dir.iterdir()):
            raise RuntimeError("uninstall left transaction, stage or backup entries")
        report["uninstall_clean"] = True
        report["passed"] = True
    except Exception as error:
        report["error"] = str(error)
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(report, ensure_ascii=False))
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    sys.exit(main())
