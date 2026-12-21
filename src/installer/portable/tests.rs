use super::*;

const GUEST_LOCK: &str = "licenses/wpl-hyperv-guest/Cargo.lock";

struct Fixture {
    root: PathBuf,
    target: PathBuf,
    old: Package,
    new: Package,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("wp-test-{}", uuid::Uuid::new_v4().simple()));
        let target = root.join("portable");
        let old = package(&target, "0.2.0", false);
        let new = package(&root.join("source"), "0.2.1", true);
        fs::write(target.join("desktop.sqlite"), b"configuration").unwrap();
        fs::write(target.join("desktop.sqlite-wal"), b"journal").unwrap();
        Self {
            root,
            target,
            old,
            new,
        }
    }

    fn verify(&self, committed: bool) {
        let expected = if committed { &self.new } else { &self.old };
        assert_eq!(self.target.join(GUEST_LOCK).exists(), committed);
        assert_eq!(
            get_package(&self.target, Layout::Portable).unwrap().digest,
            expected.digest
        );
        assert_eq!(
            fs::read(self.target.join("desktop.sqlite")).unwrap(),
            b"configuration"
        );
        assert_eq!(
            fs::read(self.target.join("desktop.sqlite-wal")).unwrap(),
            b"journal"
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).unwrap();
    }
}

fn package(root: &Path, version: &str, guest: bool) -> Package {
    fs::create_dir_all(root).unwrap();
    let license = format!("licenses/sample-{version}/LICENSE");
    let mut files = Vec::new();
    for name in ROOT_NAMES
        .iter()
        .copied()
        .chain([license.as_str()])
        .chain(guest.then_some(GUEST_LOCK))
    {
        let file = root.join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, version).unwrap();
        files.push(
            json!({"path": name, "size": version.len(), "sha256":sha256_file(&file).unwrap()}),
        );
    }
    let manifest = json!({
        "schema_version":1, "product":PRODUCT, "version":version, "target":TARGET, "architecture":"x64",
        "kind":"release-candidate", "files":files,
        "payload":{"backend":"wsl-proxyctl.exe", "desktop":DESKTOP,"installer":"wsl-proxy-installer.exe"},
        "verification":{}, "licenses":{}
    });
    fs::write(root.join(MANIFEST), manifest.to_string()).unwrap();
    get_package(root, Layout::Source).unwrap()
}

#[test]
fn guest_lock_is_verified_without_expanding_the_root_allowlist() {
    assert!(!relative_allowed("hyperv-guest-Cargo.lock"));
    let fixture = Fixture::new();
    let path = fixture.new.root.join(GUEST_LOCK);
    fs::write(&path, b"0.2.2").unwrap();
    assert!(get_package(&fixture.new.root, Layout::Source).is_err());
    fs::write(&path, b"0.2.1").unwrap();
    get_package(&fixture.new.root, Layout::Source).unwrap();
    fs::remove_file(path).unwrap();
    assert!(get_package(&fixture.new.root, Layout::Source).is_err());
}

#[test]
fn partial_moves_are_recoverable_without_moving_the_database() {
    let fixture = Fixture::new();
    let Fixture {
        target, old, new, ..
    } = &fixture;
    let total = roots(old).len() + roots(new).len();
    // Simulate process termination after each filesystem move, including
    // the two commit boundaries, then enter the real recovery path.
    for stop in 0..=total {
        let work = target.join(WORK);
        prepare(target, old, new).unwrap();
        let mut moves = 0;
        let mut guard = || {
            if moves == stop {
                return Err("simulated interruption".to_owned());
            }
            moves += 1;
            Ok(())
        };
        let result = transfer(target, &work.join("old"), old, false, &mut guard)
            .and_then(|()| transfer(&work.join("new"), target, new, true, &mut guard));
        assert_eq!(result.is_ok(), stop == total);
        assert!(check_upgrade_target(target, "0.2.0").is_err());
        restore(target, &mut || Ok(())).unwrap();
        fixture.verify(stop == total);
    }
}

#[test]
fn locked_controller_rolls_back_after_the_desktop_was_moved() {
    let fixture = Fixture::new();
    let Fixture {
        target, old, new, ..
    } = &fixture;
    let _in_use = pin_program(
        &target.join("wsl-proxyctl.exe"),
        &old.files["wsl-proxyctl.exe"].sha256,
    )
    .unwrap();
    assert!(switch(target, old, new, &mut || Ok(())).is_err());
    fixture.verify(false);
}

#[test]
fn recovery_never_overwrites_a_colliding_or_tampered_entry() {
    let fixture = Fixture::new();
    let Fixture {
        target, old, new, ..
    } = &fixture;
    prepare(target, old, new).unwrap();
    let backup = target.join(WORK).join("old").join(DESKTOP);
    let path = target.join(DESKTOP);
    move_entry(&path, &backup).unwrap();
    fs::write(&path, b"unexpected").unwrap();
    assert!(restore(target, &mut || Ok(())).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"unexpected");
    fs::remove_file(&path).unwrap();
    fs::write(&backup, b"tampered").unwrap();
    assert!(restore(target, &mut || Ok(())).is_err());
    assert!(!path.exists());
    assert!(target.join(WORK).is_dir());
}

#[test]
fn lost_maintenance_stops_moves_until_explicit_recovery() {
    let fixture = Fixture::new();
    let Fixture {
        target, old, new, ..
    } = &fixture;
    let mut checks = 0;
    let result = switch(target, old, new, &mut || {
        checks += 1;
        if checks > 3 {
            Err("maintenance lost".to_owned())
        } else {
            Ok(())
        }
    });
    assert!(result.unwrap_err().contains("recover"));
    assert!(target.join(WORK).is_dir());
    restore(target, &mut || Ok(())).unwrap();
    fixture.verify(false);
}

#[test]
fn portable_mode_does_not_override_an_install_marker_or_sibling_journal() {
    let fixture = Fixture::new();
    let target = &fixture.target;
    for path in [transaction_path(target), target.join(MARKER_NAME)] {
        fs::write(&path, b"{}").unwrap();
        assert!(!is_portable(target).unwrap());
        assert!(check_upgrade_target(target, "0.2.0").is_err());
        fs::remove_file(path).unwrap();
    }
    assert!(check_upgrade_target(target, "0.2.1").is_err());
    assert!(check_upgrade_target(target, "0.2.0").is_ok());
    fs::create_dir(target.join("desktop.sqlite-shm")).unwrap();
    assert!(check_upgrade_target(target, "0.2.0").is_err());
}

#[test]
fn private_creation_never_adopts_a_preexisting_file_or_directory() {
    let fixture = Fixture::new();
    let dir = scratch(&fixture.target);
    fs::create_dir(&dir).unwrap();
    let file = dir.join("existing.txt");
    fs::write(&file, b"preserve").unwrap();
    assert!(security::create_private_directory(&dir).is_err());
    assert!(security::create_private_file(&file).is_err());
    assert!(security::create_private_file(&dir).is_err());
    assert!(security::create_private_directory(&file).is_err());
    assert_eq!(fs::read(file).unwrap(), b"preserve");
}

#[test]
fn old_empty_scratch_is_preserved_and_unknown_names_still_block() {
    let fixture = Fixture::new();
    let old_scratch = scratch(&fixture.target);
    fs::create_dir(&old_scratch).unwrap();
    let unrelated = fixture.target.join(".wsl-proxy-tmp-not-a-transaction");
    fs::create_dir(&unrelated).unwrap();
    assert!(check_upgrade_target(&fixture.target, "0.2.0").is_err());
    fs::remove_dir(unrelated).unwrap();
    check_upgrade_target(&fixture.target, "0.2.0").unwrap();
    switch(&fixture.target, &fixture.old, &fixture.new, &mut || Ok(())).unwrap();
    fixture.verify(true);
    assert_eq!(fs::read_dir(old_scratch).unwrap().count(), 0);
}
