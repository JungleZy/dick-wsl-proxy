//! Refresh the standby copy under the same per-user lock as normal startup.
//! Never rename/delete the source, or replace a locally edited database.
use crate::{
    deployment::{self, HANDOFF, HANDOFF_TEMP, NEXT, STORE},
    update::file_sha256,
};
use rusqlite::{Connection, OpenFlags};
use std::{fs, io::Write, path::Path};

const FAILED: &str = "desktop_handoff_failed";
const CHANGED: &str = "desktop_handoff_destination_changed";
const OLDER: &str = "desktop_handoff_source_older";
const STAGING: &str = "desktop.sqlite-migrating";

fn open(path: &Path) -> Result<Connection, String> {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|_| FAILED.into())
}

fn revision(db: &Connection) -> Result<i64, String> {
    db.query_row("SELECT revision FROM desktop_state WHERE id=1", [], |r| {
        r.get::<_, i64>(0)
    })
    .ok()
    .filter(|n| *n >= 0)
    .ok_or_else(|| FAILED.into())
}

pub(crate) fn snapshot(source: &Path, staging: &Path) -> Result<i64, String> {
    if source.is_symlink() || staging.is_symlink() {
        return Err(FAILED.into());
    }
    let db = open(source)?;
    fs::File::create_new(staging).map_err(|_| FAILED)?;
    db.execute("VACUUM INTO ?1", [staging.to_str().ok_or(FAILED)?])
        .map_err(|_| FAILED)?;
    drop(db);
    let copy = open(staging)?;
    let integrity: String = copy
        .query_row("PRAGMA quick_check", [], |r| r.get(0))
        .map_err(|_| FAILED)?;
    if integrity != "ok" {
        return Err(FAILED.into());
    }
    let rev = revision(&copy)?;
    drop(copy);
    fs::OpenOptions::new()
        .write(true)
        .open(staging)
        .and_then(|f| f.sync_all())
        .map_err(|_| FAILED)?;
    Ok(rev)
}

fn target_digest(dir: &Path) -> Result<String, String> {
    if dir.join(STORE).is_symlink()
        || ["wal", "shm", "journal"].iter().any(|s| {
            let p = dir.join(format!("{STORE}-{s}"));
            p.is_symlink() || p.try_exists().unwrap_or(true)
        })
    {
        return Err(CHANGED.into());
    }
    file_sha256(&dir.join(STORE)).map_err(|_| CHANGED.into())
}

fn write_marker(dir: &Path, name: &str, data: &[u8]) -> Result<(), String> {
    let tmp = dir.join(HANDOFF_TEMP);
    fs::File::create_new(&tmp)
        .and_then(|mut f| {
            f.write_all(data)?;
            f.sync_all()
        })
        .and_then(|_| fs::rename(tmp, dir.join(name)))
        .map_err(|_| FAILED.into())
}

pub fn finish_handoff(dir: &Path) -> Result<(), String> {
    let Some(mut h) = deployment::pending(dir)? else {
        return Ok(());
    };
    let target = dir.join(STORE);
    let source = h.source.join(STORE);
    let staging = dir.join(STAGING);
    let next = dir.join(NEXT);
    let tmp = dir.join(HANDOFF_TEMP);
    if next.is_symlink() || tmp.is_symlink() || staging.is_symlink() || source.is_symlink() {
        return Err(FAILED.into());
    }
    let current = target_digest(dir)?;
    let original = current.eq_ignore_ascii_case(&h.snapshot_sha256);
    let receipt = fs::read_to_string(&next).is_ok_and(|s| current.eq_ignore_ascii_case(&s));
    if !original && !receipt {
        return Err(CHANGED.into());
    }
    let staged = staging.try_exists().map_err(|_| FAILED)?;
    // A receipt is written *before* rename. An identical standby can already
    // have that digest, and a previous owner may have committed more WAL data.
    if !source.try_exists().map_err(|_| FAILED)? {
        if !receipt || staged {
            return Err(FAILED.into());
        }
        revision(&open(&target)?)?;
    } else {
        let floor = revision(&open(&target)?)?;
        if staged {
            if original && receipt {
                fs::remove_file(&next).map_err(|_| FAILED)?;
            }
            fs::remove_file(&staging).map_err(|_| FAILED)?;
        }
        if snapshot(&source, &staging)? < floor {
            return Err(OLDER.into());
        }
        let digest = file_sha256(&staging).map_err(|_| FAILED)?;
        if tmp.try_exists().map_err(|_| FAILED)? {
            fs::remove_file(&tmp).map_err(|_| FAILED)?;
        }
        // After a prior rename NEXT may be the only proof of the current
        // destination. Anchor it in HANDOFF before publishing a new receipt,
        // so another crash on either side of rename remains recoverable.
        if !original {
            h.snapshot_sha256 = current.clone();
            write_marker(dir, HANDOFF, &serde_json::to_vec(&h).map_err(|_| FAILED)?)?;
        }
        write_marker(dir, NEXT, digest.as_bytes())?;
        if target_digest(dir)? != current {
            return Err(CHANGED.into());
        }
        fs::rename(staging, target).map_err(|_| FAILED)?;
    }
    if tmp.try_exists().map_err(|_| FAILED)? {
        fs::remove_file(tmp).map_err(|_| FAILED)?;
    }
    fs::remove_file(dir.join(HANDOFF)).map_err(|_| FAILED)?;
    let _ = fs::remove_file(next);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (std::path::PathBuf, Connection) {
        let dir = std::env::temp_dir().join(format!("handoff-{}", uuid::Uuid::new_v4()));
        let source = dir.join("old");
        fs::create_dir_all(&source).unwrap();
        let db = Connection::open(source.join(STORE)).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE desktop_state(id INTEGER PRIMARY KEY,revision INTEGER);INSERT INTO desktop_state VALUES(1,9);").unwrap();
        snapshot(&source.join(STORE), &dir.join(STORE)).unwrap();
        let h = deployment::Handoff {
            source,
            controller_sha256: "0".repeat(64),
            snapshot_sha256: file_sha256(&dir.join(STORE)).unwrap(),
        };
        fs::write(dir.join(HANDOFF), serde_json::to_vec(&h).unwrap()).unwrap();
        (dir, db)
    }

    fn saved_revision(dir: &Path) -> i64 {
        Connection::open_with_flags(dir.join(STORE), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap()
            .query_row("SELECT revision FROM desktop_state WHERE id=1", [], |r| {
                r.get(0)
            })
            .unwrap()
    }

    #[test]
    fn older_source_preserves_marker_and_standby_until_a_valid_retry() {
        let (dir, db) = fixture();
        let marker = fs::read(dir.join(HANDOFF)).unwrap();
        let standby = fs::read(dir.join(STORE)).unwrap();
        for rev in [0, 8] {
            db.execute("UPDATE desktop_state SET revision=?1", [rev])
                .unwrap();
            assert!(finish_handoff(&dir).is_err());
            assert_eq!(fs::read(dir.join(HANDOFF)).unwrap(), marker);
            assert_eq!(fs::read(dir.join(STORE)).unwrap(), standby);
            assert!(!dir.join(NEXT).exists());
        }
        db.execute_batch("UPDATE desktop_state SET revision=9")
            .unwrap();
        finish_handoff(&dir).unwrap();
        assert_eq!(saved_revision(&dir), 9);
        assert!(!dir.join(HANDOFF).exists());
        drop(db);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn matching_digest_before_or_after_rename_still_copies_new_wal_commits() {
        for before_rename in [true, false] {
            let (dir, db) = fixture();
            let stage = dir.join("desktop.sqlite-migrating");
            if before_rename {
                fs::copy(dir.join(STORE), &stage).unwrap();
            }
            fs::write(dir.join(NEXT), file_sha256(&dir.join(STORE)).unwrap()).unwrap();
            db.execute_batch("UPDATE desktop_state SET revision=10")
                .unwrap();
            finish_handoff(&dir).unwrap();
            assert_eq!(saved_revision(&dir), 10);
            assert!(!stage.exists() && !dir.join(NEXT).exists() && !dir.join(HANDOFF).exists());
            drop(db);
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn retry_compares_against_the_latest_replaced_copy() {
        let (dir, db) = fixture();
        let stage = dir.join("desktop.sqlite-migrating");
        db.execute_batch("UPDATE desktop_state SET revision=11")
            .unwrap();
        snapshot(&dir.join("old").join(STORE), &stage).unwrap();
        fs::write(dir.join(NEXT), file_sha256(&stage).unwrap()).unwrap();
        fs::rename(stage, dir.join(STORE)).unwrap();
        db.execute_batch("UPDATE desktop_state SET revision=10")
            .unwrap();
        assert!(finish_handoff(&dir).is_err());
        assert_eq!(saved_revision(&dir), 11);
        assert!(dir.join(HANDOFF).is_file());
        db.execute_batch("UPDATE desktop_state SET revision=12")
            .unwrap();
        finish_handoff(&dir).unwrap();
        assert_eq!(saved_revision(&dir), 12);
        drop(db);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unfinished_rename_cannot_be_acknowledged_without_its_source() {
        let (dir, db) = fixture();
        let stage = dir.join("desktop.sqlite-migrating");
        fs::copy(dir.join(STORE), &stage).unwrap();
        fs::write(dir.join(NEXT), file_sha256(&stage).unwrap()).unwrap();
        drop(db);
        fs::rename(dir.join("old"), dir.join("away")).unwrap();
        for _ in 0..2 {
            assert!(finish_handoff(&dir).is_err());
            assert!(dir.join(HANDOFF).exists() && stage.exists());
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[cfg(windows)]
    fn receipt_locked_during_a_second_handoff_is_recoverable() {
        use std::os::windows::fs::OpenOptionsExt;
        let (dir, db) = fixture();
        let stage = dir.join(STAGING);
        db.execute_batch("UPDATE desktop_state SET revision=10")
            .unwrap();
        snapshot(&dir.join("old").join(STORE), &stage).unwrap();
        let hash = file_sha256(&stage).unwrap();
        fs::write(dir.join(NEXT), &hash).unwrap();
        fs::rename(stage, dir.join(STORE)).unwrap();
        let lock = fs::File::options()
            .read(true)
            .share_mode(1)
            .open(dir.join(NEXT))
            .unwrap();
        db.execute_batch("UPDATE desktop_state SET revision=11")
            .unwrap();
        assert!(finish_handoff(&dir).is_err());
        assert_eq!(
            deployment::pending(&dir).unwrap().unwrap().snapshot_sha256,
            hash
        );
        assert_eq!(saved_revision(&dir), 10);
        drop(lock);
        db.execute_batch("UPDATE desktop_state SET revision=12")
            .unwrap();
        finish_handoff(&dir).unwrap();
        assert_eq!(saved_revision(&dir), 12);
        for name in [HANDOFF, HANDOFF_TEMP, NEXT, STAGING] {
            assert!(!dir.join(name).exists());
        }
        drop(db);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn same_revision_still_refreshes_other_tables_and_rejects_target_sidecars() {
        let (dir, db) = fixture();
        fs::write(dir.join(NEXT), file_sha256(&dir.join(STORE)).unwrap()).unwrap();
        db.execute_batch(
            "CREATE TABLE settings(value TEXT); INSERT INTO settings VALUES('saved');",
        )
        .unwrap();
        for suffix in ["wal", "shm", "journal"] {
            let sidecar = dir.join(format!("{STORE}-{suffix}"));
            fs::write(&sidecar, "unmerged").unwrap();
            assert_eq!(finish_handoff(&dir).unwrap_err(), CHANGED);
            assert!(dir.join(HANDOFF).is_file());
            fs::remove_file(sidecar).unwrap();
        }
        finish_handoff(&dir).unwrap();
        let value: String = open(&dir.join(STORE))
            .unwrap()
            .query_row("SELECT value FROM settings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(value, "saved");
        drop(db);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn adopts_late_wal_commits_once_without_mutating_old_store() {
        let (dir, db) = fixture();
        db.execute_batch("UPDATE desktop_state SET revision=10")
            .unwrap();
        finish_handoff(&dir).unwrap();
        db.execute_batch("UPDATE desktop_state SET revision=11")
            .unwrap();
        finish_handoff(&dir).unwrap();
        assert_eq!(
            Connection::open(dir.join(STORE))
                .unwrap()
                .query_row("SELECT revision FROM desktop_state", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            10
        );
        assert!(!dir.join(HANDOFF).exists());
        drop(db);
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn refuses_changed_destination_and_recovers_completed_rename() {
        let (dir, db) = fixture();
        Connection::open(dir.join(STORE))
            .unwrap()
            .execute_batch("UPDATE desktop_state SET revision=12")
            .unwrap();
        assert_eq!(finish_handoff(&dir).unwrap_err(), CHANGED);
        fs::write(dir.join(NEXT), file_sha256(&dir.join(STORE)).unwrap()).unwrap();
        drop(db);
        fs::remove_dir_all(dir.join("old")).unwrap();
        finish_handoff(&dir).unwrap();
        assert!(!dir.join(HANDOFF).exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
