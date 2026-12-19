#!/usr/bin/env python3
"""Sample Windows handle/thread counts while the Rust ingress lifetime test runs."""
import argparse
import ctypes
import json
import os
from pathlib import Path
import subprocess
import sys

kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
psapi = ctypes.WinDLL("psapi", use_last_error=True)
PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
PROCESS_VM_READ = 0x0010
TH32CS_SNAPTHREAD = 0x00000004
INVALID_HANDLE_VALUE = ctypes.c_void_p(-1).value


class THREADENTRY32(ctypes.Structure):
    _fields_ = [("dwSize", ctypes.c_uint32), ("cntUsage", ctypes.c_uint32), ("th32ThreadID", ctypes.c_uint32), ("th32OwnerProcessID", ctypes.c_uint32), ("tpBasePri", ctypes.c_int32), ("tpDeltaPri", ctypes.c_int32), ("dwFlags", ctypes.c_uint32)]


class PROCESS_MEMORY_COUNTERS(ctypes.Structure):
    _fields_ = [("cb", ctypes.c_uint32), ("PageFaultCount", ctypes.c_uint32), ("PeakWorkingSetSize", ctypes.c_size_t), ("WorkingSetSize", ctypes.c_size_t), ("QuotaPeakPagedPoolUsage", ctypes.c_size_t), ("QuotaPagedPoolUsage", ctypes.c_size_t), ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t), ("QuotaNonPagedPoolUsage", ctypes.c_size_t), ("PagefileUsage", ctypes.c_size_t), ("PeakPagefileUsage", ctypes.c_size_t)]


def metrics(pid):
    handle = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, False, pid)
    if not handle:
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        handles = ctypes.c_uint32()
        if not kernel32.GetProcessHandleCount(handle, ctypes.byref(handles)):
            raise ctypes.WinError(ctypes.get_last_error())
        memory = PROCESS_MEMORY_COUNTERS()
        memory.cb = ctypes.sizeof(memory)
        if not psapi.GetProcessMemoryInfo(handle, ctypes.byref(memory), memory.cb):
            raise ctypes.WinError(ctypes.get_last_error())
        snapshot = kernel32.CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0)
        if snapshot == INVALID_HANDLE_VALUE:
            raise ctypes.WinError(ctypes.get_last_error())
        try:
            entry = THREADENTRY32()
            entry.dwSize = ctypes.sizeof(entry)
            threads = 0
            if kernel32.Thread32First(snapshot, ctypes.byref(entry)):
                while True:
                    threads += entry.th32OwnerProcessID == pid
                    if not kernel32.Thread32Next(snapshot, ctypes.byref(entry)):
                        break
        finally:
            kernel32.CloseHandle(snapshot)
        return {"Threads": int(threads), "Handles": int(handles.value), "PrivateBytes": int(memory.PagefileUsage)}
    finally:
        kernel32.CloseHandle(handle)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--samples", type=int, default=10)
    args = parser.parse_args()
    if not 1 <= args.samples <= 100:
        parser.error("samples must be between 1 and 100")
    root = Path(__file__).resolve().parent.parent
    messages = subprocess.run(["cargo", "test", "--locked", "--bin", "wsl-proxyctl", "--no-run", "--message-format=json"], cwd=root, text=True, stdout=subprocess.PIPE, check=True)
    binary = None
    for line in messages.stdout.splitlines():
        try:
            value = json.loads(line)
        except json.JSONDecodeError:
            continue
        target = value.get("target", {})
        if target.get("name") == "wsl-proxyctl" and value.get("profile", {}).get("test") and value.get("executable"):
            binary = value["executable"]
            break
    if not binary:
        raise RuntimeError("Missing controller test executable")
    env = os.environ.copy()
    env["WSL_PROXY_TEST_CYCLES"] = str(args.samples * 10)
    env["WSL_PROXY_TEST_SAMPLE"] = "1"
    process = subprocess.Popen([binary, "--exact", "ingress::tests::repeated_live_tcp_udp_shutdown_releases_every_owner", "--nocapture"], cwd=root, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    count = 0
    try:
        for line in process.stdout:
            if "INGRESS_CYCLE " in line:
                cycle = int(line.split("INGRESS_CYCLE ", 1)[1].split()[0])
                print({"Cycles": cycle, **metrics(process.pid)})
                process.stdin.write("continue\n")
                process.stdin.flush()
                count += 1
        process.wait()
        if process.returncode or count != args.samples:
            raise RuntimeError(f"Incomplete lifetime test, exit={process.returncode}, samples={count}")
    finally:
        if process.poll() is None:
            process.stdin.close()
            process.terminate()
            process.wait(timeout=10)
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception as error:
        print(error, file=sys.stderr)
        raise SystemExit(1)
