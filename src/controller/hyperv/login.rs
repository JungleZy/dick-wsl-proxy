//! Secrets enter via the desktop's stdin pipe. Only a public key and
//! a salted password verifier travel to the paired guest.
use super::{Link, REG, Registration, Target, credential, desktop_store, event, json, save};
use serde::Deserialize;
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use wsl_proxyctl::hyperv_desktop::settings::Profile;

const BAD: &str = "vm_login_invalid";
const KEY: &str = "vm_key_error";
const STALE: &str = "vm_settings_stale";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Form {
    revision: u64,
    username: String,
    password: String,
    pub(super) residential: desktop_store::ResidentialSettings,
}

impl Form {
    #[cfg(windows)]
    pub(super) fn from_backup(p: Profile) -> Result<Self, String> {
        let form = Self {
            revision: 0,
            username: p.username,
            password: p.password,
            residential: serde_json::from_value(p.residential).map_err(|_| BAD)?,
        };
        form.validate_new()?;
        if form.password.is_empty() {
            return Err(BAD.into());
        }
        Ok(form)
    }
    pub(super) fn validate_new(&self) -> Result<(), String> {
        if self.revision != 0
            || !valid_user(&self.username)
            || self.password.len() > 255
            || self.password.chars().any(char::is_control)
        {
            return Err(BAD.into());
        }
        Ok(())
    }
}

fn valid_user(user: &str) -> bool {
    !matches!(
        user,
        "root" | "nobody" | "sudo" | "admin" | "daemon" | "bin" | "sys"
    ) && (1..=32).contains(&user.len())
        && user.bytes().enumerate().all(|(i, c)| {
            c.is_ascii_lowercase() || c == b'_' || (i > 0 && (c.is_ascii_digit() || c == b'-'))
        })
}

fn verifier(password: &str) -> Result<String, String> {
    if password.is_empty() || password.len() > 255 || password.chars().any(char::is_control) {
        return Err(BAD.into());
    }
    let salt = &uuid::Uuid::new_v4().simple().to_string()[..16];
    let params = sha_crypt::Sha512Params::new(200_000).map_err(|_| BAD)?;
    let encoded = sha_crypt::sha512_crypt_b64(password.as_bytes(), salt.as_bytes(), &params)
        .map_err(|_| BAD)?;
    Ok(["$6$rounds=200000", salt, &encoded].join("$"))
}

pub(super) fn silent(exe: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    cmd.stdin(Stdio::null()).stderr(Stdio::null());
    cmd
}

pub(super) fn keygen() -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        let mut buf = [0u16; 1024];
        // SAFETY: the system directory is copied within the given slice size.
        let n = unsafe {
            windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW(
                buf.as_mut_ptr(),
                buf.len() as u32,
            )
        } as usize;
        if n > 0 && n < buf.len() {
            return Ok(
                PathBuf::from(String::from_utf16_lossy(&buf[..n])).join("OpenSSH/ssh-keygen.exe")
            );
        }
    }
    Err(KEY.into())
}

fn public_key(key: &str) -> Result<String, String> {
    let mut fields = key.split_whitespace();
    let algorithm = fields.next().ok_or(KEY)?;
    let blob = fields.next().ok_or(KEY)?;
    if algorithm != "ssh-ed25519"
        || blob.len() != 68
        || !blob.starts_with("AAAAC3NzaC1lZDI1NTE5AAAAI")
        || !blob
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/'))
    {
        return Err(KEY.into());
    }
    Ok(format!("{algorithm} {blob}"))
}

fn local_key(target: &Target, prior: Option<&Profile>) -> Result<String, String> {
    let dir = target.terminal_dir()?;
    fs::create_dir_all(&dir).map_err(|_| KEY)?;
    let key = dir.join("id_ed25519");
    if !key.try_exists().map_err(|_| KEY)? {
        if prior.is_some() || dir.join("id_ed25519.pub").exists() {
            return Err(KEY.into());
        }
        let status = silent(keygen()?)
            .args([
                "-q",
                "-t",
                "ed25519",
                "-N",
                "",
                "-C",
                "hyperv-terminal",
                "-f",
            ])
            .arg(&key)
            .stdout(Stdio::null())
            .status()
            .map_err(|_| KEY)?;
        if !status.success() {
            return Err(KEY.into());
        }
    }
    let out = silent(keygen()?)
        .args(["-y", "-P", "", "-f"])
        .arg(key)
        .output()
        .map_err(|_| KEY)?;
    if !out.status.success() {
        return Err(KEY.into());
    }
    let public = public_key(std::str::from_utf8(&out.stdout).map_err(|_| KEY)?)?;
    if prior.is_some_and(|p| p.public_key != public) {
        return Err(KEY.into());
    }
    Ok(public)
}

pub(super) fn input<T: serde::de::DeserializeOwned>() -> Result<T, String> {
    read_input(16 * 1024)
}

pub(super) fn read_input<T: serde::de::DeserializeOwned>(limit: usize) -> Result<T, String> {
    let mut buf = Vec::new();
    std::io::stdin()
        .take(limit as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|_| BAD)?;
    let parsed = serde_json::from_slice::<T>(&buf);
    credential::wipe(&mut buf);
    if buf.len() > limit {
        return Err(BAD.into());
    }
    parsed.map_err(|_| BAD.into())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProxyUpdate {
    revision: u64,
    residential: desktop_store::ResidentialSettings,
}

pub(super) fn set_proxy(target: &Target, reg: Registration, check: bool) -> Result<(), String> {
    let update: ProxyUpdate = input()?;
    let p = target
        .profile()?
        .filter(|p| reg.database && p.revision == update.revision)
        .ok_or(STALE)?;
    if update.residential.is_blank() {
        return Err("vm_proxy_missing".into());
    }
    if check {
        reg.with_proxy(&update.residential)?;
        event(
            "proxy_checked",
            json!({"vm_id":target.vm_id,"revision":p.revision}),
        );
        return Ok(());
    }
    configure(
        target,
        reg,
        Form {
            revision: p.revision,
            username: p.username,
            password: p.password,
            residential: update.residential,
        },
    )
}

pub(super) fn configure(
    target: &Target,
    mut reg: Registration,
    mut form: Form,
) -> Result<(), String> {
    if !valid_user(&form.username) {
        return Err(BAD.into());
    }
    let existing = target.profile()?;
    let old = existing.as_ref();
    if old.map_or(0, |p| p.revision) != form.revision || (existing.is_none() && reg.database) {
        return Err(STALE.into());
    }
    if old.is_some_and(|p| p.username != form.username && target.username_fixed(p)) {
        return Err("vm_user_fixed".into());
    }
    let settings = form.residential;
    if !settings.is_blank() {
        reg.with_proxy(&settings)?;
    }
    if form.password.is_empty() {
        if old.is_some() {
            return Err(BAD.into());
        }
        form.password = uuid::Uuid::new_v4().simple().to_string()[..24].to_owned();
    }
    let crypt = match old {
        Some(p) if p.password == form.password => p.crypt.clone(),
        _ => verifier(&form.password)?,
    };
    let profile = Profile {
        revision: form.revision.checked_add(1).ok_or(STALE)?,
        username: form.username,
        password: form.password,
        crypt,
        residential: serde_json::to_value(&settings).map_err(|_| "vm_proxy_invalid")?,
        public_key: local_key(target, old)?,
        host_key: old.and_then(|p| p.host_key.clone()),
    };
    target.save_profile(&profile, form.revision)?;
    reg.database = true;
    reg.proxy_ready = !settings.is_blank();
    reg.protocol = settings.protocol;
    save(&target.root, REG, reg)?;
    event(
        "configured",
        json!({"saved":true,"revision":profile.revision}),
    );
    Ok(())
}

pub(super) fn config_path(path: &Path) -> Result<String, String> {
    let s = path.to_str().ok_or(KEY)?.replace('\\', "/");
    if s.chars()
        .any(|c| c.is_control() || "%\"$&|<>^".contains(c) || c == '\x60')
    {
        return Err(KEY.into());
    }
    Ok(s)
}

pub(super) fn prepare(
    target: &Target,
    p: &mut Profile,
    link: &Link,
    run: &str,
) -> Result<(), String> {
    local_key(target, Some(p))?;
    let response = link
        .call(json!(["login", p.username, p.crypt, p.public_key]))
        .map_err(|_| "vm_user_setup")?;
    let host = public_key(response.as_str().ok_or(KEY)?)?;
    if p.host_key.as_ref().is_some_and(|old| old != &host) {
        return Err("vm_ssh_host_changed".into());
    }
    if p.host_key.is_none() {
        p.host_key = Some(host.clone());
        let old = p.revision;
        p.revision = old.checked_add(1).ok_or(STALE)?;
        target.save_profile(p, old)?;
    }
    let actual = target.terminal_dir()?;
    let dir = config_path(&actual)?;
    let exe = config_path(&wsl_proxyctl::paths::program_dir()?.join("wsl-proxyctl.exe"))?;
    let id = &target.vm_id;
    let username = &p.username;
    let config = format!(
        r#"Host hv0
    HostName hv0
    HostKeyAlias hv-{id}
    User {username}
    BatchMode yes
    IdentitiesOnly yes
    IdentityAgent none
    IdentityFile "{dir}/id_ed25519"
    StrictHostKeyChecking yes
    UpdateHostKeys no
    UserKnownHostsFile "{dir}/known_hosts"
    GlobalKnownHostsFile none
    HostKeyAlgorithms ssh-ed25519
    ForwardAgent no
    ClearAllForwardings yes
    ConnectTimeout 12
    ProxyCommand "{exe}" hyperv --root . --expected-vm {id} --expected-run {run} terminal-proxy
"#
    );
    fs::write(actual.join("known_hosts"), format!("hv-{id} {host}\n")).map_err(|_| KEY)?;
    fs::write(actual.join("ssh_config"), config).map_err(|_| KEY)?;
    event("login", json!({"configured":true}));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn safe_linux_login_and_credentials_only() {
        assert!(valid_user("dev_1"));
        for bad in [
            "root", "nobody", "sudo", "-opt", "1x", "x:a", "a b", "x\n", "x/", "",
        ] {
            assert!(!valid_user(bad));
        }
        assert!(!valid_user(&"d".repeat(33)));
        for bad in ["", "a\nb", "a\0b"] {
            assert!(verifier(bad).is_err())
        }
        assert!(public_key("ssh-rsa invalid").is_err());
    }
}
