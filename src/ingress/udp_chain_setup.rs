//! Two-hop UDP associations take several proxy round trips and may wait for the
//! full setup deadline. Build them off the ingress thread so one slow hop cannot
//! freeze TCP accepts, the other UDP mappings or DNS intake.
//!
//! Each mapping holds a bounded FIFO during setup. Every held datagram needs a
//! fresh kernel authorization before send. A failed setup refuses the same
//! mapping for a short backoff instead of rebuilding it for every retransmission.
use super::Flow;
use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Setups running at once; further new chained mappings are refused.
pub(super) const MAX_SETUPS: usize = 16;
// Drain each FIFO intact before new arrivals for its peer. Reserve at least half
// the next batch for other traffic, including DNS. Running and ready setups
// share one cap, so each family holds at most 2 MiB of datagram payloads.
const MAX_HELD_PACKETS: usize = super::UDP_BATCH / 2;
const MAX_HELD_BYTES: usize = 128 * 1024;
/// How long a mapping whose setup failed is refused before the next attempt.
pub(super) const FAILURE_BACKOFF: Duration = Duration::from_secs(3);

/// Why a datagram from a mapping without a flow must not be processed now.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Hold {
    /// No setup is running or recently failed for this mapping.
    No,
    Queued,
    Full,
    /// Its setup failed moments ago.
    BackedOff,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Refused {
    /// Another setup is already running for this guest socket.
    Busy,
    /// `MAX_SETUPS` setups are running.
    Full,
    Spawn(String),
}

impl Refused {
    pub(super) fn message(&self) -> String {
        match self {
            Self::Busy => "UDP chain setup already running for this guest socket".into(),
            Self::Full => {
                format!("UDP chain setup capacity reached: {MAX_SETUPS} setups in progress")
            }
            Self::Spawn(error) => format!("start UDP chain setup: {error}"),
        }
    }
}

/// A finished setup and its FIFO in receive order.
pub(super) struct Ready<K, T> {
    pub(super) peer: K,
    pub(super) origin: SocketAddr,
    pub(super) stats: Flow,
    pub(super) datagrams: Vec<Vec<u8>>,
    pub(super) result: Result<T, String>,
}

struct Pending {
    token: u64,
    origin: SocketAddr,
    stats: Flow,
    datagrams: Vec<Vec<u8>>,
    worker: JoinHandle<()>,
}

type Message<K, T> = (u64, K, Result<T, String>);

pub(super) struct ChainSetups<K, T> {
    pending: BTreeMap<K, Pending>,
    // A source port can be reused while its old handshake is still in flight.
    // Retire that worker off the receive path and keep counting it against the cap.
    retiring: Vec<JoinHandle<()>>,
    backoff: BTreeMap<K, (SocketAddr, Instant)>,
    ready: VecDeque<Ready<K, T>>,
    sender: Sender<Message<K, T>>,
    results: Receiver<Message<K, T>>,
    next_token: u64,
}

impl<K: Ord + Copy + Send + 'static, T: Send + 'static> ChainSetups<K, T> {
    pub(super) fn new() -> Self {
        let (sender, results) = mpsc::channel();
        Self {
            pending: BTreeMap::new(),
            retiring: Vec::new(),
            backoff: BTreeMap::new(),
            ready: VecDeque::new(),
            sender,
            results,
            next_token: 0,
        }
    }

    /// Failed setups also need a turn to retire their backoff records.
    pub(super) fn idle(&self) -> bool {
        self.pending.is_empty()
            && self.retiring.is_empty()
            && self.ready.is_empty()
            && self.backoff.is_empty()
    }

    /// Incoming datagrams wake WSAPoll. Only a setup completion arrives on a
    /// channel, so the short poll interval is needed only while one can finish.
    pub(super) fn poll_timeout(&self) -> Duration {
        if self.pending.is_empty() && self.ready.is_empty() {
            Duration::from_millis(50)
        } else {
            super::POLL_INTERVAL
        }
    }

    /// Checked before a datagram opens a connection record for `peer`.
    pub(super) fn hold(
        &mut self,
        peer: K,
        origin: SocketAddr,
        datagram: &[u8],
        now: Instant,
    ) -> Hold {
        let active = self
            .pending
            .get_mut(&peer)
            .map(|p| (p.origin, &mut p.datagrams))
            .or_else(|| {
                self.ready
                    .iter_mut()
                    .find(|item| item.peer == peer)
                    .map(|r| (r.origin, &mut r.datagrams))
            });
        if let Some((expected, packets)) = active {
            if expected == origin {
                // A failed completion waiting behind another FIFO has already
                // discarded its packets and must never acquire another one.
                if packets.is_empty() {
                    return Hold::BackedOff;
                }
                if packets.len() >= MAX_HELD_PACKETS
                    || datagram.len() > MAX_HELD_BYTES - packets.iter().map(Vec::len).sum::<usize>()
                {
                    return Hold::Full;
                }
                packets.push(datagram.to_vec());
                return Hold::Queued;
            }
            self.invalidate(peer);
        }
        match self.backoff.get(&peer) {
            Some((failed, until)) if *failed == origin && now < *until => Hold::BackedOff,
            Some(_) => {
                self.backoff.remove(&peer);
                Hold::No
            }
            None => Hold::No,
        }
    }

    /// Once a mapping disappears or changes, even a later observation of the
    /// old address cannot revive the buffered payloads.
    pub(super) fn invalidate(&mut self, peer: K) {
        if let Some(pending) = self.pending.remove(&peer) {
            pending.stats.failed();
            self.retiring.push(pending.worker);
        }
        if let Some(index) = self.ready.iter().position(|item| item.peer == peer) {
            let ready = self.ready.remove(index).unwrap();
            ready.stats.failed();
        }
    }

    pub(super) fn reset_vm(&mut self) {
        for (_, item) in std::mem::take(&mut self.pending) {
            item.stats.stopped();
            self.retiring.push(item.worker);
        }
        for item in self.ready.drain(..) {
            item.stats.stopped();
        }
        self.backoff.clear();
    }

    /// Starts `connect` on its own thread and holds `datagram` until it
    /// finishes. A refusal hands the accounting record back to the caller.
    pub(super) fn start(
        &mut self,
        peer: K,
        origin: SocketAddr,
        datagram: &[u8],
        stats: Flow,
        connect: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) -> Result<(), (Flow, Refused)> {
        if self.pending.contains_key(&peer) || self.ready.iter().any(|item| item.peer == peer) {
            return Err((stats, Refused::Busy));
        }
        if self.pending.len() + self.ready.len() + self.retiring.len() >= MAX_SETUPS
            || datagram.len() > MAX_HELD_BYTES
        {
            return Err((stats, Refused::Full));
        }
        let token = self.next_token;
        self.next_token = self.next_token.wrapping_add(1);
        let sender = self.sender.clone();
        let worker = thread::Builder::new()
            .name("m2-udp-chain".into())
            .spawn(move || {
                let result = connect();
                let _ = sender.send((token, peer, result));
            });
        match worker {
            Ok(worker) => {
                self.pending.insert(
                    peer,
                    Pending {
                        token,
                        origin,
                        stats,
                        datagrams: vec![datagram.to_vec()],
                        worker,
                    },
                );
                Ok(())
            }
            Err(error) => Err((stats, Refused::Spawn(error.to_string()))),
        }
    }

    /// Oldest completed setups first, bounded by datagrams rather than workers.
    pub(super) fn finished(&mut self, now: Instant) -> Vec<Ready<K, T>> {
        self.backoff.retain(|_, (_, until)| now < *until);
        for worker in self.retiring.extract_if(.., |worker| worker.is_finished()) {
            let _ = worker.join();
        }
        // A worker sends its result before it exits. Look at the exited ones
        // first, then drain: an exited worker without a result has panicked.
        let exited: Vec<K> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.worker.is_finished())
            .map(|(peer, _)| *peer)
            .collect();
        while let Ok((token, peer, result)) = self.results.try_recv() {
            if self
                .pending
                .get(&peer)
                .is_some_and(|pending| pending.token == token)
            {
                self.complete(peer, result, now);
            }
        }
        for peer in exited {
            if self.pending.contains_key(&peer) {
                self.complete(peer, Err("UDP chain setup worker panicked".into()), now);
            }
        }
        let mut available = MAX_HELD_PACKETS;
        let count = self
            .ready
            .iter()
            .take_while(|item| {
                if item.datagrams.len() > available {
                    return false;
                }
                available -= item.datagrams.len();
                true
            })
            .count();
        self.ready.drain(..count).collect()
    }

    fn complete(&mut self, peer: K, result: Result<T, String>, now: Instant) {
        let Some(pending) = self.pending.remove(&peer) else {
            return;
        };
        let _ = pending.worker.join();
        if result.is_err() {
            self.backoff
                .insert(peer, (pending.origin, now + FAILURE_BACKOFF));
        }
        self.ready.push_back(Ready {
            peer,
            origin: pending.origin,
            stats: pending.stats,
            datagrams: if result.is_ok() {
                pending.datagrams
            } else {
                Vec::new()
            },
            result,
        });
    }
}

impl<K, T> Drop for ChainSetups<K, T> {
    fn drop(&mut self) {
        // Every setup ends within its own deadline. Join them so none outlives
        // the ingress, and close their records as stopped, not completed.
        for (_, pending) in std::mem::take(&mut self.pending) {
            let _ = pending.worker.join();
            pending.stats.stopped();
        }
        for ready in self.ready.drain(..) {
            ready.stats.stopped();
        }
        for worker in self.retiring.drain(..) {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::flow_stats::FlowStats;
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4};
    use std::sync::Arc;

    fn address(port: u16) -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 7), port))
    }

    fn wait_ready(setups: &mut ChainSetups<u16, u8>, now: Instant) -> Ready<u16, u8> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(ready) = setups.finished(now).pop() {
                return ready;
            }
            assert!(Instant::now() < deadline, "setup did not finish");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn vm_reset_discards_payloads_even_if_pending_setup_succeeds_later() {
        let stats = Arc::new(FlowStats::new());
        let mut setups: ChainSetups<u16, u8> = ChainSetups::new();
        let (release, gate) = mpsc::channel::<()>();
        setups
            .start(1, address(443), b"old", stats.begin("udp"), move || {
                gate.recv().unwrap();
                Ok(7)
            })
            .map_err(|(_, e)| e)
            .unwrap();
        setups.reset_vm();
        release.send(()).unwrap();
        setups
            .start(1, address(443), b"new", stats.begin("udp"), || Ok(8))
            .map_err(|(_, e)| e)
            .unwrap();
        let ready = wait_ready(&mut setups, Instant::now());
        assert_eq!(ready.datagrams, vec![b"new".to_vec()]);
        assert!(setups.finished(Instant::now()).is_empty());
    }

    #[test]
    fn a_slow_setup_does_not_block_and_holds_only_its_own_mapping() {
        let stats = Arc::new(FlowStats::new());
        let mut setups: ChainSetups<u16, u8> = ChainSetups::new();
        let (release, gate) = mpsc::channel::<()>();
        let idle_wait = setups.poll_timeout();
        assert!(setups.idle());
        let started = Instant::now();
        setups
            .start(1, address(443), b"first", stats.begin("udp"), move || {
                gate.recv().unwrap();
                Ok(7)
            })
            .map_err(|(_, refused)| refused)
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(setups.poll_timeout() < idle_wait);
        assert!(!setups.idle());
        let now = Instant::now();
        assert_eq!(setups.hold(1, address(443), b"second", now), Hold::Queued);
        assert_eq!(setups.hold(1, address(443), b"", now), Hold::Queued);
        assert_eq!(setups.hold(1, address(443), b"last", now), Hold::Queued);
        assert_eq!(setups.hold(2, address(443), b"other", now), Hold::No);
        let (stats_back, refused) = setups
            .start(1, address(444), b"x", stats.begin("udp"), || Ok(0))
            .unwrap_err();
        assert_eq!(refused, Refused::Busy);
        stats_back.failed();
        assert!(setups.finished(now).is_empty());

        release.send(()).unwrap();
        let ready = wait_ready(&mut setups, now);
        assert_eq!(setups.poll_timeout(), idle_wait);
        assert!(setups.idle());
        assert_eq!(ready.peer, 1);
        assert_eq!(
            ready.datagrams,
            [b"first".as_slice(), b"second", b"", b"last"]
        );
        assert_eq!(ready.result, Ok(7));
        assert_eq!(setups.hold(1, address(443), b"next", now), Hold::No);
        drop(ready);
    }

    #[test]
    fn packet_and_byte_caps_drop_only_the_excess_and_keep_fifo_order() {
        let stats = Arc::new(FlowStats::new());
        let mut setups: ChainSetups<u16, u8> = ChainSetups::new();
        let now = Instant::now();
        for peer in 1..=2 {
            setups
                .start(peer, address(443), &[0], stats.begin("udp"), || Ok(1))
                .map_err(|(_, error)| error)
                .unwrap();
        }
        for i in 1..MAX_HELD_PACKETS {
            assert_eq!(setups.hold(1, address(443), &[i as u8], now), Hold::Queued);
        }
        assert_eq!(setups.hold(1, address(443), b"", now), Hold::Full);
        let large = vec![1; 65_000];
        for _ in 0..2 {
            assert_eq!(setups.hold(2, address(443), &large, now), Hold::Queued);
        }
        assert_eq!(setups.hold(2, address(443), &large, now), Hold::Full);
        assert_eq!(setups.hold(2, address(443), b"tail", now), Hold::Queued);
        let mut completed = [wait_ready(&mut setups, now), wait_ready(&mut setups, now)];
        completed.sort_by_key(|item| item.peer);
        assert_eq!(
            completed[0].datagrams,
            (0..MAX_HELD_PACKETS)
                .map(|i| vec![i as u8])
                .collect::<Vec<_>>()
        );
        assert_eq!(
            completed[1].datagrams,
            [vec![0], large.clone(), large, b"tail".to_vec()]
        );
    }

    #[test]
    fn a_deferred_completion_stays_bounded_and_keeps_new_packets_behind_the_first() {
        let stats = Arc::new(FlowStats::new());
        let mut setups: ChainSetups<u16, u8> = ChainSetups::new();
        let now = Instant::now();
        for peer in 1..=MAX_SETUPS as u16 {
            setups.ready.push_back(Ready {
                peer,
                origin: address(443),
                stats: stats.begin("udp"),
                datagrams: vec![vec![1]; if peer == 1 { MAX_HELD_PACKETS } else { 1 }],
                result: Ok(1),
            });
        }
        let (_, refused) = setups
            .start(99, address(443), b"x", stats.begin("udp"), || Ok(0))
            .unwrap_err();
        assert_eq!(refused, Refused::Full);
        let first = setups.finished(now);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].peer, 1);
        assert_eq!(setups.hold(2, address(443), &[2], now), Hold::Queued);
        let next = setups.finished(now);
        assert_eq!(next[0].peer, 2);
        assert_eq!(next[0].datagrams, [vec![1], vec![2]]);
        assert!(
            next.iter().map(|item| item.datagrams.len()).sum::<usize>()
                <= super::super::UDP_BATCH / 2
        );
        setups.invalidate(MAX_SETUPS as u16);
        assert!(
            !setups
                .ready
                .iter()
                .any(|item| item.peer == MAX_SETUPS as u16)
        );
    }

    #[test]
    fn a_port_reuse_discards_the_old_fifo_without_waiting_for_its_worker() {
        let stats = Arc::new(FlowStats::new());
        let mut setups: ChainSetups<u16, u8> = ChainSetups::new();
        let (release, gate) = mpsc::channel::<()>();
        let now = Instant::now();
        setups
            .start(1, address(443), b"old", stats.begin("udp"), move || {
                gate.recv_timeout(Duration::from_secs(4)).unwrap();
                Ok(1)
            })
            .map_err(|(_, error)| error)
            .unwrap();
        assert_eq!(setups.hold(1, address(443), b"old2", now), Hold::Queued);
        assert_eq!(setups.hold(1, address(444), b"new", now), Hold::No);
        setups
            .start(1, address(444), b"new", stats.begin("udp"), || Ok(2))
            .map_err(|(_, error)| error)
            .unwrap();
        let ready = wait_ready(&mut setups, now);
        assert_eq!(ready.datagrams, [b"new".as_slice()]);
        assert_eq!(ready.result, Ok(2));
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !setups.idle() {
            assert!(setups.finished(now).is_empty());
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_failed_setup_backs_off_its_mapping_then_allows_a_retry() {
        let stats = Arc::new(FlowStats::new());
        let mut setups: ChainSetups<u16, u8> = ChainSetups::new();
        setups
            .start(1, address(443), b"q", stats.begin("udp"), || {
                Err("residential UDP authentication rejected".into())
            })
            .map_err(|(_, refused)| refused)
            .unwrap();
        let now = Instant::now();
        assert_eq!(setups.hold(1, address(443), b"another", now), Hold::Queued);
        let ready = wait_ready(&mut setups, now);
        assert!(ready.result.is_err());
        assert!(ready.datagrams.is_empty());
        ready.stats.failed();
        assert!(!setups.idle());
        assert_eq!(setups.hold(1, address(443), b"q", now), Hold::BackedOff);
        // A different destination from the same socket is a different mapping.
        assert_eq!(setups.hold(1, address(53), b"dns", now), Hold::No);
        assert_eq!(
            setups.hold(1, address(443), b"q", now + FAILURE_BACKOFF),
            Hold::No
        );
    }

    #[test]
    fn running_setups_are_bounded() {
        let stats = Arc::new(FlowStats::new());
        let mut setups: ChainSetups<u16, u8> = ChainSetups::new();
        let (release, gate) = mpsc::channel::<()>();
        let gate = Arc::new(std::sync::Mutex::new(gate));
        for peer in 0..MAX_SETUPS as u16 {
            let gate = Arc::clone(&gate);
            setups
                .start(peer, address(443), b"q", stats.begin("udp"), move || {
                    let _ = gate.lock().unwrap().recv();
                    Ok(0)
                })
                .map_err(|(_, refused)| refused)
                .unwrap();
        }
        let (stats_back, refused) = setups
            .start(999, address(443), b"q", stats.begin("udp"), || Ok(0))
            .unwrap_err();
        assert_eq!(refused, Refused::Full);
        stats_back.failed();
        drop(stats_back);
        drop(release); // Unblocks every worker; drop joins them.
        drop(setups);
        let (connections, _) = stats.snapshot();
        let recent = connections["recent"].as_array().unwrap();
        assert_eq!(recent.len(), MAX_SETUPS + 1);
        let stopped = recent
            .iter()
            .filter(|row| row["status"] == "stopped")
            .count();
        assert_eq!(stopped, MAX_SETUPS);
        assert!(connections["active"].as_array().unwrap().is_empty());
    }

    #[test]
    fn a_panicking_setup_is_reported_as_a_failure() {
        let stats = Arc::new(FlowStats::new());
        let mut setups: ChainSetups<u16, u8> = ChainSetups::new();
        setups
            .start(1, address(443), b"q", stats.begin("udp"), || {
                panic!("setup bug")
            })
            .map_err(|(_, refused)| refused)
            .unwrap();
        let ready = wait_ready(&mut setups, Instant::now());
        assert_eq!(
            ready.result,
            Err("UDP chain setup worker panicked".to_string())
        );
        ready.stats.failed();
    }
}
