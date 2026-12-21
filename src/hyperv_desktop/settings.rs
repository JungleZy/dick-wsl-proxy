//! Only the controller writes under hyperv.lock. The UI decrypts on explicit
//! edit. Neither the WSL daemon nor the guest needs access to this SQLite file.
use super::Target;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

const DB: &str = "hyperv.sqlite";
const STORE: &str = "vm_database_error";
const BINDING: &str = "vm_database_binding";
const LIMIT: usize = 16 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub revision: u64,
    pub username: String,
    pub password: String,
    pub crypt: String,
    pub residential: serde_json::Value,
    pub public_key: String,
    pub host_key: Option<String>,
}

pub(super) fn erase(buf: &mut [u8]) {
    for b in buf {
        // SAFETY: the mutable borrow is live throughout the volatile store.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
}

#[cfg(windows)]
pub(super) fn dpapi(data: &[u8], binding: &str, protect: bool) -> Result<Vec<u8>, String> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CRYPT_INTEGER_BLOB as Blob, CRYPTPROTECT_UI_FORBIDDEN as FLAGS, CryptProtectData,
            CryptUnprotectData,
        },
    };
    let blob = |data: &[u8]| Blob {
        cbData: data.len() as u32,
        pbData: data.as_ptr().cast_mut(),
    };
    let mut out = Blob::default();
    // SAFETY: DPAPI reads the inputs during this call. We never enable machine
    // scope, request a description or display a prompt from a worker thread.
    let ok = unsafe {
        if protect {
            CryptProtectData(
                &blob(data),
                null(),
                &blob(binding.as_bytes()),
                null(),
                null(),
                FLAGS,
                &mut out,
            )
        } else {
            CryptUnprotectData(
                &blob(data),
                null_mut(),
                &blob(binding.as_bytes()),
                null(),
                null(),
                FLAGS,
                &mut out,
            )
        }
    };
    if ok == 0 || out.pbData.is_null() {
        return Err(BINDING.into());
    }
    // SAFETY: successful DPAPI calls provide a uniquely owned LocalAlloc buffer.
    unsafe {
        let bytes = std::slice::from_raw_parts_mut(out.pbData, out.cbData as usize);
        let result = bytes.to_vec();
        erase(bytes);
        LocalFree(out.pbData.cast());
        Ok(result)
    }
}

#[cfg(not(windows))]
fn dpapi(_: &[u8], _: &str, _: bool) -> Result<Vec<u8>, String> {
    Err(BINDING.into())
}

fn binding(id: &str, rev: u64) -> String {
    format!("WSLProxyLab-HyperV/v1/{id}/{rev}")
}

impl Target {
    /// A personalized copy already has a Linux account even before the first
    /// normal boot pins its regenerated host key.
    pub fn username_fixed(&self, profile: &Profile) -> bool {
        profile.host_key.is_some()
            || self
                .terminal_dir()
                .is_ok_and(|dir| dir.join("known_hosts").is_file())
    }

    pub fn terminal_dir(&self) -> Result<PathBuf, String> {
        if !uuid::Uuid::parse_str(&self.vm_id).is_ok_and(|v| v.to_string() == self.vm_id) {
            return Err(BINDING.into());
        }
        Ok(super::directory()?.join(&self.vm_id))
    }

    pub fn profile(&self) -> Result<Option<Profile>, String> {
        let path = self.root.join(DB);
        if !path.try_exists().map_err(|_| STORE)? {
            return Ok(None);
        }
        let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|_| STORE)?;
        let (id,rev,bytes):(String,u64,Vec<u8>)=c.query_row(
            "SELECT vm_id,revision,encrypted FROM environment WHERE id=1 AND length(encrypted)<=?1",
            [LIMIT],|row| Ok((row.get(0)?,row.get(1)?,row.get(2)?))
        ).map_err(|_| STORE)?;
        if id != self.vm_id {
            return Err(BINDING.into());
        }
        let mut clear = dpapi(&bytes, &binding(&id, rev), false)?;
        let parsed = serde_json::from_slice::<Profile>(&clear);
        erase(&mut clear);
        let profile = parsed.map_err(|_| STORE)?;
        if profile.revision != rev || rev == 0 {
            return Err(BINDING.into());
        }
        Ok(Some(profile))
    }

    pub fn save_profile(&self, profile: &Profile, expected: u64) -> Result<(), String> {
        if profile.revision != expected.checked_add(1).ok_or(STORE)? {
            return Err(STORE.into());
        }
        let mut plain = serde_json::to_vec(profile).map_err(|_| STORE)?;
        let encrypted = dpapi(&plain, &binding(&self.vm_id, profile.revision), true);
        erase(&mut plain);
        let encrypted = encrypted?;
        if encrypted.len() > LIMIT {
            return Err(STORE.into());
        }
        let path = self.root.join(DB);
        if expected != 0 && !path.try_exists().map_err(|_| STORE)? {
            return Err(STORE.into());
        }
        let mut db = Connection::open(path).map_err(|_| STORE)?;
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|_| STORE)?;
        tx.execute_batch("CREATE TABLE IF NOT EXISTS environment (
            id INTEGER PRIMARY KEY CHECK(id=1), vm_id TEXT NOT NULL, revision INTEGER NOT NULL, encrypted BLOB NOT NULL
        ) STRICT").map_err(|_| STORE)?;
        let row = tx
            .query_row(
                "SELECT vm_id, revision FROM environment WHERE id=1",
                [],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, u64>(1)?)),
            )
            .optional()
            .map_err(|_| STORE)?;
        match row {
            None if expected == 0 => {}
            Some((id, rev)) if id == self.vm_id && rev == expected => {}
            _ => return Err("vm_settings_stale".into()),
        }
        tx.execute(
            "INSERT OR REPLACE INTO environment VALUES (1,?1,?2,?3)",
            params![self.vm_id, profile.revision, encrypted],
        )
        .map_err(|_| STORE)?;
        tx.commit().map_err(|_| STORE.to_string())
    }
}

#[cfg(all(windows, test))]
mod tests {
    use super::*;
    use std::fs;
    #[test]
    fn bound_to_user_vm_and_revision_with_no_plaintext_in_sqlite() {
        let vm_id = uuid::Uuid::new_v4().to_string();
        let root = std::env::temp_dir().join(format!("login-{vm_id}"));
        fs::create_dir(&root).unwrap();
        let mut target = Target {
            root: root.clone(),
            vm_id,
        };
        let p = Profile {
            revision: 1,
            username: "developer".into(),
            password: "test-unique-passwd".into(),
            crypt: "test-crypt".into(),
            residential: serde_json::json!({"password":"secret-proxy-fixture"}),
            public_key: "key".into(),
            host_key: None,
        };
        assert!(target.profile().unwrap().is_none());
        target.save_profile(&p, 0).unwrap();
        assert_eq!(target.profile().unwrap().unwrap().password, p.password);
        assert!(target.save_profile(&p, 0).is_err());
        let bytes = fs::read(root.join(DB)).unwrap();
        for secret in ["test-unique-passwd", "secret-proxy-fixture"] {
            assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()));
        }
        let id = target.vm_id.clone();
        target.vm_id = uuid::Uuid::new_v4().to_string();
        assert!(target.profile().is_err());
        target.vm_id = id;
        Connection::open(root.join(DB))
            .unwrap()
            .execute("UPDATE environment SET revision=2", [])
            .unwrap();
        assert!(target.profile().is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
