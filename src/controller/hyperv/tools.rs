//! Short-lived CLI clients for a named machine and a specific owner run.
use super::{
    Action, Target,
    desktop::{self, Phase, catalog},
    event, file_stream, json, login, media, network,
};
use serde::Deserialize;
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Transfer {
    direction: String,
    windows: PathBuf,
    guest: String,
}

pub(super) fn execute(t: Target, expected: Option<&str>, action: Action) -> Result<(), String> {
    let entry = t.registered()?;
    let seen = t.observe()?;
    if seen.run.as_deref() != expected || !expected.is_some_and(desktop::run_id) {
        return Err("vm_session_changed".into());
    }
    let run = expected.unwrap();
    if t.root
        .join(desktop::DELETING)
        .try_exists()
        .map_err(|_| "vm_state_unavailable")?
    {
        return Err("vm_session_changed".into());
    }
    if matches!(action, Action::Diagnose) && seen.phase != Phase::Active {
        return network::inspect(&entry, &seen);
    }
    match action {
        Action::Transfer
            if matches!(seen.phase, Phase::Local | Phase::Active) && seen.live["login"] == true =>
        {
            transfer(&t, run, login::input()?)
        }
        Action::OptimizeUbuntu if seen.phase == Phase::Active => {
            super::ubuntu::request(&t, run, &seen.live)
        }
        Action::Diagnose | Action::Repair if seen.phase == Phase::Active => {
            network::request(&t, run, matches!(action, Action::Repair))
        }
        _ => Err("vm_not_active".into()),
    }
}

// Pin the relay on the command line as well as in the generated ssh_config.
// A simultaneous stop/start can replace that file, never the selected pipe.
pub(super) fn ssh(t: &Target, run: &str) -> Result<Command, String> {
    if !desktop::run_id(run) {
        return Err("vm_session_changed".into());
    }
    let config = t.terminal_dir()?.join("ssh_config");
    let exe = login::config_path(&std::env::current_exe().map_err(|_| "vm_key_error")?)?;
    let mut cmd = login::silent(login::keygen()?.with_file_name("ssh.exe"));
    cmd.arg("-F").arg(config)
        .arg("-o").arg(format!("ProxyCommand=\"{exe}\" hyperv --root . --expected-vm {} --expected-run {run} terminal-proxy",t.vm_id))
        .args(["-o","ServerAliveInterval=10","-o","ServerAliveCountMax=3","-T","hv0"])
        .stdin(Stdio::piped()).stdout(Stdio::piped());
    Ok(cmd)
}

fn guest_path(path: &str, user: &str) -> Result<String, String> {
    let home = format!("/home/{user}");
    let path = if matches!(path, "~" | ".") {
        home
    } else if let Some(part) = path.strip_prefix("~/") {
        format!("{home}/{part}")
    } else if path.starts_with('/') {
        path.into()
    } else {
        return Err("vm_file_path".into());
    };
    if path.len() > 4096
        || path.chars().any(char::is_control)
        || path.contains('\\')
        || path.split('/').any(|s| matches!(s, ".." | "."))
    {
        return Err("vm_file_path".into());
    }
    Ok(if path == "/" {
        path
    } else {
        path.trim_end_matches('/').to_owned()
    })
}

fn transfer(t: &Target, run: &str, request: Transfer) -> Result<(), String> {
    let upload = match request.direction.as_str() {
        "upload" => true,
        "download" => false,
        _ => return Err("vm_file_path".into()),
    };
    let windows = &request.windows;
    if !windows.is_absolute()
        || windows
            .to_string_lossy()
            .split(['\\', '/'])
            .any(|s| matches!(s, ".." | "."))
    {
        return Err("vm_file_path".into());
    }
    catalog::check_location(windows).map_err(|_| "vm_file_path")?;
    let user = t.profile()?.ok_or("vm_settings_required")?.username;
    let guest = guest_path(&request.guest, &user)?;
    let source = if upload {
        windows.as_path()
    } else {
        Path::new(&guest)
    };
    let name = source
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("vm_file_path")?;
    // Stream the embedded helper as this ordinary user, including for older
    // guests. Only a build-time byte count appears in the shell program.
    let command = format!(
        r#"umask 077; set -e; d=$(mktemp -d /tmp/wpl-files-XXXXXXXX); trap 'rm -f -- "$d/helper"; rmdir -- "$d"' EXIT; dd iflag=fullblock bs={} count=1 status=none of="$d/helper"; chmod 700 "$d/helper"; "$d/helper" files"#,
        media::AGENT.len()
    );
    let mut child = ssh(t, run)?
        .arg(command)
        .spawn()
        .map_err(|_| "vm_file_connection")?;
    let mut input = child.stdout.take().ok_or("vm_file_connection")?;
    let mut out = child.stdin.take().ok_or("vm_file_connection")?;
    let mut tick = Instant::now();
    let progress = |s: &file_stream::Counts| {
        if tick.elapsed() >= Duration::from_millis(500) {
            event("transferring", json!({"bytes":s.bytes,"files":s.files}));
            tick = Instant::now();
        }
    };
    let result = (|| -> Result<_, &'static str> {
        out.write_all(media::AGENT)
            .map_err(|_| "vm_file_connection")?;
        file_stream::write_msg(
            &mut out,
            json!({"path":guest,"direction":request.direction,"name":name}),
        )?;
        if upload {
            file_stream::send(windows, &mut input, &mut out, progress)
        } else {
            file_stream::receive(windows, name, &mut input, &mut out, progress)
        }
    })();
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait();
    drop(out);
    let counts = result?;
    if !status.is_ok_and(|s| s.success()) {
        return Err("vm_file_connection".into());
    }
    let dest = if upload {
        format!("{}/{name}", guest.trim_end_matches('/'))
    } else {
        windows.join(name).display().to_string()
    };
    event(
        "transferred",
        json!({"vm_id":t.vm_id,"run":run,"direction":request.direction,
        "destination":dest,"files":counts.files,"folders":counts.folders,"bytes":counts.bytes,"sha256_verified":true}),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn guest_uses_literal_paths_under_the_selected_login() {
        assert_eq!(
            guest_path("~/收件箱/$a 'b'/", "dev").unwrap(),
            "/home/dev/收件箱/$a 'b'"
        );
        assert_eq!(guest_path("~", "dev").unwrap(), "/home/dev");
        for p in [
            "",
            "~/../etc",
            "/tmp/./data",
            "~other/file",
            "/tmp/\nfile",
            "file",
        ] {
            assert!(guest_path(p, "dev").is_err());
        }
    }
}
