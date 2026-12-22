//! One disposable host-side check. No VM owner, guest link, ingress, WSL
//! controller or guest DNS ledger is opened for an address-book probe.
use super::{
    Protocol, Registration, Runtime, UdpReadiness, create, desktop, desktop_store, event, timezone,
};
use serde_json::{Value, json};
use std::{io::Read, time::Instant};

pub(super) fn execute() -> Result<(), String> {
    let mut data = Vec::new();
    std::io::stdin()
        .take(8193)
        .read_to_end(&mut data)
        .map_err(|_| "vm_proxy_invalid")?;
    let result = if data.len() > 8192 {
        Err("vm_proxy_invalid".into())
    } else {
        check(&data)
    };
    event(
        "residence",
        result.unwrap_or_else(|_| json!({"error":"policy"})),
    );
    Ok(())
}

fn elapsed(start: Instant) -> u64 {
    (start.elapsed().as_millis() as u64).max(1)
}

fn check(data: &[u8]) -> Result<Value, String> {
    let settings: desktop_store::ResidentialSettings =
        serde_json::from_slice(data).map_err(|_| "vm_proxy_invalid")?;
    let path = match create::installed_policy()? {
        Some(p) => p,
        None => create::common_policy()?,
    };
    let mut policy = Registration::residential_policy(&path, &settings)?;
    policy.enable_vm_udp_recovery();
    let start = Instant::now();
    if let Err(reason) = policy.probe_vm_transport() {
        return Ok(json!({"error":reason,"connect_ms":elapsed(start)}));
    }
    let mut report = json!({"connect_ms":elapsed(start),"path":policy.residential_path()});
    let dir = desktop::directory()?.join("residence-probe");
    let runtime = Runtime::for_vm(policy, &dir)?;
    let start = Instant::now();
    match timezone::exit_info(&runtime) {
        Ok(info) if info.ip.is_some() => {
            report["ip"] = json!(info.ip);
            report["country"] = json!(info.country);
            report["timezone"] = json!(info.timezone);
            report["exit_ms"] = json!(elapsed(start));
        }
        _ => report["error"] = json!("exit"),
    }
    report["udp"] = json!(if settings.protocol == Protocol::Http {
        "http"
    } else {
        udp(&runtime, report["ip"].as_str())
    });
    Ok(report)
}

fn udp(runtime: &Runtime, exit: Option<&str>) -> &'static str {
    let mut log = Vec::new();
    if !runtime.startup_udp(UdpReadiness::ProvisionedVm(&mut log)) {
        return if log.last().is_some_and(|a| a.residential_refused()) {
            "rejected"
        } else {
            "unknown"
        };
    }
    // ASSOCIATE alone is insufficient. A matching STUN transaction proves
    // a datagram came back through this proxy. Never open a direct socket.
    match crate::managed::stun::mapped_address(runtime) {
        Some(ip) if exit.is_some_and(|text| text != ip.to_string()) => "different",
        Some(_) => "verified",
        None => "associated",
    }
}
