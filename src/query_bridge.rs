use crate::plan::Plan;
use std::net::SocketAddr;

#[cfg(any(windows, test))]
use serde::{Deserialize, Serialize};
#[cfg(any(windows, test))]
use std::io::BufRead;

#[cfg(any(windows, test))]
const RESPONSE_LIMIT: usize = 4096;
#[cfg(any(windows, test))]
const REQUEST_LIMIT: usize = 2048;
#[cfg(any(windows, test))]
const GUEST_TIMING_LIMIT_US: u64 = 12_000_000;
pub(crate) const MAX_LOOKUPS: usize = 16;
#[cfg(windows)]
// The guest script plus a plan, sent once at start. 192 KiB since the
// private nft tables of decision 41 made the script larger; the bootstrap in
// `bootstrap.rs` receives the same amount.
const BOOTSTRAP_LIMIT: usize = 192 * 1024;

// Only this fixed program is an argument to wsl.exe. The embedded kernel source
// and all plan/query values travel as JSON over stdin, never through a shell.
#[cfg(windows)]
mod bootstrap;
#[cfg(windows)]
use bootstrap::BOOTSTRAP;

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub(crate) struct Lookup {
    pub protocol: &'static str,
    pub peer: SocketAddr,
}

/// Keep an isolated lookup inline all the way to the stdio worker. Both
/// variants serialize to the same JSON array expected by the guest.
#[derive(serde::Serialize)]
#[serde(untagged)]
pub(crate) enum LookupBatch {
    One([Lookup; 1]),
    Group(Vec<Lookup>),
}

impl LookupBatch {
    pub(crate) fn push(&mut self, key: Lookup) {
        match self {
            Self::One([first]) => {
                let mut keys = Vec::with_capacity(MAX_LOOKUPS);
                keys.extend([*first, key]);
                *self = Self::Group(keys);
            }
            Self::Group(keys) => keys.push(key),
        }
    }
}

impl std::ops::Deref for LookupBatch {
    type Target = [Lookup];

    fn deref(&self) -> &[Lookup] {
        match self {
            Self::One(keys) => keys,
            Self::Group(keys) => keys,
        }
    }
}

/// Guest durations per physical batch, measured with a monotonic clock.
/// `kernel_read_us` covers fresh Conntrack socket construction, one exact
/// reply-tuple request per lookup with its envelope validation, decoding and
/// ownership check, and socket close. `decode_lookup_us` is zero: decoding is
/// interleaved with the requests. Neither includes JSON/stdio transit, host
/// queueing, or helper startup.
#[derive(Debug)]
pub struct BatchOrigins {
    pub origins: Vec<Option<SocketAddr>>,
    pub kernel_read_us: u64,
    pub decode_lookup_us: u64,
}

#[cfg(any(windows, test))]
#[derive(Serialize)]
struct Query {
    id: u64,
    lookups: LookupBatch,
}

#[cfg(any(windows, test))]
#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Response {
    Ready {},
    Origins {
        id: u64,
        origins: Vec<Option<SocketAddr>>,
        kernel_read_us: u64,
        decode_lookup_us: u64,
    },
    LookupError {
        id: u64,
        error: String,
    },
    Fatal {
        error: String,
    },
}

#[cfg(any(windows, test))]
fn read_response(reader: &mut impl BufRead, buffer: &mut Vec<u8>) -> Result<Response, String> {
    buffer.clear();
    loop {
        let available = reader
            .fill_buf()
            .map_err(|error| format!("query_transport_read_failed: {error}"))?;
        if available.is_empty() {
            return Err("query_transport_incomplete_response".into());
        }
        let available = &available[..available.len().min(RESPONSE_LIMIT + 1 - buffer.len())];
        let count = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |position| position + 1);
        buffer.extend_from_slice(&available[..count]);
        reader.consume(count);
        if buffer.len() > RESPONSE_LIMIT {
            return Err("query_transport_response_limit".into());
        }
        if buffer.last() == Some(&b'\n') {
            break;
        }
    }
    let response: Response = serde_json::from_slice(buffer)
        .map_err(|error| format!("query_transport_invalid_response: {error}"))?;
    if let Response::LookupError { error, .. } | Response::Fatal { error } = &response
        && (error.is_empty() || error.len() > 512 || error.chars().any(char::is_control))
    {
        return Err("query_transport_invalid_error".into());
    }
    if let Response::Origins {
        kernel_read_us,
        decode_lookup_us,
        ..
    } = &response
        && kernel_read_us
            .checked_add(*decode_lookup_us)
            .is_none_or(|total| total > GUEST_TIMING_LIMIT_US)
    {
        return Err("query_transport_invalid_timing".into());
    }
    Ok(response)
}

#[cfg(any(windows, test))]
fn origin_allowed(plan: &Plan, origin: SocketAddr) -> bool {
    match origin {
        SocketAddr::V4(origin) => {
            if plan.system_dns.is_none() {
                return plan.origins.contains(&origin);
            }
            let [first, second, _, _] = origin.ip().octets();
            plan.origins.is_empty()
                && first != 0
                && first != 127
                && first < 224
                && !(first == 169 && second == 254)
                && origin.port() != 0
                && origin != plan.ingress
        }
        SocketAddr::V6(origin) => plan.ipv6.as_ref().is_some_and(|ipv6| {
            !origin.ip().is_unspecified()
                && !origin.ip().is_loopback()
                && !origin.ip().is_multicast()
                && origin.ip().to_ipv4_mapped().is_none()
                && !origin.ip().is_unicast_link_local()
                && origin.port() != 0
                && origin != ipv6.ingress
        }),
    }
}

/// A local exit hint for the protection scheduler. A dead wsl.exe can
/// mean the distribution restarted, but only a guest inspection can prove
/// loss. Holding this handle never keeps the child or distribution alive.
#[derive(Clone, Default)]
pub(crate) struct HelperWatch {
    restarts: std::sync::Arc<std::sync::atomic::AtomicU64>,
    #[cfg(windows)]
    process: std::sync::Arc<std::sync::Mutex<std::sync::Weak<windows::Process>>>,
}

impl HelperWatch {
    pub(crate) fn restarts(&self) -> u64 {
        self.restarts.load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(any(windows, test))]
    fn restarted(&self) {
        self.restarts
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn exited(&self) -> bool {
        #[cfg(windows)]
        {
            let process = self
                .process
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .upgrade();
            process.is_none_or(|process| process.exited())
        }
        #[cfg(not(windows))]
        false
    }
}

/// A bounded, ordered, read-only stdio batch, never a guest service or listener.
/// While the ingress runs, an idle lane keeps a live helper with empty requests
/// ([`QueryBridge::keepalive`]); a helper that exited anyway (its deadline passed,
/// the target stopped) is reaped, and the next query starts a fresh guarded batch.
pub struct QueryBridge {
    #[cfg(windows)]
    watch: HelperWatch,
    #[cfg(windows)]
    plan: Plan,
    #[cfg(windows)]
    transport: Option<windows::Transport>,
    #[cfg(windows)]
    reopen_after: Option<std::time::Instant>,
}

impl QueryBridge {
    pub fn open(plan: &Plan, watch: HelperWatch) -> Result<Self, String> {
        #[cfg(windows)]
        {
            let transport = windows::Transport::open(plan, &watch)?;
            Ok(Self {
                watch,
                plan: plan.clone(),
                transport: Some(transport),
                reopen_after: None,
            })
        }
        #[cfg(not(windows))]
        {
            let _ = (plan, watch);
            Err("unsupported_platform: Windows host required".into())
        }
    }

    /// A failed lookup keeps the batch usable. A transport failure discards it;
    /// only a subsequent request may reopen it, never replaying a sent request.
    pub fn query_batch(&mut self, lookups: LookupBatch) -> Result<BatchOrigins, String> {
        #[cfg(windows)]
        {
            self.query_batch_with(lookups, windows::Transport::open)
        }
        #[cfg(not(windows))]
        {
            let _ = lookups;
            Err("unsupported_platform: Windows host required".into())
        }
    }

    #[cfg(windows)]
    fn query_batch_with(
        &mut self,
        lookups: LookupBatch,
        reopen: impl FnOnce(&Plan, &HelperWatch) -> Result<windows::Transport, String>,
    ) -> Result<BatchOrigins, String> {
        if lookups.is_empty()
            || lookups.len() > MAX_LOOKUPS
            || lookups.iter().any(|key| {
                !matches!(key.protocol, "tcp" | "udp")
                    || !match key.peer {
                        SocketAddr::V4(peer) => peer.ip() == &self.plan.guest,
                        SocketAddr::V6(peer) => self
                            .plan
                            .ipv6
                            .as_ref()
                            .is_some_and(|ipv6| peer.ip() == &ipv6.guest),
                    }
                    || key.peer.port() == 0
            })
        {
            return Err("query_lookup_invalid_batch".into());
        }
        if self.transport.as_ref().is_none_or(|batch| !batch.active()) {
            if self
                .reopen_after
                .is_some_and(|deadline| std::time::Instant::now() < deadline)
            {
                return Err("query_transport_reopen_cooldown".into());
            }
            self.close()?;
            match reopen(&self.plan, &self.watch) {
                Ok(transport) => {
                    self.transport = Some(transport);
                    self.watch.restarted();
                    self.reopen_after = None;
                }
                Err(error) => {
                    self.reopen_after =
                        Some(std::time::Instant::now() + std::time::Duration::from_secs(3));
                    return Err(error);
                }
            }
        }
        let result = self
            .transport
            .as_mut()
            .expect("a transport was opened above")
            .query(lookups, &self.plan);
        if result
            .as_ref()
            .is_err_and(|error| error.starts_with("query_transport_"))
        {
            // Keep a short backoff after a transport failure so a transient
            // WSL helper crash does not freeze the target for half a minute.
            self.reopen_after = Some(std::time::Instant::now() + std::time::Duration::from_secs(3));
            if let Err(close_error) = self.close() {
                return Err(format!("{}; {close_error}", result.unwrap_err()));
            }
        }
        result
    }

    /// Keeps a live helper from reaching its idle deadline with an empty
    /// request, so the next real lookup does not pay for a new `wsl.exe`,
    /// Python start and guard. Never starts a helper: when the previous one
    /// has exited (for example because the target stopped), this does nothing
    /// and the target is not woken. Returns whether a helper answered.
    pub fn keepalive(&mut self) -> Result<bool, String> {
        #[cfg(windows)]
        {
            let Some(transport) = self.transport.as_mut().filter(|batch| batch.active()) else {
                self.close()?;
                return Ok(false);
            };
            let result = transport.query(LookupBatch::Group(Vec::new()), &self.plan);
            // No reopen cooldown: nothing waits on a keepalive, and the next
            // real lookup should simply start a fresh helper.
            if let Err(error) = &result
                && error.starts_with("query_transport_")
            {
                let error = error.clone();
                if let Err(close_error) = self.close() {
                    return Err(format!("{error}; {close_error}"));
                }
                return Err(error);
            }
            result.map(|_| true)
        }
        #[cfg(not(windows))]
        {
            Ok(false)
        }
    }

    /// Terminates and reaps only this bridge's native wsl.exe process.
    pub fn close(&mut self) -> Result<(), String> {
        #[cfg(windows)]
        if let Some(mut transport) = self.transport.take() {
            return transport.close();
        }
        Ok(())
    }
}

impl Drop for QueryBridge {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[cfg(windows)]
mod windows {
    use super::{
        BOOTSTRAP, BOOTSTRAP_LIMIT, BatchOrigins, LookupBatch, Plan, Query, REQUEST_LIMIT,
        Response, read_response,
    };
    use serde::Serialize;
    use std::io::{BufReader, Write};
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver, SyncSender};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    const START_DEADLINE: Duration = Duration::from_secs(30);
    const QUERY_DEADLINE: Duration = Duration::from_secs(12);
    const IDLE_DEADLINE: Duration = Duration::from_secs(45);
    const REUSE_WINDOW: Duration = Duration::from_secs(40);

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CancelSynchronousIo(thread: *mut std::ffi::c_void) -> i32;
    }

    pub(super) struct Process(Mutex<Child>);

    impl Process {
        pub(super) fn exited(&self) -> bool {
            // A close in progress already holds this lock. Never wait for it.
            self.0
                .try_lock()
                .is_ok_and(|mut child| matches!(child.try_wait(), Ok(Some(_))))
        }

        fn terminate(&self) -> Result<(), String> {
            let mut child = self.0.lock().unwrap_or_else(|error| error.into_inner());
            if matches!(child.try_wait(), Ok(Some(_))) {
                return Ok(());
            }
            if let Err(error) = child.kill() {
                if child.try_wait().ok().flatten().is_some() {
                    return Ok(());
                }
                return Err(format!("query_transport_terminate_failed: {error}"));
            }
            child
                .wait()
                .map(|_| ())
                .map_err(|error| format!("query_transport_reap_failed: {error}"))
        }
    }

    #[test]
    fn a_local_child_exit_is_visible_without_a_guest_request() {
        // Use the test executable as a short-lived child. No wsl.exe or
        // distribution is started by this test.
        let child = Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let process = Arc::new(Process(Mutex::new(child)));
        let watch = super::HelperWatch::default();
        *watch.process.lock().unwrap() = Arc::downgrade(&process);
        process.0.lock().unwrap().wait().unwrap();
        assert!(watch.exited());
        drop(process);
        assert!(watch.process.lock().unwrap().upgrade().is_none());
        assert!(watch.exited());
    }

    struct Reaper(Arc<Process>);

    impl Drop for Reaper {
        fn drop(&mut self) {
            let _ = self.0.terminate();
        }
    }

    pub(super) struct Transport {
        requests: Option<SyncSender<Query>>,
        responses: Receiver<Result<Response, String>>,
        worker: Option<JoinHandle<()>>,
        process: Arc<Process>,
        stopped: Arc<AtomicBool>,
        last_used: Instant,
        sequence: u64,
    }

    impl Transport {
        pub(super) fn open(plan: &Plan, watch: &super::HelperWatch) -> Result<Self, String> {
            plan.target
                .id
                .strip_prefix('{')
                .and_then(|id| id.strip_suffix('}'))
                .filter(|id| {
                    id.len() == 36
                        && id.bytes().enumerate().all(|(index, byte)| {
                            if matches!(index, 8 | 13 | 18 | 23) {
                                byte == b'-'
                            } else {
                                byte.is_ascii_hexdigit()
                            }
                        })
                })
                .ok_or("query_transport_invalid_distribution_id")?;
            #[derive(Serialize)]
            struct Initial<'a> {
                kernel: &'static str,
                plan: &'a Plan,
            }
            let mut initial = serde_json::to_vec(&Initial {
                kernel: include_str!("guest/kernel.py"),
                plan,
            })
            .map_err(|error| format!("query_transport_bootstrap_encoding_failed: {error}"))?;
            initial.push(b'\n');
            if initial.len() > BOOTSTRAP_LIMIT {
                return Err("query_transport_bootstrap_limit".into());
            }
            let executable = crate::host::wsl_executable()
                .map_err(|error| format!("query_transport_wsl_executable_failed: {error}"))?;
            let directory = executable
                .parent()
                .ok_or("query_transport_invalid_wsl_path")?;
            let child = Command::new(&executable)
                .current_dir(directory)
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
                    BOOTSTRAP,
                ])
                .env("WSL_UTF8", "1")
                .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|error| format!("query_transport_start_failed: {error}"))?;
            Self::from_child(child, initial, watch)
        }

        pub(super) fn from_child(
            mut child: Child,
            initial: Vec<u8>,
            watch: &super::HelperWatch,
        ) -> Result<Self, String> {
            let input = child.stdin.take().expect("piped stdin was requested");
            let output = child.stdout.take().expect("piped stdout was requested");
            let process = Arc::new(Process(Mutex::new(child)));
            let reaper = Reaper(Arc::clone(&process));
            let stopped = Arc::new(AtomicBool::new(false));
            let worker_stopped = Arc::clone(&stopped);
            let (requests, receiver) = mpsc::sync_channel(1);
            let (sender, responses) = mpsc::sync_channel(1);
            let worker = thread::Builder::new()
                .name("wsl-query-stdio".into())
                .spawn(move || {
                    let _reaper = reaper;
                    run(input, output, initial, receiver, sender, &worker_stopped);
                })
                .map_err(|error| format!("query_transport_thread_failed: {error}"))?;
            let transport = Self {
                requests: Some(requests),
                responses,
                worker: Some(worker),
                process,
                stopped,
                last_used: Instant::now(),
                sequence: 0,
            };
            let ready = transport.receive(START_DEADLINE);
            match ready {
                Ok(Response::Ready {}) => {
                    *watch.process.lock().unwrap_or_else(|e| e.into_inner()) =
                        Arc::downgrade(&transport.process);
                    Ok(transport)
                }
                Ok(Response::Fatal { error }) => {
                    Err(format!("query_transport_guard_failed: {error}"))
                }
                Ok(_) => Err("query_transport_expected_ready".into()),
                Err(error) => Err(error),
            }
        }

        pub(super) fn active(&self) -> bool {
            self.sequence < u64::MAX
                && self.last_used.elapsed() < REUSE_WINDOW
                && self
                    .worker
                    .as_ref()
                    .is_some_and(|worker| !worker.is_finished())
                // The stdio worker can still be waiting for its next request
                // after the child has exited. Do not spend a lookup on a dead pipe.
                && !self.process.exited()
        }

        fn receive(&self, deadline: Duration) -> Result<Response, String> {
            self.responses
                .recv_timeout(deadline)
                .map_err(|error| match error {
                    mpsc::RecvTimeoutError::Timeout => "query_transport_timeout".to_owned(),
                    mpsc::RecvTimeoutError::Disconnected => "query_transport_closed".to_owned(),
                })?
        }

        pub(super) fn query(
            &mut self,
            lookups: LookupBatch,
            plan: &Plan,
        ) -> Result<BatchOrigins, String> {
            let count = lookups.len();
            self.sequence += 1;
            self.requests
                .as_ref()
                .ok_or("query_transport_closed")?
                .try_send(Query {
                    id: self.sequence,
                    lookups,
                })
                .map_err(|error| format!("query_transport_request_channel_failed: {error}"))?;
            let response = self.receive(QUERY_DEADLINE)?;
            self.last_used = Instant::now();
            match response {
                Response::Origins {
                    id,
                    origins,
                    kernel_read_us,
                    decode_lookup_us,
                } if id == self.sequence && origins.len() == count => {
                    if !origins
                        .iter()
                        .flatten()
                        .all(|origin| super::origin_allowed(plan, *origin))
                    {
                        return Err("query_transport_unrelated_origin".into());
                    }
                    Ok(BatchOrigins {
                        origins,
                        kernel_read_us,
                        decode_lookup_us,
                    })
                }
                Response::LookupError { id, error } if id == self.sequence => {
                    Err(format!("query_lookup_{error}"))
                }
                Response::Fatal { error } => Err(format!("query_transport_guest_failed: {error}")),
                _ => Err("query_transport_response_sequence_mismatch".into()),
            }
        }

        pub(super) fn close(&mut self) -> Result<(), String> {
            self.stopped.store(true, Ordering::Release);
            self.requests.take();
            if let Some(worker) = &self.worker {
                // Cancel pending synchronous stdio before waiting for process exit.
                unsafe { CancelSynchronousIo(worker.as_raw_handle()) };
            }
            let process_result = self.process.terminate();
            if let Some(worker) = self.worker.take() {
                // Killing wsl.exe does not by itself cancel a host thread's pipe
                // I/O. Repeated cancellation covers the race before Read/WriteFile.
                while !worker.is_finished() {
                    // This live JoinHandle owns precisely our stdio thread handle.
                    unsafe { CancelSynchronousIo(worker.as_raw_handle()) };
                    thread::sleep(Duration::from_millis(2));
                }
                if worker.join().is_err() {
                    return Err("query_transport_worker_panicked".into());
                }
            }
            process_result
        }
    }

    impl Drop for Transport {
        fn drop(&mut self) {
            let _ = self.close();
        }
    }

    fn run(
        mut input: ChildStdin,
        output: ChildStdout,
        mut request: Vec<u8>,
        requests: Receiver<Query>,
        responses: SyncSender<Result<Response, String>>,
        stopped: &AtomicBool,
    ) {
        let mut output = BufReader::new(output);
        let mut response = Vec::with_capacity(super::RESPONSE_LIMIT + 1);
        let ready = exchange(&mut input, &mut output, &request, &mut response, stopped);
        let initialized = matches!(ready, Ok(Response::Ready {}));
        if responses.send(ready).is_err() || !initialized {
            return;
        }
        while !stopped.load(Ordering::Acquire) {
            let query = match requests.recv_timeout(IDLE_DEADLINE) {
                Ok(query) => query,
                Err(_) => return,
            };
            request.clear();
            let result = serde_json::to_writer(&mut request, &query)
                .map_err(|error| format!("query_transport_request_encoding_failed: {error}"))
                .and_then(|()| {
                    request.push(b'\n');
                    if request.len() > REQUEST_LIMIT {
                        return Err("query_transport_request_limit".into());
                    }
                    exchange(&mut input, &mut output, &request, &mut response, stopped)
                });
            let usable = matches!(
                result,
                Ok(Response::Origins { .. } | Response::LookupError { .. })
            );
            if responses.send(result).is_err() || !usable {
                return;
            }
        }
    }

    fn exchange(
        input: &mut ChildStdin,
        output: &mut BufReader<ChildStdout>,
        request: &[u8],
        response: &mut Vec<u8>,
        stopped: &AtomicBool,
    ) -> Result<Response, String> {
        if stopped.load(Ordering::Acquire) {
            return Err("query_transport_closed".into());
        }
        let mut remaining = request;
        while !remaining.is_empty() {
            if stopped.load(Ordering::Acquire) {
                return Err("query_transport_closed".into());
            }
            let written = input
                .write(remaining)
                .map_err(|error| format!("query_transport_write_failed: {error}"))?;
            if written == 0 {
                return Err("query_transport_closed".into());
            }
            remaining = &remaining[written..];
        }
        if stopped.load(Ordering::Acquire) {
            return Err("query_transport_closed".into());
        }
        read_response(output, response)
    }
}
#[cfg(test)]
mod tests;
