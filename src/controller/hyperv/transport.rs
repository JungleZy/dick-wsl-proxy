//! A single authenticated control channel per VM. No shell or stdio bridge.
use super::Registration;
#[cfg(windows)]
use super::{delete::elevation, wire::Channel};
use crate::query_bridge::{BatchOrigins, LookupBatch};
use serde_json::{Value, json};
#[cfg(windows)]
use std::{
    fs::{self, File},
    net::TcpStream,
    os::windows::io::OwnedHandle,
    path::PathBuf,
};
use std::{
    net::SocketAddr,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
pub(super) struct Link(Mutex<Transport>, pub(super) super::Network, Value);

fn system_info(hello: &Value) -> Value {
    let mut system = json!({});
    if hello["docker"] == true {
        system["docker"] = json!(true);
    }
    for key in ["kernel", "architecture", "distribution", "local_zone"] {
        if let Some(text) = hello[key]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 128 && !s.chars().any(char::is_control))
        {
            system[key] = json!(text);
        }
    }
    system
}

#[test]
fn system_snapshot_is_optional_and_never_includes_unsupported_fields() {
    assert_eq!(
        system_info(&json!({"kernel":"6.8.0","boot":"opaque"})),
        json!({"kernel":"6.8.0"})
    );
    assert_eq!(
        system_info(
            &json!({"kernel":"bad\nfield","distribution":"Ubuntu","local_zone":"UTC","username":"example"})
        ),
        json!({"distribution":"Ubuntu","local_zone":"UTC"})
    );
}

#[cfg(windows)]
struct Transport {
    child: OwnedHandle,
    root: PathBuf,
    run: String,
    channel: Option<Channel<TcpStream>>,
    closed: bool,
}

#[cfg(windows)]
impl Transport {
    fn path(&self, flag: &str) -> PathBuf {
        self.root.join(format!("{}.{flag}", self.run))
    }
    fn alive(&self) -> Result<(), String> {
        if self.closed || elevation::exit_code(&self.child, 0)?.is_some() {
            Err("supervisor_failed".into())
        } else {
            Ok(())
        }
    }
    fn wait(&self, flag: &str, secs: u64) -> Result<(), String> {
        let until = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < until {
            self.alive()?;
            if self.path(flag).is_file() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(160))
        }
        Err("supervisor_timeout".into())
    }
    fn call(&mut self, q: Value) -> Result<Value, String> {
        self.alive()?;
        let ch = self.channel.as_mut().ok_or("vm_channel_closed")?;
        let response = ch.send(&q).and_then(|()| ch.receive());
        let Ok(mut response) = response else {
            self.channel.take();
            return Err("vm_channel_lost".into());
        };
        if response.get("error").is_some() {
            return Err(format!(
                "guest_rejected_{}",
                q[0].as_str().unwrap_or("request")
            ));
        }
        response
            .get_mut("result")
            .map(Value::take)
            .ok_or_else(|| "vm_channel_frame".into())
    }
    fn finish(&mut self, signal: Option<&str>) -> Result<(), String> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.channel.take();
        if let Some(flag) = signal {
            let _ = File::create_new(self.path(flag));
        }
        let wait_ms = (super::supervisor::SHUTDOWN_SECS + 30) * 1_000;
        if elevation::exit_code(&self.child, wait_ms)? == Some(0) && self.path("finished").is_file()
        {
            Ok(())
        } else {
            Err("vm_shutdown_unconfirmed".into())
        }
    }
    fn connect(
        &mut self,
        listener: socket2::Socket,
        vm: uuid::Uuid,
        local: bool,
    ) -> Result<Value, String> {
        self.wait("id", 100)?;
        let id = fs::read_to_string(self.path("id")).map_err(|_| "vm_identity_changed")?;
        if uuid::Uuid::parse_str(id.trim()) != Ok(vm) {
            return Err("vm_identity_changed".into());
        }
        let key = fs::read(self.root.join("pairing.key"))
            .map_err(|_| "vm_material_missing")?
            .try_into()
            .map_err(|_| "vm_material_missing")?;
        let until = Instant::now() + Duration::from_secs(100);
        let info = loop {
            self.alive()?;
            if Instant::now() >= until {
                return Err("guest_pairing_timeout".into());
            }
            let Some(sock) =
                super::terminal::accept(&listener, vm).map_err(|_| "vm_channel_lost")?
            else {
                continue;
            };
            let Ok(channel) = Channel::pair(sock, key, true) else {
                continue;
            };
            self.channel = Some(channel);
            let Ok(info) = self.call(json!(["hello"])) else {
                self.channel.take();
                continue;
            };
            if info["version"] != 3 {
                self.channel.take();
                continue;
            }
            if info["protected"] != true
                || info["down"] != true
                || !info["boot"]
                    .as_str()
                    .is_some_and(|s| uuid::Uuid::parse_str(s).is_ok())
            {
                return Err("vm_unverified_boot".into());
            }
            // Older cloud images restart the agent during initial boot.
            if info.get("native").is_none() {
                std::thread::sleep(Duration::from_secs(3))
            }
            if self.call(json!(["heartbeat"])).is_ok_and(|v| v == true) {
                break info;
            }
            self.channel.take();
        };
        // The host may attach the NIC only after the authenticated guest
        // reports the requested kernel, with its drop rules already live.
        let gpu = self.path("gpu");
        if gpu.try_exists().map_err(|_| "vm_gpu_boot")?
            && info["kernel"] != fs::read_to_string(gpu).map_err(|_| "vm_gpu_boot")?
        {
            return Err("vm_gpu_boot".into());
        }
        File::create_new(self.path("paired")).map_err(|_| "vm_session_changed")?;
        self.wait(if local { "isolated" } else { "connected" }, 35)?;
        if !local && self.call(json!(["network"]))? != true {
            return Err("invalid_guest_network".into());
        }
        Ok(info)
    }
}
#[cfg(windows)]
impl Drop for Transport {
    fn drop(&mut self) {
        let _ = self.finish(Some("abort"));
    }
}

#[cfg(not(windows))]
struct Transport;
#[cfg(not(windows))]
impl Transport {
    fn call(&mut self, _: Value) -> Result<Value, String> {
        Err("windows_required".into())
    }
    fn finish(&mut self, _: Option<&str>) -> Result<(), String> {
        Err("windows_required".into())
    }
}

impl Link {
    #[cfg(windows)]
    pub(super) fn copy_boot(
        root: &Path,
        run: &str,
        slot: u8,
        cmd: &str,
    ) -> Result<(Arc<Self>, uuid::Uuid), String> {
        let net = super::Network::for_slot(slot)?;
        let listener =
            super::terminal::listen(net.channel).map_err(|_| "vm_source_channel_busy")?;
        let child = elevation::spawn(cmd)?;
        let mut io = Transport {
            child,
            root: root.to_owned(),
            run: run.to_owned(),
            channel: None,
            closed: false,
        };
        io.wait("id", 120)?;
        let id = fs::read_to_string(io.path("id")).map_err(|_| "vm_identity_changed")?;
        let vm = uuid::Uuid::parse_str(id.trim()).map_err(|_| "vm_identity_changed")?;
        let hello = io.connect(listener, vm, true)?;
        Ok((Self::live(io, net, hello, true, true)?, vm))
    }
    #[cfg(not(windows))]
    pub(super) fn open(
        _: &Path,
        _: &Registration,
        _: &str,
        _: Option<&str>,
        _: bool,
    ) -> Result<Arc<Self>, String> {
        Err("windows_required".into())
    }
    #[cfg(windows)]
    pub(super) fn open(
        root: &Path,
        reg: &Registration,
        run: &str,
        recover: Option<&str>,
        local: bool,
    ) -> Result<Arc<Self>, String> {
        let vm = uuid::Uuid::parse_str(&reg.vm_id).map_err(|_| "vm_identity_changed")?;
        let net = reg.network()?;
        let path = super::native::argument(root)?;
        if !super::desktop::run_id(run)
            || recover.is_some_and(|id| !super::desktop::run_id(id) || local)
        {
            return Err("vm_session_changed".into());
        }
        let mode = if let Some(id) = recover {
            format!(" --recover {id}")
        } else if local {
            " --local".into()
        } else {
            String::new()
        };
        let listener = if recover.is_none() {
            Some(super::terminal::listen(net.channel).map_err(|_| "vm_channel_bind")?)
        } else {
            None
        };
        let cmd = format!(
            "hyperv --root \"{path}\" --expected-vm {vm} --expected-run {run} supervise {}{mode}",
            std::process::id()
        );
        let child = elevation::spawn(&cmd).map_err(|e| {
            if e == "uac_cancelled" {
                e
            } else {
                "supervisor_failed".into()
            }
        })?;
        let mut io = Transport {
            child,
            root: root.to_owned(),
            run: run.into(),
            channel: None,
            closed: false,
        };
        let hello = if let Some(listener) = listener {
            let info = io.connect(listener, vm, local)?;
            super::event(
                "paired",
                json!({"disconnected_at_boot":true,"guest_guard":true}),
            );
            info
        } else {
            io.finish(None).map_err(|_| "vm_recovery_incomplete")?;
            Value::Null
        };
        Self::live(io, net, hello, local, recover.is_none())
    }

    #[cfg(windows)]
    fn live(
        io: Transport,
        net: super::Network,
        hello: Value,
        local: bool,
        heartbeat: bool,
    ) -> Result<Arc<Self>, String> {
        let mut system = system_info(&hello);
        if !local && let Some(fields) = system.as_object_mut() {
            fields.remove("local_zone");
        }
        let link = Arc::new(Self(Mutex::new(io), net, system));
        if heartbeat {
            let weak = Arc::downgrade(&link);
            std::thread::Builder::new()
                .name("vm-heartbeat".into())
                .spawn(move || {
                    loop {
                        std::thread::sleep(Duration::from_secs(4));
                        let Some(link) = weak.upgrade() else { break };
                        if link.expect(json!(["heartbeat"])).is_err() {
                            break;
                        }
                    }
                })
                .map_err(|_| "vm_channel_lost")?;
        }
        Ok(link)
    }

    pub(super) fn system(&self) -> &Value {
        &self.2
    }

    pub(super) fn call(&self, req: Value) -> Result<Value, String> {
        self.0.lock().map_err(|_| "vm_channel_lock")?.call(req)
    }

    pub(super) fn expect(&self, req: Value) -> Result<(), String> {
        if self.call(req)? != true {
            return Err("vm_guard_unconfirmed".into());
        }
        Ok(())
    }

    pub(super) fn apply(
        &self,
        operation: &str,
        cookie: u32,
        runtime: &crate::managed::Runtime,
    ) -> Result<(), String> {
        if runtime.policy.residential_only() {
            self.expect(json!([operation, cookie, "residential_only"]))
        } else {
            self.expect(json!([operation, cookie]))
        }
    }

    pub(super) fn close(&self) -> Result<(), String> {
        self.0
            .lock()
            .map_err(|_| "vm_channel_lock")?
            .finish(Some("done"))
    }

    /// Only the elevated supervisor can observe power before requesting
    /// shutdown. Its ordinary successful cleanup also powers the VM off,
    /// so a zero exit status and an empty completion file are insufficient.
    pub(super) fn close_session(&self, channel_lost: bool) -> Result<bool, String> {
        #[cfg(windows)]
        if channel_lost {
            let mut io = self.0.lock().map_err(|_| "vm_channel_lock")?;
            io.finish(Some(super::supervisor::CHANNEL_LOST))?;
            return Ok(fs::read(io.path("finished"))
                .is_ok_and(|flag| flag == super::supervisor::POWERED_OFF.as_bytes()));
        }
        #[cfg(not(windows))]
        let _ = channel_lost;
        self.close().map(|()| false)
    }

    pub(super) fn lookup(&self, cookie: u32, keys: LookupBatch) -> Result<BatchOrigins, String> {
        if keys.is_empty()
            || keys.len() > crate::query_bridge::MAX_LOOKUPS
            || keys.iter().any(|k| {
                k.peer.ip() != self.1.guest
                    || k.peer.port() == 0
                    || !matches!(k.protocol, "tcp" | "udp")
            })
        {
            return Err("invalid_vm_lookup".into());
        }
        let requests: Vec<_> = keys.iter().map(|k| (k.protocol, k.peer)).collect();
        let reply = self.call(json!(["origins", cookie, requests]))?;
        let origins: Vec<Option<SocketAddr>> =
            serde_json::from_value(reply).map_err(|_| "invalid_vm_origin")?;
        if origins.len() != keys.len()
            || origins
                .iter()
                .flatten()
                .any(|s| !s.is_ipv4() || s.port() == 0)
        {
            return Err("invalid_vm_origins".into());
        }
        Ok(BatchOrigins {
            origins,
            kernel_read_us: 0,
            decode_lookup_us: 0,
        })
    }

    pub(super) fn probe(&self, action: &str, arg: &str) -> Result<String, String> {
        self.probe_while(action, arg, || Ok(()))
    }

    pub(super) fn probe_while(
        &self,
        action: &str,
        arg: &str,
        mut pulse: impl FnMut() -> Result<(), String>,
    ) -> Result<String, String> {
        self.expect(json!(["probe", action, arg]))?;
        let until = Instant::now() + Duration::from_secs(30);
        let mut next = Instant::now() + Duration::from_secs(1);
        while Instant::now() < until {
            std::thread::sleep(Duration::from_millis(60));
            if Instant::now() >= next {
                pulse()?;
                next = Instant::now() + Duration::from_secs(1);
            }
            let reply = self.call(json!(["poll"]))?;
            if reply.is_null() {
                continue;
            }
            return reply["value"]
                .as_str()
                .filter(|_| reply["ok"] == true)
                .map(String::from)
                .ok_or_else(|| format!("guest_{action}_failed"));
        }
        Err("vm_probe_timeout".into())
    }
}
