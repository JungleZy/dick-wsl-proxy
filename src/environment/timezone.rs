//! With the deny-only startup guard in place, the target's timezone is set to
//! where the residential exit is, and only that distribution is restarted, so
//! every process in it starts again with that timezone. A failed step refuses
//! the takeover; the timezone is never restored when the takeover stops.

use crate::host;
use crate::managed::Runtime;
use crate::{kernel, plan::Plan};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};
use std::time::{Duration, Instant};

/// Answers with the caller's public IP facts, including an IANA timezone.
const LOOKUP_HOST: &str = "my.ippure.com";
const LOOKUP_PATH: &str = "/v1/info";
/// Asked only after `LOOKUP_HOST` failed twice: its Cloudflare trace names the
/// exit, and its risk lookup gives that address's IANA timezone.
const FALLBACK_HOST: &str = "ip.net.coffee";
const FALLBACK_TRACE_PATH: &str = "/cdn-cgi/trace";
const FALLBACK_RISK_PATH: &str = "/api/iprisk/";
/// How often `LOOKUP_HOST` is asked before the fallback.
const LOOKUP_ATTEMPTS: usize = 2;
/// One attempt, from the moment the chain is up to the last byte of every
/// answer it needs (the chain dial keeps its own limits).
const ATTEMPT_DEADLINE: Duration = Duration::from_secs(20);
/// All attempts together; the start request also has to restart the target
/// within the desktop's response deadline.
const LOOKUP_BUDGET: Duration = Duration::from_secs(60);
const MAX_RESPONSE: usize = 64 * 1024;
const APPLY_DEADLINE: Duration = Duration::from_secs(30);
const TERMINATE_DEADLINE: Duration = Duration::from_secs(30);
/// The whole wait for the restarted target, including systemd's own limit.
const BOOT_DEADLINE: Duration = Duration::from_secs(75);

/// What the lookup through the two hops found: the timezone the takeover
/// needs, and the residential exit the service saw.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ExitInfo {
    pub(crate) timezone: String,
    /// The exit's IPv4 address, when the answer carried one.
    pub(crate) ip: Option<Ipv4Addr>,
    /// Two ASCII letters, or empty, as the guest exit probe reports it.
    pub(crate) country: String,
}

/// Looks the residential exit's timezone up through the two hops, writes it
/// into the target together with `[time] useWindowsTimezone=false` (otherwise
/// WSL puts the Windows timezone back at the next start), then restarts only
/// the target and waits for its boot to settle. Returns what the lookup found.
pub(crate) fn sync_and_restart(
    runtime: &Runtime,
    owner: &Plan,
) -> Result<(ExitInfo, Plan), String> {
    let exit = exit_info(runtime)?;
    let reboot = set_and_restart(owner, &exit.timezone)?;
    Ok((exit, reboot))
}

fn set_and_restart(owner: &Plan, timezone: &str) -> Result<Plan, String> {
    let target = &owner.target;
    host::guest_script_with_timeout(target, &apply_script(timezone)?, APPLY_DEADLINE)
        .map_err(|error| format!("timezone_apply_failed: {}", host::failure_tail(&error)))
        .and_then(|output| match output.trim() {
            "ok" => Ok(()),
            _ => Err("timezone_apply_failed: unexpected guest output".to_string()),
        })?;
    if !host::distributions()?.contains(target) {
        return Err("startup_target_registration_changed".into());
    }
    host::wsl_command(
        &["--terminate".into(), target.name.clone()],
        None,
        TERMINATE_DEADLINE,
    )
    .map_err(|error| format!("target_restart_failed: {}", host::failure_tail(&error)))?;
    // --system enters the selected cgroup before its workload PID 1.
    // Block there too, even if the systemd unit is delayed or damaged.
    let mut reboot = kernel::early::snapshot(
        target,
        std::num::NonZeroU16::new(owner.ingress.port()).ok_or("zero_ingress")?,
    )?;
    reboot.cookie = owner.cookie;
    kernel::early::arm(&reboot)?;
    // Starting it again here, not in the next probe, keeps a slow boot out of
    // the takeover's own short guest deadlines.
    host::guest_script_with_timeout(target, BOOT_WAIT, BOOT_DEADLINE)
        .map_err(|error| format!("target_restart_failed: {}", host::failure_tail(&error)))?;
    // Check the effective timezone and command lookup as the default user
    // after WSL has had a chance to apply its own startup settings.
    let check = query_setup(timezone, true);
    let output = host::user_script_with_timeout(target, &check, APPLY_DEADLINE)
        .map_err(|error| format!("timezone_verify_failed: {}", host::failure_tail(&error)))?;
    if output.trim() != "ok" {
        return Err("timezone_verify_failed: unexpected guest output".into());
    }
    Ok(reboot)
}

/// Waits for systemd to finish booting, if the target runs it. A degraded or
/// slow boot is not an error here; the takeover's preflight judges the guest.
const BOOT_WAIT: &str = "if command -v systemctl >/dev/null 2>&1; then
    timeout 60 systemctl is-system-running --wait >/dev/null 2>&1 || true
fi
echo ok
";

/// Asks `LOOKUP_HOST` up to `LOOKUP_ATTEMPTS` times, then `FALLBACK_HOST`,
/// all through the two hops. The first answer with a valid timezone wins; when
/// none does, the error names every attempt's failure.
pub(crate) fn exit_info(runtime: &Runtime) -> Result<ExitInfo, String> {
    // Asked directly, the service would report the Windows address instead.
    if runtime.policy.allows_domain(LOOKUP_HOST) {
        return Err("timezone_lookup_domain_is_direct".into());
    }
    let budget = Instant::now() + LOOKUP_BUDGET;
    let mut failures = Vec::new();
    for attempt in 0..LOOKUP_ATTEMPTS {
        let result = attempt_deadline(budget).and_then(|deadline| {
            let response = https_get(runtime, LOOKUP_HOST, LOOKUP_PATH, attempt, deadline)?;
            parse_info(&response)
        });
        match result {
            Ok(exit) => return Ok(exit),
            Err(error) => failures.push(format!("{LOOKUP_HOST} #{}: {error}", attempt + 1)),
        }
    }
    let fallback = if runtime.policy.allows_domain(FALLBACK_HOST) {
        Err("skipped: in the direct allowlist".to_string())
    } else {
        attempt_deadline(budget).and_then(|deadline| {
            let trace = https_get(runtime, FALLBACK_HOST, FALLBACK_TRACE_PATH, 0, deadline)?;
            let (ip, country) = parse_trace(&trace)?;
            let path = format!("{FALLBACK_RISK_PATH}{ip}");
            let risk = https_get(runtime, FALLBACK_HOST, &path, 0, deadline)?;
            parse_risk(&risk, ip, &country)
        })
    };
    match fallback {
        Ok(exit) => Ok(exit),
        Err(error) => {
            failures.push(format!("{FALLBACK_HOST}: {error}"));
            Err(format!("timezone_lookup_failed: {}", failures.join("; ")))
        }
    }
}

/// When the next attempt must be done by: its own deadline, cut short by the
/// whole lookup's budget.
fn attempt_deadline(budget: Instant) -> Result<Instant, String> {
    let now = Instant::now();
    if budget <= now {
        return Err("no time left".into());
    }
    Ok((now + ATTEMPT_DEADLINE).min(budget))
}

/// One `GET https://{host}{path}` through the two hops, without a client name,
/// returning the raw HTTP/1.1 response. A retry (`attempt` > 0) goes to the
/// next chainable address the name resolved to, when there is one.
fn https_get(
    runtime: &Runtime,
    host: &str,
    path: &str,
    attempt: usize,
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    let addresses: Vec<SocketAddrV4> = runtime
        .dns
        .resolve_ipv4(host)
        .map_err(|error| format!("resolve: {error}"))?
        .into_iter()
        .map(|ip| SocketAddrV4::new(ip, 443))
        .filter(|endpoint| {
            !runtime.policy.allows_ip(*endpoint.ip())
                && !runtime.policy.is_reserved_endpoint(*endpoint)
        })
        .collect();
    let address = *addresses
        .get(attempt % addresses.len().max(1))
        .ok_or("no chainable address")?;
    let remaining = |deadline: Instant| {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or_else(|| "timed out".to_string())
    };
    let stream = runtime
        .policy
        .chain(address)
        .map_err(|error| format!("chain: {error}"))?;
    let left = remaining(deadline)?;
    stream
        .set_read_timeout(Some(left))
        .and_then(|()| stream.set_write_timeout(Some(left)))
        .map_err(|error| format!("socket: {error}"))?;
    let mut builder = native_tls::TlsConnector::builder();
    builder.min_protocol_version(Some(native_tls::Protocol::Tlsv12));
    let connector = builder.build().map_err(|error| format!("tls: {error}"))?;
    let mut tls = connector
        .connect(host, stream)
        .map_err(|error| format!("tls: {error}"))?;
    // The same request the guest exit probe sends: no client name goes out.
    write!(
        tls,
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n"
    )
    .and_then(|()| tls.flush())
    .map_err(|error| format!("send: {error}"))?;
    let mut response = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        let left = remaining(deadline)?;
        tls.get_ref()
            .set_read_timeout(Some(left))
            .map_err(|error| format!("socket: {error}"))?;
        match tls.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                response.extend_from_slice(&buffer[..read]);
                if response.len() > MAX_RESPONSE {
                    return Err("response too large".into());
                }
            }
            // Some servers close without a TLS close_notify; a body that is
            // already complete is still usable, anything less is not.
            Err(_) if complete(&response) => break,
            Err(error) => return Err(format!("read: {error}")),
        }
    }
    Ok(response)
}

/// Whether `response` already holds a whole body by its Content-Length.
fn complete(response: &[u8]) -> bool {
    split_response(response)
        .ok()
        .and_then(|(headers, body)| content_length(&headers).map(|length| body.len() >= length))
        .unwrap_or(false)
}

fn split_response(response: &[u8]) -> Result<(String, &[u8]), String> {
    let end = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or("incomplete response")?;
    let headers = std::str::from_utf8(&response[..end])
        .map_err(|_| "non-ASCII headers")?
        .to_ascii_lowercase();
    Ok((headers, &response[end + 4..]))
}

fn content_length(headers: &str) -> Option<usize> {
    headers
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse().ok())
}

/// The body of a complete `200` response, unchunked; anything else is an error.
fn ok_body(response: &[u8]) -> Result<Vec<u8>, String> {
    let (headers, body) = split_response(response)?;
    let status = headers.lines().next().unwrap_or_default();
    if !status.starts_with("http/1.1 200 ") && !status.starts_with("http/1.0 200 ") {
        return Err(format!(
            "status {}",
            status.chars().take(32).collect::<String>()
        ));
    }
    if headers
        .lines()
        .any(|line| line.starts_with("transfer-encoding:") && line.contains("chunked"))
    {
        return dechunk(body);
    }
    match content_length(&headers) {
        Some(length) if body.len() >= length => Ok(body[..length].to_vec()),
        Some(_) => Err("truncated body".into()),
        None => Ok(body.to_vec()),
    }
}

/// A timezone from a lookup answer, validated as a zoneinfo name before it is
/// allowed anywhere near a guest script.
fn timezone_field(info: &serde_json::Value) -> Result<String, String> {
    let timezone = info["timezone"].as_str().ok_or("no timezone in response")?;
    if !super::valid_timezone(timezone) {
        return Err("invalid timezone name".into());
    }
    Ok(timezone.to_owned())
}

/// Two ASCII letters in upper case, or empty: the exit is only shown to the
/// user, so an odd country is left out rather than refusing the takeover.
fn country_code(code: Option<&str>) -> String {
    code.filter(|code| code.len() == 2 && code.bytes().all(|b| b.is_ascii_alphabetic()))
        .map(str::to_ascii_uppercase)
        .unwrap_or_default()
}

/// The timezone in a complete `/v1/info` response and the exit the service saw.
fn parse_info(response: &[u8]) -> Result<ExitInfo, String> {
    let body = ok_body(response)?;
    let info: serde_json::Value =
        serde_json::from_slice(&body).map_err(|_| "no timezone in response")?;
    Ok(ExitInfo {
        timezone: timezone_field(&info)?,
        ip: info["ip"].as_str().and_then(|ip| ip.parse().ok()),
        country: country_code(info["countryCode"].as_str()),
    })
}

/// The exit address and country in a Cloudflare `/cdn-cgi/trace` response.
/// The address goes into the next request's path, so only a parsed IP passes.
fn parse_trace(response: &[u8]) -> Result<(IpAddr, String), String> {
    let body = ok_body(response)?;
    let body = String::from_utf8_lossy(&body);
    let field = |name: &str| {
        body.lines()
            .find_map(|line| line.trim().strip_prefix(name)?.strip_prefix('='))
    };
    let ip = field("ip")
        .and_then(|ip| ip.parse().ok())
        .ok_or("no exit address in trace")?;
    Ok((ip, country_code(field("loc"))))
}

/// The timezone in a complete `/api/iprisk/{ip}` response about `ip`, the exit
/// the trace saw. An answer about another address is refused.
fn parse_risk(response: &[u8], ip: IpAddr, country: &str) -> Result<ExitInfo, String> {
    let body = ok_body(response)?;
    let info: serde_json::Value =
        serde_json::from_slice(&body).map_err(|_| "no timezone in response")?;
    if let Some(answered) = info["ip"].as_str()
        && answered.parse::<IpAddr>().ok() != Some(ip)
    {
        return Err("answer is about another address".into());
    }
    let timezone = timezone_field(&info)?;
    let country = match country_code(info["countryCode"].as_str()) {
        code if code.is_empty() => country.to_owned(),
        code => code,
    };
    Ok(ExitInfo {
        timezone,
        ip: match ip {
            IpAddr::V4(ip) => Some(ip),
            IpAddr::V6(_) => None,
        },
        country,
    })
}

fn dechunk(mut body: &[u8]) -> Result<Vec<u8>, String> {
    let malformed = || "malformed chunked body".to_string();
    let mut out = Vec::new();
    loop {
        let line_end = body
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or_else(malformed)?;
        let size = std::str::from_utf8(&body[..line_end]).map_err(|_| malformed())?;
        let size = size.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size, 16).map_err(|_| malformed())?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if body.len() < size + 2 || &body[size..size + 2] != b"\r\n" {
            return Err(malformed());
        }
        out.extend_from_slice(&body[..size]);
        body = &body[size + 2..];
    }
}

/// Windows ICU maps IANA names to Windows IDs. Unknown names may give a
/// successful status and an empty string. Never substitute the host default.
#[cfg(windows)]
fn windows_id(zone: &str) -> Option<String> {
    use windows_sys::Win32::Globalization::{U_ZERO_ERROR, ucal_getWindowsTimeZoneID};

    let input: Vec<u16> = zone.encode_utf16().collect();
    let mut output = [0u16; 128];
    let mut status = U_ZERO_ERROR;
    // SAFETY: lengths count UTF-16 units. Both buffers and the status word
    // remain valid for the entire synchronous call.
    let length = unsafe {
        ucal_getWindowsTimeZoneID(
            input.as_ptr(),
            input.len().try_into().ok()?,
            output.as_mut_ptr(),
            output.len() as i32,
            &mut status,
        )
    };
    if status > U_ZERO_ERROR || length <= 0 {
        return None;
    }
    String::from_utf16(output.get(..length as usize)?).ok()
}

#[cfg(not(windows))]
fn windows_id(_: &str) -> Option<String> {
    None
}

/// All arguments are quoted strings in a fixed, non-expanding here-document.
pub(super) fn query_setup(timezone: &str, verify: bool) -> String {
    let config = include_str!("../guest/time_config.py");
    let template = include_str!("../guest/time_query.py");
    let args = serde_json::json!([timezone, windows_id(timezone).unwrap_or_default(), template]);
    let check = if verify { "True" } else { "False" };
    let done = if verify { "print('ok')" } else { "" };
    format!(
        "/usr/bin/python3 -IS - <<'WPL_TIME'\n{config}\nconfigure(*{args}, verify={check})\n{done}\nWPL_TIME\n"
    )
}

/// Replace existing symlinks so we never write through one into zoneinfo.
pub(super) const WRITE_ZONE: &str = r#"ln -sfnT "$zone" /etc/localtime
zone_file=$(mktemp /etc/.wsl-proxy-timezone.XXXXXX)
trap 'rm -f "$zone_file"' EXIT
printf '%s\n' "$timezone" > "$zone_file"
chmod 0644 "$zone_file"
mv -fT "$zone_file" /etc/timezone
trap - EXIT"#;

fn apply_script(timezone: &str) -> Result<String, String> {
    // Only ASCII letters, digits and `/_+-.` pass: safe inside single quotes.
    if !super::valid_timezone(timezone) {
        return Err("timezone_lookup_failed: invalid timezone name".into());
    }
    let wsl_conf_set = super::WSL_CONF_SET;
    let commands = query_setup(timezone, false);
    let write_zone = WRITE_ZONE;
    Ok(format!(
        r#"set -eu
timezone='{timezone}'
zone="/usr/share/zoneinfo/$timezone"
{commands}
{wsl_conf_set}
{write_zone}
wsl_conf_set time useWindowsTimezone false
echo ok
"#
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(headers: &str, body: &str) -> Vec<u8> {
        format!("{headers}\r\n\r\n{body}").into_bytes()
    }

    #[test]
    fn reads_the_timezone_from_a_plain_or_chunked_answer() {
        let body = r#"{"ip":"192.0.2.8","timezone":"America/Chicago","city":"Kansas City"}"#;
        let plain = response(
            &format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}",
                body.len()
            ),
            body,
        );
        assert_eq!(
            parse_info(&plain).map(|exit| exit.timezone),
            Ok("America/Chicago".into())
        );
        assert!(complete(&plain));
        let chunked = response(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked",
            &format!(
                "10\r\n{}\r\n{:x}\r\n{}\r\n0\r\n\r\n",
                &body[..16],
                body.len() - 16,
                &body[16..]
            ),
        );
        assert_eq!(
            parse_info(&chunked).map(|exit| exit.timezone),
            Ok("America/Chicago".into())
        );
        let unframed = response("HTTP/1.0 200 OK", body);
        assert_eq!(
            parse_info(&unframed).map(|exit| exit.timezone),
            Ok("America/Chicago".into())
        );
        assert!(!complete(&unframed));
    }

    #[test]
    fn keeps_the_exit_it_saw_and_drops_an_odd_one_without_refusing() {
        let ok = |body: &str| parse_info(&response("HTTP/1.1 200 OK", body)).unwrap();
        assert_eq!(
            ok(r#"{"ip":"192.0.2.8","countryCode":"US","timezone":"America/Chicago"}"#),
            ExitInfo {
                timezone: "America/Chicago".into(),
                ip: Some(Ipv4Addr::new(192, 0, 2, 8)),
                country: "US".into(),
            }
        );
        // Only shown to the user: an exit it cannot read is left out, and the
        // timezone still counts.
        for body in [
            r#"{"ip":"2001:db8::8","countryCode":"USA","timezone":"America/Chicago"}"#,
            r#"{"ip":8,"countryCode":"U1","timezone":"America/Chicago"}"#,
            r#"{"timezone":"America/Chicago"}"#,
        ] {
            let exit = ok(body);
            assert_eq!(exit.timezone, "America/Chicago", "{body}");
            assert_eq!((exit.ip, exit.country.as_str()), (None, ""), "{body}");
        }
    }

    #[test]
    fn refuses_failures_and_names_that_are_not_zoneinfo_names() {
        let ok_headers = "HTTP/1.1 200 OK";
        for body in [
            r#"{"timezone":"../../etc/passwd"}"#,
            r#"{"timezone":"/etc/localtime"}"#,
            r#"{"timezone":"Asia/Shang'hai"}"#,
            r#"{"timezone":"America/Chicago; reboot"}"#,
            r#"{"timezone":""}"#,
            r#"{"ip":"192.0.2.8"}"#,
            "not json",
        ] {
            assert!(parse_info(&response(ok_headers, body)).is_err(), "{body}");
        }
        let good = r#"{"timezone":"America/Chicago"}"#;
        assert!(parse_info(&response("HTTP/1.1 503 Service Unavailable", good)).is_err());
        assert!(parse_info(&response("HTTP/1.1 200 OK\r\nContent-Length: 999", good)).is_err());
        assert!(parse_info(good.as_bytes()).is_err());
    }

    #[test]
    fn the_fallback_reads_the_exit_from_the_trace_and_the_zone_from_the_risk_answer() {
        let trace = response(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain",
            "fl=1f1\nh=ip.net.coffee\nip=192.0.2.8\nts=1.2\nloc=US\ntls=TLSv1.3\n",
        );
        let (ip, country) = parse_trace(&trace).unwrap();
        assert_eq!(ip, IpAddr::V4(Ipv4Addr::new(192, 0, 2, 8)));
        assert_eq!(country, "US");
        let risk = response(
            "HTTP/1.1 200 OK",
            r#"{"ip":"192.0.2.8","countryCode":"us","timezone":"America/Chicago","src":"g1"}"#,
        );
        assert_eq!(
            parse_risk(&risk, ip, &country),
            Ok(ExitInfo {
                timezone: "America/Chicago".into(),
                ip: Some(Ipv4Addr::new(192, 0, 2, 8)),
                country: "US".into(),
            })
        );
        // Without a country of its own, the trace's one is kept.
        let bare = response("HTTP/1.1 200 OK", r#"{"timezone":"America/Chicago"}"#);
        assert_eq!(parse_risk(&bare, ip, "US").unwrap().country, "US");
    }

    #[test]
    fn the_fallback_refuses_answers_it_cannot_trust() {
        for body in [
            "ip=\nloc=US\n",
            "loc=US\n",
            "ip=192.0.2.8/../x\n",
            "zip=192.0.2.8\n",
        ] {
            assert!(
                parse_trace(&response("HTTP/1.1 200 OK", body)).is_err(),
                "{body}"
            );
        }
        assert!(parse_trace(&response("HTTP/1.1 403 Forbidden", "ip=192.0.2.8\n")).is_err());
        let ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 8));
        for body in [
            r#"{"ip":"192.0.2.9","timezone":"America/Chicago"}"#,
            r#"{"ip":"192.0.2.8","timezone":"../../etc/passwd"}"#,
            r#"{"ip":"192.0.2.8"}"#,
            "not json",
        ] {
            assert!(
                parse_risk(&response("HTTP/1.1 200 OK", body), ip, "US").is_err(),
                "{body}"
            );
        }
    }

    #[test]
    fn the_guest_script_sets_the_zone_and_stops_windows_timezone_sync() {
        let script = apply_script("America/Chicago").unwrap();
        assert!(script.contains("timezone='America/Chicago'\n"));
        assert!(script.contains("ln -sfnT \"$zone\" /etc/localtime"));
        assert!(script.contains("wsl_conf_set time useWindowsTimezone false"));
        assert!(script.contains("timezone_not_in_target"));
        assert!(script.contains("verify=False"));
        assert!(query_setup("America/Chicago", true).contains("verify=True"));
        assert!(apply_script("Asia/Shang'hai").is_err());
        assert!(apply_script("../etc").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn maps_iana_to_windows_without_using_the_host_default() {
        for (zone, expected) in [
            ("America/Los_Angeles", "Pacific Standard Time"),
            ("Asia/Kolkata", "India Standard Time"),
            ("Etc/UTC", "UTC"),
        ] {
            assert_eq!(windows_id(zone).as_deref(), Some(expected), "{zone}");
        }
        assert_eq!(windows_id("Invalid/Test"), None);
    }
}
