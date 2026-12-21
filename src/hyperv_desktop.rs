//! Per-user reference to the paired VM, separate from the WSL store and owner.
pub mod catalog;
#[cfg(windows)]
pub mod manager;
#[cfg(windows)]
pub mod operations;
#[cfg(windows)]
pub mod residences;
#[cfg(windows)]
pub mod resources;
pub mod settings;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

pub const NAME: &str = "WPL-HV0-261220";
pub const POINTER: &str = "desktop.json";
pub const JOURNAL: &str = "hyperv-session.json";
pub const DELETING: &str = "hyperv-deleting.json";
pub const LAST_ZONE: &str = "hyperv-timezone.json";
pub const UBUNTU_SETUP: &str = "hyperv-ubuntu.json";

pub fn directory() -> Result<PathBuf, String> {
    Ok(crate::paths::state_dir()?.with_file_name("WSLProxyLab-HyperV"))
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub root: PathBuf,
    pub vm_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    DeletePending,
    Starting,
    Active,
    Local,
    Stopping,
    Verifying,
    Recover,
    Unconfirmed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Observation {
    pub phase: Phase,
    pub run: Option<String>,
    pub offline_confirmed: bool,
    pub proxy: String,
    pub configured: bool,
    pub proxy_ready: bool,
    pub live: Value,
}

pub fn run_id(id: &str) -> bool {
    id.len() == 12 && id.bytes().all(|c| c.is_ascii_hexdigit())
}

fn read(path: &Path) -> io::Result<Vec<u8>> {
    read_file(fs::File::open(path)?)
}

fn read_file(file: fs::File) -> io::Result<Vec<u8>> {
    use io::Read;
    let mut bytes = Vec::new();
    file.take(65537).read_to_end(&mut bytes)?;
    if bytes.len() > 65536 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

impl Target {
    pub fn ubuntu_setup(&self) -> Option<Value> {
        let path = self.root.join(UBUNTU_SETUP);
        catalog::check_location(&path).ok()?;
        let data: Value = serde_json::from_slice(&read(&path).ok()?).ok()?;
        (data["vm_id"] == self.vm_id).then_some(data)
    }

    pub fn last_zone(&self) -> Option<String> {
        let data: Value = serde_json::from_slice(&read(&self.root.join(LAST_ZONE)).ok()?).ok()?;
        let zone = data["timezone"].as_str()?;
        (data["vm_id"] == self.vm_id
            && data["run"].as_str().is_some_and(run_id)
            && !zone.is_empty()
            && zone.len() <= 100
            && zone
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/_+-".contains(&b)))
        .then(|| zone.to_owned())
    }
    pub fn load() -> Result<Option<Self>, String> {
        let raw = match read(&directory()?.join(POINTER)) {
            Ok(raw) => raw,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("vm_pointer_unavailable".into()),
        };
        let target: Self = serde_json::from_slice(&raw).map_err(|_| "vm_pointer_invalid")?;
        if !target.root.is_absolute()
            || !uuid::Uuid::parse_str(&target.vm_id).is_ok_and(|id| id.to_string() == target.vm_id)
        {
            return Err("vm_pointer_invalid".into());
        }
        Ok(Some(target))
    }

    pub fn observe(&self) -> Result<Observation, String> {
        catalog::check_location(&self.root)?;
        let parse = |file: fs::File| -> Result<Value, String> {
            let raw = read_file(file).map_err(|_| "vm_record_unavailable")?;
            serde_json::from_slice(&raw).map_err(|_| "vm_record_invalid".into())
        };
        let open =
            |name: &str| fs::File::open(self.root.join(name)).map_err(|_| "vm_record_unavailable");
        let reg = parse(open("hyperv.json")?)?;
        // The owner publishes by atomic rename. A path lookup after reading
        // could give an old record the timestamp of a different session.
        let file = open(JOURNAL)?;
        let modified = file.metadata().and_then(|m| m.modified()).ok();
        let journal = parse(file)?;
        if reg["vm_id"] != self.vm_id || journal["vm_id"] != self.vm_id {
            return Err("vm_identity_changed".into());
        }
        let run = journal["run"]
            .as_str()
            .filter(|s| run_id(s))
            .map(str::to_owned);
        let mut obs = Observation {
            phase: Phase::Idle,
            offline_confirmed: run
                .as_ref()
                .is_some_and(|id| self.root.join(format!("{id}.finished")).is_file()),
            run,
            configured: reg["database"] == true,
            proxy_ready: reg["proxy_ready"] == true,
            proxy: if reg["proxy_ready"] == true {
                format!(
                    "{} · 已保存",
                    reg["protocol"].as_str().unwrap_or("?").to_ascii_uppercase()
                )
            } else {
                "未配置 · 仅本地".into()
            },
            live: Value::Null,
        };
        if journal["phase"] == "idle" {
            if self
                .root
                .join(DELETING)
                .try_exists()
                .map_err(|_| "vm_record_unavailable")?
            {
                obs.phase = Phase::DeletePending;
            }
            return Ok(obs);
        }
        let id = obs.run.as_deref().ok_or("vm_record_invalid")?;
        let lock = fs::File::open(self.root.join("hyperv.lock")).map_err(|_| "vm_lock_error")?;
        // Only check a non-idle owner. Never block a start or create resources.
        match lock.try_lock_shared() {
            Ok(()) => {
                obs.phase = Phase::Recover;
                return Ok(obs);
            }
            Err(fs::TryLockError::WouldBlock) => {}
            Err(_) => return Err("vm_lock_error".into()),
        }
        obs.phase = match journal["phase"].as_str() {
            Some("stopping") => Phase::Stopping,
            Some("starting") => Phase::Starting,
            Some("verifying") => Phase::Verifying,
            Some("active" | "local") if self.root.join(format!("{id}.stop")).is_file() => {
                Phase::Stopping
            }
            Some("active" | "local") => {
                let recent = modified
                    .and_then(|at| at.elapsed().ok())
                    .is_some_and(|d| d < Duration::from_secs(15));
                if recent
                    && journal["phase"] == "local"
                    && journal["live"]["isolated"] == true
                    && journal["live"]["login"] == true
                {
                    obs.live = journal["live"].clone();
                    Phase::Local
                } else if recent
                    && journal["phase"] == "active"
                    && journal["live"]["healthy"] == true
                {
                    obs.live = journal["live"].clone();
                    Phase::Active
                } else {
                    Phase::Unconfirmed
                }
            }
            _ => return Err("vm_record_invalid".into()),
        };
        Ok(obs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_dead_vm_owner_never_appears_online_and_another_id_is_refused() {
        let vm_id = uuid::Uuid::new_v4().to_string();
        let root = std::env::temp_dir().join(format!("vm-view-{vm_id}"));
        fs::create_dir(&root).unwrap();
        let target = Target {
            root: root.clone(),
            vm_id: vm_id.clone(),
        };
        fs::write(
            root.join("hyperv.json"),
            json!({"vm_id":vm_id,"protocol":"socks5","credential":"sample"}).to_string(),
        )
        .unwrap();
        let lock = fs::File::create_new(root.join("hyperv.lock")).unwrap();
        let state = |id: &str, phase: &str, healthy: bool| {
            fs::write(
                root.join(JOURNAL),
                json!({"vm_id":id, "phase":phase, "run":"123456789abc","live":{"healthy":healthy}})
                    .to_string(),
            )
            .unwrap();
        };
        state(&vm_id, "active", true);
        assert_eq!(target.observe().unwrap().phase, Phase::Recover);
        lock.try_lock().unwrap();
        assert_eq!(target.observe().unwrap().phase, Phase::Active);
        state(&vm_id, "active", false);
        assert_eq!(target.observe().unwrap().phase, Phase::Unconfirmed);
        state(&vm_id, "verifying", false);
        assert_eq!(target.observe().unwrap().phase, Phase::Verifying);
        state(&vm_id, "idle", false);
        assert!(!target.observe().unwrap().offline_confirmed);
        fs::write(root.join(DELETING), b"{}").unwrap();
        assert_eq!(target.observe().unwrap().phase, Phase::DeletePending);
        state("different", "idle", false);
        assert_eq!(target.observe().unwrap_err(), "vm_identity_changed");
        drop(lock);
        fs::remove_dir_all(root).unwrap();
    }
}
