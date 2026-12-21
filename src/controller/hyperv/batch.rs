//! Serialize boots, including provisioning during cloning. A ready owner
//! remains independent of the queue and of the desktop observing the queue.
use super::{
    Value,
    desktop::{self, Target, catalog},
    event, json, login,
};
use serde::Deserialize;
use std::{
    collections::HashSet,
    io::{BufRead, BufReader},
    process::Stdio,
};

const BAD: &str = "vm_batch_invalid";
const NO_REPLY: &str = "vm_batch_unconfirmed";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Batch {
    action: String,
    jobs: Vec<Job>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Job {
    vm_id: String,
    run: String,
    #[serde(default)]
    data: Value,
}

impl Batch {
    fn validate(&self) -> Result<(), String> {
        if self.jobs.is_empty() || self.jobs.len() > usize::from(catalog::MAX_SLOT) {
            return Err(BAD.into());
        }
        let mut ids = HashSet::new();
        let mut names = HashSet::new();
        for job in &self.jobs {
            if uuid::Uuid::parse_str(&job.vm_id).is_err()
                || !desktop::run_id(&job.run)
                || (!ids.insert(&job.vm_id) && self.action != "clone")
            {
                return Err(BAD.into());
            }
            match self.action.as_str() {
                "start" | "local" | "stop" | "diagnose" if job.data.is_null() => {}
                "clone" => {
                    let name = job.data["name"].as_str().ok_or(BAD)?;
                    if !names.insert(name.to_ascii_lowercase()) {
                        return Err(BAD.into());
                    }
                }
                "set-proxy"
                    if job.data["revision"].is_u64() && job.data["residential"].is_object() => {}
                _ => return Err(BAD.into()),
            }
        }
        Ok(())
    }
}

fn invoke(
    i: usize,
    job: &Job,
    action: &str,
    check: bool,
    entries: &[catalog::Entry],
) -> Result<Value, String> {
    let mut matches = entries.iter().filter(|e| e.target.vm_id == job.vm_id);
    let t = &matches.next().ok_or("vm_identity_changed")?.target;
    if matches.next().is_some() {
        return Err("vm_identity_changed".into());
    }
    let mut cmd = login::silent(std::env::current_exe().map_err(|_| NO_REPLY)?);
    cmd.args(["hyperv", "--root"]).arg(&t.root).args([
        "--expected-vm",
        &job.vm_id,
        "--expected-run",
        &job.run,
        action,
    ]);
    if check {
        cmd.arg("--check");
    }
    if !job.data.is_null() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd.stdout(Stdio::piped()).spawn().map_err(|_| NO_REPLY)?;
    if let Some(input) = child.stdin.take() {
        let _ = serde_json::to_writer(input, &job.data);
    }
    let mut reply = Err(NO_REPLY.to_owned());
    for line in BufReader::new(child.stdout.take().ok_or(NO_REPLY)?)
        .lines()
        .map_while(Result::ok)
    {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if v["code"] == "hyperv" {
            reply = Err(v["message"].as_str().unwrap_or(NO_REPLY).to_string());
            continue;
        }
        let result = &v["result"];
        let step = v["step"].as_str().unwrap_or_default();
        match (action, step) {
            ("backup", "backed_up")
                if result["verified"] == true && result["directory"].is_string() =>
            {
                reply = Ok(result.clone())
            }
            ("recover", "recovered") if result == true => reply = Ok(result.clone()),
            ("start", "active") | ("local", "local") => {
                // Deliberately release the process handle, never wait for an
                // entire session. Owner events tolerate a detached reader.
                return owner_ready(t, job, step, result);
            }
            ("stop", "stopped") if result == true => reply = Ok(json!({"stopped":true})),
            ("diagnose", "diagnosed")
                if result["vm_id"] == job.vm_id && result["run"] == job.run =>
            {
                reply = diagnosis(&result["report"]).map(|_| result["report"].clone())
            }
            ("clone", "created")
                if result["source"] == "clone"
                    && result["configured"] == true
                    && result["vm_id"]
                        .as_str()
                        .is_some_and(|id| id != job.vm_id && uuid::Uuid::parse_str(id).is_ok()) =>
            {
                reply = Ok(result.clone())
            }
            ("set-proxy", "proxy_checked")
                if check
                    && result["vm_id"] == job.vm_id
                    && result["revision"] == job.data["revision"] =>
            {
                reply = Ok(result.clone())
            }
            ("set-proxy", "configured")
                if !check
                    && result["saved"] == true
                    && result["revision"].as_u64()
                        == job.data["revision"].as_u64().and_then(|r| r.checked_add(1)) =>
            {
                reply = Ok(result.clone())
            }
            (_, "copying" | "checking_copy" | "policy" | "ready" | "login" | "udp_probe") => event(
                "batch_progress",
                json!({"index":i,"step":step,"bytes":result["bytes"],"copied":result["copied"]}),
            ),
            _ => {}
        }
    }
    if !child.wait().is_ok_and(|code| code.success()) && reply.is_ok() {
        return Err(NO_REPLY.into());
    }
    reply
}

fn owner_ready(t: &Target, job: &Job, step: &str, result: &Value) -> Result<Value, String> {
    let run = result["run"]
        .as_str()
        .filter(|r| desktop::run_id(r))
        .ok_or(NO_REPLY)?;
    if run == job.run || result["vm_id"] != job.vm_id {
        return Err(NO_REPLY.into());
    }
    let seen = t.observe()?;
    if seen.run.as_deref() != Some(run)
        || !matches!(
            (seen.phase, step),
            (desktop::Phase::Local, "local") | (desktop::Phase::Active, "active")
        )
    {
        return Err(NO_REPLY.into());
    }
    Ok(json!({"phase":step,"run":run}))
}

fn diagnosis(v: &Value) -> Result<(), String> {
    let keys: &[&str] = match v["phase"].as_str() {
        Some("active") => &["passed"],
        Some("local") => &["isolated", "login"],
        Some("idle") => &["material", "account", "proxy", "ingress"],
        _ => return Err("vm_recovery_required".into()),
    };
    if let Some(&k) = keys.iter().find(|&&k| v[k] != true) {
        let reason = match k {
            "proxy" => "vm_proxy_missing",
            "ingress" => "vm_ingress_unavailable",
            "account" => "vm_settings_required",
            "material" => "vm_material_missing",
            _ if v["guard"] == false => "vm_guard_failed",
            _ if v["dns_udp"] == false || v["dns_tcp"] == false || v["resolver"] == false => {
                "vm_batch_dns"
            }
            _ if v["exit"] == false => "vm_guest_exit_unavailable",
            _ => "vm_batch_diagnosis",
        };
        return Err(reason.into());
    }
    Ok(())
}

pub(super) fn scheduled(
    entry: &catalog::Entry,
    run: &str,
    action: &str,
    data: Value,
) -> Result<Value, String> {
    let job = Job {
        vm_id: entry.target.vm_id.clone(),
        run: run.into(),
        data,
    };
    invoke(0, &job, action, false, std::slice::from_ref(entry))
}

pub(super) fn detach_pipes() -> Result<(), String> {
    // Redirecting the child alone does not clear inheritance on the queue's
    // Windows pipes. A long-lived owner could keep the viewer waiting for EOF.
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{
        HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
    };
    for h in [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ] {
        // SAFETY: these are borrowed handles of this CLI process. Only the
        // inheritance bit changes and ownership stays with the standard streams.
        if !h.is_null()
            && h != INVALID_HANDLE_VALUE
            && unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0) } == 0
        {
            return Err(NO_REPLY.into());
        }
    }
    Ok(())
}

pub(super) fn execute() -> Result<(), String> {
    detach_pipes()?;
    let batch: Batch = login::read_input(256 * 1024)?;
    batch.validate()?;
    let _file = desktop::operations::queue_lock()?;
    let entries = catalog::catalog()?;
    // Validate the complete proxy mapping before the first write. Each write
    // repeats the checks under the per-machine lock with the same revision.
    let mut invalid = vec![None; batch.jobs.len()];
    if batch.action == "set-proxy" {
        for (i, job) in batch.jobs.iter().enumerate() {
            event("batch_progress", json!({"index":i,"step":"checking"}));
            invalid[i] = invoke(i, job, &batch.action, true, &entries).err();
        }
    }
    let abort = invalid.iter().any(Option::is_some);
    let mut failed = 0;
    for (i, job) in batch.jobs.iter().enumerate() {
        let result = if abort {
            Err(invalid[i]
                .take()
                .unwrap_or_else(|| "vm_batch_skipped".into()))
        } else {
            event("batch_progress", json!({"index":i,"step":"running"}));
            invoke(i, job, &batch.action, false, &entries)
        };
        failed += usize::from(result.is_err());
        event(
            "batch_item",
            json!({"index":i,"vm_id":job.vm_id,"ok":result.is_ok(),"error":result.as_ref().err(),"result":result.as_ref().ok()}),
        );
    }
    event(
        "batch_complete",
        json!({"count":batch.jobs.len(),"failed":failed}),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_clones_can_repeat_an_id_and_destinations_must_differ() {
        let j = json!({"vm_id":"00000000-0000-4000-8000-000000000003","run":"000000000001"});
        let mut b: Batch = serde_json::from_value(json!({"action":"start","jobs":[j,j]})).unwrap();
        assert!(b.validate().is_err());
        b.action = "clone".into();
        b.jobs[0].data = json!({"name":"Copy01"});
        b.jobs[1].data = json!({"name":"copy01"});
        assert!(b.validate().is_err());
        b.jobs[1].data["name"] = json!("Copy02");
        assert!(b.validate().is_ok());
        b.jobs[0].run = "".into();
        assert!(b.validate().is_err());
        b.jobs.clear();
        assert!(b.validate().is_err());
    }
    #[test]
    fn batch_refuses_unlisted_actions_and_failed_diagnostics() {
        let b:Batch=serde_json::from_value(json!({"action":"delete","jobs":[{"vm_id":"00000000-0000-4000-8000-000000000003","run":"000000000001"}]})).unwrap();
        assert!(b.validate().is_err());
        assert!(diagnosis(&json!({"phase":"active","passed":false})).is_err());
        assert!(diagnosis(&json!({"phase":"idle","proxy":true})).is_err());
        assert!(diagnosis(&json!({"phase":"local","login":true,"isolated":true})).is_ok());
        assert!(diagnosis(&json!({"phase":"active","passed":true,"udp":false})).is_ok());
    }
}
