mod command;
mod controller;
mod credential;
mod desktop_control;
mod desktop_store;
mod environment;
mod host;
mod ingress;
mod kernel;
mod kernel_env;
mod lease;
#[cfg(test)]
mod loopback;
mod managed;
mod managed_dns;
mod plan;
mod policy;
mod ports;
mod probe;
mod protection;
mod query_bridge;
mod transition;
mod wsl_platform;

use std::io::{self, BufRead};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::Parser;
use command::{Command, Failure};
use protection::ProtectionWatch;

/// Finished flows waiting for the connection recorder. A takeover stop ends up to 256
/// active rows at once; beyond this many queued rows, new ones are counted and dropped.
const CONNECTION_QUEUE: usize = 8192;

/// Both the desktop and the installer allow 15 seconds for startup.
const STARTUP_LOCK_WAIT: Duration = Duration::from_secs(10);

// A port custodian can briefly hold the lock during daemon startup. Likewise,
// the retiring broker can still be flushing records after acknowledging an
// idle shutdown. Maintenance must acquire the lock and recheck the journals.
fn acquire_controller<T>(
    command: &Command,
    mut acquire: impl FnMut() -> Result<T, host::LockError>,
) -> Result<T, host::LockError> {
    let deadline = Instant::now() + STARTUP_LOCK_WAIT;
    loop {
        match acquire() {
            #[cfg(windows)]
            Err(host::LockError::Busy)
                if matches!(command, Command::Daemon | Command::Maintenance)
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(250));
            }
            result => return result,
        }
    }
}

/// Decision 33 with no controller left: while no process holds this user's
/// controller lock, the port custodian blocks the recorded target whose
/// rules are gone. The read-only check runs without the lock; the recheck and
/// the block run under it, so a controller starting meanwhile (which would
/// get `controller_busy` for those seconds) and any stop it runs come before
/// or after, never in between. Logs only when the outcome changes.
fn custodian_round(
    cookie: u32,
    store: &Option<PathBuf>,
    last: &mut Option<Result<Vec<String>, String>>,
) {
    // A live controller checks for itself; do not duplicate its guest calls.
    if host::acquire().is_err() {
        return;
    }
    let Some(round) = controller::RecoveryRound::all_recorded()
        .into_iter()
        .find(|round| round.plan().cookie == cookie)
    else {
        return;
    };
    if !round.due() {
        return;
    }
    let Ok(_lock) = host::acquire() else {
        return;
    };
    if !round.current() {
        return;
    }
    let outcome = round.block().map(|blocked| blocked.bridges);
    let termination = if outcome.is_err() {
        Some(host::wsl_command(
            &["--terminate".into(), round.plan().target.name.clone()],
            None,
            Duration::from_secs(30),
        ))
    } else {
        None
    };
    if last.as_ref() == Some(&outcome) {
        return;
    }
    if let Some(path) = store {
        let (level, message) = match &outcome {
            Ok(bridges) => (
                "warning",
                format!(
                    "后台不在，已由端口持有进程在目标里断网：目标本机进程新发起的连接一律丢弃（回环除外），{}。请重新连接后台，停止接管并恢复直连。",
                    controller::containers_blocked(bridges)
                ),
            ),
            Err(error) => (
                "error",
                format!(
                    "后台不在，端口持有进程在目标里断网失败（{error}），已尝试终止目标发行版（结果：{termination:?}）。请尽快重新连接后台并停止接管。"
                ),
            ),
        };
        let _ = desktop_store::append_runtime_log(
            path,
            level,
            "protection",
            &message,
            None,
            Some(&round.plan().target.name),
            None,
        );
    }
    *last = Some(outcome);
}

/// The operator-facing log line for a `protection_lost: <kind>: ...` reason.
fn protection_lost_message(reason: &str) -> String {
    let mut parts = reason.splitn(3, ": ");
    let _ = parts.next();
    let kind = parts.next().unwrap_or_default();
    let detail = parts.next().unwrap_or_default();
    let cause = match kind {
        "restarted" => "目标发行版或 WSL 重启过，本次接管的规则已不再生效".to_owned(),
        "rules_incomplete" | "rules_missing" => {
            "目标发行版里本次接管的规则已缺失或不完整".to_owned()
        }
        "container_networks_unavailable" => {
            "目标发行版的 Docker 网络无法读取，无法确认容器流量仍受住宅代理保护".to_owned()
        }
        "target_unregistered" => {
            return "目标发行版已被注销，无法再停止或清理它。请在概览页点「放弃本次记录」，并在下次启动接管前执行一次 wsl --shutdown。".into();
        }
        "environment_changed" => format!(
            "目标发行版的环境变了（{}），无法再确认本次接管覆盖它的全部流量",
            detail.split(':').next().unwrap_or(detail)
        ),
        _ => "无法再确认本次接管仍然有效".to_owned(),
    };
    if matches!(
        kind,
        "restarted" | "rules_incomplete" | "rules_missing" | "container_networks_unavailable"
    ) {
        // The result of the block has its own log line.
        return format!(
            "{cause}，新连接可能已直连。请查看断网结果。请停止接管并恢复，再重新启动接管。"
        );
    }
    format!("{cause}，它的新连接可能已不经代理。请停止接管并恢复，再重新启动接管。")
}

#[derive(Parser)]
#[command(
    version,
    about = "WSL2 single-target controller — scoped TCP/UDP ingress"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

/// Reconcile before the first recovery check can install rules in the new
/// VM. A failure for one environment leaves its normal recovery path intact.
fn reconcile_after_boot(
    controller: &controller::Controller,
    store: Option<&std::path::Path>,
    mut requested: Option<(String, &mut u64)>,
) {
    let scopes = match transition::scopes() {
        Ok(scopes) => scopes,
        Err(error) => {
            eprintln!("读取接管记录失败（{error}）");
            return;
        }
    };
    for scope in scopes {
        let result = transition::load(&scope).and_then(|op| {
            if op.active_boot.is_none() {
                return Ok(None);
            }
            controller.session(&scope).lock().expire_previous_boot(&op)
        });
        let (level, message, target, generation) = match result {
            Ok(None) => continue,
            Ok(Some((name, generation))) => {
                if let Some((target, expected)) = &mut requested
                    && *target == scope
                {
                    **expected = generation;
                }
                (
                    "info",
                    "Windows 已重新启动，上次接管已结束。可以重新启动接管。".to_owned(),
                    Some(name),
                    Some(generation),
                )
            }
            Err(error) => (
                "warning",
                format!("未能确认上次接管已结束，保留恢复记录（{scope}，{error}）"),
                None,
                None,
            ),
        };
        if let Some(path) = store {
            let _ = desktop_store::append_runtime_log(
                path,
                level,
                "lifecycle",
                &message,
                generation.map(|_| "idle"),
                target.as_deref(),
                generation,
            );
        } else {
            eprintln!("{message}");
        }
    }
}

fn run(mut command: Command) -> Result<u8, Failure> {
    if let Command::Hyperv(args) = command {
        // The VM has its own owner lock, journal, network and DNS ledger.
        // In particular do not reconcile WSL records or contact its daemon.
        return controller::hyperv::execute(args).map_err(|why| Failure::new("hyperv", why));
    }
    if matches!(command, Command::Rpc) {
        use std::io::Read;
        const LIMIT: u64 = 1024 * 1024;
        let mut bytes = Vec::new();
        io::stdin()
            .lock()
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| Failure::new("rpc_input", e.to_string()))?;
        if bytes.len() as u64 > LIMIT {
            return Err(Failure::new("rpc_input", "Request exceeds limit"));
        }
        let req = serde_json::from_slice(without_bom(&bytes))
            .map_err(|_| Failure::new("rpc_input", "Expected one JSON request"))?;
        #[cfg(windows)]
        let response =
            wsl_proxyctl::deployment::previous_controller().and_then(|peer| match peer {
                Some(peer) => peer.request(&req),
                None => wsl_proxyctl::ipc::request(&req),
            });
        #[cfg(not(windows))]
        let response = wsl_proxyctl::ipc::request(&req);
        let reply = response.map_err(|e| Failure::new("rpc_transport", e))?;
        let rc = if reply.get("code").is_some() {
            1
        } else if reply.get("passed").and_then(|v| v.as_bool()) == Some(false) {
            2
        } else {
            0
        };
        command::emit(&reply)?;
        return Ok(rc);
    }
    if let Command::LeaseWorker { cookie } = command {
        // The takeover whose ports this worker holds: the environment whose
        // journal names this cookie (decision 40).
        let mut plan = None;
        for scope in transition::scopes().map_err(|e| Failure::new("lease_journal", e))? {
            if let Some(found) = controller::journal::load(&scope)
                .map_err(|e| Failure::new("lease_journal", e))?
                .filter(|p| p.cookie == cookie)
            {
                plan = Some(found);
                break;
            }
        }
        let plan =
            plan.ok_or_else(|| Failure::new("lease_journal", "Instance no longer present"))?;
        let store = desktop_store::path().ok();
        let mut last = None;
        lease::worker(&plan, || custodian_round(cookie, &store, &mut last))
            .map_err(|e| Failure::new("lease_worker", e))?;
        return Ok(0);
    }
    let _lock = acquire_controller(&command, host::acquire).map_err(|e| match e {
        #[cfg(windows)]
        host::LockError::Busy => Failure::new(
            "controller_busy",
            "Another controller holds this Windows user's lock",
        ),
        host::LockError::Other(s) => Failure::new("lock_failed", s),
    })?;
    let controller = controller::Controller::default();
    if matches!(command, Command::Maintenance) {
        // Do not start WSL, try recovery or even consult a live guest. A journal or pending
        // transition is sufficient reason to refuse. _lock stays alive across the handshake.
        let unknown = |e: String| Failure::new("maintenance_state_unknown", e);
        let legacy_left = controller::journal::load_legacy()
            .map_err(unknown)?
            .is_some()
            || transition::legacy_pending().map_err(unknown)?;
        if legacy_left || controller.any_owned().map_err(unknown)? {
            return Err(Failure::new(
                "maintenance_requires_restore",
                "Restore the existing target before updating or uninstalling",
            ));
        }
        command::emit(
            // Protocol 2: no single operation generation since decision 40;
            // the refusal above already covers every environment.
            &serde_json::json!({"maintenance":true,"protocol":2,"phase":"idle","version":env!("CARGO_PKG_VERSION"),"pid":std::process::id()}),
        )?;
        use std::io::Read;
        let mut release = Vec::new();
        io::stdin()
            .lock()
            .take(16)
            .read_until(b'\n', &mut release)
            .map_err(|e| Failure::new("maintenance_input", e.to_string()))?;
        if !maintenance_release(&release) {
            return Err(Failure::new(
                "maintenance_input",
                "Expected release or end of input",
            ));
        }
        return Ok(0);
    }
    // Only the account-wide owner may finish an online desktop move. Never
    // create an empty store if the final copy failed.
    let directory = host::data_dir().map_err(|e| Failure::new("controller_error", e))?;
    wsl_proxyctl::deployment::finish_handoff(&directory)
        .map_err(|e| Failure::new("controller_error", e))?;
    // Records of a release before decision 40 move to their environment
    // before anything reads them.
    transition::migrate_legacy().map_err(|e| Failure::new("controller_error", e))?;
    if matches!(command, Command::Daemon) {
        let store = desktop_store::path().ok();
        reconcile_after_boot(&controller, store.as_deref(), None);
        let watch = ProtectionWatch::spawn(controller.sessions.clone(), store.clone())?;
        if let Some(path) = &store {
            let _ = desktop_store::append_runtime_log(
                path,
                "info",
                "runtime",
                "后台服务已启动",
                None,
                None,
                None,
            );
        }
        // Every takeover served by this daemon keeps its finished connections in the
        // desktop store. Without a recorder, forwarding behaves exactly as before.
        let recorder = store.clone().and_then(|path| {
            let (sink, events) = ingress::FlowSink::new(CONNECTION_QUEUE);
            desktop_store::spawn_connection_recorder(path, events).ok()?;
            ingress::install_flow_sink(sink.clone());
            Some(sink)
        });
        let served = wsl_proxyctl::ipc::serve(|req| desktop_control::serve(req, &controller));
        drop(watch);
        if let Some(sink) = &recorder {
            // shutdown_daemon is accepted only when idle, so every flow has already ended
            // and been queued; wait for the last batch before the process exits.
            let _ = sink.flush(std::time::Duration::from_secs(5));
        }
        served.map_err(|e| Failure::new("daemon_failed", e))?;
        return Ok(0);
    }
    // If a foreground start supplied a generation, check it before
    // reconciliation and carry forward only our own stop of that target.
    let needs_watch = matches!(
        command,
        Command::Session | Command::Start { .. } | Command::StartScoped { .. }
    );
    let mut requested = None;
    if let Command::Start {
        target,
        expected_generation: Some(generation),
        ..
    }
    | Command::StartScoped {
        target,
        expected_generation: Some(generation),
        ..
    } = &mut command
    {
        let scope = command::scope_of(&controller, Some(target))?;
        controller::lifecycle::checked(&scope, Some(*generation))
            .map_err(|e| Failure::new("controller_error", e))?;
        requested = Some((scope, generation));
    }
    // Refuse a foreground start before changing the guest if monitoring
    // cannot be started. One-shot commands never need a scheduler.
    let watch = needs_watch
        .then(|| {
            reconcile_after_boot(&controller, None, requested);
            ProtectionWatch::spawn(controller.sessions.clone(), None)
        })
        .transpose()?;
    if matches!(command, Command::Session) {
        command::dispatch(Command::Status, &controller)?;
    } else {
        let foreground = matches!(command, Command::Start { .. } | Command::StartScoped { .. });
        let rc = command::dispatch(command, &controller)?;
        if !foreground || rc != 0 {
            return Ok(rc);
        }
    }
    for (index, line) in io::stdin().lock().lines().enumerate() {
        // A broken input or output stream must still reach the stop below,
        // exactly like EOF. One undecodable line is reported and reading goes on.
        let line = match line {
            Ok(line) => line,
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                if command::emit(&Failure::new("invalid_request", error.to_string())).is_err() {
                    break;
                }
                continue;
            }
            Err(error) => {
                let _ = command::emit(&Failure::new("input_failed", error.to_string()));
                break;
            }
        };
        let line = if index == 0 {
            line.strip_prefix('\u{feff}').unwrap_or(&line)
        } else {
            &line
        };
        let result = serde_json::from_str(line)
            .map_err(|e| Failure::new("invalid_request", e.to_string()))
            .and_then(|req| command::dispatch(req, &controller));
        if let Err(e) = result
            && command::emit(&e).is_err()
        {
            break;
        }
    }
    drop(watch);
    // End of input stops every takeover this session runs.
    for scope in controller.live_scopes() {
        controller
            .session(&scope)
            .stop(None)
            .map_err(|e| Failure::new("restore_failed", e))?;
    }
    Ok(0)
}

fn main() -> ExitCode {
    match run(Cli::parse().command) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            let code = if e.code == "controller_busy" { 3 } else { 1 };
            if let Err(write_error) = command::emit(&e) {
                eprintln!("{}", write_error.message);
            }
            ExitCode::from(code)
        }
    }
}

/// `bytes` without one UTF-8 BOM at its start. Windows PowerShell 5.1 begins a
/// child's standard input with a BOM when the console input code page is
/// UTF-8 (`chcp 65001`, or Windows set to use UTF-8 for all languages, as on
/// GitHub's Windows runners). The installer talks to `rpc` and `maintenance`
/// that way; without this, such a console reported every finished install or
/// uninstall as failed and could not shut down an idle backend.
fn without_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes)
}

/// Whether the installer's last line to a maintenance helper releases it:
/// `release` with LF or CRLF, or end of input, after an optional BOM.
fn maintenance_release(line: &[u8]) -> bool {
    matches!(without_bom(line), b"" | b"release\n" | b"release\r\n")
}

#[cfg(test)]
mod tests {
    use super::{maintenance_release, without_bom};

    #[cfg(windows)]
    #[test]
    fn maintenance_waits_for_shutdown_but_status_and_lock_errors_return_immediately() {
        use super::{Command, acquire_controller, host::LockError};
        let mut attempts = [Err(LockError::Busy), Ok(())].into_iter();
        acquire_controller(&Command::Maintenance, || attempts.next().unwrap()).unwrap();
        for (command, error) in [
            (Command::Status, LockError::Busy),
            (Command::Maintenance, LockError::Other("denied".into())),
        ] {
            let mut failure = Some(error);
            assert!(acquire_controller::<()>(&command, || Err(failure.take().unwrap())).is_err());
        }
    }

    #[test]
    fn only_one_leading_bom_is_dropped_from_a_request() {
        assert_eq!(
            without_bom(b"\xEF\xBB\xBF{\"command\":\"status\"}"),
            b"{\"command\":\"status\"}"
        );
        assert_eq!(without_bom(b"{}"), b"{}");
        assert_eq!(
            without_bom(b"\xEF\xBB\xBF\xEF\xBB\xBF{}"),
            b"\xEF\xBB\xBF{}"
        );
        assert!(
            serde_json::from_slice::<serde_json::Value>(without_bom(
                b"\xEF\xBB\xBF{\"command\":\"status\"}"
            ))
            .is_ok()
        );
    }

    #[test]
    fn maintenance_release_accepts_a_utf8_bom_and_nothing_else() {
        for line in [
            &b""[..],
            b"release\n",
            b"release\r\n",
            b"\xEF\xBB\xBF",
            b"\xEF\xBB\xBFrelease\n",
            b"\xEF\xBB\xBFrelease\r\n",
        ] {
            assert!(maintenance_release(line), "{line:?}");
        }
        for line in [
            &b"release"[..],
            b"\xEF\xBB\xBFrelease",
            b"Release\n",
            b"release now\n",
            b"\xEF\xBB\xBF\xEF\xBB\xBFrelease\n",
            b"\n",
        ] {
            assert!(!maintenance_release(line), "{line:?}");
        }
    }
}
