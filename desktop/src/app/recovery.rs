//! 多个环境同时接管时的总状态，以及「需要恢复」的原因（决策 44）。
//!
//! 凡是显示一个总状态的地方（底栏、DNS、连接页 UDP、托盘、状态岛）都取全部环境里
//! 最坏的一个，免得需要恢复的环境藏在另一个正常接管的环境后面。

use serde_json::Value;

/// 全部环境里最坏的阶段：需要恢复 > 后台状态未确认 > 诊断转发 > 接管中 > 未接管。
/// 状态没确认时会话列表不可信，一律是 `unknown`；后台报了不认识的阶段也算未确认。
pub(crate) fn worst_phase(status_valid: bool, sessions: &[Value]) -> &'static str {
    if !status_valid {
        return "unknown";
    }
    let rank = |phase: &str| match phase {
        "recovery_required" => 4,
        "forwarding_scoped" => 2,
        "forwarding_managed" => 1,
        "idle" => 0,
        _ => 3,
    };
    let worst = sessions
        .iter()
        .map(|session| session["phase"].as_str().unwrap_or(""))
        .max_by_key(|phase| rank(phase))
        .map_or(0, rank);
    match worst {
        4 => "recovery_required",
        3 => "unknown",
        2 => "forwarding_scoped",
        1 => "forwarding_managed",
        _ => "idle",
    }
}

/// 一个需要恢复的环境为什么需要恢复。`short` 是结论，放在窄地方（首页卡片、
/// 状态岛、托盘）；`full` 以同一个结论开头，再写清原因和下一步。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Reason {
    pub(crate) short: String,
    pub(crate) full: String,
}

/// 后台会话的原因；不是需要恢复的会话返回 `None`。措辞和后台运行日志一致。
pub(crate) fn reason(session: &Value) -> Option<Reason> {
    if session["phase"] != "recovery_required" {
        return None;
    }
    if session["target_registered"] == false {
        return Some(Reason {
            short: "已从 WSL 注销".to_owned(),
            full: "已从 WSL 注销：这个环境已不在 WSL 注册表里，只能放弃本次接管记录。".to_owned(),
        });
    }
    Some(reason_of(
        session["issue"].as_str().unwrap_or(""),
        block_state(&session["protection_check"]["fallback_block"]),
    ))
}

/// 后台在目标里断网的结果（决策 33）：`installed`、`failed`、`target_stopped`，
/// 还没断过时为 `None`。断网时记下了目标的 Docker 网络，容器转发出去的也一并丢弃，
/// 这种情况单独算 `installed_with_containers`。
fn block_state(block: &Value) -> Option<&str> {
    match block["state"].as_str() {
        Some("installed")
            if block["bridges"]
                .as_array()
                .is_some_and(|bridges| !bridges.is_empty()) =>
        {
            Some("installed_with_containers")
        }
        state => state,
    }
}

fn reason_of(issue: &str, block: Option<&str>) -> Reason {
    let make = |short: &str, detail: String| Reason {
        short: short.to_owned(),
        full: format!("{short}：{detail}"),
    };
    if issue.starts_with("managed_install_unverified:container_networks_unavailable") {
        return make(
            "容器可能直连",
            "读不出目标里 Docker 的网络，目标本机的流量已阻断，但目标的容器没有被拦住。请停止接管并恢复直连，确认 Docker 正常后再启动。".to_owned(),
        );
    }
    let cause = match issue.strip_prefix("protection_lost: ") {
        Some(lost) => match lost.split(':').next().unwrap_or("") {
            "restarted" => "目标发行版或 WSL 重启过，本次接管的规则已不再生效",
            "rules_incomplete" | "rules_missing" => "目标里本次接管的规则已缺失或不完整",
            "environment_changed" => "目标的环境变了，无法再确认本次接管覆盖它的全部流量",
            _ => "无法再确认本次接管仍然有效",
        },
        // 后台重新启动后接手的记录：规则已经不在了才会断网。
        None if block.is_some() => "上次接管没有正常结束，本次接管的规则已失效",
        None if issue.is_empty() => {
            return make("上次接管没有正常结束", "请停止接管并恢复直连。".to_owned());
        }
        // 启动时就绪探测没通过、转发出了故障这类：后台的错误说明已经写清楚了。
        None => {
            let detail = super::backend::humanize_error(issue);
            return make("接管没有就绪", detail);
        }
    };
    let then = "请停止接管并恢复直连，再重新启动接管。";
    match block {
        Some("installed_with_containers") => make(
            "规则失效，已断网",
            format!(
                "{cause}。已在目标里断网：目标本机进程的新连接一律丢弃，目标的 Docker 容器转发出去的也一并丢弃（接管期间没见过的网络除外）。{then}"
            ),
        ),
        Some("installed") => make(
            "已断网，容器可能直连",
            format!(
                "{cause}。已在目标里断网：目标本机进程的新连接一律丢弃，但没有记下目标的 Docker 网络，若目标里有容器，它们可能直连。{then}"
            ),
        ),
        Some("failed") => make(
            "断网失败，可能直连",
            format!("{cause}，在目标里断网没有成功，新连接可能直连。{then}"),
        ),
        Some("target_stopped") => make(
            "目标未运行，再启动后可能直连",
            format!(
                "{cause}。目标现在没有运行；它再启动后，要等下一轮核对（最长约 30 秒）才会在里面断网，此前新连接可能直连。{then}"
            ),
        ),
        _ => make(
            "规则失效，可能直连",
            format!("{cause}，新连接可能已不经代理。{then}"),
        ),
    }
}

/// 多个需要恢复的环境合成一句，给托盘悬停和状态岛的说明行：
/// 一个时「名字：结论」，多个时各环境的结论用「；」连起来。
pub(crate) fn summary(sessions: &[&Value], name: impl Fn(&Value) -> String) -> Option<String> {
    let parts: Vec<String> = sessions
        .iter()
        .filter_map(|session| reason(session).map(|reason| (name(session), reason)))
        .map(|(name, reason)| format!("{name}：{}", reason.short))
        .collect();
    (!parts.is_empty()).then(|| parts.join("；"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_worst_phase_wins() {
        let sessions = |phases: &[&str]| -> Vec<Value> {
            phases.iter().map(|phase| json!({"phase": phase})).collect()
        };
        assert_eq!(
            worst_phase(false, &sessions(&["recovery_required"])),
            "unknown"
        );
        assert_eq!(worst_phase(true, &[]), "idle");
        assert_eq!(
            worst_phase(
                true,
                &sessions(&["forwarding_managed", "recovery_required"])
            ),
            "recovery_required"
        );
        assert_eq!(
            worst_phase(
                true,
                &sessions(&["forwarding_managed", "forwarding_scoped"])
            ),
            "forwarding_scoped"
        );
        assert_eq!(
            worst_phase(true, &sessions(&["idle", "forwarding_managed"])),
            "forwarding_managed"
        );
        assert_eq!(
            worst_phase(true, &sessions(&["forwarding_scoped", "something_new"])),
            "unknown"
        );
    }

    #[test]
    fn puts_the_conclusion_first() {
        let lost = "protection_lost: restarted: the target or the WSL VM restarted; this takeover's rules no longer apply";
        let session = |issue: &str, block: Value| {
            json!({
                "phase": "recovery_required",
                "issue": issue,
                "protection_check": {"fallback_block": block},
            })
        };
        let failed = reason(&session(lost, json!({"state": "failed"}))).unwrap();
        assert_eq!(failed.short, "断网失败，可能直连");
        assert!(
            failed
                .full
                .starts_with("断网失败，可能直连：目标发行版或 WSL 重启过")
        );
        let covered = reason(&session(
            lost,
            json!({"state": "installed", "bridges": ["docker0"]}),
        ))
        .unwrap();
        assert_eq!(covered.short, "规则失效，已断网");
        assert!(covered.full.contains("容器转发出去的也一并丢弃"));
        let uncovered =
            reason(&session(lost, json!({"state": "installed", "bridges": []}))).unwrap();
        assert_eq!(uncovered.short, "已断网，容器可能直连");
        assert_eq!(
            reason(&session(lost, Value::Null)).unwrap().short,
            "规则失效，可能直连"
        );
        assert_eq!(
            reason(&session(lost, json!({"state": "target_stopped"})))
                .unwrap()
                .short,
            "目标未运行，再启动后可能直连"
        );
        assert_eq!(
            reason(&session("", Value::Null)).unwrap().full,
            "上次接管没有正常结束：请停止接管并恢复直连。"
        );
        assert!(
            reason(&session("", json!({"state": "installed"})))
                .unwrap()
                .full
                .contains("上次接管没有正常结束，本次接管的规则已失效。已在目标里断网")
        );
        assert_eq!(
            reason(&session(
                "managed_install_unverified:container_networks_unavailable:install:docker_networks_unavailable",
                Value::Null
            ))
            .unwrap()
            .short,
            "容器可能直连"
        );
        assert_eq!(
            reason(&session("managed_readiness_failed: dns", Value::Null))
                .unwrap()
                .short,
            "接管没有就绪"
        );
    }

    #[test]
    fn a_deregistered_environment_can_only_be_abandoned() {
        let gone = json!({"phase": "recovery_required", "target_registered": false});
        assert_eq!(reason(&gone).unwrap().short, "已从 WSL 注销");
        assert_eq!(reason(&json!({"phase": "forwarding_managed"})), None);
    }

    #[test]
    fn sums_up_several_environments() {
        let a = json!({"phase": "recovery_required", "issue": "", "name": "A"});
        let b = json!({"phase": "forwarding_managed", "name": "B"});
        let c = json!({"phase": "recovery_required", "target_registered": false, "name": "C"});
        let name = |session: &Value| session["name"].as_str().unwrap().to_owned();
        assert_eq!(
            summary(&[&a, &b, &c], name).as_deref(),
            Some("A：上次接管没有正常结束；C：已从 WSL 注销")
        );
        assert_eq!(summary(&[&b], name), None);
    }
}
