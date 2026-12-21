//! Shared package identity and one-time handover of a running WSL installation.
//! Only the original authenticated pipe can be reused. The old EXE is never started.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

mod handoff;
pub use handoff::finish_handoff;
#[cfg(windows)]
pub(crate) use handoff::snapshot;

pub const HANDOFF: &str = "desktop-handoff.json";
pub const NEXT: &str = "desktop-handoff.next";
pub(crate) const HANDOFF_TEMP: &str = "desktop-handoff.tmp";
pub const STORE: &str = "desktop.sqlite";
pub const CONTROLLER: &str = "wsl-proxyctl.exe";
pub const ENVIRONMENT_API: u64 = 1;

pub fn compatible(manifest: &Value) -> bool {
    manifest["verification"]["environment_api"].as_u64() == Some(ENVIRONMENT_API)
}

pub fn unified(dir: &Path) -> Result<bool, String> {
    let path = dir.join("release.json");
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err("package_manifest_unavailable".into()),
    };
    let manifest: Value = serde_json::from_slice(&bytes).map_err(|_| "package_manifest_invalid")?;
    if !compatible(&manifest) {
        return Ok(false);
    }
    let mut version_ok = manifest["version"] == env!("CARGO_PKG_VERSION");
    #[cfg(windows)]
    if !version_ok
        && manifest["verification"]["component_api"] == 1
        && crate::paths::data_dir().as_deref() == Ok(dir)
        && crate::paths::program_dir().is_ok_and(|p| p != dir)
    {
        version_ok = true;
    }
    if manifest["product"] != "wsl-proxy" || !version_ok {
        return Err("package_version_mismatch".into());
    }
    Ok(true)
}

/// A snapshot lives in the new package. Finalize the last WAL writes only
/// under the normal controller lock, after the previous owner has exited.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Handoff {
    pub source: PathBuf,
    pub controller_sha256: String,
    pub snapshot_sha256: String,
}

pub fn pending(dir: &Path) -> Result<Option<Handoff>, String> {
    let path = dir.join(HANDOFF);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !path.is_symlink() => {
            return Ok(None);
        }
        Err(_) => return Err("handoff_unavailable".into()),
    };
    let h: Handoff = serde_json::from_slice(&bytes).map_err(|_| "handoff_invalid")?;
    let digest = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
    if path.is_symlink()
        || !h.source.is_absolute()
        || h.source == dir
        || !digest(&h.controller_sha256)
        || !digest(&h.snapshot_sha256)
    {
        return Err("handoff_invalid".into());
    }
    #[cfg(windows)]
    if !matches!(h.source.components().next(),Some(std::path::Component::Prefix(p)) if matches!(p.kind(),std::path::Prefix::Disk(_)))
    {
        return Err("handoff_invalid".into());
    }
    Ok(Some(h))
}

pub fn hash_matches(path: &Path, expected: &str) -> bool {
    !path.is_symlink()
        && crate::update::file_sha256(path).is_ok_and(|s| s.eq_ignore_ascii_case(expected))
}

pub fn installed_policy(dir: &Path) -> Result<Option<PathBuf>, String> {
    if !unified(dir)? {
        return Ok(None);
    }
    // While a previous owner is still saving preferences, it is authoritative.
    // After finalization all registrations use the same local file.
    let file = match pending(dir)? {
        Some(h) => h.source.join(STORE),
        None => dir.join(STORE),
    };
    Ok(Some(file))
}

#[cfg(windows)]
pub fn previous_controller() -> Result<Option<crate::ipc::RunningController>, String> {
    let Some(h) = pending(&crate::paths::data_dir()?)? else {
        return Ok(None);
    };
    let path = h.source.join(CONTROLLER);
    if !path.try_exists().map_err(|_| "handoff_unavailable")? {
        return Ok(None);
    }
    if !hash_matches(&path, &h.controller_sha256) {
        return Err("handoff_controller_changed".into());
    }
    let peer = crate::ipc::RunningController::attach(&path)?;
    match peer.request(&serde_json::json!({"command":"status"})) {
        Ok(_) => Ok(Some(peer)),
        Err(e) if e == "ipc_unavailable: Windows error 2" => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn old_packages_cannot_replace_the_environment_controller() {
        assert!(!compatible(&serde_json::json!({"verification":{}})));
        assert!(!compatible(
            &serde_json::json!({"verification":{"environment_api":2}})
        ));
        assert!(compatible(
            &serde_json::json!({"verification":{"environment_api":1}})
        ));
    }
}
