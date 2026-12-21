#!/usr/bin/env python3
"""Windows: python scripts/test-portable-upgrade.py --installer target/release/wsl-proxy-installer.exe

Run the native installer against isolated ZIP fixtures. Both application binaries
are Rust process doubles. Neither can talk to the real desktop or controller.
"""
import argparse
from contextlib import ExitStack
import ctypes
from ctypes import wintypes
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
import tomllib
import zipfile

FIXTURE = Path(__file__).resolve().with_name("portable-upgrade-fixture.rs")
TARGET = "x86_64-pc-windows-msvc"
INSTALLER = "wsl-proxy-installer.exe"
PAYLOAD = {"backend": "wsl-proxyctl.exe", "desktop": "wsl-proxy-desktop.exe", "installer": INSTALLER}
DATA = {f"desktop.sqlite{suffix}": f"fixture data {suffix}".encode() for suffix in ("", "-wal", "-shm", "-journal")}


def digest(data):
    return hashlib.sha256(data).hexdigest()


def private_directory(path, *, modify_only=False):
    # TemporaryDirectory may supply full control even under --work-root.
    # Set Modify explicitly on the fixture for both the user and the
    # Administrators group, since the runner can be elevated.
    access = "(OI)(CI)M" if modify_only else "(OI)(CI)F"
    user = subprocess.check_output(["whoami"], text=True).strip()
    subprocess.run(["icacls", path, "/inheritance:r", "/grant:r", f"{user}:{access}",
                    "*S-1-5-18:(OI)(CI)F", f"*S-1-5-32-544:{access}"],
                   check=True, stdout=subprocess.DEVNULL)


def verify_scratch_rights(target):
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.CreateFileW.restype = wintypes.HANDLE
    probe = target / "acl-probe"
    probe.mkdir()
    try:
        # Ask for each right separately on a freshly inherited directory.
        # FILE_FLAG_BACKUP_SEMANTICS is required to open a directory handle.
        for right, expected in ((0x40000, 0), (0x80000, 5)):  # WRITE_DAC, WRITE_OWNER
            handle = kernel.CreateFileW(str(probe), right, 7, None, 3, 0x02000000, None)
            if handle == wintypes.HANDLE(-1).value:
                error = ctypes.get_last_error()
            else:
                kernel.CloseHandle(wintypes.HANDLE(handle))
                error = 0
            if error != expected:
                raise AssertionError(f"Fixture right {right:#x}: got error {error}, expected {expected}")
    finally:
        probe.rmdir()


def owner_and_dacl(path):
    security = ctypes.WinDLL("advapi32", use_last_error=True)
    size = wintypes.DWORD()
    # OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION
    security.GetFileSecurityW(str(path), 5, None, 0, ctypes.byref(size))
    if not size.value:
        raise ctypes.WinError(ctypes.get_last_error())
    buf = ctypes.create_string_buffer(size.value)
    if not security.GetFileSecurityW(str(path), 5, buf, size.value, ctypes.byref(size)):
        raise ctypes.WinError(ctypes.get_last_error())
    return buf.raw[:size.value]


def package(worker, version, *, guest=False):
    mock = worker.parent / f"fixture-{version}.exe"
    subprocess.run(["rustc", "--edition=2024", FIXTURE, "-o", mock], cwd=worker.parent,
                   env={**os.environ, "FIXTURE_VERSION": version}, check=True, timeout=90)
    app = mock.read_bytes()
    files = {PAYLOAD["backend"]: app, PAYLOAD["desktop"]: app, INSTALLER: worker.read_bytes(),
             "USAGE.txt": version.encode(), "LICENSE": b"fixture", "Cargo.lock": b"version = 4",
             "THIRD-PARTY-NOTICES.json": b"{}", f"licenses/sample-{version}/LICENSE": b"fixture"}
    if guest:
        # Exercise both addition and replacement of the guest dependency record.
        files["licenses/wpl-hyperv-guest/Cargo.lock"] = f"version = 4\n# fixture {version}\n".encode()
    common = {"schema_version": 1, "version": version, "target": TARGET}
    record = {**common, "cargo_lock_sha256": digest(files["Cargo.lock"]),
              "binaries": {n: {"version": version, "sha256": digest(files[n])} for n in PAYLOAD.values()}}
    files["BUILD-RECORD.json"] = json.dumps(record).encode()
    manifest = {**common, "product": "wsl-proxy", "architecture": "x64", "kind": "release-candidate",
                "payload": PAYLOAD, "verification": {"environment_api": 1}, "licenses": {},
                "files": [{"path": name, "size": len(data), "sha256": digest(data)} for name, data in files.items()]}
    files["release.json"] = json.dumps(manifest).encode()
    return files


def write_tree(root, files):
    for name, data in files.items():
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)


def check_tree(root, files, retained=()):
    expected = {name: digest(data) for name, data in files.items()}
    actual = {p.relative_to(root).as_posix(): digest(p.read_bytes()) for p in root.rglob("*") if p.is_file()}
    if (actual != expected or (root / ".wsl-proxy-portable").exists()
            or set(root.glob(".wsl-proxy-tmp-*")) != set(retained)):
        raise AssertionError(f"Unexpected program files, data, marker or transaction in {root.name}")


def managed_upgrade(worker, old, new):
    root = worker.parent / "managed"
    root.mkdir()
    private_directory(root)
    target = root / "app"
    env = {**os.environ, "FIXTURE_LOG": str(root / "fixture.log")}
    env.pop("FIXTURE_BUSY", None)
    marker = ".wsl-proxy-install.json"
    identity = None
    for label, files in (("before", old), ("after", new)):
        source = root / label
        write_tree(source, files)
        subprocess.run([worker, "install", "--source", source, "--install-dir", target],
                       cwd=root, env=env, check=True, stdout=subprocess.PIPE, timeout=45)
        record = (target / marker).read_bytes()
        installation = json.loads(record)["installation_id"]
        if identity is None:
            identity = installation
            write_tree(target, DATA)
        elif installation != identity:
            raise AssertionError("Managed upgrade changed the installation ID")
        check_tree(target, {**files, **DATA, marker: record})
    print("PASS managed upgrade with settings")


def wait_for(predicate, description, timeout=20):
    deadline = time.monotonic() + timeout
    while not predicate():
        if time.monotonic() >= deadline:
            raise AssertionError(f"Timed out waiting for {description}")
        time.sleep(0.05)


def live_handoff(target, args, env, result, log, original, case, after):
    """Exercise a retained process object, a reopened copy and PID reuse."""
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.OpenProcess.restype = wintypes.HANDLE
    desktop = target / PAYLOAD["desktop"]
    staging = result.parent / "staging"

    def start(*params):
        # Closing stdin also lets a fixture exit on assertion failures.
        return subprocess.Popen([desktop, *params], env=env, cwd=staging, stdin=subprocess.PIPE)

    def retain(pid):
        handle = kernel.OpenProcess(0x1000, False, pid)  # PROCESS_QUERY_LIMITED_INFORMATION
        if not handle:
            raise ctypes.WinError(ctypes.get_last_error())
        stack.callback(kernel.CloseHandle, wintypes.HANDLE(handle))
        return wintypes.HANDLE(handle)

    def assert_busy(process):
        outcome = json.loads(result.read_bytes())
        if process.poll() is not None or f"PID {process.pid}" not in outcome["output"]:
            raise AssertionError(f"Expected refusal naming the running desktop: {outcome}")

    with ExitStack() as stack:
        with start("--handoff", *args) as old:
            handle = retain(old.pid)
            times = [wintypes.FILETIME() for _ in range(4)]
            if not kernel.GetProcessTimes(handle, *(ctypes.byref(t) for t in times)):
                raise ctypes.WinError(ctypes.get_last_error())
            created = times[0].dwHighDateTime << 32 | times[0].dwLowDateTime
            if case == "helper-pid-reused":
                created -= 1  # Live PID, different creation time.
            old.stdin.write(f"{created}\n".encode())
            old.stdin.flush()
            if case == "helper-pid-reused":
                wait_for(result.is_file, "reused PID refusal")
                assert_busy(old)
                return

            wait_for(lambda: any(staging.glob("worker-*")) or result.exists() or old.poll() is not None,
                     "the installed helper's worker")
            if case == "helper-reopened":
                second = stack.enter_context(start("--reopen"))
                wait_for(lambda: log.exists() and "reopened " in log.read_text(), "second desktop")
            time.sleep(0.25)
            if old.poll() is not None or result.exists() or any(staging.glob("worker-*/package")):
                raise AssertionError("The worker did not wait for the running desktop")
            check_tree(target, original)
            old.stdin.close()
            if old.wait(timeout=5) != 0:
                raise AssertionError("Old desktop did not exit cleanly")
            # The previous worker used the continued success of OpenProcess
            # as proof that this already-exited desktop was still running.
            retain(old.pid)
        del old  # keep only the explicit handles until the upgrade completes
        wait_for(result.is_file, "upgrade result with retained desktop handle")
        if case == "helper-reopened":
            assert_busy(second)
        elif json.loads(result.read_bytes())["ok"]:
            wait_for(lambda: f"desktop {after}" in log.read_text(), "desktop restart with retained handle", timeout=5)


def exercise(worker, case, old, new, *, modify_only=False, previous_target=None):
    label = f"{case}-without-write-owner" if modify_only else case
    if previous_target is not None:
        label += "-repeat"
    root = worker.parent / label
    root.mkdir()
    log = root / "fixture.log"
    env = {**os.environ, "FIXTURE_LOG": str(log)}
    env.pop("FIXTURE_BUSY", None)
    original = {**old, **DATA}
    if case == "unrelated":
        original["personal.txt"] = b"keep me"
    if case == "bad-marker":
        original[".wsl-proxy-install.json"] = b"{}"
    if case == "tampered-old":
        original["USAGE.txt"] += b"bad"
    if case == "busy":
        env["FIXTURE_BUSY"] = "1"
    if previous_target is None:
        parent = root / "drive" if modify_only else root
        if modify_only:
            parent.mkdir()
            private_directory(parent, modify_only=True)
        target = parent / "解压 app"
        write_tree(target, original)
    else:
        target = previous_target
    retained = {}
    if modify_only:
        verify_scratch_rights(target)
        if case == "helper":
            # A 0.9.8 failure can leave an empty scratch directory that
            # inherited the drive's ACL before the owner change was refused.
            stale = target / (".wsl-proxy-tmp-" + "1234abcd" * 4)
            if previous_target is None:
                stale.mkdir()
            retained[stale] = stale.stat().st_ino
        permissions = {p: owner_and_dacl(p) for p in [target.parent, target, *retained, *(target / n for n in DATA)]}
    before = json.loads(old["release.json"])["version"]
    after = json.loads(new["release.json"])["version"]
    tray = case in ("tray-no-health", "tray-rolled-back")
    if tray:
        # Both cases must be refused before contacting any WSL peer. Use
        # a real helper process and a desktop double that records --tray.
        manifest = json.loads(new["release.json"])
        manifest["verification"]["component_api"] = 1
        library = target.with_name(target.name + ".components")
        records = {}
        if case == "tray-rolled-back":
            manifest["verification"]["health_api"] = 1
            failure = {"anchor": digest(old["release.json"]), "version": after,
                       "manifest": digest(json.dumps(manifest).encode())}
            records["failed-update.json"] = json.dumps(failure).encode()
            write_tree(library, records)
        new = {**new, "release.json": json.dumps(manifest).encode()}
    live = case in ("helper-live", "helper-reopened", "helper-pid-reused")
    success = case in ("upgrade", "helper", "helper-live", "manual")
    result = root / "result.json"
    if case == "manual":
        source = root / "source"
        write_tree(source, new)
        args = ["install", "--source", source, "--install-dir", target]
    else:
        staging = root / "staging"
        staging.mkdir()
        private_directory(staging, modify_only=previous_target is not None)
        if previous_target is not None:
            verify_scratch_rights(staging)
            permissions[staging] = owner_and_dacl(staging)
        archive = staging / f"wsl-proxy-{after}-windows-x64.zip"
        with zipfile.ZipFile(archive, "x", zipfile.ZIP_DEFLATED) as z:
            for name, data in new.items():
                if case == "tampered-new" and name == "USAGE.txt":
                    data += b"bad"
                z.writestr(name, data)
        sha = "0" * 64 if case == "bad-hash" else digest(archive.read_bytes())
        # The same installation can be spelled differently than the Win32 image path.
        install_dir = target.as_posix() if case == "helper-reopened" else target
        args = ["--zip", archive, "--sha256", sha, "--staging", staging,
                "--install-dir", install_dir, "--result", result, "--version", after, "--from", before]
        if not live:
            pid = subprocess.check_output([target / PAYLOAD["desktop"], "--exited-pid"], env=env, timeout=5).decode().strip()
            action = "--upgrade-helper" if case == "helper" or tray else "--upgrade-worker"
            args = [action, *args, "--desktop-pid", pid]
            if tray:
                args.extend(["--tray", "1"])
        unrelated = staging / "package" / "unrelated.txt"
        unrelated.parent.mkdir()
        unrelated.write_bytes(b"keep previous recovery data")
    if live:
        live_handoff(target, args, env, result, log, original, case, after)
    else:
        program = target / INSTALLER if case == "helper" or tray else worker
        run = subprocess.run([program, *args], cwd=root, env=env, capture_output=True, encoding="utf-8", timeout=45)
        if run.returncode and (success or not result.is_file()):
            raise AssertionError(f"{case}: installer failed {run.returncode} {run.stdout} {run.stderr}")
    if case != "manual":
        if case == "helper" or tray:
            wait_for(result.is_file, "upgrade result")
        outcome = json.loads(result.read_bytes())
        if outcome["ok"] is not success or (success and outcome["stage"] != "installed"):
            raise AssertionError(f"{case}: {outcome}")
        if unrelated.read_bytes() != b"keep previous recovery data":
            raise AssertionError("Worker modified an unrelated cached directory")
    if case in ("upgrade", "helper"):
        wait_for(lambda: log.exists() and f"desktop {after}" in log.read_text(), "updated desktop", timeout=5)
    if tray:
        expected = "启动确认和回滚" if case == "tray-no-health" else "上一次自动升级已回退"
        if outcome["stage"] != "failed" or expected not in outcome["output"]:
            raise AssertionError(f"{case}: unexpected refusal {outcome}")
        wait_for(lambda: log.exists() and f"tray {before}" in log.read_text(),
                 "previous desktop reopened in tray", timeout=5)
        check_tree(library, records)
    events = log.read_text().splitlines() if log.exists() else []
    actions = [line.split()[0] for line in events]
    if success:
        if "shutdown" not in actions or f"maintenance {after}" not in events or f"release {after}" not in events:
            raise AssertionError(f"{case}: incomplete maintenance handshake {events}")
        if case in ("upgrade", "helper", "helper-live") and events[-1] != f"desktop {after}":
            raise AssertionError(f"Updated desktop was not reopened: {events}")
    elif tray and events != [f"tray {before}"]:
        raise AssertionError(f"{case}: refusal must only reopen the old desktop, got {events}")
    elif live and actions != (["handoff", "reopened"] if case == "helper-reopened" else ["handoff"]):
        raise AssertionError(f"Controller contacted while a desktop was open: {events}")
    elif case == "busy" and actions != ["status"]:
        raise AssertionError(f"Expected a read-only check of the active broker: {events}")
    check_tree(target, {**new, **DATA} if success else original, retained)
    if modify_only:
        for path, identity in retained.items():
            if any(path.iterdir()) or path.stat().st_ino != identity:
                raise AssertionError(f"{label}: previous scratch directory changed")
        for path, descriptor in permissions.items():
            if owner_and_dacl(path) != descriptor:
                raise AssertionError(f"{label}: owner or DACL changed on {path.name}")
        verify_scratch_rights(target)
    print(f"PASS {label}")
    return target


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--installer", type=Path, required=True)
    parser.add_argument("--work-root", type=Path, help="Existing directory to simulate portable drive permissions")
    args = parser.parse_args()
    if os.name != "nt" or args.installer.name.lower() != INSTALLER:
        parser.error(f"Run on Windows with a built {INSTALLER}")
    cargo = tomllib.loads((FIXTURE.parents[1] / "Cargo.toml").read_text(encoding="utf-8"))
    current = cargo["workspace"]["package"]["version"]
    major, minor, patch = map(int, current.split("."))
    with tempfile.TemporaryDirectory(prefix="wp-portable-", dir=args.work_root) as temp:
        if not args.work_root:
            private_directory(temp)
        worker = Path(temp) / INSTALLER
        shutil.copyfile(args.installer, worker)
        old = package(worker, current)
        new = package(worker, f"{major}.{minor}.{patch + 1}", guest=True)
        managed_upgrade(worker, old, new)
        for case in ("upgrade", "helper", "helper-live", "helper-reopened", "helper-pid-reused", "manual", "unrelated",
                     "bad-marker", "tampered-old", "tampered-new", "busy", "bad-hash",
                     "tray-no-health", "tray-rolled-back"):
            exercise(worker, case, old, new)
        exercise(worker, "downgrade", old, package(worker, "0.1.1"))
        exercise(worker, "manual", old, new, modify_only=True)
        target = exercise(worker, "helper", old, new, modify_only=True)
        newer = package(worker, f"{major}.{minor}.{patch + 2}", guest=True)
        exercise(worker, "helper", new, newer, modify_only=True, previous_target=target)


if __name__ == "__main__":
    main()
