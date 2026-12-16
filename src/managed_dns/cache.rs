//! Validated upstream answers, reused until their TTL runs out, and for a while
//! after that as stale answers while a refresh runs (RFC 8767). A hit stands in
//! for the upstream exchange only: the caller still matches, validates and
//! rewrites it like a fresh response, so whitelist aliases are granted the same
//! way. Nothing is cached across controller sessions.
use super::wire::{Lifetime, lifetime, word};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Whether a validated response may be cached.
enum Usable {
    Keep(Lifetime),
    /// A normal answer the upstream says not to reuse.
    DoNotKeep,
    /// Not a normal answer: a server error, a truncated or unreadable one.
    Failure,
}

fn usable(response: &[u8]) -> Usable {
    let Ok(flags) = word(response, 2) else {
        return Usable::Failure;
    };
    if flags & 0x0200 != 0 || !matches!(flags & 15, 0 | 3) {
        return Usable::Failure;
    }
    match lifetime(response) {
        Ok(Some(lifetime)) => Usable::Keep(lifetime),
        Ok(None) => Usable::DoNotKeep,
        Err(_) => Usable::Failure,
    }
}

/// Upper bound on how long any answer is reused, whatever its TTL.
const MAX_CACHE_SECONDS: u32 = 3600;
pub(super) const MAX_ENTRIES: usize = 4096;
/// Per resolver, bound variable-sized allocations independently of the
/// entry limit. The map and expiry index share each question.
pub(super) const MAX_BYTES: usize = 8 * 1024 * 1024;
/// How long after expiry an answer may still be served stale.
const STALE_WINDOW: u32 = 3600;
/// The TTL a stale answer carries, as RFC 8767 recommends.
const STALE_TTL: u32 = 30;

/// A cached answer for a query, and whether it had already expired.
pub(super) struct Hit {
    pub(super) wire: Vec<u8>,
    pub(super) stale: bool,
}

/// Question plus the query bits that change what an upstream returns:
/// recursion desired, checking disabled and DNSSEC OK.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct Key {
    name: Box<str>,
    kind: u16,
    class: u16,
    flags: u16,
    dnssec: bool,
}

impl Key {
    pub(super) fn new(name: &str, kind: u16, class: u16, flags: u16, dnssec: bool) -> Self {
        Self {
            name: name.into(),
            kind,
            class,
            flags: flags & 0x0110,
            dnssec,
        }
    }
}

struct Entry {
    wire: Box<[u8]>,
    ttl_offsets: Box<[usize]>,
    stored: Instant,
    expires: Instant,
}

impl Entry {
    fn bytes(&self, key: &Key) -> usize {
        key.name.len() + self.wire.len() + std::mem::size_of_val(&*self.ttl_offsets)
    }

    fn unusable(expires: Instant, now: Instant) -> bool {
        now.saturating_duration_since(expires) >= Duration::from_secs(u64::from(STALE_WINDOW))
    }
}

#[derive(Default)]
struct Entries {
    answers: HashMap<Arc<Key>, Entry>,
    // Earliest expiry first, including stale answers. Keep exactly one
    // record per key so repeated refreshes cannot grow the index.
    by_expiry: BTreeSet<(Instant, Arc<Key>)>,
    bytes: usize,
    evictions: u64,
}

impl Entries {
    fn remove(&mut self, key: &Key) {
        if let Some((key, entry)) = self.answers.remove_entry(key) {
            self.bytes -= entry.bytes(&key);
            self.by_expiry.remove(&(entry.expires, key));
        }
    }

    fn insert(&mut self, key: Key, entry: Entry) {
        self.remove(&key);
        let bytes = entry.bytes(&key);
        if bytes > MAX_BYTES {
            return;
        }
        while let Some((expires, oldest)) = self.by_expiry.first() {
            if !Entry::unusable(*expires, entry.stored) {
                if self.answers.len() < MAX_ENTRIES && self.bytes + bytes <= MAX_BYTES {
                    break;
                }
                self.evictions += 1;
            }
            // Expired beyond the stale window, or displaced by either limit.
            let oldest = Arc::clone(oldest);
            self.remove(&oldest);
        }
        let key = Arc::new(key);
        self.bytes += bytes;
        self.by_expiry.insert((entry.expires, Arc::clone(&key)));
        self.answers.insert(key, entry);
    }
}

pub(super) struct Usage {
    pub(super) entries: usize,
    pub(super) bytes: usize,
    pub(super) evictions: u64,
}

#[derive(Default)]
pub(super) struct Cache {
    entries: Mutex<Entries>,
}

impl Cache {
    pub(super) fn usage(&self) -> Usage {
        let entries = super::lock(&self.entries);
        Usage {
            entries: entries.answers.len(),
            bytes: entries.bytes,
            evictions: entries.evictions,
        }
    }

    /// `lookup` without stale answers.
    #[cfg(test)]
    pub(super) fn get(&self, key: &Key, query: &[u8], now: Instant) -> Option<Vec<u8>> {
        self.lookup(key, query, now)
            .filter(|hit| !hit.stale)
            .map(|hit| hit.wire)
    }

    /// A copy of the cached response for `query`: its ID and question bytes
    /// (including letter case) taken from the query, every TTL reduced by the
    /// whole seconds it has been cached. An answer that expired less than
    /// `STALE_WINDOW` ago comes back marked stale, every TTL then set to
    /// `STALE_TTL`; the caller refreshes it.
    pub(super) fn lookup(&self, key: &Key, query: &[u8], now: Instant) -> Option<Hit> {
        let entries = super::lock(&self.entries);
        let entry = entries.answers.get(key)?;
        if Entry::unusable(entry.expires, now) {
            return None;
        }
        let elapsed = u32::try_from(now.saturating_duration_since(entry.stored).as_secs()).ok()?;
        let stale = now >= entry.expires;
        let mut wire = with_query_identity(&entry.wire, query)?;
        for &at in &entry.ttl_offsets {
            let ttl =
                (u32::from(word(&wire, at).ok()?) << 16) | u32::from(word(&wire, at + 2).ok()?);
            let left = if stale {
                STALE_TTL
            } else {
                ttl.saturating_sub(elapsed)
            };
            wire[at..at + 4].copy_from_slice(&left.to_be_bytes());
        }
        Some(Hit { wire, stale })
    }

    /// Keeps a response that already passed validation for its query. Answers
    /// without a usable lifetime (zero TTL, truncated, server errors, empty
    /// answers without an SOA) are not kept.
    pub(super) fn put(&self, key: Key, response: &[u8], now: Instant) {
        if let Usable::Keep(lifetime) = usable(response) {
            self.insert(key, response, lifetime, now);
        }
    }

    /// Stores what a refresh of an expired answer brought back. Like `put`,
    /// and when the upstream answered normally (NOERROR or NXDOMAIN, not
    /// truncated) but said not to keep the answer (zero TTL, an empty answer
    /// without SOA), the expired copy goes too: it must not be served stale
    /// again. A failure (SERVFAIL, REFUSED, truncated, unreadable) leaves the
    /// expired copy to be served stale until its window ends (decision 04).
    pub(super) fn refresh(&self, key: Key, response: &[u8], now: Instant) {
        match usable(response) {
            Usable::Keep(lifetime) => self.insert(key, response, lifetime, now),
            Usable::DoNotKeep => super::lock(&self.entries).remove(&key),
            Usable::Failure => {}
        }
    }

    fn insert(&self, key: Key, response: &[u8], lifetime: Lifetime, now: Instant) {
        let entry = Entry {
            wire: response.into(),
            ttl_offsets: lifetime.ttl_offsets.into_boxed_slice(),
            stored: now,
            expires: now + Duration::from_secs(u64::from(lifetime.seconds.min(MAX_CACHE_SECONDS))),
        };
        super::lock(&self.entries).insert(key, entry);
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.usage().entries
    }
}

/// `response` re-addressed to `query`: its ID and question bytes, letter
/// case included. `None` unless both carry the same-length question.
pub(super) fn with_query_identity(response: &[u8], query: &[u8]) -> Option<Vec<u8>> {
    // Same question, so the same uncompressed length right after the header.
    let question_end = 12 + question_length(query)?;
    if response.len() < question_end || query.len() < question_end {
        return None;
    }
    let mut wire = response.to_vec();
    wire[..2].copy_from_slice(&query[..2]);
    wire[12..question_end].copy_from_slice(&query[12..question_end]);
    Some(wire)
}

/// Bytes of the question name plus type and class in an uncompressed query.
pub(super) fn question_length(wire: &[u8]) -> Option<usize> {
    let mut at = 12;
    loop {
        let length = usize::from(*wire.get(at)?);
        if length & 0xc0 != 0 {
            return None;
        }
        at += 1 + length;
        if length == 0 {
            break;
        }
    }
    (at + 4 <= wire.len()).then_some(at + 4 - 12)
}
