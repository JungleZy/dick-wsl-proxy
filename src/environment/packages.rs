//! 在环境里升级软件包：以 root 运行 `apt-get update` 再 `apt-get -y upgrade`，
//! 和用户在里面敲 `sudo apt update && sudo apt upgrade -y` 一样，只是不用密码、
//! 不会停下来问配置文件怎么处理（保留现有的）。
//!
//! apt 的机读进度（`APT::Status-Fd`）一边跑一边读出来，换算成整体百分比写进环境
//! 进度文件，桌面端照读新建、编辑环境进度的方式读它。apt 自己的输出写进发行版里的
//! `/var/log/wsl-proxy-upgrade.log`，不经 wsl.exe 传回来，免得一次大升级超过输出上限、
//! 在 dpkg 半路被掐断。

use serde_json::{Value, json};

use crate::host;

/// 大升级要下载、解包几百个包（实测一个环境 40 个包、下载 800 MB 多）。到点会结束
/// apt，若正在安装，dpkg 会停在半路，所以给得很宽：最多等 2 小时。
const DEADLINE: std::time::Duration = std::time::Duration::from_secs(2 * 60 * 60);

/// 每行进度只在整数百分比变了时才打一行（`awk` 去重），一次升级最多几百行。
/// apt 的标准输入接 `/dev/null`：脚本本身是从 `sh -s` 的标准输入读进来的，
/// 不能被 apt 或 dpkg 吃掉。
const SCRIPT: &str = r#"
if ! command -v apt-get >/dev/null 2>&1; then echo wpl-upgrade:no_apt; exit 0; fi
export DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=a
log=/var/log/wsl-proxy-upgrade.log
: 2>/dev/null >"$log" || log=/tmp/wsl-proxy-upgrade.log
rc="${TMPDIR:-/tmp}/wpl-upgrade.$$"
step() {
    name=$1; shift
    { apt-get -o APT::Status-Fd=3 -o DPkg::Lock::Timeout=120 "$@" 3>&1 >>"$log" 2>&1 </dev/null; echo $? >"$rc"; } \
        | awk -F: -v step="$name" '($1=="dlstatus"||$1=="pmstatus"){p=int($3); if(!($1 in last)||p!=last[$1]){last[$1]=p; d=$4; for(i=5;i<=NF;i++)d=d":"$i; print "wpl-progress:" step ":" $1 ":" p ":" d; fflush()}}'
    code=$(cat "$rc" 2>/dev/null); rm -f "$rc"
    [ "$code" = 0 ]
}
fail() {
    tail -n 5 "$log" | tr -cd '[:print:]\n' | cut -c1-200
    echo "wpl-upgrade:failed:$1"
    exit 0
}
step update update || fail update
step upgrade -y -o Dpkg::Options::=--force-confdef -o Dpkg::Options::=--force-confold upgrade || fail upgrade
echo "wpl-upgrade:done:$(grep -c '^Setting up ' "$log")"
"#;

/// 一行进度换算成整体进度：更新软件源占 0–20%，下载软件包 20–50%，安装 50–99%。
/// 不是进度行时返回 `None`。
fn progress(line: &str) -> Option<(u8, &'static str, String)> {
    let rest = line.trim().strip_prefix("wpl-progress:")?;
    let mut parts = rest.splitn(4, ':');
    let step = parts.next()?;
    let kind = parts.next()?;
    let percent: u32 = parts.next()?.parse::<u32>().ok()?.min(100);
    let detail: String = parts
        .next()
        .unwrap_or("")
        .trim()
        .chars()
        .take(120)
        .collect();
    let (base, span, stage) = match (step, kind) {
        ("update", _) => (0, 20, "更新软件源"),
        ("upgrade", "dlstatus") => (20, 30, "下载软件包"),
        ("upgrade", "pmstatus") => (50, 49, "安装软件包"),
        _ => return None,
    };
    Some(((base + span * percent / 100) as u8, stage, detail))
}

/// 脚本最后一行说明结果；前面几行是失败时 apt 日志的最后几行。
fn outcome(output: &str) -> Result<Value, String> {
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("wpl-progress:"))
        .collect();
    let Some(last) = lines.last() else {
        return Err("environment_upgrade_unverified".into());
    };
    if *last == "wpl-upgrade:no_apt" {
        return Err("environment_upgrade_requires_apt".into());
    }
    if let Some(count) = last.strip_prefix("wpl-upgrade:done:") {
        return Ok(json!({"upgraded": count.parse::<u64>().unwrap_or(0)}));
    }
    if let Some(step) = last.strip_prefix("wpl-upgrade:failed:") {
        let tail = lines[..lines.len() - 1].join(" / ");
        return Err(format!("environment_upgrade_failed:{step}:{tail}"));
    }
    Err("environment_upgrade_unverified".into())
}

pub(crate) fn upgrade(key: &str) -> Result<Value, String> {
    let distro = super::locate(key)?;
    let name = distro.name.clone();
    super::write_progress(&name, "update", 0, "更新软件源", "正在运行 apt-get update");
    let mut last = None;
    let result = host::guest_script_observed(&distro, SCRIPT, DEADLINE, &mut |line| {
        if let Some(step) = progress(line)
            && last.as_ref() != Some(&step)
        {
            super::write_progress(&name, "upgrade", step.0, step.1, &step.2);
            last = Some(step);
        }
    });
    super::clear_progress(&name);
    let mut view =
        outcome(&result.map_err(|error| format!("environment_upgrade_failed:run:{error}"))?)?;
    view["name"] = json!(name);
    Ok(view)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_apt_status_onto_one_bar() {
        assert_eq!(
            progress("wpl-progress:update:dlstatus:50:Retrieving file 3 of 6"),
            Some((10, "更新软件源", "Retrieving file 3 of 6".into()))
        );
        assert_eq!(
            progress("wpl-progress:upgrade:dlstatus:100:Retrieving file 9 of 9").map(|p| p.0),
            Some(50)
        );
        assert_eq!(
            progress("wpl-progress:upgrade:pmstatus:100:Installed libc6:amd64"),
            Some((99, "安装软件包", "Installed libc6:amd64".into()))
        );
        assert_eq!(progress("Reading package lists..."), None);
        assert_eq!(progress("wpl-progress:upgrade:pmerror:3:x"), None);
    }

    #[test]
    fn reports_only_what_the_last_line_says() {
        assert_eq!(
            outcome("wpl-progress:update:dlstatus:1:x\nwpl-upgrade:done:12\n").unwrap(),
            json!({"upgraded": 12})
        );
        assert_eq!(
            outcome("wpl-upgrade:no_apt").unwrap_err(),
            "environment_upgrade_requires_apt"
        );
        assert_eq!(
            outcome("E: Could not get lock\nwpl-upgrade:failed:update\n").unwrap_err(),
            "environment_upgrade_failed:update:E: Could not get lock"
        );
        assert_eq!(
            outcome("wpl-progress:update:dlstatus:1:x\n").unwrap_err(),
            "environment_upgrade_unverified"
        );
    }

    #[test]
    fn the_script_keeps_apt_off_the_script_input() {
        assert!(SCRIPT.contains("</dev/null"));
        assert!(SCRIPT.contains("--force-confold"));
        assert!(!SCRIPT.contains('\r'));
    }
}
