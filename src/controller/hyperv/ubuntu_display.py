"""Ubuntu GNOME enhanced session, also embedded in the first-run script."""
import os
import pwd
import secrets
import shutil
import subprocess
import tempfile
import time
from pathlib import Path


class UbuntuDisplay:
    root = Path("/opt/wpl-gnome-vmconnect")
    config = Path("/etc/wpl-gnome-vmconnect")
    system = Path("/etc/systemd/system")
    grd = "gnome-remote-desktop.service"
    bridge = "wpl-gnome-vmconnect.service"
    module = Path("lib/x86_64-linux-gnu/freerdp3/proxy/libproxy-wpldisplay-plugin.so")

    @staticmethod
    def supported():
        # An X11 session, desktop meta-package or the live ISO's desktop alone
        # cannot establish that the installed guest and VM transport match.
        marker = Path("/etc/wpl-hvsocket")
        return (marker.is_file() and marker.read_text().strip() == "ubuntu-gnome"
                and all(Path(name).is_file() for name in (
                    "/usr/share/wayland-sessions/ubuntu.desktop",
                    "/usr/bin/gnome-shell", "/usr/sbin/gdm3")))

    def __init__(self, run, install, apt):
        self.run, self.install, self.apt = run, install, apt
        self.drop = self.system / (self.grd + ".d") / "20-wpl-local.conf"
        self.unit = self.system / self.bridge
        self.ini = self.config / "bridge.ini"
        self.owned = self.config / ".managed"

    def active(self, service):
        return self.run("systemctl", "is-active", "--quiet", service, check=False).returncode == 0

    def value(self, service, prop):
        return self.run("systemctl", "show", service, "--value", "-p", prop,
                        capture=True).stdout.strip()

    @staticmethod
    def module_source():
        return (DISPLAY_SOURCE if "DISPLAY_SOURCE" in globals() else
                Path(__file__).with_name("wpldisplay.c").read_text())

    def build(self):
        # Extract Ubuntu's signed packages to a temporary tree. Only the
        # runtime and the module remain installed, not a compiler or dev stack.
        with tempfile.TemporaryDirectory(prefix="wpl-display-", dir="/var/tmp") as tmp:
            work = Path(tmp)
            work.chmod(0o755)
            cache = work / "archives"
            cache.mkdir()
            (cache / "partial").mkdir()
            cc = shutil.which("gcc")
            if not cc or not Path("/usr/include/stdio.h").is_file():
                self.run(*self.apt, "--download-only", "--no-remove", "--no-install-recommends",
                         "-o", f"Dir::Cache::archives={cache}", "install", "gcc", "libc6-dev")
            version = self.run("dpkg-query", "-W", "-f=${Version}", "freerdp-proxy",
                               capture=True).stdout.strip()
            self.run(*self.apt, "download", f"freerdp3-dev={version}", f"libwinpr3-dev={version}",
                     "libsystemd-dev", "libssl-dev", cwd=work)
            for package in sorted([*cache.glob("*.deb"), *work.glob("*.deb")]):
                self.run("dpkg-deb", "-x", package, work)
            usr = work / "usr"
            inc = usr / "include"
            arch = "x86_64-linux-gnu"
            options = []
            if not cc:
                cc = usr / "bin/gcc"
                # cpp may already be installed outside the temporary prefix.
                for gcc in (usr / "lib/gcc" / arch).glob("*"):
                    options.append(f"-B/usr/libexec/gcc/{arch}/{gcc.name}/")
            if not Path("/usr/include/stdio.h").is_file():
                options.append(f"-B{usr}/lib/{arch}/")
            for path in [inc / "freerdp3", inc / "winpr3", inc / arch, inc]:
                options.extend(["-isystem", path])
            source = self.module_source()
            (work / "wpldisplay.c").write_text(source)
            self.run(cc, *options, "-O2", "-fPIC", "-shared", "-fstack-protector-strong",
                     "-D_FORTIFY_SOURCE=3", "-Wl,-z,relro,-z,now,-z,defs", "wpldisplay.c",
                     "-o", "display.so", "-l:libsystemd.so.0", "-l:libfreerdp3.so.3", cwd=work)
            target = self.root / self.module
            target.parent.mkdir(parents=True, exist_ok=True)
            self.write(target, (work / "display.so").read_bytes())
            self.write(self.root / "wpldisplay.c", source)

    @staticmethod
    def write(path, data, group=None):
        with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as output:
            output.write(data.encode() if isinstance(data, str) else data)
        try:
            if group is not None:
                os.chown(output.name, 0, group)
            os.chmod(output.name, 0o640 if group is not None else 0o644)
            os.replace(output.name, path)
        finally:
            Path(output.name).unlink(missing_ok=True)

    def bridge_config(self, password):
        return f"""[Server]
Host=vsock://-1
Port=3389

[Target]
FixedTarget=true
Host=127.0.0.1
Port=33989
User=vmconsole
Password={password}
Domain=.
SmartcardAuth=false
CertificatePolicy=pinned
CertificatePEM={self.config}/local.crt

[Codecs]
RFX=true
NSC=true

[Channels]
RemoteApp=false
GFX=true
DisplayControl=true
Clipboard=true
AudioInput=false
AudioOutput=true
DeviceRedirection=false
VideoRedirection=false
CameraRedirection=false
PassthroughIsBlacklist=true
Passthrough=

[Input]
Keyboard=true
Mouse=true
Multitouch=true

[Security]
ServerExtSecurity=false
ServerTlsSecurity=false
ServerNlaSecurity=false
ServerRdpSecurity=true
ClientExtSecurity=true
ClientTlsSecurity=true
ClientNlaSecurity=true
ClientRdpSecurity=false
ClientAllowFallbackToTls=true

[Certificates]
CertificateFile={self.config}/console.crt
PrivateKeyFile={self.config}/console.key

[Plugins]
Modules=wpldisplay
Required=wpldisplay
"""

    def service(self):
        return f"""[Unit]
Description=Hyper-V Enhanced Session for Ubuntu GNOME
Requires={self.grd}
After={self.grd} display-manager.service
PartOf={self.grd}
JoinsNamespaceOf={self.grd}

[Service]
Type=simple
WorkingDirectory={self.root}
User=gnome-remote-desktop
PrivateNetwork=yes
NoNewPrivileges=yes
ProtectHome=yes
ProtectSystem=strict
PrivateTmp=yes
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX AF_VSOCK
Environment=WLOG_LEVEL=WARN
Environment=HOME=/var/lib/gnome-remote-desktop
StateDirectory=gnome-remote-desktop
ExecStart=/usr/bin/freerdp-proxy {self.ini}
Restart=on-failure
RestartSec=3

[Install]
WantedBy=graphical.target
"""

    def configure(self, account):
        group = account.pw_gid
        os.chown(self.config, 0, group)
        self.config.chmod(0o750)
        # VMConnect standard RDP requires RSA-2048 on the Hyper-V side.
        for name, bits in (("console", 2048), ("local", 3072)):
            key, cert = [self.config / f"{name}.{ext}" for ext in ("key", "crt")]
            self.run("openssl", "req", "-new", "-x509", "-nodes", "-sha256", "-days", "1825",
                     "-newkey", f"rsa:{bits}", "-subj", "/CN=localhost",
                     "-addext", "subjectAltName=IP:127.0.0.1,DNS:localhost",
                     "-keyout", key, "-out", cert, stderr=subprocess.DEVNULL)
            for path in (key, cert):
                os.chown(path, 0, group)
                path.chmod(0o640)
        password = secrets.token_hex(28)
        self.write(self.ini, self.bridge_config(password), group)
        self.drop.parent.mkdir(exist_ok=True)
        self.write(self.drop, "[Service]\nPrivateNetwork=yes\n")
        self.write(self.unit, self.service())
        self.run("systemctl", "daemon-reload")
        for service in (self.grd, self.bridge):
            if self.value(service, "PrivateNetwork") != "yes":
                raise RuntimeError("private GNOME display network unavailable")
        grd = ["grdctl", "--system", "rdp"]
        self.run(*grd, "set-tls-key", self.config / "local.key")
        self.run(*grd, "set-tls-cert", self.config / "local.crt")
        self.run(*grd, "set-port", "33989")
        # Use the noninteractive form that accepts just the password on stdin.
        # GDM still authenticates the actual Ubuntu login interactively.
        subprocess.run([*grd, "set-credentials", "vmconsole"], input=password + "\n",
                       text=True, capture_output=True, check=True)
        self.run(*grd, "enable")
        self.run("systemctl", "enable", "--now", self.grd, self.bridge)

    def ready(self):
        if not all(self.active(unit) for unit in (self.grd, self.bridge)):
            return False
        grd, bridge = (self.value(unit, "MainPID") for unit in (self.grd, self.bridge))
        net = Path("/proc") / bridge / "ns/net"
        if net.samefile("/proc/1/ns/net") or not net.samefile(f"/proc/{grd}/ns/net"):
            raise RuntimeError("GNOME listener not isolated")
        if str(self.root / self.module) not in Path(f"/proc/{bridge}/maps").read_text():
            return False
        for kind, port in (("--vsock", "3389"), ("--tcp", "33989")):
            sockets = self.run("nsenter", "-t", bridge, "-n", "ss", "-Hln", kind,
                               capture=True).stdout
            if not any(field.endswith(":" + port) for field in sockets.split()):
                return False
        return True

    def setup(self):
        if not self.owned.is_file():
            # Never take over a manually configured remote login or xrdp.
            if (any(os.path.lexists(p) for p in (
                    self.unit, self.drop, self.config, self.root,
                    "/etc/gnome-remote-desktop/grd.conf"))
                    or self.active(self.grd) or self.active("xrdp.service")):
                raise RuntimeError("existing remote desktop configuration")
            self.config.mkdir(mode=0o700)
            self.owned.touch(mode=0o600)
        elif self.ready():
            # Only refresh our module on an explicit setup retry. Atomic
            # replacement leaves the live desktop on its current mapping
            # until the next bridge start. Keep credentials and units intact.
            installed = self.root / "wpldisplay.c"
            if installed.is_file() and installed.read_text() != self.module_source():
                self.build()
            return
        elif self.active(self.bridge) or self.active(self.grd):
            raise RuntimeError("display service in use, refusing to replace it")

        self.install("gnome-remote-desktop", "freerdp-proxy", "openssl", "iproute2", "util-linux")
        account = pwd.getpwnam("gnome-remote-desktop")
        self.build()
        try:
            self.configure(account)
            for _ in range(20):
                time.sleep(0.5)
                if self.ready():
                    return
            raise RuntimeError("GNOME enhanced session not ready")
        except Exception:
            # Keep the private namespace drop-in even on failure. A retry
            # recognizes our marker. Local GDM, SSH and guest policy stay up.
            self.run("systemctl", "disable", "--now", self.bridge, self.grd, check=False)
            raise
