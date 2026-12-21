"""ProxyCommand for Windows OpenSSH, forwarding a single local pipe as a byte stream."""
import _winapi as win
import msvcrt
import os
import re
import sys
import threading
import uuid


def upload(handle):
    try:
        while chunk := os.read(0, 32768):
            transfer, _ = win.WriteFile(handle, chunk, overlapped=True)
            n, err = transfer.GetOverlappedResult(True)
            if err or n != len(chunk):
                break
    except OSError:
        pass
    # The client has quit. Don't leave a blocked read holding the session.
    os._exit(0)


def main():
    vm_id = str(uuid.UUID(sys.argv[1]))
    run = sys.argv[2]
    if not re.fullmatch("[a-f0-9]{12}", run):
        sys.exit("Invalid Hyper-V session.")
    for fd in (0, 1):
        msvcrt.setmode(fd, os.O_BINARY)
    # SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS and overlapped duplex I/O.
    path = rf"\\.\pipe\WSLProxyLab-HyperV-{vm_id}-{run}"
    win.WaitNamedPipe(path, 5000)
    handle = win.CreateFile(path, win.GENERIC_READ | win.GENERIC_WRITE, 0, 0,
                            win.OPEN_EXISTING, win.FILE_FLAG_OVERLAPPED | 0x100000, 0)
    try:
        threading.Thread(target=upload, args=(handle,), daemon=True).start()
        while True:
            transfer, _ = win.ReadFile(handle, 32768, overlapped=True)
            n, err = transfer.GetOverlappedResult(True)
            if err or not n:
                return
            chunk = transfer.getbuffer()
            while chunk:
                chunk = chunk[os.write(1, chunk):]
    finally:
        win.CloseHandle(handle)


if __name__ == "__main__":
    try:
        main()
    except OSError as exc:
        if getattr(exc, "winerror", None) not in (109, 232, 233):
            sys.exit("Hyper-V terminal unavailable. Check the VM in the controller.")
