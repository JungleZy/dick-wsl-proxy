use super::{Instant, Line, Value};
use std::{
    io::Write,
    os::windows::process::CommandExt,
    process::{Command, Stdio},
    time::Duration,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
use wsl_proxyctl::hyperv_desktop::catalog;

pub(super) fn run(line: &Line) -> Option<Value> {
    let mut child = Command::new(crate::app::backend::hyperv_controller().ok()?)
        .arg("hyperv")
        .arg("--root")
        .arg(catalog::pool().ok()?)
        .arg("check-residence")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let wrote = child.stdin.take().is_some_and(|mut pipe| {
        serde_json::to_writer(&mut pipe, line).is_ok() && pipe.flush().is_ok()
    });
    let start = Instant::now();
    while wrote && start.elapsed() < Duration::from_secs(130) {
        match child.try_wait() {
            Ok(Some(_)) => {
                let output = child.wait_with_output().ok()?;
                if !output.status.success() {
                    return None;
                }
                return output.stdout.split(|b| *b == b'\n').find_map(|part| {
                    let v: Value = serde_json::from_slice(part).ok()?;
                    (v["step"] == "residence" && v["result"].is_object())
                        .then(|| v["result"].clone())
                });
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

pub(super) fn outcome(r: &Value) -> (&'static str, bool) {
    let s = match r["error"].as_str() {
        Some("controller") => "检测未完成，请检查 Hyper-V 组件版本或稍后重试",
        Some("policy") => "无法载入代理或网络策略，请检查配置",
        Some("residential_unresolved") => "无法解析代理服务器地址",
        Some("residential_unreachable") => "无法连接代理服务器",
        Some("residential_auth_rejected") => "代理认证被拒绝，请检查账号和密码",
        Some("residential_connect_rejected") => "代理已响应，但拒绝连接上游",
        Some(
            "residential_speaks_http"
            | "residential_speaks_socks5"
            | "residential_not_http"
            | "residential_method_rejected",
        ) => "代理握手失败，请检查协议与认证方式",
        Some("exit") => "代理连接通过，公网出口或时区未核实",
        None if r["ip"].is_string() && r["timezone"].is_string() && r["path"].is_string() => {
            return match r["udp"].as_str() {
                Some("different") => ("已连通，UDP 与 HTTPS 出口不同", true),
                _ => ("代理认证与 HTTPS 出口核验通过", false),
            };
        }
        _ => "检测未完成，请检查代理配置",
    };
    (s, true)
}

pub(super) fn udp(r: &Value) -> &'static str {
    match r["udp"].as_str() {
        Some("http") => "HTTP 不支持",
        Some("rejected") => "代理拒绝 UDP 协商",
        Some("verified") => "已验证收发",
        Some("different") => "已收发，出口不同",
        Some("associated") => "协商通过，收发未核实",
        Some("unknown") => "协商未通过",
        _ => "未检测",
    }
}
