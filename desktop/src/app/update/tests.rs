// 升级前的判断、结果说明和原生安装器交接测试。
// 不用 `use super::*`：那会把 gpui 的 `test` 宏一起引进来，顶掉标准的 `#[test]`。
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use wsl_proxyctl::update::{Downloaded, UpdateError, file_sha256};

use super::{
    CheckedTarget, Event, OUTPUT_LINES, Outcome, Updater, check_target, describe, megabytes,
    outcome_text, overlaps, updates_dir, upgrade_blocker,
};

#[test]
fn automatic_handoff_waits_for_continuous_idle_tray_and_stops_on_interaction() {
    use super::{TRAY_DELAY, TrayInstall, Version};
    let now = std::time::Instant::now();
    let mut tray = TrayInstall::default();
    let version = Version::current();
    assert!(!tray.begin(version, now));
    tray.observe(true, now);
    assert!(!tray.begin(version, now));
    tray.observe(false, now + TRAY_DELAY);
    assert!(!tray.begin(version, now + TRAY_DELAY));
    tray.observe(true, now + TRAY_DELAY);
    assert!(tray.begin(version, now + TRAY_DELAY * 2));
    tray.observe(false, now + TRAY_DELAY * 2);
    tray.observe(true, now + TRAY_DELAY * 3);
    assert!(tray.interrupted);
    tray.background = false;
    assert!(!tray.begin(version, now + TRAY_DELAY * 4));
}

fn outcome(ok: bool, stage: &str) -> Outcome {
    Outcome {
        ok,
        stage: stage.into(),
        version: "0.1.12".into(),
        from: "0.1.11".into(),
        install_dir: r"C:\Users\Tester\AppData\Local\Programs\WslProxy".into(),
        package: r"C:\Users\Tester\AppData\Local\WSLProxyLab\updates\0.1.12\package".into(),
        output: "line 1\n\nline 2".into(),
    }
}

#[test]
fn upgrades_wait_for_a_confirmed_idle_backend_and_no_running_operation() {
    let session = |phase: &str, target: Option<&str>| serde_json::json!({"phase": phase, "active_target": target, "operation_generation": 1});
    let idle = session("idle", None);
    assert_eq!(upgrade_blocker(true, &[], false), None);
    assert_eq!(
        upgrade_blocker(true, std::slice::from_ref(&idle), false),
        None
    );
    assert!(
        upgrade_blocker(false, std::slice::from_ref(&idle), false)
            .unwrap()
            .contains("后台状态未确认")
    );
    // 任何一个环境非空闲都要拦住，文案要求先停止全部接管。
    for busy in [
        session("forwarding_managed", Some("Env-B")),
        session("forwarding_scoped", Some("Env-B")),
        session("idle", Some("Env-B")),
        session("recovery_required", None),
    ] {
        let reason = upgrade_blocker(true, &[idle.clone(), busy], false).unwrap();
        assert!(reason.contains("停止全部接管"), "{reason}");
        assert!(reason.contains("恢复"), "{reason}");
    }
    assert!(
        upgrade_blocker(true, std::slice::from_ref(&idle), true)
            .unwrap()
            .contains("操作正在进行")
    );
}

#[test]
fn the_result_file_round_trips_only_with_its_schema() {
    let text = "\u{feff}{\"schema_version\":1,\"ok\":false,\"stage\":\"refused\",\"version\":\"0.1.12\",\"from\":\"0.1.11\",\"install_dir\":\"C:\\\\Users\\\\Tester\\\\AppData\\\\Local\\\\Programs\\\\WslProxy\",\"package\":\"C:\\\\Users\\\\Tester\\\\AppData\\\\Local\\\\WSLProxyLab\\\\updates\\\\0.1.12\\\\package\",\"output\":\"line 1\\n\\nline 2\",\"finished_at\":\"2026-11-25T18:00:00Z\"}";
    assert_eq!(Outcome::parse(text), Some(outcome(false, "refused")));
    assert_eq!(Outcome::parse("{\"schema_version\":2,\"ok\":true}"), None);
    assert_eq!(Outcome::parse("not json"), None);
}

#[test]
fn a_refused_upgrade_explains_and_offers_the_manual_command_only_when_the_package_is_there() {
    let (title, lines) = outcome_text(&outcome(false, "refused"), "0.1.11");
    assert_eq!(title, "升级没有完成");
    assert!(lines[0].0.starts_with("安装器拒绝了这次升级"));
    assert!(lines[0].0.contains("v0.1.11"));
    // The package directory does not exist here, so no command to rerun it.
    assert!(
        !lines
            .iter()
            .any(|(text, _)| text.contains("wsl-proxy-installer.exe"))
    );
    assert_eq!(lines.last().unwrap(), &("line 1\nline 2".to_owned(), true));
    let (_, lines) = outcome_text(&outcome(false, "failed"), "0.1.11");
    assert!(lines[0].0.starts_with("升级助手未能完成所有步骤"));
    assert!(!lines[0].0.contains("没有改动"));
}

#[test]
fn an_interrupted_upgrade_gives_the_recover_command() {
    let (title, lines) = outcome_text(&outcome(false, "interrupted"), "0.1.11");
    assert!(title.contains("中断"));
    assert_eq!(
        lines[1],
        (
            r"& 'C:\Users\Tester\AppData\Local\WSLProxyLab\updates\0.1.12\package\wsl-proxy-installer.exe' recover --source 'C:\Users\Tester\AppData\Local\WSLProxyLab\updates\0.1.12\package' --install-dir 'C:\Users\Tester\AppData\Local\Programs\WslProxy'".to_owned(),
            true
        )
    );
}

#[test]
fn a_reported_install_of_another_version_is_not_shown_as_success() {
    let (title, lines) = outcome_text(&outcome(true, "installed"), "0.1.11");
    assert_eq!(title, "升级结果和当前版本不一致");
    assert!(lines[0].0.contains("v0.1.12") && lines[0].0.contains("v0.1.11"));
}

#[test]
fn only_the_last_lines_of_the_installer_output_are_shown() {
    let mut long = outcome(false, "refused");
    long.output = (1..=30)
        .map(|n| format!("line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let (_, lines) = outcome_text(&long, "0.1.11");
    let shown = &lines.last().unwrap().0;
    assert_eq!(shown.lines().count(), OUTPUT_LINES);
    assert!(shown.starts_with("line 19") && shown.ends_with("line 30"));
}

#[test]
fn paths_compare_without_case_or_trailing_separators() {
    assert!(overlaps(
        Path::new(r"C:\Apps\WslProxy\"),
        Path::new(r"c:\apps\wslproxy")
    ));
    assert!(overlaps(
        Path::new(r"C:\Apps\WslProxy\updates"),
        Path::new(r"C:\apps\wslproxy")
    ));
    assert!(overlaps(
        Path::new(r"C:\Apps"),
        Path::new(r"C:\Apps\WslProxy")
    ));
    assert!(!overlaps(
        Path::new(r"C:\Apps\WslProxy2"),
        Path::new(r"C:\Apps\WslProxy")
    ));
}

#[test]
fn the_program_must_not_live_inside_the_update_cache() {
    let cache = updates_dir().unwrap();
    for directory in [
        cache.clone(),
        cache.join("portable"),
        cache.parent().unwrap().to_owned(),
    ] {
        assert!(check_target(directory, None).unwrap_err().contains("重叠"));
    }
}

#[test]
fn a_portable_copy_is_checked_before_confirmation_and_again_after_download() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("wsl-proxy-ui-{}-{nonce}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let mut files = Vec::new();
    for name in [
        "wsl-proxyctl.exe",
        "wsl-proxy-desktop.exe",
        "wsl-proxy-installer.exe",
        "USAGE.txt",
        "BUILD-RECORD.json",
        "Cargo.lock",
        "THIRD-PARTY-NOTICES.json",
    ] {
        let path = dir.join(name);
        fs::write(&path, name).unwrap();
        files.push(serde_json::json!({
            "path": name, "size": name.len(), "sha256": file_sha256(&path).unwrap(),
        }));
    }
    let manifest = serde_json::json!({
        "schema_version": 1, "product":"wsl-proxy", "version":env!("CARGO_PKG_VERSION"),
        "target":"x86_64-pc-windows-msvc", "architecture":"x64", "kind":"release-candidate",
        "payload": {
            "backend":"wsl-proxyctl.exe", "desktop":"wsl-proxy-desktop.exe",
            "installer":"wsl-proxy-installer.exe"
        },
        "files":files, "verification":{}, "licenses":{}
    });
    fs::write(dir.join("release.json"), manifest.to_string()).unwrap();
    fs::write(dir.join("desktop.sqlite"), b"test settings").unwrap();
    // 不读取注册表，也不消费用户目录里的上一次升级结果。
    let mut updater = Updater::initialize(false, None);
    let mut check = |package: Option<Downloaded>| {
        updater.verify_target(dir.clone(), package);
        assert!(updater.busy());
        let Event::TargetChecked(result) = updater
            .events
            .recv_timeout(Duration::from_secs(15))
            .unwrap()
        else {
            panic!("expected a directory check");
        };
        result
    };
    let CheckedTarget::Confirm(confirmed) = check(None).unwrap() else {
        panic!("must confirm before upgrading");
    };
    assert_eq!(confirmed, dir);
    let installer = dir.join("wsl-proxy-installer.exe");
    let package = Downloaded {
        path: dir.with_extension("zip"),
        sha256: "a".repeat(64),
    };
    fs::write(&installer, b"changed").unwrap();
    assert!(check(Some(package.clone())).is_err());
    fs::write(&installer, "wsl-proxy-installer.exe").unwrap();
    let CheckedTarget::Install(verified) = check(Some(package.clone())).unwrap() else {
        panic!("must hand off a verified download");
    };
    assert_eq!(verified.directory, dir);
    assert_eq!(verified.downloaded, package);
    for path in [&installer, &dir.join("release.json")] {
        assert!(fs::OpenOptions::new().write(true).open(path).is_err());
    }
    drop(verified);
    fs::OpenOptions::new().write(true).open(&installer).unwrap();
    assert_eq!(
        fs::read(dir.join("desktop.sqlite")).unwrap(),
        b"test settings"
    );
    assert!(!dir.join(".wsl-proxy-install.json").exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn sizes_are_shown_in_megabytes() {
    assert_eq!(megabytes(43_189_826), "41.2 MB");
    assert_eq!(megabytes(0), "0.0 MB");
}

#[test]
fn update_errors_read_as_chinese_with_the_detail_kept() {
    assert!(describe(&UpdateError::RateLimited).contains("60 次"));
    assert!(describe(&UpdateError::Checksum).contains("SHA-256"));
    assert!(
        describe(&UpdateError::Network("direct: timed out".into())).contains("direct: timed out")
    );
}
