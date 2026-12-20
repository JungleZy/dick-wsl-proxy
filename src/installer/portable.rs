//! In-place updates for complete, unregistered release ZIPs. All renames
//! stay inside the existing directory. Only manifest-owned top-level entries
//! move, so the SQLite database and its sidecars never leave their locations.
use super::*;
#[cfg(test)]
mod tests;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_WRITE, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

pub(super) const WORK: &str = ".wsl-proxy-portable";
const DESKTOP: &str = "wsl-proxy-desktop.exe";
const MANIFEST: &str = "release.json";

fn present(path: &Path) -> Result<bool, String> {
    assert_no_reparse(path)?;
    path.try_exists()
        .map_err(|e| format!("无法检查 {}：{e}", path.display()))
}

/// A bad marker is a failed managed install check, never permission to adopt it.
pub(super) fn is_portable(target: &Path) -> Result<bool, String> {
    Ok(!present(&target.join(MARKER_NAME))?
        && !present(&transaction_path(target))?
        && (present(&target.join(WORK))? || present(&target.join(MANIFEST))?))
}

fn check_root(target: &Path) -> Result<(), String> {
    security::assert_portable_owner(target)?;
    for name in [
        MANIFEST,
        "wsl-proxyctl.exe",
        DESKTOP,
        "wsl-proxy-installer.exe",
    ] {
        security::assert_portable_owner(&target.join(name))?;
    }
    Ok(())
}

/// Full read-only preflight. Call from a worker, never the UI event loop.
pub fn check_upgrade_target(dir: &Path, current_version: &str) -> Result<(), String> {
    let target = normalize_path(dir)?;
    if present(&transaction_path(&target))? || present(&target.join(WORK))? {
        return Err("上一次升级未完成。请先用完整发布包中的安装器执行 recover。".into());
    }
    let package = if present(&target.join(MARKER_NAME))? {
        resolve_target(Some(&target))?;
        get_install(&target, &target)?.package
    } else {
        if !present(&target.join(MANIFEST))? {
            return Err("缺少 release.json。请将完整的 Windows 发布包解压到独立目录。".into());
        }
        check_root(&target)?;
        get_package(&target, Layout::Portable)?
    };
    if package.version != current_version {
        return Err(format!(
            "目录中的版本 v{} 和正在运行的 v{current_version} 不一致，请检查解压包。",
            package.version
        ));
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    schema_version: u32,
    owner_sid: String,
    target: PathBuf,
    old_digest: String,
    new_digest: String,
}

// Unlike fs::rename, do not overwrite an entry that appeared after validation.
fn move_entry(from: &Path, to: &Path) -> Result<(), String> {
    assert_no_reparse(from)?;
    assert_no_reparse(to)?;
    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>()
    };
    let source = wide(from);
    let destination = wide(to);
    // SAFETY: both strings are NUL terminated and live through the call.
    if unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(format!(
            "移动 {} 失败：{}",
            from.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

fn roots(package: &Package) -> Vec<&str> {
    let mut names = vec![DESKTOP];
    names.extend(ROOT_NAMES.iter().copied().filter(|n| *n != DESKTOP));
    names.extend(
        OPTIONAL_ROOT_NAMES
            .iter()
            .copied()
            .filter(|n| package.files.contains_key(*n)),
    );
    if package.directories.contains("licenses") {
        names.push("licenses");
    }
    // This last move is the durable boundary between saving and installing.
    names.push(MANIFEST);
    names
}

fn transfer(
    from: &Path,
    to: &Path,
    package: &Package,
    placing: bool,
    guard: &mut impl FnMut() -> Result<(), String>,
) -> Result<(), String> {
    let mut names = roots(package);
    if placing {
        names.reverse(); // put the GUI back only after everything else
    }
    for name in names {
        let file = from.join(name);
        if present(&file)? {
            guard()?;
            move_entry(&file, &to.join(name))?;
        } else if !present(&to.join(name))? {
            return Err(format!("事务缺少条目：{name}"));
        }
    }
    Ok(())
}

fn verify_digest(package: Package, expected: &str) -> Result<Package, String> {
    if package.digest != expected {
        return Err("便携版事务的清单摘要不匹配，已保留现场".into());
    }
    Ok(package)
}

fn read_journal(target: &Path) -> Result<Journal, String> {
    let work = target.join(WORK);
    security::assert_owned(&work)?;
    for entry in fs::read_dir(&work).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        security::assert_owned(&entry.path())?;
        if !matches!(
            entry.file_name().to_str(),
            Some("old" | "new" | "transaction.json")
        ) {
            return Err("便携升级事务含有未知条目，拒绝清理".into());
        }
    }
    let tx: Journal = serde_json::from_value(read_json(&work.join("transaction.json"))?)
        .map_err(|e| e.to_string())?;
    if tx.schema_version != 1
        || tx.owner_sid != security::identity()?.sid
        || !same_path(&tx.target, target)
        || tx.old_digest == tx.new_digest
        || !work.join("old").is_dir()
        || !work.join("new").is_dir()
    {
        return Err("便携升级事务与当前目录或用户不匹配".into());
    }
    Ok(tx)
}

fn scratch(target: &Path) -> PathBuf {
    target.join(format!(".wsl-proxy-tmp-{}", uuid::Uuid::new_v4().simple()))
}

// Never adopt or delete another run's scratch directory. A crash before the
// first move or after the last may leave one beside an intact live package.
pub(super) fn is_scratch(name: &str) -> bool {
    name.strip_prefix(".wsl-proxy-tmp-")
        .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn prepare(target: &Path, old: &Package, new: &Package) -> Result<(), String> {
    let tmp = scratch(target);
    fs::create_dir(&tmp).map_err(|e| format!("无法在解压目录中创建升级暂存区：{e}"))?;
    let result = (|| {
        security::make_private(&tmp)?;
        security::assert_owned(&tmp)?;
        new_private_directory(&tmp.join("old"))?;
        copy_payload(new, &tmp.join("new"))?;
        verify_digest(get_package(&tmp.join("new"), Layout::Source)?, &new.digest)?;
        let tx = Journal {
            schema_version: 1,
            owner_sid: security::identity()?.sid,
            target: target.to_owned(),
            old_digest: old.digest.clone(),
            new_digest: new.digest.clone(),
        };
        write_new_json(&tmp.join("transaction.json"), &tx)?;
        move_entry(&tmp, &target.join(WORK))
    })();
    if result.is_err() && security::assert_owned(&tmp).is_ok() {
        let _ = fs::remove_dir_all(&tmp);
    }
    result
}

// Only retire the private workspace after verifying BOTH complete packages.
// A crash during cleanup leaves a disposable scratch directory, not a partial
// transaction that could be mistaken for an active update.
fn finish(
    target: &Path,
    tx: &Journal,
    committed: bool,
    guard: &mut impl FnMut() -> Result<(), String>,
) -> Result<(), String> {
    let work = target.join(WORK);
    let (live, spare, full, empty) = if committed {
        (&tx.new_digest, &tx.old_digest, "old", "new")
    } else {
        (&tx.old_digest, &tx.new_digest, "new", "old")
    };
    verify_digest(get_package(target, Layout::Switching)?, live)?;
    verify_digest(get_package(&work.join(full), Layout::Source)?, spare)?;
    if fs::read_dir(work.join(empty))
        .map_err(|e| e.to_string())?
        .next()
        .is_some()
    {
        return Err("事务目录仍有未核对文件，拒绝清理".into());
    }
    guard()?;
    let done = scratch(target);
    move_entry(&work, &done)?;
    // This rename is the commit. A file scanner holding an old file open
    // may delay disposal, but must not turn a verified upgrade into failure.
    if security::assert_owned(&done).is_ok() {
        let _ = fs::remove_dir_all(&done);
    }
    Ok(())
}

fn restore(target: &Path, guard: &mut impl FnMut() -> Result<(), String>) -> Result<(), String> {
    let tx = read_journal(target)?;
    let work = target.join(WORK);
    let old = work.join("old");
    let new = work.join("new");
    if present(&old.join(MANIFEST))? {
        // Old manifest moved last. All old entries are safe, and the new
        // payload may be partly visible in the application directory.
        verify_digest(get_package(&old, Layout::Source)?, &tx.old_digest)?;
        let incoming = verify_digest(
            verify_package(target, Layout::Switching, Some(&new))?,
            &tx.new_digest,
        )?;
        if !present(&new.join(DESKTOP))? {
            return finish(target, &tx, true, guard);
        }
        transfer(target, &new, &incoming, false, guard)?;
    }
    verify_digest(get_package(&new, Layout::Source)?, &tx.new_digest)?;
    let previous = verify_digest(
        verify_package(target, Layout::Switching, Some(&old))?,
        &tx.old_digest,
    )?;
    transfer(&old, target, &previous, true, guard)?;
    finish(target, &tx, false, guard)
}

fn switch(
    target: &Path,
    old: &Package,
    new: &Package,
    guard: &mut impl FnMut() -> Result<(), String>,
) -> Result<(), String> {
    guard()?;
    prepare(target, old, new)?;
    let work = target.join(WORK);
    let tx = read_journal(target)?;
    let result = (|| {
        verify_digest(get_package(target, Layout::Switching)?, &old.digest)?;
        transfer(target, &work.join("old"), old, false, guard)?;
        transfer(&work.join("new"), target, new, true, guard)?;
        finish(target, &tx, true, guard)
    })();
    if let Err(error) = result {
        if work.exists()
            && let Err(recovery) = restore(target, guard)
        {
            return Err(format!(
                "{error}。自动恢复未完成：{recovery}。请保留事务目录并执行 recover。"
            ));
        }
        return Err(error);
    }
    Ok(())
}

pub(super) fn run(source: &Path, target: &Path, recover: bool) -> Result<String, String> {
    assert_separate(source, target)?;
    security::assert_portable_owner(target)?;
    let _root = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(target)
        .map_err(|e| e.to_string())?;
    let new = get_package(source, Layout::Source)?;
    let current = if present(&target.join(WORK))? {
        if !recover {
            return Err("便携版存在未完成的升级，请从完整新包运行 recover".into());
        }
        let tx = read_journal(target)?;
        if tx.new_digest != new.digest {
            return Err("请使用发起升级时的同一份新包恢复".into());
        }
        None
    } else {
        if recover {
            return Err("没有可恢复的便携版升级事务".into());
        }
        check_root(target)?;
        let old = get_package(target, Layout::Portable)?;
        if new.digest == old.digest {
            return Ok(format!("已是 v{}，没有修改文件\n", old.version));
        }
        if compare_version(&new.version, &old.version)? != std::cmp::Ordering::Greater {
            return Err("便携版升级只接受更高版本的完整发布包".into());
        }
        Some(old)
    };
    assert_gui_closed(target)?;
    close_idle_broker(None, current.as_ref().unwrap_or(&new))?;
    // Keep the lock holder under the Windows account's private LocalAppData,
    // independent of the permissions of the extraction directory's parent.
    let state = crate::paths::state_dir()?;
    let mut gate = start_maintenance(&new, state.parent().ok_or("无法定位用户目录")?)?;
    let result = (|| {
        gate.assert_live()?;
        assert_gui_closed(target)?;
        if !is_portable(target)? {
            return Err("取得维护锁后目录归属已变化".into());
        }
        if let Some(old) = current {
            switch(target, &old, &new, &mut || gate.assert_live())?;
            Ok(format!(
                "已在 {} 原地升级到 v{}，配置文件保留在原处\n",
                target.display(),
                new.version
            ))
        } else {
            restore(target, &mut || gate.assert_live())?;
            Ok(format!(
                "已恢复 {} 的便携升级事务，请检查版本\n",
                target.display()
            ))
        }
    })();
    finish_maintenance(gate, result)
}
