// 升级前的判断、结果说明和原生安装器交接测试。
// 不用 `use super::*`：那会把 gpui 的 `test` 宏一起引进来，顶掉标准的 `#[test]`。
use std::path::Path;

use wsl_proxyctl::update::UpdateError;

use super::{
    OUTPUT_LINES, Outcome, describe, megabytes, outcome_text, overlaps, same_path, upgrade_blocker,
};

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
    assert!(lines[0].0.starts_with("升级在运行安装器之前就停下了"));
}

#[test]
fn an_interrupted_upgrade_gives_the_recover_command() {
    let (title, lines) = outcome_text(&outcome(false, "interrupted"), "0.1.11");
    assert!(title.contains("中断"));
    assert_eq!(
        lines[1],
        (
            r"'C:\Users\Tester\AppData\Local\WSLProxyLab\updates\0.1.12\package\wsl-proxy-installer.exe' recover --source 'C:\Users\Tester\AppData\Local\WSLProxyLab\updates\0.1.12\package' --install-dir 'C:\Users\Tester\AppData\Local\Programs\WslProxy'".to_owned(),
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
    assert!(same_path(
        Path::new(r"C:\Apps\WslProxy\"),
        Path::new(r"c:\apps\wslproxy")
    ));
    assert!(!same_path(
        Path::new(r"C:\Apps\WslProxy2"),
        Path::new(r"C:\Apps\WslProxy")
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
