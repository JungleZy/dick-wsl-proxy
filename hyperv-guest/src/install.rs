use crate::{Result, check, command, run};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
};

const SERVICE: &str = "[Unit]
Description=Paired Hyper-V guest
After=local-fs.target systemd-modules-load.service
[Service]
WorkingDirectory=/opt/hv0
ExecStartPre=-/usr/sbin/modprobe hv_sock
ExecStart=/opt/hv0/agent serve
Restart=always
RestartSec=2
[Install]
WantedBy=multi-user.target
";
const SOCKET: &str = "[Unit]
Description=Local Hyper-V terminal
After=systemd-modules-load.service
[Socket]
ListenStream=vsock::46744
Accept=yes
MaxConnections=32
";
const SSH: &str = "[Unit]
Description=Interactive session on this VM
After=systemd-user-sessions.service
[Service]
ExecStart=/usr/sbin/sshd -i -e -f /etc/hv0-login/sshd_config
StandardInput=socket
StandardOutput=socket
StandardError=journal
RuntimeDirectory=sshd
RuntimeDirectoryPreserve=yes
";

/// Update the executable on a disconnected maintenance boot. The old
/// process keeps its open executable and guard until normal shutdown.
pub fn upgrade() -> Result<()> {
    use std::io::Write;
    let dir = Path::new("/opt/hv0");
    let net = crate::Network::load(fs::read_to_string(dir.join("slot"))?.trim().parse()?)?;
    let dev = crate::interface()?;
    check(
        fs::read_to_string(format!("/sys/class/net/{dev}/operstate"))?.trim() != "up"
            && command(&["ip", "-4", "route", "show", "default"])?.is_empty()
            && command(&["ip", "-6", "route", "show", "default"])?.is_empty()
            && crate::table()?.contains("policy drop"),
    )?;
    let dns_uid = command(&["id", "-u", "systemd-resolve"])?.parse()?;
    for active in [false, true] {
        run(
            &["nft", "-c", "-f", "-"],
            Some(&net.rules(&dev, 1, dns_uid, active, crate::docker_installed())),
        )?;
    }
    let path = dir.join("agent");
    let agent = fs::read("/proc/self/exe")?;
    check(fs::symlink_metadata(&path)?.is_file())?;
    if fs::read(&path)? != agent {
        let next = dir.join(format!(".agent-{}", std::process::id()));
        let mut file = fs::File::create_new(&next)?;
        let result = (|| -> Result<()> {
            file.write_all(&agent)?;
            file.set_permissions(fs::Permissions::from_mode(0o755))?;
            file.sync_all()?;
            check(fs::read(&next)? == agent)?;
            let previous = dir.join("agent.previous");
            if previous.try_exists()? {
                check(fs::symlink_metadata(&previous)?.is_file())?;
                fs::remove_file(&previous)?;
            }
            fs::hard_link(&path, previous)?;
            fs::rename(&next, &path)?;
            fs::File::open(dir)?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(next);
        }
        result?;
    }
    println!("upgraded");
    Ok(())
}

/// This entry point is only used on a new disconnected copy. Never replace
/// the account, home directory or user-managed application files.
pub fn rebind(slot: u8) -> Result<()> {
    use std::io::Read;
    check((1..=63).contains(&slot) && Path::new("/etc/hv0-login/account").is_file())?;
    let mut key = [0u8; 32];
    std::io::stdin().read_exact(&mut key)?;
    check(key != [0; 32] && fs::read("/opt/hv0/key")? != key)?;
    let agent = fs::read("/proc/self/exe")?;
    fs::write("/opt/hv0/agent.next", &agent)?;
    fs::set_permissions("/opt/hv0/agent.next", fs::Permissions::from_mode(0o755))?;
    fs::rename("/opt/hv0/agent.next", "/opt/hv0/agent")?;
    fs::write("/opt/hv0/key", key)?;
    fs::set_permissions("/opt/hv0/key", fs::Permissions::from_mode(0o600))?;
    fs::write("/opt/hv0/slot", slot.to_string())?;
    fs::write("/etc/systemd/system/hv0.service", SERVICE)?;
    fs::write("/etc/hostname", format!("wpl-{slot:02}\n"))?;
    let random = fs::read_to_string("/proc/sys/kernel/random/uuid")?;
    let id = random.trim().replace('-', "");
    check(id.len() == 32)?;
    fs::write("/etc/machine-id", format!("{id}\n"))?;
    if Path::new("/var/lib/dbus/machine-id").is_file()
        && !Path::new("/var/lib/dbus/machine-id").is_symlink()
    {
        fs::write("/var/lib/dbus/machine-id", format!("{id}\n"))?;
    }
    for kind in ["ed25519", "rsa", "ecdsa"] {
        for ext in ["", ".pub"] {
            let path = format!("/etc/ssh/ssh_host_{kind}_key{ext}");
            if Path::new(&path).try_exists()? {
                fs::remove_file(path)?;
            }
        }
    }
    command(&["ssh-keygen", "-A"])?;
    check(Path::new("/etc/ssh/ssh_host_ed25519_key.pub").is_file())?;
    command(&["sync"])?;
    println!("rebound");
    Ok(())
}

/// Only the plain, final ext4 root partition created by our direct layout
/// qualifies. Never guess a device or use a forced filesystem resize.
pub fn grow(gib: u16) -> Result<()> {
    use std::process::Stdio;
    check((32..=512).contains(&gib))?;
    let root = command(&["findmnt", "-nro", "SOURCE", "/"])?;
    check(command(&["findmnt", "-nro", "FSTYPE", "/"])? == "ext4")?;
    let p = root.strip_prefix("/dev/sda").ok_or("unsupported root")?;
    check(!p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))?;
    let size = u64::from(gib) << 30;
    check(command(&["blockdev", "--getsize64", "/dev/sda"])?.parse::<u64>()? == size)?;
    let start = fs::read_to_string(format!("/sys/class/block/sda{p}/start"))?
        .trim()
        .parse::<u64>()?
        * 512;
    let end = || -> Result<u64> {
        Ok(start + command(&["blockdev", "--getsize64", &root])?.parse::<u64>()?)
    };
    let resize = |args: &[&str]| -> Result<()> {
        let status = crate::timeout_command()
            .args(["-k", "2", "90"])
            .args(args)
            .env_clear()
            .env("PATH", crate::PATH)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        check(status.success())
    };
    if end()? + (16 << 20) < size {
        resize(&["growpart", "/dev/sda", p])?;
    }
    check(end()? + (16 << 20) >= size)?;
    resize(&["resize2fs", &root])?;
    let stats = command(&["stat", "-f", "-c", "%S %b", "/"])?;
    let (block, count) = stats.split_once(' ').ok_or("filesystem size")?;
    check(block.parse::<u64>()? * count.parse::<u64>()? > (size - start) * 9 / 10)?;
    println!("expanded");
    Ok(())
}

pub fn install(slot: u8) -> Result<()> {
    let root = Path::new("/target");
    check(
        (1..=63).contains(&slot)
            && root.join("etc/os-release").exists()
            && root.join("usr/sbin/sshd").is_file(),
    )?;
    let key = fs::read("/run/wpl-media/key")?;
    check(key.len() == 32)?;
    let write = |path: &str, data: &[u8], mode| -> Result<()> {
        let to = root.join(path);
        fs::create_dir_all(to.parent().unwrap())?;
        fs::write(&to, data)?;
        fs::set_permissions(to, fs::Permissions::from_mode(mode))?;
        Ok(())
    };
    write("opt/hv0/agent", &fs::read("/proc/self/exe")?, 0o755)?;
    write("opt/hv0/key", &key, 0o600)?;
    write("opt/hv0/slot", slot.to_string().as_bytes(), 0o600)?;
    write("etc/systemd/system/hv0.service", SERVICE.as_bytes(), 0o644)?;
    write(
        "etc/systemd/system/hv0-ssh.socket",
        SOCKET.as_bytes(),
        0o644,
    )?;
    write("etc/systemd/system/hv0-ssh@.service", SSH.as_bytes(), 0o644)?;
    write("etc/hostname", format!("wpl-{slot:02}\n").as_bytes(), 0o644)?;
    write("etc/cloud/cloud-init.disabled", b"", 0o644)?;
    write("etc/modules-load.d/hv0.conf", b"hv_sock\n", 0o644)?;
    for path in [
        "system/ssh.socket",
        "system/ssh.service",
        "system-generators/systemd-ssh-generator",
    ] {
        let unit = root.join("etc/systemd").join(path);
        fs::create_dir_all(unit.parent().unwrap())?;
        if unit.symlink_metadata().is_ok() {
            fs::remove_file(&unit)?
        }
        symlink("/dev/null", unit)?;
    }
    let net = root.join("etc/netplan");
    fs::create_dir_all(&net)?;
    for item in fs::read_dir(net)? {
        let path = item?.path();
        if path.extension().is_some_and(|x| x == "yaml") {
            fs::rename(&path, path.with_extension("installer"))?
        }
    }
    write(
        "etc/netplan/70-wpl.yaml",
        b"network:
  version: 2
  renderer: networkd
  ethernets:
    lab:
      match: {name: \"e*\"}
      optional: true
      dhcp4: false
      dhcp6: false
      accept-ra: false
      link-local: []
",
        0o600,
    )?;
    write(
        "etc/NetworkManager/conf.d/90-wpl.conf",
        b"[keyfile]\nunmanaged-devices=interface-name:e*\n",
        0o644,
    )?;
    let gdm = root.join("etc/gdm3/custom.conf");
    if gdm.is_file() {
        let cfg =
            fs::read_to_string(&gdm)?.replacen("[daemon]", "[daemon]\nInitialSetupEnable=false", 1);
        fs::write(gdm, cfg)?;
    }
    run(&["chroot", "/target", "ssh-keygen", "-A"], None)?;
    run(
        &[
            "systemctl",
            "--root=/target",
            "enable",
            "hv0.service",
            "systemd-networkd.service",
            "systemd-resolved.service",
        ],
        None,
    )?;
    // Probe the target, not the live installer. The host sets the transport
    // after shutdown. No display packages are installed from this offline hook.
    let gnome = [
        "usr/share/wayland-sessions/ubuntu.desktop",
        "usr/bin/gnome-shell",
        "usr/sbin/gdm3",
    ]
    .iter()
    .all(|file| root.join(file).is_file());
    if gnome {
        write("etc/wpl-hvsocket", b"ubuntu-gnome\n", 0o644)?;
    }
    write("etc/wpl-installed", b"ubuntu-26.04.1-desktop\n", 0o644)?;
    unsafe { libc::sync() };
    run(&["modprobe", "hv_sock"], None)?;
    let net = crate::Network::load(slot)?;
    let mut ch = crate::channel(&net, key.try_into().map_err(|_| "install key")?)?;
    ch.send(&serde_json::json!(["installed", slot, gnome]))?;
    check(ch.receive()? == true)
}
