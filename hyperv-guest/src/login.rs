use crate::{Result, check, run};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

const STATE: &str = "/etc/hv0-login";
fn publish(name: &str, data: &str, mode: u32) -> Result<()> {
    let dest = Path::new(STATE).join(name);
    let tmp = dest.with_extension("tmp");
    if tmp.try_exists()? {
        fs::remove_file(&tmp)?;
    }
    let mut out = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(mode)
        .open(&tmp)?;
    out.write_all(data.as_bytes())?;
    out.sync_all()?;
    fs::rename(tmp, dest)?;
    Ok(())
}
fn key(s: &str) -> bool {
    s.strip_prefix("ssh-ed25519 ").is_some_and(|k| {
        k.len() == 68
            && k.starts_with("AAAAC3NzaC1lZDI1NTE5AAAAI")
            && k.bytes()
                .all(|x| x.is_ascii_alphanumeric() || matches!(x, b'/' | b'+'))
    })
}

pub fn configure(user: &str, hash: &str, public: &str) -> Result<String> {
    check(
        !matches!(
            user,
            "root" | "daemon" | "bin" | "sys" | "sudo" | "nobody" | "admin"
        ) && (1..=32).contains(&user.len())
            && user.bytes().enumerate().all(|(i, b)| {
                b.is_ascii_lowercase() || b == b'_' || (i > 0 && (b == b'-' || b.is_ascii_digit()))
            }),
    )?;
    let parts: Vec<_> = hash.split('$').collect();
    check(
        matches!(&parts[..],["","6","rounds=200000",s,h] if s.len()==16 && s.bytes().all(|x|x.is_ascii_hexdigit())&&h.len()==86&&h.bytes().all(|x|x.is_ascii_alphanumeric()||matches!(x,b'.'|b'/')))
            && key(public),
    )?;
    let host = fs::read_to_string("/etc/ssh/ssh_host_ed25519_key.pub")?
        .split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ");
    check(key(&host))?;
    fs::create_dir_all(STATE)?;
    let meta = fs::symlink_metadata(STATE)?;
    check(meta.is_dir() && meta.uid() == 0 && meta.mode() & 0o022 == 0)?;
    let stamp = Path::new(STATE).join("account");
    let home = format!("/home/{user}");
    let fresh = !stamp.try_exists()?;
    if fresh {
        for db in ["/etc/passwd", "/etc/group"] {
            check(
                !fs::read_to_string(db)?
                    .lines()
                    .any(|s| s.split(':').next() == Some(user)),
            )?;
        }
        check(
            fs::symlink_metadata(&home).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
        )?;
        run(
            &[
                "useradd",
                "--create-home",
                "--user-group",
                "--shell",
                "/bin/bash",
                user,
            ],
            None,
        )?;
    }
    let passwd = fs::read_to_string("/etc/passwd")?;
    let fields = passwd
        .lines()
        .find(|s| s.split(':').next() == Some(user))
        .ok_or("missing user")?
        .split(':')
        .collect::<Vec<_>>();
    check(fields.len() == 7 && fields[5] == home && fields[6] == "/bin/bash")?;
    let uid = fields[2].parse::<u32>()?;
    let m = fs::symlink_metadata(home)?;
    check((1000..60000).contains(&uid) && m.is_dir() && m.uid() == uid)?;
    let mut account: Value = if fresh {
        let v = json!({"user":user,"uid":uid});
        publish("account", &v.to_string(), 0o600)?;
        v
    } else {
        serde_json::from_slice(&fs::read(stamp)?)?
    };
    check(account["user"] == user && account["uid"] == uid)?;
    let update = hex::encode(Sha256::digest(hash.as_bytes()));
    if account["update"] != update {
        run(
            &["chpasswd", "--encrypted"],
            Some(&format!("{user}:{hash}\n")),
        )?;
        account["update"] = json!(update);
        publish("account", &account.to_string(), 0o600)?;
    }
    if !run(&["id", "-nG", user], None)?
        .split_whitespace()
        .any(|s| s == "sudo")
    {
        run(&["usermod", "-aG", "sudo", user], None)?;
    }
    publish("authorized_keys", &format!("{public}\n"), 0o644)?;
    publish(
        "sshd_config",
        &format!(
            "HostKey /etc/ssh/ssh_host_ed25519_key
AllowUsers {user}
AuthorizedKeysFile /etc/hv0-login/authorized_keys
PubkeyAuthentication yes
AuthenticationMethods publickey
PasswordAuthentication no
KbdInteractiveAuthentication no
PermitRootLogin no
DisableForwarding yes
PermitTunnel no
UsePAM yes
PrintMotd no
AcceptEnv LANG LC_*
Subsystem sftp internal-sftp
"
        ),
        0o644,
    )?;
    fs::create_dir_all("/run/sshd")?;
    run(
        &["/usr/sbin/sshd", "-t", "-f", "/etc/hv0-login/sshd_config"],
        None,
    )?;
    run(&["systemctl", "start", "hv0-ssh.socket"], None)?;
    run(
        &["systemctl", "is-active", "--quiet", "hv0-ssh.socket"],
        None,
    )?;
    Ok(host)
}
