//! Durable transition intent, independent of the immutable active-session journal.
//! Callers hold the current-user controller lock and mutate guests only after a write succeeds.
//!
//! One record per environment (decision 40): `m3-operation-<scope>.json`, where
//! the scope is the distribution's registry GUID in lower case without braces.
//! Each environment has its own generation.
use crate::{host, plan::Plan};
use serde::{Deserialize, Deserializer, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_BYTES: usize = 64 * 1024;
/// The single record of releases before decision 40; `migrate_legacy` moves
/// it to the environment it belongs to.
const LEGACY_FILE_NAME: &str = "m3-operation.json";
const FILE_PREFIX: &str = "m3-operation-";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub generation: u64,
    #[serde(deserialize_with = "required_option")]
    pub pending: Option<Intent>,
    /// Only a successfully committed start can provide this evidence. Keep
    /// host metadata out of the immutable Plan used to identify guest rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_boot: Option<ActiveBoot>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActiveBoot {
    pub windows_boot_id: NonZeroU32,
    pub cookie: NonZeroU32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Intent {
    pub kind: Kind,
    pub stage: Stage,
    #[serde(deserialize_with = "required_option")]
    pub old: Option<Plan>,
    #[serde(deserialize_with = "required_option")]
    pub new: Option<Plan>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Start,
    Stop,
    Switch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    ReleasingOld,
    OldRestored,
    /// Only the --system deny rules may exist. Neither a target guest
    /// invocation to install a service nor a private table is authorized.
    EarlyOnly,
    StartingNew,
}

// Unlike serde's default Option handling, missing durable fields are not an idle state.
fn required_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

fn validate(record: &Record) -> Result<(), String> {
    if record.active_boot.is_some() && (record.generation == 0 || record.pending.is_some()) {
        return Err("transition_invalid_active_boot".into());
    }
    let Some(intent) = &record.pending else {
        return Ok(());
    };
    if record.generation == 0 {
        return Err("transition_pending_without_generation".into());
    }
    let valid = match intent.kind {
        Kind::Start => {
            intent.old.is_none()
                && intent.new.as_ref().is_some_and(|p| match intent.stage {
                    Stage::EarlyOnly => p.system_dns.is_some() && p.ipv6.is_none(),
                    Stage::StartingNew => true,
                    _ => false,
                })
        }
        Kind::Stop => {
            intent.old.is_some()
                && intent.new.is_none()
                && matches!(intent.stage, Stage::ReleasingOld | Stage::OldRestored)
        }
        Kind::Switch => {
            intent.stage != Stage::EarlyOnly
                && matches!((&intent.old,&intent.new),(Some(old),Some(new))
                    if !old.target.id.eq_ignore_ascii_case(&new.target.id) && old.cookie!=new.cookie)
        }
    };
    if !valid {
        return Err("transition_invalid_intent".into());
    }
    for plan in intent.old.iter().chain(intent.new.iter()) {
        plan.validate()
            .map_err(|error| format!("transition_invalid_plan:{error}"))?;
    }
    Ok(())
}

/// The scope of a distribution's records: its registry GUID, lower case,
/// without braces. Anything else is refused, so a scope is always a safe
/// file-name part.
pub fn scope(distro_id: &str) -> Result<String, String> {
    let id = distro_id
        .trim()
        .trim_start_matches('{')
        .trim_end_matches('}')
        .to_ascii_lowercase();
    let valid = id.len() == 36
        && id.char_indices().all(|(index, c)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                c == '-'
            } else {
                c.is_ascii_hexdigit()
            }
        });
    if valid {
        Ok(id)
    } else {
        Err("invalid_record_scope".into())
    }
}

fn journal(scope: &str) -> Result<PathBuf, String> {
    Ok(host::state_dir()?.join(format!("{FILE_PREFIX}{scope}.json")))
}

/// Every scope that has an operation record or an owner journal on disk.
pub fn scopes() -> Result<Vec<String>, String> {
    let directory = host::state_dir()?;
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("transition_scopes:{error}")),
    };
    let mut found = Vec::new();
    for entry in entries {
        let name = entry
            .map_err(|error| format!("transition_scopes:{error}"))?
            .file_name();
        let Some(name) = name.to_str() else { continue };
        let middle = name
            .strip_prefix(FILE_PREFIX)
            .or_else(|| name.strip_prefix(crate::controller::journal::FILE_PREFIX))
            .and_then(|rest| rest.strip_suffix(".json"));
        if let Some(scope) = middle.and_then(|middle| self::scope(middle).ok())
            && !found.contains(&scope)
        {
            found.push(scope);
        }
    }
    found.sort();
    Ok(found)
}

/// Whether the single record of a release before decision 40 still holds an
/// operation in flight; read without moving it.
pub fn legacy_pending() -> Result<bool, String> {
    Ok(load_at(&host::state_dir()?.join(LEGACY_FILE_NAME))?
        .pending
        .is_some())
}

/// Moves the records of a release before decision 40 to the environment they
/// belong to: the owner journal's target, or the pending intent's. A record
/// with neither belongs to nobody and is dropped. Run once at controller
/// start, under the controller lock; an interrupted move is simply redone.
pub fn migrate_legacy() -> Result<(), String> {
    migrate_legacy_in(&host::state_dir()?)
}

fn migrate_legacy_in(directory: &Path) -> Result<(), String> {
    let legacy = directory.join(LEGACY_FILE_NAME);
    let record = load_at(&legacy)?;
    let owner = crate::controller::journal::load_legacy_in(directory)?;
    let scope = match (&record.pending, &owner) {
        (Some(intent), _) => intent
            .old
            .as_ref()
            .or(intent.new.as_ref())
            .map(|plan| scope(&plan.target.id))
            .transpose()?,
        (None, Some(plan)) => Some(scope(&plan.target.id)?),
        (None, None) => None,
    };
    if let Some(scope) = &scope {
        let path = directory.join(format!("{FILE_PREFIX}{scope}.json"));
        let current = load_at(&path)?;
        if record != Record::default() && current != record {
            if current != Record::default() {
                return Err("transition_legacy_record_conflict".into());
            }
            persist(&path, &current, &record)?;
        }
        if owner.is_some() {
            crate::controller::journal::adopt_legacy_in(directory, scope)?;
        }
    }
    match fs::remove_file(&legacy) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("transition_legacy_remove:{error}")),
    }
}

fn is_reparse(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn directory(path: &Path, create: bool) -> Result<bool, String> {
    let parent = path.parent().ok_or("transition_parent_missing")?;
    if create {
        match fs::create_dir(parent) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(format!("transition_directory_create:{error}")),
        }
    }
    let metadata = match fs::symlink_metadata(parent) {
        Ok(metadata) => metadata,
        Err(error) if !create && error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("transition_directory_metadata:{error}")),
    };
    if !metadata.is_dir() || is_reparse(&metadata) {
        return Err("transition_directory_not_regular".into());
    }
    Ok(true)
}

fn load_at(path: &Path) -> Result<Record, String> {
    if !directory(path, false)? {
        return Ok(Record::default());
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Record::default()),
        Err(error) => return Err(format!("transition_metadata:{error}")),
    };
    if !metadata.is_file() || is_reparse(&metadata) || metadata.len() > MAX_BYTES as u64 {
        return Err("transition_not_regular_or_too_large".into());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options
        .open(path)
        .map_err(|error| format!("transition_open:{error}"))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("transition_handle_metadata:{error}"))?;
    if !metadata.is_file() || is_reparse(&metadata) || metadata.len() > MAX_BYTES as u64 {
        return Err("transition_not_regular_or_too_large".into());
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("transition_read:{error}"))?;
    if bytes.len() > MAX_BYTES {
        return Err("transition_too_large".into());
    }
    let record = serde_json::from_slice(&bytes)
        .map_err(|error| format!("transition_invalid_json:{error}"))?;
    validate(&record)?;
    Ok(record)
}

/// Absence is the generation-zero idle state; malformed state is never ignored.
pub fn load(scope: &str) -> Result<Record, String> {
    load_at(&journal(scope)?)
}

struct BoundedBytes(Vec<u8>);

impl Write for BoundedBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_BYTES - self.0.len() {
            return Err(io::Error::other("transition_too_large"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(windows)]
pub(crate) fn atomic_replace(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    let wide = |path: &Path| -> io::Result<Vec<u16>> {
        let mut value: Vec<u16> = path.as_os_str().encode_wide().collect();
        if value.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path_contains_nul",
            ));
        }
        value.push(0);
        Ok(value)
    };
    let source = wide(source)?;
    let destination = wide(destination)?;
    // This also handles the first publication: no non-durable bootstrap rename exists.
    if unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
pub(crate) fn atomic_replace(source: &Path, destination: &Path) -> io::Result<()> {
    fs::rename(source, destination)?;
    fs::File::open(
        destination
            .parent()
            .ok_or_else(|| io::Error::other("parent_missing"))?,
    )?
    .sync_all()
}

fn persist_with(
    path: &Path,
    expected: &Record,
    next: &Record,
    replace: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> Result<(), String> {
    validate(expected)?;
    validate(next)?;
    directory(path, true)?;
    if load_at(path)? != *expected {
        return Err("transition_stale_record".into());
    }
    let mut bytes = BoundedBytes(Vec::new());
    serde_json::to_writer(&mut bytes, next)
        .map_err(|error| format!("transition_encode:{error}"))?;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let temporary = path.with_file_name(format!(
        "m3-transition-{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut file = options
        .open(&temporary)
        .map_err(|error| format!("transition_create:{error}"))?;
    let result = (|| {
        file.write_all(&bytes.0)
            .and_then(|_| file.flush())
            .and_then(|_| file.sync_all())
            .map_err(|error| format!("transition_write:{error}"))?;
        drop(file);
        // Any failure here is ambiguous: publication may have succeeded before durability failed.
        replace(&temporary, path)
            .map_err(|error| format!("transition_commit_ambiguous_reload_required:{error}"))
    })();
    if let Err(error) = result {
        return match fs::remove_file(&temporary) {
            Ok(()) => Err(error),
            Err(cleanup) if cleanup.kind() == io::ErrorKind::NotFound => Err(error),
            Err(cleanup) => Err(format!("{error};transition_temporary_cleanup:{cleanup}")),
        };
    }
    Ok(())
}

fn persist(path: &Path, expected: &Record, next: &Record) -> Result<(), String> {
    persist_with(path, expected, next, atomic_replace)
}

fn begin_intent_at(path: &Path, expected: &Record, intent: Intent) -> Result<Record, String> {
    if expected.pending.is_some() {
        return Err("transition_pending_intent".into());
    }
    let next = Record {
        generation: expected
            .generation
            .checked_add(1)
            .ok_or("transition_generation_exhausted")?,
        active_boot: None,
        pending: Some(intent),
    };
    persist(path, expected, &next)?;
    Ok(next)
}

fn begin_at(
    path: &Path,
    expected: &Record,
    kind: Kind,
    old: Option<&Plan>,
    new: Option<&Plan>,
) -> Result<Record, String> {
    begin_intent_at(
        path,
        expected,
        Intent {
            kind,
            stage: if kind == Kind::Start {
                Stage::StartingNew
            } else {
                Stage::ReleasingOld
            },
            old: old.cloned(),
            new: new.cloned(),
        },
    )
}

fn begin_early_at(path: &Path, expected: &Record, plan: &Plan) -> Result<Record, String> {
    begin_intent_at(
        path,
        expected,
        Intent {
            kind: Kind::Start,
            stage: Stage::EarlyOnly,
            old: None,
            new: Some(plan.clone()),
        },
    )
}

pub(crate) fn begin_early(scope: &str, expected: &Record, plan: &Plan) -> Result<Record, String> {
    begin_early_at(&journal(scope)?, expected, plan)
}

/// Persist the next generation before any release, install, or activation of ownership.
pub fn begin(
    scope: &str,
    expected: &Record,
    kind: Kind,
    old: Option<&Plan>,
    new: Option<&Plan>,
) -> Result<Record, String> {
    begin_at(&journal(scope)?, expected, kind, old, new)
}

/// Replace only the guest evidence collected before the timezone restart.
/// Both snapshots name the same managed takeover. The operation stays pending
/// in the same generation, including after a crash during publication.
fn replace_start_at(
    path: &Path,
    record_scope: &str,
    expected: &Record,
    plan: &Plan,
    from: Stage,
) -> Result<Record, String> {
    let mut next = expected.clone();
    let Some(Intent {
        kind: Kind::Start,
        stage,
        old: None,
        new: Some(previous),
    }) = &mut next.pending
    else {
        return Err("transition_start_required".into());
    };
    if *stage != from {
        return Err("transition_invalid_stage_change".into());
    }
    if scope(&plan.target.id)? != record_scope
        || previous.target != plan.target
        || previous.cookie != plan.cookie
        || previous.ingress.port() != plan.ingress.port()
        || previous.system_dns.is_none()
        || plan.system_dns.is_none()
        || plan
            .ipv6
            .as_ref()
            .is_some_and(|v6| v6.ingress.port() != plan.ingress.port())
    {
        return Err("transition_start_owner_changed".into());
    }
    // The first preflight may discover IPv6 and a different resolver, but
    // it must be in precisely the cgroup already fenced by --system.
    if from == Stage::EarlyOnly
        && (previous.boot_id != plan.boot_id
            || previous.cgroup_ns != plan.cgroup_ns
            || previous.cgroup_root != plan.cgroup_root
            || previous.ingress != plan.ingress
            || previous.guest != plan.guest)
    {
        return Err("startup_system_identity_changed".into());
    }
    *stage = Stage::StartingNew;
    *previous = plan.clone();
    // persist compares the entire original intent with disk before the
    // atomic replacement, even if the two guest snapshots happen to match.
    persist(path, expected, &next)?;
    Ok(next)
}

/// Publish the possibility of a persistent guest guard before invoking
/// its installer. A launcher failure can then never select early-only cleanup.
pub(crate) fn promote_early(scope: &str, expected: &Record, plan: &Plan) -> Result<Record, String> {
    if crate::controller::journal::load(scope)?.is_some() {
        return Err("operation_owner_mismatch".into());
    }
    replace_start_at(&journal(scope)?, scope, expected, plan, Stage::EarlyOnly)
}

pub(crate) fn refresh_start(scope: &str, expected: &Record, plan: &Plan) -> Result<Record, String> {
    replace_start_at(&journal(scope)?, scope, expected, plan, Stage::StartingNew)
}

fn advance_at(path: &Path, expected: &Record, stage: Stage) -> Result<Record, String> {
    let mut next = expected.clone();
    let intent = next
        .pending
        .as_mut()
        .ok_or("transition_no_pending_intent")?;
    if !matches!(
        (intent.kind, intent.stage, stage),
        (_, Stage::ReleasingOld, Stage::OldRestored)
            | (Kind::Switch, Stage::OldRestored, Stage::StartingNew)
    ) {
        return Err("transition_invalid_stage_change".into());
    }
    intent.stage = stage;
    persist(path, expected, &next)?;
    Ok(next)
}

/// Record old ownership restored before opening the gap or starting the next owner.
pub fn advance(scope: &str, expected: &Record, stage: Stage) -> Result<Record, String> {
    advance_at(&journal(scope)?, expected, stage)
}

fn finish_at(path: &Path, expected: &Record) -> Result<Record, String> {
    if expected
        .pending
        .as_ref()
        .is_some_and(|intent| intent.stage == Stage::ReleasingOld)
    {
        return Err("transition_old_not_restored".into());
    }
    settle_at(path, expected, None)
}

fn settle_at(
    path: &Path,
    expected: &Record,
    active_boot: Option<ActiveBoot>,
) -> Result<Record, String> {
    validate(expected)?;
    let actual = load_at(path)?;
    let next = Record {
        generation: expected.generation,
        pending: None,
        active_boot,
    };
    if actual == next {
        return Ok(next);
    }
    if actual != *expected {
        return Err("transition_stale_record".into());
    }
    persist(path, expected, &next)?;
    Ok(next)
}

fn commit_start_at(
    path: &Path,
    expected: &Record,
    boot: Option<NonZeroU32>,
) -> Result<Record, String> {
    let Some(Intent {
        kind: Kind::Start,
        stage: Stage::StartingNew,
        new: Some(plan),
        ..
    }) = &expected.pending
    else {
        return Err("transition_start_required".into());
    };
    let cookie = NonZeroU32::new(plan.cookie).ok_or("transition_invalid_cookie")?;
    settle_at(
        path,
        expected,
        boot.map(|windows_boot_id| ActiveBoot {
            windows_boot_id,
            cookie,
        }),
    )
}

pub fn commit_start(scope: &str, expected: &Record) -> Result<Record, String> {
    commit_start_at(&journal(scope)?, expected, host::windows_boot_id())
}

/// Reuse the stop transaction, including its new generation, when Windows
/// has already destroyed the old VM and no port custodian survived. Never
/// skip a pending operation or release a different instance's journal.
fn expire_in(
    directory: &Path,
    scope: &str,
    expected: &Record,
    boot: Option<NonZeroU32>,
    can_release: impl FnOnce(&Plan) -> Result<bool, String>,
) -> Result<Option<(String, u64)>, String> {
    use crate::controller::journal;
    let (Some(active), Some(current)) = (expected.active_boot, boot) else {
        return Ok(None);
    };
    if expected.pending.is_some() || current <= active.windows_boot_id {
        return Ok(None);
    }
    let Some(plan) = journal::load_in(directory, scope)? else {
        return Ok(None);
    };
    // A Windows reboot destroys the VM, but not the managed guard in /etc.
    // Only an explicit stop can verify its removal and retire its cookie.
    if plan.system_dns.is_some() || active.cookie.get() != plan.cookie || !can_release(&plan)? {
        return Ok(None);
    }
    let path = directory.join(format!("{FILE_PREFIX}{scope}.json"));
    let releasing = begin_at(&path, expected, Kind::Stop, Some(&plan), None)?;
    journal::forget_in(directory, &plan)?;
    let restored = advance_at(&path, &releasing, Stage::OldRestored)?;
    let idle = finish_at(&path, &restored)?;
    Ok(Some((plan.target.name, idle.generation)))
}

pub fn expire_previous_boot(
    scope: &str,
    expected: &Record,
    can_release: impl FnOnce(&Plan) -> Result<bool, String>,
) -> Result<Option<(String, u64)>, String> {
    expire_in(
        &host::state_dir()?,
        scope,
        expected,
        host::windows_boot_id(),
        can_release,
    )
}

/// A recovery block can install *new* rules after an earlier reboot could
/// not be confirmed. Do not let a later retry forget those rules.
pub fn before_recovery_block(scope: &str) -> Result<(), String> {
    before_recovery_block_at(&journal(scope)?, host::windows_boot_id())
}

fn before_recovery_block_at(path: &Path, boot: Option<NonZeroU32>) -> Result<(), String> {
    let record = load_at(path)?;
    if record.pending.is_some() {
        return Err("transition_pending_intent".into());
    }
    if let Some(active) = record.active_boot
        && Some(active.windows_boot_id) != boot
    {
        settle_at(path, &record, None)?;
    }
    Ok(())
}

fn abandon_at(path: &Path, expected: &Record) -> Result<Record, String> {
    settle_at(path, expected, None)
}

/// Clears an intent at any stage, keeping its generation. Only the explicit
/// operator abandon of a target that is no longer registered may call this:
/// there is no guest left to restore. A normal stop uses `finish`, which never
/// skips the release of an old owner.
pub fn abandon(scope: &str, expected: &Record) -> Result<Record, String> {
    abandon_at(&journal(scope)?, expected)
}

/// Clear completed or safely rolled-back intent, retaining its generation for stale callers.
/// Retrying a successful finish is harmless; an old-owner release cannot be finished early.
pub fn finish(scope: &str, expected: &Record) -> Result<Record, String> {
    finish_at(&journal(scope)?, expected)
}

#[test]
fn prepared_start_refresh_keeps_the_generation_and_rejects_a_different_owner() {
    let before = Plan {
        target: host::Distro {
            id: "{01234567-89ab-cdef-0123-456789abcdef}".into(),
            name: "StartupFixture".into(),
            base_path: r"D:\WSL\StartupFixture".into(),
            version: 2,
        },
        cgroup_ns: "cgroup:[42]".into(),
        cgroup_root: "1:2".into(),
        boot_id: "00000000-0000-0000-0000-000000000001".into(),
        guest: "172.20.0.2".parse().unwrap(),
        ingress: "172.20.0.1:43531".parse().unwrap(),
        origins: vec![],
        cookie: 41,
        system_dns: Some("10.0.0.1".parse().unwrap()),
        ipv6: None,
    };
    let after = Plan {
        cgroup_ns: "cgroup:[43]".into(),
        cgroup_root: "1:3".into(),
        boot_id: "00000000-0000-0000-0000-000000000002".into(),
        guest: "172.21.0.2".parse().unwrap(),
        ingress: "172.21.0.1:43531".parse().unwrap(),
        system_dns: Some("10.0.0.2".parse().unwrap()),
        ..before.clone()
    };
    let scope = scope(&before.target.id).unwrap();
    let dir = std::env::temp_dir().join(format!("wsl-proxy-guard-test-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let path = dir.join(format!("{FILE_PREFIX}{scope}.json"));
    let early = begin_early_at(&path, &Record::default(), &before).unwrap();
    assert_eq!(load_at(&path).unwrap(), early);
    assert_eq!(early.pending.as_ref().unwrap().stage, Stage::EarlyOnly);
    let mut invalid = early.clone();
    let intent = invalid.pending.as_mut().unwrap();
    intent.kind = Kind::Stop;
    intent.old = intent.new.take();
    assert!(validate(&invalid).is_err());
    let mut invalid = early.clone();
    let intent = invalid.pending.as_mut().unwrap();
    intent.kind = Kind::Switch;
    let mut other = before.clone();
    other.cookie += 1;
    other.target.id = "{00000000-0000-0000-0000-000000000002}".into();
    intent.old = Some(other);
    assert!(validate(&invalid).is_err());
    assert!(commit_start_at(&path, &early, None).is_err());
    assert!(advance_at(&path, &early, Stage::StartingNew).is_err());
    let promote = |plan: &Plan| replace_start_at(&path, &scope, &early, plan, Stage::EarlyOnly);
    let refresh = |record: &Record, plan: &Plan| {
        replace_start_at(&path, &scope, record, plan, Stage::StartingNew)
    };
    assert!(refresh(&early, &after).is_err());
    assert!(promote(&after).is_err());
    let mut wrong_owner = before.clone();
    wrong_owner.cookie += 1;
    assert!(promote(&wrong_owner).is_err());
    assert_eq!(load_at(&path).unwrap(), early);
    let mut preflight = before.clone();
    preflight.system_dns = Some("10.0.0.3".parse().unwrap());
    let first = promote(&preflight).unwrap();
    assert_eq!(first.generation, early.generation);
    assert_eq!(first.pending.as_ref().unwrap().stage, Stage::StartingNew);
    assert!(promote(&before).is_err());
    assert!(finish_at(&path, &early).is_err());
    assert_eq!(load_at(&path).unwrap(), first);
    let refuse = |changed: &Plan| {
        assert!(refresh(&first, changed).is_err());
        assert_eq!(load_at(&path).unwrap(), first);
    };
    let mut changed = after.clone();
    changed.cookie += 1;
    refuse(&changed);
    let mut changed = after.clone();
    changed.ingress.set_port(43532);
    refuse(&changed);
    let mut changed = after.clone();
    changed.target.base_path.push_str("-moved");
    refuse(&changed);
    let mut changed = after.clone();
    changed.target.name.push_str("-renamed");
    refuse(&changed);
    let mut changed = after.clone();
    changed.target.id = "{00000000-0000-0000-0000-000000000002}".into();
    refuse(&changed);
    let mut scoped = after.clone();
    scoped.system_dns = None;
    scoped.origins.push("172.21.0.2:18080".parse().unwrap());
    refuse(&scoped);
    assert!(replace_start_at(&path, "other", &first, &after, Stage::StartingNew).is_err());
    let next = refresh(&first, &after).unwrap();
    assert_eq!(next.generation, first.generation);
    assert_eq!(next.pending.as_ref().unwrap().new.as_ref(), Some(&after));
    // An old caller has the same generation and cookie but stale evidence.
    assert_eq!(
        refresh(&first, &after).unwrap_err(),
        "transition_stale_record"
    );
    assert!(commit_start_at(&path, &first, None).is_err());
    assert_eq!(load_at(&path).unwrap(), next);
    let committed = commit_start_at(&path, &next, NonZeroU32::new(7)).unwrap();
    assert_eq!(committed.active_boot.unwrap().cookie.get(), before.cookie);
    assert!(refresh(&next, &before).is_err());
    assert_eq!(load_at(&path).unwrap(), committed);
    fs::remove_file(path).unwrap();
    fs::remove_dir(dir).unwrap();
}

#[cfg(test)]
mod tests;
