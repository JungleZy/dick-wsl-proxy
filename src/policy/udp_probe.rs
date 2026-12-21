//! Retry only unopened associations for newly provisioned Hyper-V machines.
//! No packet is sent to the probe destination. Application packets stay in
//! the ingress FIFO until the setup worker returns and ownership is rechecked.
use super::{Policy, RESIDENTIAL_HTTP_NO_UDP, SETUP_TIMEOUT, UdpChain};
use serde::Serialize;
use std::net::SocketAddrV4;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const BUDGET: Duration = Duration::from_secs(22);
const DELAYS: [Duration; 2] = [Duration::from_millis(300), Duration::from_millis(900)];

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Stage {
    Policy,
    FirstHopConnect,
    FirstHopMethod,
    FirstHopAssociate,
    ResidentialConnect,
    ResidentialMethod,
    ResidentialAuth,
    ResidentialAssociate,
    LocalSocket,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Ok,
    Closed,
    Timeout,
    ConnectFailed,
    ReadFailed,
    WriteFailed,
    ResolutionFailed,
    MethodRejected,
    AuthRejected,
    AssociateRejected(u8),
    InvalidRelay,
    HttpNoUdp,
    InvalidReply,
    Other,
}

impl Outcome {
    // Only known errors from our local SOCKS implementation can trigger a
    // retry. Never serialize raw errors, endpoints or credential material.
    fn failure(message: &str, expired: bool) -> Self {
        use Outcome::*;
        match message {
            RESIDENTIAL_HTTP_NO_UDP => HttpNoUdp,
            "SOCKS5 chain setup deadline exceeded"
            | "residential hostname resolution timed out" => Timeout,
            "SOCKS5 chain reply closed" | "SOCKS5 chain write closed" => Closed,
            "SOCKS5 chain read failed or timed out" => {
                if expired {
                    Timeout
                } else {
                    ReadFailed
                }
            }
            "SOCKS5 chain write failed or timed out" => {
                if expired {
                    Timeout
                } else {
                    WriteFailed
                }
            }
            "cannot connect to residential proxy directly"
            | "cannot connect to first-hop SOCKS5 endpoint"
            | "cannot connect to first-hop SOCKS5 endpoint for UDP" => {
                if expired {
                    Timeout
                } else {
                    ConnectFailed
                }
            }
            "residential hostname could not be resolved directly" => ResolutionFailed,
            "residential UDP authentication rejected" => AuthRejected,
            "residential UDP authentication method rejected"
            | "SOCKS5 UDP no-auth method rejected"
            | "first-hop SOCKS5 method rejected" => MethodRejected,
            _ if message.contains("SOCKS5 UDP relay") => InvalidRelay,
            _ if message.ends_with("SOCKS5 UDP ASSOCIATE returned a malformed response") => {
                InvalidReply
            }
            _ => ["first-hop", "residential"]
                .into_iter()
                .find_map(|label| message.strip_prefix(label))
                .and_then(|s| s.strip_prefix(" SOCKS5 UDP ASSOCIATE rejected with reply code 0x"))
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                .map_or(Other, AssociateRejected),
        }
    }

    fn transient(self) -> bool {
        matches!(
            self,
            Self::Closed
                | Self::Timeout
                | Self::ConnectFailed
                | Self::ReadFailed
                | Self::WriteFailed
                | Self::ResolutionFailed
                | Self::AssociateRejected(1 | 3..=6)
        )
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct Attempt {
    stage: Stage,
    outcome: Outcome,
    elapsed_ms: u64,
}

#[cfg(windows)]
impl Attempt {
    pub(crate) fn residential_refused(&self) -> bool {
        self.stage == Stage::ResidentialAssociate
            && matches!(self.outcome, Outcome::AssociateRejected(_))
    }
}

#[derive(Default, Serialize)]
struct Stats {
    retried: u64,
    recovered: u64,
    last_retry: Option<Attempt>,
}

#[derive(Default)]
pub(super) struct Recovery(Mutex<Stats>);

impl Policy {
    pub(crate) fn enable_vm_udp_recovery(&mut self) {
        self.vm_udp = Some(Recovery::default());
    }

    pub(crate) fn vm_udp_recovery(&self) -> Option<serde_json::Value> {
        let stats = self
            .vm_udp
            .as_ref()?
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Some(serde_json::json!(&*stats))
    }

    // One fresh connection for a control stream that died before a complete
    // response. Both attempts share the usual setup timeout and worker slot.
    // Never retry a SOCKS refusal or replay a datagram after an association.
    pub(super) fn open_udp_flow(
        &self,
        mut open: impl FnMut(Option<Instant>, &mut Stage) -> Result<UdpChain, String>,
    ) -> Result<UdpChain, String> {
        let Some(recovery) = &self.vm_udp else {
            return open(None, &mut Stage::Policy);
        };
        let start = Instant::now();
        let deadline = start + SETUP_TIMEOUT;
        let mut stage = Stage::Policy;
        let error = match open(Some(deadline), &mut stage) {
            Ok(chain) => return Ok(chain),
            Err(e) => e,
        };
        let outcome = Outcome::failure(&error, Instant::now() >= deadline);
        if !matches!(
            outcome,
            Outcome::Closed | Outcome::ReadFailed | Outcome::WriteFailed
        ) || deadline.saturating_duration_since(Instant::now()) <= DELAYS[0]
        {
            return Err(error);
        }
        let first = Attempt {
            stage,
            outcome,
            elapsed_ms: start.elapsed().as_millis() as u64,
        };
        std::thread::sleep(DELAYS[0]);
        if Instant::now() >= deadline {
            return Err(error);
        }
        self.dialer.ensure_open()?;
        let result = open(Some(deadline), &mut Stage::Policy);
        let mut stats = recovery.0.lock().unwrap_or_else(|e| e.into_inner());
        stats.retried += 1;
        stats.recovered += u64::from(result.is_ok());
        stats.last_retry = Some(first);
        result
    }

    pub(crate) fn probe_vm_udp(&self, target: SocketAddrV4, log: &mut Vec<Attempt>) -> bool {
        self.probe_vm_udp_with(target, log, BUDGET, &DELAYS)
    }

    pub(super) fn probe_vm_udp_with(
        &self,
        target: SocketAddrV4,
        log: &mut Vec<Attempt>,
        budget: Duration,
        delays: &[Duration],
    ) -> bool {
        let until = Instant::now() + budget;
        for delay in std::iter::once(Duration::ZERO).chain(delays.iter().copied()) {
            if !delay.is_zero() {
                if until.saturating_duration_since(Instant::now()) <= delay {
                    break;
                }
                std::thread::sleep(delay);
            }
            let start = Instant::now();
            if start >= until {
                break;
            }
            let deadline = until.min(start + SETUP_TIMEOUT);
            let mut stage = Stage::Policy;
            let outcome = match self.chain_udp_before(target.into(), Some(deadline), &mut stage) {
                Ok(_) => Outcome::Ok,
                Err(e) => Outcome::failure(&e, Instant::now() >= deadline),
            };
            log.push(Attempt {
                stage,
                outcome,
                elapsed_ms: start.elapsed().as_millis() as u64,
            });
            if !outcome.transient() {
                return outcome == Outcome::Ok;
            }
        }
        false
    }
}
