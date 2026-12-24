//! Ubuntu setup is opt-in at creation or by an explicit request for a live run.
//! Only the session owner writes status. Package downloads never block its guard.
use super::{Target, Value, desktop, event, fs, json, save, schedule, tools};
use sha2::{Digest, Sha256};
use std::{
    io::{BufRead, BufReader, Read, Write},
    process::Stdio,
    sync::mpsc::{self, Receiver, Sender},
};

// Supply the matching module source with the same authenticated, length-checked
// stream. Nothing has to be copied beside the Windows executable.
const SCRIPT: &[u8] = concat!(
    "DISPLAY_SOURCE = r'''",
    include_str!("wpldisplay.c"),
    "'''\n",
    include_str!("gpu/desktop.py"),
    "\n",
    include_str!("ubuntu_display.py"),
    "\n",
    include_str!("ubuntu_input.py"),
    "\n",
    include_str!("ubuntu_setup.py"),
)
.as_bytes();
const ERROR: &str = "vm_ubuntu_unavailable";

fn request_path(t: &Target, run: &str) -> std::path::PathBuf {
    t.root.join(format!("{run}.ubuntu-request"))
}

pub(super) fn request(t: &Target, run: &str, live: &Value) -> Result<(), String> {
    if live["ubuntu_setup"]["available"] != true || live["exit_retry"] != 0 || live["login"] != true
    {
        return Err(ERROR.into());
    }
    let file = request_path(t, run);
    desktop::catalog::check_location(&file)?;
    fs::File::create_new(file).map_err(|_| ERROR)?;
    event("ubuntu_queued", json!({"vm_id":t.vm_id,"run":run}));
    Ok(())
}

enum Update {
    Progress(String, String),
    Finished(bool),
}

fn valid_progress(edition: &str, step: &str) -> bool {
    match step {
        "packages" | "integration" | "complete" => matches!(edition, "desktop" | "headless"),
        "gpu_desktop" | "display" | "display_ready" | "terminal" | "pinyin" | "chrome"
        | "defaults" | "firefox" => edition == "desktop",
        _ => false,
    }
}

fn execute(t: &Target, run: &str, tx: &Sender<Update>) -> Result<(), String> {
    let account = t.profile()?.ok_or("vm_settings_required")?;
    let seen = t.observe()?;
    if seen.phase != desktop::Phase::Active
        || seen.run.as_deref() != Some(run)
        || seen.live["exit_retry"] != 0
    {
        return Err(ERROR.into());
    }
    // Wait for sudo to finish reading its password before sending the payload.
    // A short stream (including interrupted SSH) must never execute a prefix.
    let command = format!(
        r#"/usr/bin/sudo -k -S -p "" -- /usr/bin/systemd-run --unit=wpl-ubuntu-setup --quiet --collect --wait --pipe --property=RuntimeMaxSec=45min /usr/bin/python3 -I -c 'import hashlib,sys
print("ready",flush=True)
data=sys.stdin.buffer.read({})
if hashlib.sha256(data).hexdigest() != "{}": sys.exit(1)
exec(compile(data,"ubuntu_setup.py","exec"))'"#,
        SCRIPT.len(),
        hex::encode(Sha256::digest(SCRIPT)),
    );
    let mut child = tools::ssh(t, run)?
        .arg(command)
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| ERROR)?;
    let result = (|| {
        let mut input = child.stdin.take().ok_or(ERROR)?;
        let output = child.stdout.take().ok_or(ERROR)?;
        let mut lines = BufReader::new(output.take(4096)).lines();
        writeln!(input, "{}", account.password).map_err(|_| ERROR)?;
        if lines.next().and_then(Result::ok).as_deref() != Some("ready") {
            return Err(ERROR);
        }
        input.write_all(SCRIPT).map_err(|_| ERROR)?;
        drop(input);
        let mut complete = false;
        for line in lines {
            let line = line.map_err(|_| ERROR)?;
            let (edition, step) = line.split_once(' ').ok_or(ERROR)?;
            if !valid_progress(edition, step) {
                return Err(ERROR);
            }
            complete = step == "complete";
            tx.send(Update::Progress(edition.to_owned(), step.to_owned()))
                .map_err(|_| ERROR)?;
        }
        complete.then_some(()).ok_or(ERROR)
    })();
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().map_err(|_| ERROR)?;
    result?;
    status.success().then_some(()).ok_or_else(|| ERROR.into())
}

pub(super) struct Job {
    state: Value,
    published: bool,
    worker: Option<Receiver<Update>>,
}

impl Job {
    pub(super) fn new(t: &Target) -> Self {
        let mut state = t.ubuntu_setup().unwrap_or_else(|| json!({"status":"idle"}));
        // An interrupted install may have changed packages. Resume only on request.
        if state["status"] == "running" {
            state["status"] = json!("interrupted");
        }
        Self {
            state,
            published: false,
            worker: None,
        }
    }

    fn start(&mut self, t: &Target, run: &str) {
        self.state = json!({"vm_id":t.vm_id,"run":run,"status":"running","step":"connect"});
        // Consume the automatic request durably before any package mutation.
        if save(&t.root, desktop::UBUNTU_SETUP, &self.state).is_err() {
            self.state["status"] = json!("failed");
            return;
        }
        let (tx, rx) = mpsc::channel();
        let target = t.clone();
        let id = run.to_owned();
        let task = std::thread::Builder::new()
            .name("ubuntu-setup".into())
            .spawn(move || {
                let ok = execute(&target, &id, &tx).is_ok();
                let _ = tx.send(Update::Finished(ok));
            });
        if task.is_ok() {
            self.worker = Some(rx);
        } else {
            self.finish(t, run, false);
        }
    }

    fn finish(&mut self, t: &Target, run: &str, ok: bool) {
        self.worker = None;
        self.state["status"] = json!(if ok { "done" } else { "failed" });
        let _ = save(&t.root, desktop::UBUNTU_SETUP, &self.state);
        schedule::notice(
            t,
            run,
            "管理",
            if ok { "信息" } else { "警告" },
            if ok {
                "Ubuntu 使用优化已完成"
            } else {
                "Ubuntu 优化未完成，可在更多菜单中重试"
            },
        );
    }

    pub(super) fn sample(&mut self, t: &Target, run: &str, ready: bool) -> Value {
        let request = request_path(t, run);
        // Leave a queued request for this run in place during exit recovery.
        // A new run never consumes it. Coalesce any repeated clicks during work.
        let manual = self.published
            && (ready || self.worker.is_some())
            && request.is_file()
            && fs::remove_file(request).is_ok();
        if self.worker.is_some() {
            let mut changed = false;
            while let Some(rx) = self.worker.as_ref() {
                match rx.try_recv() {
                    Ok(Update::Progress(edition, step)) => {
                        if step == "display_ready" {
                            self.state["enhanced"] = json!(true);
                        }
                        if step == "gpu_desktop" {
                            self.state["gpu_desktop"] = json!(true);
                        }
                        self.state["edition"] = json!(edition);
                        self.state["step"] = json!(step);
                        changed = true;
                    }
                    Ok(Update::Finished(ok)) => self.finish(t, run, ok),
                    Err(mpsc::TryRecvError::Disconnected) => self.finish(t, run, false),
                    Err(mpsc::TryRecvError::Empty) => break,
                }
            }
            if changed && self.worker.is_some() {
                let _ = save(&t.root, desktop::UBUNTU_SETUP, &self.state);
            }
        } else if self.published && ready && (manual || self.state["status"] == "pending") {
            self.start(t, run);
        }
        self.published = true;
        let mut snapshot = self.state.clone();
        snapshot["available"] =
            json!(ready && self.worker.is_none() && self.state["status"] != "pending");
        snapshot
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enhanced_progress_is_desktop_only() {
        for step in ["gpu_desktop", "display", "display_ready", "pinyin"] {
            assert!(valid_progress("desktop", step));
            assert!(!valid_progress("headless", step));
        }
        assert!(valid_progress("headless", "complete"));
        assert!(!valid_progress("desktop", "display_ready extra"));
        assert!(!valid_progress("unknown", "integration"));
    }
}
