#!/usr/bin/env python3
"""Windows: python scripts/test-portable-upgrade.py --installer target/release/wsl-proxy-installer.exe

Run the native installer against isolated ZIP fixtures. Both application binaries
are Rust process doubles. Neither can talk to the real desktop or controller.
"""
import argparse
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


def private_directory(path):
    # Match the per-user update cache even when the inherited permissions
    # on a runner's temporary directory allow writes by other accounts.
    user = subprocess.check_output(["whoami"], text=True).strip()
    subprocess.run(["icacls", path, "/inheritance:r", "/grant:r", f"{user}:(OI)(CI)F",
                    "*S-1-5-18:(OI)(CI)F", "*S-1-5-32-544:(OI)(CI)F"],
                   check=True, stdout=subprocess.DEVNULL)


def package(worker, version):
    mock = worker.parent / f"fixture-{version}.exe"
    subprocess.run(["rustc", "--edition=2024", FIXTURE, "-o", mock], cwd=worker.parent,
                   env={**os.environ, "FIXTURE_VERSION": version}, check=True, timeout=90)
    app = mock.read_bytes()
    files = {PAYLOAD["backend"]: app, PAYLOAD["desktop"]: app, INSTALLER: worker.read_bytes(),
             "USAGE.txt": version.encode(), "LICENSE": b"fixture", "Cargo.lock": b"version = 4",
             "THIRD-PARTY-NOTICES.json": b"{}", f"licenses/sample-{version}/LICENSE": b"fixture"}
    common = {"schema_version": 1, "version": version, "target": TARGET}
    record = {**common, "cargo_lock_sha256": digest(files["Cargo.lock"]),
              "binaries": {n: {"version": version, "sha256": digest(files[n])} for n in PAYLOAD.values()}}
    files["BUILD-RECORD.json"] = json.dumps(record).encode()
    manifest = {**common, "product": "wsl-proxy", "architecture": "x64", "kind": "release-candidate",
                "payload": PAYLOAD, "verification": {}, "licenses": {},
                "files": [{"path": name, "size": len(data), "sha256": digest(data)} for name, data in files.items()]}
    files["release.json"] = json.dumps(manifest).encode()
    return files


def write_tree(root, files):
    for name, data in files.items():
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)


def check_tree(root, files):
    expected = {name: digest(data) for name, data in files.items()}
    actual = {p.relative_to(root).as_posix(): digest(p.read_bytes()) for p in root.rglob("*") if p.is_file()}
    if actual != expected or (root / ".wsl-proxy-portable").exists():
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


def exercise(worker, case, old, new):
    root = worker.parent / case
    target = root / "解压 app"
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
    write_tree(target, original)
    before = json.loads(old["release.json"])["version"]
    after = json.loads(new["release.json"])["version"]
    success = case in ("upgrade", "helper", "manual")
    result = root / "result.json"
    if case == "manual":
        source = root / "source"
        write_tree(source, new)
        args = ["install", "--source", source, "--install-dir", target]
    else:
        staging = root / "staging"
        staging.mkdir()
        private_directory(staging)
        archive = staging / f"wsl-proxy-{after}-windows-x64.zip"
        with zipfile.ZipFile(archive, "x", zipfile.ZIP_DEFLATED) as z:
            for name, data in new.items():
                if case == "tampered-new" and name == "USAGE.txt":
                    data += b"bad"
                z.writestr(name, data)
        sha = "0" * 64 if case == "bad-hash" else digest(archive.read_bytes())
        pid = subprocess.check_output([target / PAYLOAD["desktop"], "--exited-pid"], env=env, timeout=5).decode().strip()
        action = "--upgrade-helper" if case == "helper" else "--upgrade-worker"
        args = [action, "--zip", archive, "--sha256", sha, "--staging", staging,
                "--install-dir", target, "--result", result, "--desktop-pid", pid, "--version", after, "--from", before]
        unrelated = staging / "package" / "unrelated.txt"
        unrelated.parent.mkdir()
        unrelated.write_bytes(b"keep previous recovery data")
    program = target / INSTALLER if case == "helper" else worker
    run = subprocess.run([program, *args], cwd=root, env=env, capture_output=True, encoding="utf-8", timeout=45)
    if run.returncode and (success or not result.is_file()):
        raise AssertionError(f"{case}: installer failed {run.returncode} {run.stdout} {run.stderr}")
    if case != "manual":
        if case == "helper":
            for _ in range(400):
                if result.is_file():
                    break
                time.sleep(0.05)
        outcome = json.loads(result.read_bytes())
        if outcome["ok"] is not success or (success and outcome["stage"] != "installed"):
            raise AssertionError(f"{case}: {outcome}")
        if unrelated.read_bytes() != b"keep previous recovery data":
            raise AssertionError("Worker modified an unrelated cached directory")
    if case in ("upgrade", "helper"):
        for _ in range(100):
            if log.exists() and f"desktop {after}" in log.read_text():
                break
            time.sleep(0.05)
    events = log.read_text().splitlines() if log.exists() else []
    actions = [line.split()[0] for line in events]
    if success:
        if "shutdown" not in actions or f"maintenance {after}" not in events or f"release {after}" not in events:
            raise AssertionError(f"{case}: incomplete maintenance handshake {events}")
        if case in ("upgrade", "helper") and events[-1] != f"desktop {after}":
            raise AssertionError(f"Updated desktop was not reopened: {events}")
    elif case == "busy" and actions != ["status"]:
        raise AssertionError(f"Expected a read-only check of the active broker: {events}")
    check_tree(target, {**new, **DATA} if success else original)
    print(f"PASS {case}")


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
        new = package(worker, f"{major}.{minor}.{patch + 1}")
        managed_upgrade(worker, old, new)
        for case in ("upgrade", "helper", "manual", "unrelated", "bad-marker", "tampered-old", "tampered-new", "busy", "bad-hash"):
            exercise(worker, case, old, new)
        exercise(worker, "downgrade", old, package(worker, "0.1.1"))


if __name__ == "__main__":
    main()
