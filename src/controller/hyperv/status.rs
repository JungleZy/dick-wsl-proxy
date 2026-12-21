//! CLI health reporting and exit probes use the desktop's live observation.
//! A suspended owner can retain its lock while its last healthy sample expires.
use super::{Target, Value, desktop};
use std::path::Path;

pub(super) fn phase<'a>(
    root: &Path,
    previous: &'a Value,
    owner_running: bool,
) -> Result<&'a str, String> {
    let recorded = previous["phase"].as_str().unwrap_or("unknown");
    if recorded == "idle" {
        if root
            .join(desktop::DELETING)
            .try_exists()
            .map_err(|_| "vm_state_unavailable")?
        {
            return Ok("delete_pending");
        }
        return Ok("idle");
    }
    if !owner_running {
        return Ok("recovery_required");
    }
    if !matches!(recorded, "active" | "local") {
        return Ok(recorded);
    }
    let run = previous["run"]
        .as_str()
        .filter(|id| desktop::run_id(id))
        .ok_or("vm_record_invalid")?;
    let target = Target {
        root: root.to_owned(),
        vm_id: previous["vm_id"]
            .as_str()
            .ok_or("vm_record_invalid")?
            .to_owned(),
    };
    let observed = target.observe()?;
    // A stop or a restart can race the identity checks in the command handler.
    if observed.run.as_deref() != Some(run) {
        return Err("vm_session_changed".into());
    }
    use desktop::Phase;
    match observed.phase {
        Phase::Active if recorded == "active" => Ok("active"),
        Phase::Local if recorded == "local" => Ok("local"),
        Phase::Stopping => Ok("stopping"),
        Phase::Recover => Ok("recovery_required"),
        Phase::Unconfirmed => Ok("unconfirmed"),
        _ => Err("vm_session_changed".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{
        fs,
        time::{Duration, SystemTime},
    };

    #[test]
    fn same_owner_needs_fresh_evidence_and_stale_commands_cannot_cross_runs() {
        let vm_id = uuid::Uuid::new_v4().to_string();
        let root = std::env::temp_dir().join(format!("vm-status-{vm_id}"));
        fs::create_dir(&root).unwrap();
        fs::write(root.join("hyperv.json"), json!({"vm_id":vm_id}).to_string()).unwrap();
        let lock = fs::File::create_new(root.join("hyperv.lock")).unwrap();
        lock.try_lock().unwrap();
        let path = root.join(desktop::JOURNAL);
        for mode in ["active", "local"] {
            let record = json!({"vm_id":vm_id, "run":"0123456789ab", "phase":mode,
                "live":{"healthy":true,"isolated":true,"login":true}});
            fs::write(&path, record.to_string()).unwrap();
            assert_eq!(phase(&root, &record, true).unwrap(), mode);
            for time in [
                SystemTime::now() - Duration::from_secs(30),
                SystemTime::now() + Duration::from_secs(30),
            ] {
                fs::File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(time)
                    .unwrap();
                assert_eq!(phase(&root, &record, true).unwrap(), "unconfirmed");
            }
            let stop = root.join("0123456789ab.stop");
            fs::write(&stop, b"stop").unwrap();
            assert_eq!(phase(&root, &record, true).unwrap(), "stopping");
            fs::remove_file(stop).unwrap();
            let mut other = record.clone();
            other["run"] = json!("abcdeffedcba");
            assert_eq!(
                phase(&root, &other, true).unwrap_err(),
                "vm_session_changed"
            );
            assert_eq!(phase(&root, &record, false).unwrap(), "recovery_required");
        }
        drop(lock);
        fs::remove_dir_all(root).unwrap();
    }
}
