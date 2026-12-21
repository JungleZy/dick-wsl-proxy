//! Combine only queries already waiting for a fresh conntrack observation. No cache,
//! collection delay, retries or shared results between observations.
use crate::{
    plan::Plan,
    query_bridge::{BatchOrigins, HelperWatch, Lookup, LookupBatch, MAX_LOOKUPS, QueryBridge},
};
use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

type Origin = Result<SocketAddr, String>;

/// Each synchronous caller has at most one outstanding job. The two IP
/// families each have one UDP loop, in addition to the IPv4 DNS workers.
const UDP_QUEUE: usize = super::MAX_DNS_UDP + 2;

pub(super) struct Observation {
    pub origin: Origin,
    pub started: Instant,
    pub elapsed: Duration,
    // Count each physical query once, separately from per-lookup timings.
    pub batch: usize,
    pub guest_us: Option<(u64, u64)>,
}
enum Job {
    Datagram(Lookup, SyncSender<Observation>),
    One(Lookup, SyncSender<Observation>),
    Group(Vec<Lookup>, SyncSender<Vec<Observation>>),
}

#[derive(Default)]
struct QueueStats {
    #[cfg(test)]
    aggregate_only: bool,
    depth: AtomicUsize,
    rejected: AtomicUsize,
    expired: AtomicUsize,
}

/// Includes a group deferred behind singles. Release on dequeue, expiry,
/// failed admission or dispatcher shutdown, before waiting for the helper.
struct QueueSlot(Arc<QueueStats>);

impl Drop for QueueSlot {
    fn drop(&mut self) {
        self.0.depth.fetch_sub(1, Ordering::Relaxed);
    }
}

// A slow helper can outlive callers' timeouts. Discard their queued work
// before a new guest exchange, including a group deferred behind singles.
struct Queued {
    slot: Option<QueueSlot>,
    job: Job,
    expires: Instant,
}

impl Queued {
    fn expired(&self) -> bool {
        let expired = self.expires <= Instant::now();
        if expired && let Some(slot) = &self.slot {
            slot.0.expired.fetch_add(1, Ordering::Relaxed);
        }
        expired
    }
}

impl From<Job> for Queued {
    fn from(job: Job) -> Self {
        Self {
            job,
            slot: None,
            expires: Instant::now() + super::METADATA_WAIT_TIMEOUT,
        }
    }
}

/// Independent, authenticated transports per protocol. A blocked read, a
/// restart or a full queue on one must never stall admission on the other.
pub(super) struct MetadataLanes {
    tcp: MetadataLane,
    udp: MetadataLane,
}

impl MetadataLanes {
    pub(super) fn vm(
        lookup: super::VmLookup,
        stopping: &Arc<AtomicBool>,
        max_tcp: usize,
    ) -> Result<Self, String> {
        Self::start_with(max_tcp, |name, capacity| {
            let (send, recv) = mpsc::sync_channel(capacity);
            let query = Arc::clone(&lookup);
            let stopping = Arc::clone(stopping);
            let worker = thread::Builder::new()
                .name(name.replace("wsl-", "vm-"))
                .spawn(move || {
                    dispatch(
                        recv,
                        &stopping,
                        KEEPALIVE_IDLE,
                        move |batch| query(batch),
                        || {},
                    );
                    Ok(())
                })
                .map_err(|_| "vm_metadata_thread_unavailable")?;
            Ok(MetadataLane {
                stats: Arc::default(),
                helper: HelperWatch::default(),
                jobs: Some(send),
                worker: Some(worker),
            })
        })
    }

    pub(super) fn start(
        plan: &Plan,
        stopping: &Arc<AtomicBool>,
        max_tcp: usize,
    ) -> Result<Self, String> {
        Self::start_with(max_tcp, |name, capacity| {
            MetadataLane::start(plan, Arc::clone(stopping), name, capacity)
        })
    }

    fn start_with(
        max_tcp: usize,
        start: impl Fn(&'static str, usize) -> Result<MetadataLane, String> + Sync,
    ) -> Result<Self, String> {
        // Run both handshakes inside the same startup window. Never publish
        // a half-ready pair. Dropping a successful sibling closes its child.
        thread::scope(|scope| {
            let tcp = thread::Builder::new()
                .name("wsl-metadata-start".into())
                .spawn_scoped(scope, || start("wsl-metadata-tcp", 2 * max_tcp))
                .map_err(|e| format!("query_transport_dispatch: {e}"))?;
            let udp = start("wsl-metadata-udp", UDP_QUEUE);
            let tcp = tcp
                .join()
                .map_err(|_| "query_transport_dispatch_panicked")??;
            Ok(Self { tcp, udp: udp? })
        })
    }

    #[cfg(test)]
    pub(super) fn fixture(
        tcp: impl FnMut(LookupBatch) -> Result<BatchOrigins, String> + Send + 'static,
        udp: impl FnMut(LookupBatch) -> Result<BatchOrigins, String> + Send + 'static,
    ) -> Self {
        Self {
            tcp: MetadataLane::fixture(tcp),
            udp: MetadataLane::fixture(udp),
        }
    }

    #[cfg(test)]
    pub(super) fn udp_fixture(
        udp: impl FnMut(LookupBatch) -> Result<BatchOrigins, String> + Send + 'static,
    ) -> Self {
        Self::fixture(|_| panic!("unexpected TCP query"), udp)
    }

    /// Disable only the new queue counters for the paired release benchmark.
    #[cfg(test)]
    pub(super) fn aggregate_only(&mut self) {
        for lane in [&mut self.tcp, &mut self.udp] {
            Arc::get_mut(&mut lane.stats)
                .expect("before first submission")
                .aggregate_only = true;
        }
    }

    pub(super) fn snapshot(&self) -> serde_json::Value {
        serde_json::json!({"tcp":self.tcp.snapshot(), "udp":self.udp.snapshot()})
    }

    pub(super) fn helper_exited(&self) -> bool {
        self.tcp.helper.exited() || self.udp.helper.exited()
    }

    pub(super) fn submit(&self, key: Lookup) -> Result<Receiver<Observation>, String> {
        match key.protocol {
            "tcp" => self.tcp.submit(key),
            "udp" => self.udp.submit(key),
            _ => Err("query_lookup_invalid_batch".into()),
        }
    }

    pub(super) fn submit_datagram(
        &self,
        key: Lookup,
        send: SyncSender<Observation>,
    ) -> Result<(), String> {
        self.udp.enqueue(Job::Datagram(key, send))
    }

    pub(super) fn submit_group(
        &self,
        keys: &[Lookup],
    ) -> Result<Receiver<Vec<Observation>>, String> {
        self.udp.submit_group(keys)
    }

    pub(super) fn close(mut self) -> Result<(), String> {
        // Wake both dispatchers before joining either one, even if one
        // transport is still finishing a query or reports an error on close.
        self.tcp.jobs.take();
        self.udp.jobs.take();
        match (self.tcp.close(), self.udp.close()) {
            (Err(tcp), Err(udp)) => Err(format!("{tcp}; {udp}")),
            (tcp, udp) => tcp.and(udp),
        }
    }
}

struct MetadataLane {
    stats: Arc<QueueStats>,
    helper: HelperWatch,
    jobs: Option<SyncSender<Queued>>,
    worker: Option<JoinHandle<Result<(), String>>>,
}

impl MetadataLane {
    fn start(
        plan: &Plan,
        stopping: Arc<AtomicBool>,
        name: &'static str,
        queue: usize,
    ) -> Result<Self, String> {
        let helper = HelperWatch::default();
        let mut bridge = QueryBridge::open(plan, helper.clone())?;
        let (jobs, receiver) = mpsc::sync_channel(queue);
        let worker = thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let shared = std::cell::RefCell::new(&mut bridge);
                dispatch(
                    receiver,
                    &stopping,
                    KEEPALIVE_IDLE,
                    |keys| shared.borrow_mut().query_batch(keys),
                    || {
                        // A failed keepalive closes the helper; the next
                        // lookup starts a fresh one, as after an idle exit.
                        let _ = shared.borrow_mut().keepalive();
                    },
                );
                bridge.close()
            })
            .map_err(|e| format!("query_transport_dispatch: {e}"))?;
        Ok(Self {
            stats: Arc::default(),
            helper,
            jobs: Some(jobs),
            worker: Some(worker),
        })
    }
    #[cfg(test)]
    fn fixture(
        query: impl FnMut(LookupBatch) -> Result<BatchOrigins, String> + Send + 'static,
    ) -> Self {
        let (send, recv) = mpsc::sync_channel(8);
        let worker = thread::spawn(move || {
            dispatch(recv, &AtomicBool::new(false), KEEPALIVE_IDLE, query, || {});
            Ok(())
        });
        Self {
            stats: Arc::default(),
            helper: HelperWatch::default(),
            jobs: Some(send),
            worker: Some(worker),
        }
    }

    fn submit(&self, key: Lookup) -> Result<Receiver<Observation>, String> {
        let (send, reply) = mpsc::sync_channel(1);
        self.enqueue(Job::One(key, send))?;
        Ok(reply)
    }

    fn submit_group(&self, keys: &[Lookup]) -> Result<Receiver<Vec<Observation>>, String> {
        if !(1..=MAX_LOOKUPS).contains(&keys.len()) {
            return Err("query_transport_invalid_group_size".into());
        }
        let (send, reply) = mpsc::sync_channel(1);
        self.enqueue(Job::Group(keys.to_vec(), send))?;
        Ok(reply)
    }

    fn snapshot(&self) -> serde_json::Value {
        serde_json::json!({
            "queue_depth": self.stats.depth.load(Ordering::Relaxed),
            "queue_rejections": self.stats.rejected.load(Ordering::Relaxed),
            "expired": self.stats.expired.load(Ordering::Relaxed),
            "helper_restarts": self.helper.restarts(),
        })
    }

    fn queue_slot(&self) -> Option<QueueSlot> {
        #[cfg(test)]
        if self.stats.aggregate_only {
            return None;
        }
        self.stats.depth.fetch_add(1, Ordering::Relaxed);
        Some(QueueSlot(self.stats.clone()))
    }

    fn enqueue(&self, job: Job) -> Result<(), String> {
        let jobs = self.jobs.as_ref().ok_or("query_transport_closed")?;
        let mut queued = Queued::from(job);
        queued.slot = self.queue_slot();
        jobs.try_send(queued).map_err(|e| match e {
            mpsc::TrySendError::Full(_) => {
                self.stats.rejected.fetch_add(1, Ordering::Relaxed);
                "query_transport_queue_full".into()
            }
            mpsc::TrySendError::Disconnected(_) => "query_transport_closed".into(),
        })
    }
    fn close(&mut self) -> Result<(), String> {
        self.jobs.take();
        match self.worker.take() {
            Some(worker) => worker
                .join()
                .map_err(|_| "query_transport_dispatch_panicked")?,
            None => Ok(()),
        }
    }
}
impl Drop for MetadataLane {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

/// With no lookup for this long, the lane sends the helper an empty
/// keepalive request. It is well inside the host's 40-second reuse window and
/// the helper's own 45- and 60-second idle deadlines.
const KEEPALIVE_IDLE: Duration = Duration::from_secs(20);

fn dispatch(
    receiver: Receiver<Queued>,
    stopping: &AtomicBool,
    idle: Duration,
    mut query: impl FnMut(LookupBatch) -> Result<BatchOrigins, String>,
    mut keepalive: impl FnMut(),
) {
    let mut next = None;
    let mut senders = Vec::with_capacity(MAX_LOOKUPS);
    loop {
        let job = match next.take() {
            Some(job) => job,
            None => match receiver.recv_timeout(idle) {
                Ok(job) => job,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !stopping.load(Ordering::Acquire) {
                        keepalive();
                    }
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            },
        };
        if job.expired() {
            continue;
        }
        drop(job.slot);
        match job.job {
            Job::Datagram(key, send) => {
                // This is the UDP loop's complete one-packet batch. No
                // collection pass, just like a multi-packet group below.
                let reply = observe(LookupBatch::One([key]), stopping, &mut query)
                    .next()
                    .expect("one observation for a datagram");
                let _ = send.send(reply);
            }
            Job::Group(keys, send) => {
                // The whole group was received before enqueue. No timer or split/replay.
                let _ =
                    send.send(observe(LookupBatch::Group(keys), stopping, &mut query).collect());
            }
            Job::One(first, send) => {
                let mut keys = LookupBatch::One([first]);
                senders.push(send);
                while keys.len() < MAX_LOOKUPS {
                    match receiver.try_recv() {
                        Ok(item) if item.expired() => continue,
                        Ok(Queued {
                            job: Job::One(key, send),
                            ..
                        }) => {
                            keys.push(key);
                            senders.push(send);
                        }
                        Ok(group) => {
                            next = Some(group);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                for (send, obs) in senders.drain(..).zip(observe(keys, stopping, &mut query)) {
                    let _ = send.send(obs);
                }
            }
        }
    }
}

fn observe(
    keys: LookupBatch,
    stopping: &AtomicBool,
    query: &mut impl FnMut(LookupBatch) -> Result<BatchOrigins, String>,
) -> impl Iterator<Item = Observation> {
    let count = keys.len();
    let started = Instant::now();
    let results = if stopping.load(Ordering::Acquire) {
        Err("ingress is stopping".into())
    } else {
        query(keys).and_then(|v| {
            if v.origins.len() == count {
                Ok(v)
            } else {
                Err("query_transport_result_count_mismatch".into())
            }
        })
    };
    let elapsed = started.elapsed();
    (0..count).map(move |i| {
        let origin = match &results {
            Ok(batch) => match batch.origins[i] {
                Some(origin) => Ok(origin),
                None => Err("query_lookup_mapping_missing_ambiguous_or_unowned".to_owned()),
            },
            Err(e) => Err(e.clone()),
        };
        Observation {
            origin,
            started,
            elapsed,
            batch: if i == 0 { count } else { 0 },
            guest_us: results
                .as_ref()
                .ok()
                .filter(|_| i == 0)
                .map(|b| (b.kernel_read_us, b.decode_lookup_us)),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dispatch_now(
        receiver: Receiver<Queued>,
        query: impl FnMut(LookupBatch) -> Result<BatchOrigins, String>,
    ) {
        dispatch(
            receiver,
            &AtomicBool::new(false),
            KEEPALIVE_IDLE,
            query,
            || {},
        );
    }

    #[test]
    fn an_idle_lane_keeps_its_helper_alive_without_a_lookup() {
        let (send, recv) = mpsc::sync_channel(4);
        let keepalives = std::cell::Cell::new(0);
        let worker = thread::spawn(move || {
            thread::sleep(Duration::from_millis(120));
            drop(send);
        });
        dispatch(
            recv,
            &AtomicBool::new(false),
            Duration::from_millis(20),
            |_| panic!("no lookup was submitted"),
            || keepalives.set(keepalives.get() + 1),
        );
        worker.join().unwrap();
        // Several idle periods passed before the lane closed.
        assert!(keepalives.get() >= 2, "{}", keepalives.get());
    }

    #[test]
    fn a_stopping_lane_sends_no_keepalive() {
        let (send, recv) = mpsc::sync_channel::<Queued>(1);
        let worker = thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            drop(send);
        });
        dispatch(
            recv,
            &AtomicBool::new(true),
            Duration::from_millis(10),
            |_| panic!("no lookup was submitted"),
            || panic!("keepalive while stopping"),
        );
        worker.join().unwrap();
    }
    use std::net::SocketAddrV4;
    #[test]
    fn queued_queries_share_a_fresh_observation_but_not_each_others_result() {
        let (send, recv) = mpsc::sync_channel(32);
        let mut replies = Vec::new();
        for i in 0..MAX_LOOKUPS + 1 {
            let (tx, rx) = mpsc::sync_channel(1);
            send.send(
                Job::One(
                    Lookup {
                        protocol: "tcp",
                        peer: SocketAddr::V4(SocketAddrV4::new(
                            [127, 0, 0, 1].into(),
                            9000 + i as u16,
                        )),
                    },
                    tx,
                )
                .into(),
            )
            .unwrap();
            replies.push(rx);
        }
        drop(send);
        let mut batches = 0;
        dispatch_now(recv, |keys| {
            batches += 1;
            Ok(BatchOrigins {
                origins: keys
                    .iter()
                    .map(|k| (k.peer.port() % 2 == 0).then_some(k.peer))
                    .collect(),
                kernel_read_us: 1,
                decode_lookup_us: 2,
            })
        });
        assert_eq!(batches, 2);
        for (i, r) in replies.into_iter().enumerate() {
            let observation = r.recv().unwrap();
            if i % 2 == 0 {
                assert_eq!(observation.origin.unwrap().port(), 9000 + i as u16)
            } else {
                assert!(observation.origin.is_err())
            }
        }
    }
    #[test]
    fn a_group_is_not_split_or_paired_with_the_next_request() {
        let (send, recv) = mpsc::sync_channel(3);
        let (first, r1) = mpsc::sync_channel(1);
        let (group, rg) = mpsc::sync_channel(1);
        let (last, r2) = mpsc::sync_channel(1);
        let key = |p| Lookup {
            protocol: "udp",
            peer: SocketAddr::V4(SocketAddrV4::new([127, 0, 0, 1].into(), p)),
        };
        send.send(Job::One(key(1), first).into()).unwrap();
        send.send(Job::Group(vec![key(2), key(3)], group).into())
            .unwrap();
        send.send(Job::One(key(4), last).into()).unwrap();
        drop(send);
        dispatch_now(recv, |keys| {
            Ok(BatchOrigins {
                origins: keys
                    .iter()
                    .map(|k| (k.peer.port() != 3).then_some(k.peer))
                    .collect(),
                kernel_read_us: 1,
                decode_lookup_us: 2,
            })
        });
        assert_eq!(r1.recv().unwrap().origin.unwrap().port(), 1);
        let mut group = rg.recv().unwrap().into_iter();
        let obs = group.next().unwrap();
        assert_eq!(obs.origin.unwrap().port(), 2);
        assert_eq!(obs.batch, 2);
        let miss = group.next().unwrap();
        assert!(miss.origin.is_err());
        assert_eq!(miss.guest_us, None);
        assert_eq!(r2.recv().unwrap().origin.unwrap().port(), 4);
    }

    #[test]
    fn stop_drains_a_full_lane_without_starting_another_helper_query() {
        let stopping = Arc::new(AtomicBool::new(false));
        let (jobs, receiver) = mpsc::sync_channel(8);
        let (entered, started) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let flag = stopping.clone();
        let worker = thread::spawn(move || {
            dispatch(
                receiver,
                &flag,
                KEEPALIVE_IDLE,
                |_| {
                    entered.send(()).unwrap();
                    resume.recv_timeout(Duration::from_secs(5)).unwrap();
                    Err("in-flight failure".into())
                },
                || {},
            );
            Ok(())
        });
        let mut lane = MetadataLane {
            stats: Arc::default(),
            helper: HelperWatch::default(),
            jobs: Some(jobs),
            worker: Some(worker),
        };
        let key = Lookup {
            protocol: "udp",
            peer: "127.0.0.1:32100".parse().unwrap(),
        };
        let first = lane.submit(key).unwrap();
        started.recv_timeout(Duration::from_secs(3)).unwrap();
        let queued: Vec<_> = (0..7).map(|_| lane.submit(key).unwrap()).collect();
        let group = lane.submit_group(&[key; MAX_LOOKUPS]).unwrap();
        assert_eq!(lane.snapshot()["queue_depth"], 8);
        assert!(lane.submit(key).is_err());
        stopping.store(true, Ordering::Release);
        release.send(()).unwrap();
        drop(release);
        lane.close().unwrap();
        assert_eq!(
            first.recv().unwrap().origin.unwrap_err(),
            "in-flight failure"
        );
        for reply in queued {
            assert_eq!(
                reply.recv().unwrap().origin.unwrap_err(),
                "ingress is stopping"
            );
        }
        let replies = group.recv().unwrap();
        assert_eq!(replies.len(), MAX_LOOKUPS);
        assert!(
            replies
                .into_iter()
                .all(|obs| obs.origin.unwrap_err() == "ingress is stopping")
        );
        assert_eq!(lane.snapshot()["queue_depth"], 0);
        assert_eq!(Arc::strong_count(&lane.stats), 1);
        assert!(started.try_recv().is_err());
    }

    #[test]
    fn full_tcp_queue_does_not_consume_udp_or_dns_capacity() {
        let max_tcp = crate::policy::Limits::default().max_tcp;
        let (tx, rx) = mpsc::channel();
        let lanes = MetadataLanes::start_with(max_tcp, |_, capacity| {
            // Leave both queues undrained, as if the helpers had stalled.
            let (jobs, receiver) = mpsc::sync_channel(capacity);
            tx.send(receiver).unwrap();
            Ok(MetadataLane {
                stats: Arc::default(),
                helper: HelperWatch::default(),
                jobs: Some(jobs),
                worker: None,
            })
        })
        .unwrap();
        let key = |protocol, port| Lookup {
            protocol,
            peer: SocketAddr::V4(SocketAddrV4::new([127, 0, 0, 1].into(), port)),
        };
        let tcp = key("tcp", 10000);
        let udp = key("udp", 10001);
        for _ in 0..2 * max_tcp {
            lanes.submit(tcp).unwrap();
        }
        assert_eq!(
            lanes.submit(tcp).err().as_deref(),
            Some("query_transport_queue_full")
        );
        for _ in 0..super::super::MAX_DNS_UDP {
            lanes.submit(udp).unwrap();
        }
        for _ in 0..2 {
            lanes.submit_group(&[udp; MAX_LOOKUPS]).unwrap();
        }
        assert_eq!(
            lanes.submit(udp).err().as_deref(),
            Some("query_transport_queue_full")
        );
        let snapshot = lanes.snapshot();
        assert_eq!(snapshot["tcp"]["queue_depth"], 2 * max_tcp);
        assert_eq!(snapshot["udp"]["queue_depth"], UDP_QUEUE);
        for protocol in ["tcp", "udp"] {
            assert_eq!(snapshot[protocol]["queue_rejections"], 1);
        }
        assert_eq!(rx.try_iter().count(), 2);
        assert_eq!(lanes.snapshot()["tcp"]["queue_depth"], 0);
        assert_eq!(lanes.snapshot()["udp"]["queue_depth"], 0);
    }

    #[test]
    fn a_failed_handshake_closes_the_other_worker_before_returning() {
        for failed in ["wsl-metadata-tcp", "wsl-metadata-udp"] {
            let (tx, rx) = mpsc::channel();
            let lanes = MetadataLanes::start_with(1, |name, _| {
                if name == failed {
                    return Err("handshake failed".into());
                }
                let (jobs, recv) = mpsc::sync_channel(1);
                let done = tx.clone();
                let worker = thread::spawn(move || {
                    assert!(recv.recv().is_err());
                    done.send(()).unwrap();
                    Ok(())
                });
                Ok(MetadataLane {
                    stats: Arc::default(),
                    helper: HelperWatch::default(),
                    jobs: Some(jobs),
                    worker: Some(worker),
                })
            });
            assert_eq!(lanes.err().as_deref(), Some("handshake failed"));
            rx.try_recv().unwrap();
        }
    }

    #[test]
    fn close_joins_both_workers_and_reports_both_errors() {
        let lanes = MetadataLanes::start_with(1, |name, _| {
            let (jobs, recv) = mpsc::sync_channel(1);
            let worker = thread::spawn(move || {
                assert!(recv.recv().is_err());
                Err(name.into())
            });
            Ok(MetadataLane {
                stats: Arc::default(),
                helper: HelperWatch::default(),
                jobs: Some(jobs),
                worker: Some(worker),
            })
        })
        .unwrap();
        let error = lanes.close().unwrap_err();
        assert!(error.contains("wsl-metadata-tcp") && error.contains("wsl-metadata-udp"));
    }

    #[test]
    fn timed_out_lookups_do_not_delay_fresh_traffic() {
        let (tx, rx) = mpsc::sync_channel(4);
        let key = Lookup {
            protocol: "udp",
            peer: "127.0.0.1:1234".parse().unwrap(),
        };
        let (one, expired) = mpsc::sync_channel(1);
        let (group, old_group) = mpsc::sync_channel(1);
        let (live, reply) = mpsc::sync_channel(1);
        let stats = Arc::new(QueueStats::default());
        stats.depth.store(2, Ordering::Relaxed);
        tx.send(Queued {
            job: Job::One(key, one),
            slot: Some(QueueSlot(stats.clone())),
            expires: Instant::now(),
        })
        .unwrap();
        tx.send(Job::One(key, live).into()).unwrap();
        tx.send(Queued {
            job: Job::Group(vec![key; MAX_LOOKUPS], group),
            slot: Some(QueueSlot(stats.clone())),
            expires: Instant::now(),
        })
        .unwrap();
        drop(tx);
        let mut calls = 0;
        dispatch_now(rx, |keys| {
            calls += 1;
            assert_eq!(keys.len(), 1);
            Ok(BatchOrigins {
                origins: vec![Some(key.peer)],
                kernel_read_us: 0,
                decode_lookup_us: 0,
            })
        });
        assert_eq!(calls, 1);
        assert!(expired.recv().is_err());
        assert!(old_group.recv().is_err());
        assert_eq!(stats.expired.load(Ordering::Relaxed), 2);
        assert_eq!(stats.depth.load(Ordering::Relaxed), 0);
        assert_eq!(reply.recv().unwrap().origin.unwrap(), key.peer);
    }
}
