//! Wake the guest synchronizer on link changes. The periodic protection
//! round remains authoritative and repairs missed notifications.
use crate::{kernel, plan::Plan};
use serde::Serialize;
use std::io::Write;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const WATCH: &str = include_str!("../guest/network_watch.py");

pub(super) struct NetworkWatch {
    child: Child,
    started: Instant,
    writer: Option<JoinHandle<std::io::Result<ChildStdin>>>,
}

impl NetworkWatch {
    pub(super) fn start(plan: &Plan, installed: &[String]) -> Option<Self> {
        use std::os::windows::process::CommandExt;

        kernel::validate(plan).ok()?;
        plan.system_dns?;
        #[derive(Serialize)]
        struct Bootstrap<'a> {
            kernel: &'static str,
            plan: &'a Plan,
            installed: &'a [String],
        }
        let mut initial = serde_json::to_vec(&Bootstrap {
            kernel: include_str!("../guest/kernel.py"),
            plan,
            installed,
        })
        .ok()?;
        initial.push(b'\n');
        if initial.len() > 256 * 1024 {
            return None;
        }
        let exe = crate::host::wsl_executable().ok()?;
        let child = Command::new(&exe)
            .current_dir(exe.parent()?)
            .args([
                "--distribution-id",
                &plan.target.id,
                "--cd",
                "/",
                "--user",
                "root",
                "--exec",
                "/usr/bin/python3",
                "-I",
                "-u",
                "-c",
                WATCH,
            ])
            .env("WSL_UTF8", "1")
            .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        Self::attach(child, initial)
    }

    fn attach(mut child: Child, initial: Vec<u8>) -> Option<Self> {
        let mut input = child.stdin.take().expect("piped stdin");
        let mut watch = Self {
            child,
            started: Instant::now(),
            writer: None,
        };
        // Never make a protection round or stop wait for a blocked WSL pipe.
        watch.writer = Some(
            thread::Builder::new()
                .name("docker-link".into())
                .spawn(move || {
                    input.write_all(&initial)?;
                    Ok(input)
                })
                .ok()?,
        );
        Some(watch)
    }

    pub(super) fn running(&mut self) -> bool {
        if !matches!(self.child.try_wait(), Ok(None)) {
            return false;
        }
        if let Some(writer) = &self.writer {
            if !writer.is_finished() {
                return self.started.elapsed() < Duration::from_secs(30);
            }
            self.child.stdin = self.writer.take().unwrap().join().ok().and_then(Result::ok);
        }
        self.child.stdin.is_some()
    }
}

impl Drop for NetworkWatch {
    fn drop(&mut self) {
        // Revoke the guest via EOF first. If WSL never consumed the
        // bootstrap, killing just this launcher also releases the writer.
        self.writer.take();
        self.child.stdin.take();
        for _ in 0..10 {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        if self.child.kill().is_ok() {
            let _ = self.child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::process::CommandExt;

    #[test]
    fn closed_launcher_is_detected_even_with_a_pending_bootstrap() {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--list", "--exact", "nonexistent"])
            .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut watch = NetworkWatch::attach(child, vec![0; 192 * 1024]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while watch.running() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
    }
}
