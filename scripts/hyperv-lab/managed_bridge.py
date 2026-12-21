"""Stdio transport between wsl-proxyctl and the paired Linux VM. No proxy data."""
import ctypes
import json
import os
from pathlib import Path
import re
import socket
import subprocess
import sys
import threading
import time
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parent))
from wire import Channel, SERVICE


class Bridge:
    def __init__(self, root, vm_id, run, owner, old):
        self.root = Path(root).resolve(strict=True)
        self.vm = uuid.UUID(vm_id)
        if not re.fullmatch(r"[a-f0-9]{12}", run) or (old and not re.fullmatch(r"[a-f0-9]{12}", old)):
            raise ValueError("invalid run")
        self.run, self.old = run, old
        self.local = False
        # Windows Store's Python launcher may sit between the interpreter
        # and the controller. The supervisor verifies the actual owner.
        self.owner = str(int(owner))
        self.key = (self.root / "pairing.key").read_bytes()
        if len(self.key) != 32:
            raise ValueError("pairing key")
        self.channel = None
        self.lock = threading.Lock()
        self.stop = threading.Event()
        self.launched = False

    def path(self, name):
        return self.root / (self.run + "." + name)

    def check_running(self, closing=False):
        if self.path("failed").is_file() or (not closing and self.path("finished").is_file()):
            raise RuntimeError("supervisor_failed")

    def launch(self):
        program = Path(os.environ["SystemRoot"]) / "System32/WindowsPowerShell/v1.0/powershell.exe"
        args = ["-NoProfile", "-NoLogo", "-NonInteractive", "-File", str(Path(__file__).with_name("lab.ps1")),
                "-Root", str(self.root), "-Run", self.run, "-Retest", str(self.vm),
                "-Managed", "-OwnerPid", self.owner]
        if self.old:
            args += ["-RecoverRun", self.old]
        elif self.local:
            args.append("-LocalOnly")
        execute = ctypes.WinDLL("shell32").ShellExecuteW
        execute.restype = ctypes.c_ssize_t
        if execute(None, "runas", str(program), subprocess.list2cmdline(args), str(self.root), 0) <= 32:
            raise RuntimeError("uac_cancelled")
        self.launched = True

    def wait(self, flag, seconds):
        until = time.monotonic() + seconds
        while time.monotonic() < until:
            self.check_running(closing=flag == "finished")
            if self.path(flag).is_file():
                return
            time.sleep(.2)
        raise RuntimeError("supervisor_timeout")

    def call(self, q):
        with self.lock:
            self.channel.send(q)
            reply = self.channel.receive()
            if "error" in reply:
                # Do not include a guest-controlled string in host logs.
                raise RuntimeError("guest_rejected_" + str(q[0])[:25])
            return reply["result"]

    def heartbeat(self):
        while not self.stop.wait(4):
            try:
                self.check_running()
                self.call(["heartbeat"])
            except Exception:
                self.stop.set()
                self.channel.close()
                return

    def connect(self):
        with socket.socket(socket.AF_HYPERV, socket.SOCK_STREAM, socket.HV_PROTOCOL_RAW) as listener:
            listener.bind((socket.HV_GUID_CHILDREN, SERVICE))
            listener.listen(2)
            listener.settimeout(3)
            self.launch()
            self.wait("id", 100)
            if uuid.UUID(self.path("id").read_text(encoding="ascii").strip()) != self.vm:
                raise RuntimeError("unexpected_identity")
            deadline = time.monotonic() + 100
            while time.monotonic() < deadline:
                self.check_running()
                try:
                    conn, addr = listener.accept()
                except TimeoutError:
                    continue
                if uuid.UUID(addr[0]) != self.vm:
                    conn.close()
                    continue
                conn.settimeout(10)
                try:
                    self.channel = Channel(conn, self.key, host=True)
                    info = self.call(["hello"])
                    # On an ISO update cloud-init restarts the service during
                    # boot. Keep the host listener alive through that restart.
                    time.sleep(3)
                    self.call(["heartbeat"])
                except (OSError, ValueError, RuntimeError):
                    # The original lab service may be running while cloud-init
                    # installs the new unit from the replacement DVD.
                    conn.close()
                    self.channel = None
                    time.sleep(1)
                    continue
                if info["version"] != 3:
                    self.channel.close()
                    self.channel = None
                    time.sleep(1)
                    continue
                if not info["down"] or not info["protected"]:
                    raise RuntimeError("not_isolated_at_boot")
                break
            else:
                raise RuntimeError("guest_pairing_timeout")
        threading.Thread(target=self.heartbeat, daemon=True).start()
        self.path("paired").touch(exist_ok=False)
        if self.local:
            self.wait("isolated", 35)
            return info
        self.wait("connected", 35)
        if not self.call(["network"]):
            raise RuntimeError("invalid_guest_network")
        return info

    def close(self):
        self.stop.set()
        if self.channel:
            self.channel.close()
        if self.launched:
            if not self.old:
                self.path("done").touch()
            self.wait("finished", 75)


def emit(**record):
    print(json.dumps(record, separators=(",", ":")), flush=True)


def main():
    mode = sys.argv[5] if len(sys.argv)>5 else ""
    hv = Bridge(*sys.argv[1:5], "" if mode=="local" else mode)
    hv.local = mode == "local"
    try:
        if hv.old:
            hv.launch()
        else:
            emit(result=hv.connect())
            for line in sys.stdin:
                q = json.loads(line)
                if q == ["close"]:
                    break
                if hv.stop.is_set():
                    raise RuntimeError("channel_lost")
                try:
                    emit(result=hv.call(q))
                except RuntimeError as exc:
                    emit(error=str(exc)[:64])
    except RuntimeError as exc:
        emit(error=str(exc)[:64])
    except Exception as exc:
        emit(error="hyperv_transport_" + type(exc).__name__.lower())
    finally:
        try:
            hv.close()
            emit(result="offline")
        except Exception:
            emit(error="shutdown_unconfirmed")


if __name__ == "__main__":
    main()
