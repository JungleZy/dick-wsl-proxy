//! A deny-only guard in the selected distribution's WSL system context.
//! Only the registry GUID and the operation cookie survive a target restart.
use crate::{host, plan::Plan, transition};
use std::hash::{BuildHasher, RandomState};
use std::net::SocketAddrV4;
use std::num::NonZeroU16;
use std::time::Duration;

const SYSTEM: &str = r#"set -eu
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
export LC_ALL=C
fail() { echo "$1" >&2; exit 1; }
[ "$(id -u)" = 0 ] || fail early_root_required

identity() {
    [ "$(cat /proc/self/cgroup)" = '0::/non-systemd' ] || fail early_unexpected_cgroup
    awk '/ - cgroup2 / { n++; if ($4 != "/" || $5 != "/sys/fs/cgroup") bad=1 }
         END { if (n != 1 || bad) exit 1 }' /proc/self/mountinfo || fail early_cgroup_mount
    readlink /proc/self/ns/cgroup || fail early_cgroup_namespace
    stat -c '%d:%i' /sys/fs/cgroup || fail early_cgroup_root
    cat /proc/sys/kernel/random/boot_id || fail early_boot_id
}
"#;

const SNAPSHOT: &str = r#"
before=$(identity)
routes=$(ip -4 route show default)
gateway=$(printf '%s\n' "$routes" | awk '
    NR != 1 || $1 != "default" || $2 != "via" || $3 !~ /^[0-9.]+$/ || $4 != "dev" || $5 != "eth0" {exit 1}
    {print $3}') || fail early_default_route
route=$(ip -4 route get "$gateway")
guest=$(printf '%s\n' "$route" | awk -v gateway="$gateway" '
    NR > 1 && $1 == "cache" {next}
    NR != 1 || $1 != gateway {bad=1}
    {for (i=1; i<NF; i++) {
        if ($i == "dev") {dev++; if ($(i+1) != "eth0") bad=1}
        if ($i == "src") {src++; address=$(i+1)}
    }}
    END {if (bad || dev != 1 || src != 1) exit 1; print address}') || fail early_gateway_source
dns=$(awk '
    {sub(/[#;].*/, "")}
    $1 == "nameserver" {
        if (NF != 2 || (dns != "" && dns != $2)) bad=1
        dns=$2
    }
    END {if (bad || dns == "") exit 1; print dns}' /etc/resolv.conf) || fail early_resolver
after=$(identity)
[ "$before" = "$after" ] || fail early_identity_changed
printf '%s\n' "$before" "$gateway" "$guest" "$dns"
"#;

const GUARD: &str = r#"
mode=$1
marker=$2
# Hold a stable inode over the entire operation, including the final readback.
exec 9</run
flock -w 5 9 || fail early_guard_lock

check_identity() {
    actual=$(identity)
    [ "$actual" = "$expected" ] || fail early_identity_changed
}

# Count only the exact comment, including when xtables quotes it. A failed
# -C alone never proves that an old cgroup rule disappeared. When armed,
# both drops must also precede any ACCEPT in their respective chains.
inventory() {
    saved=$("$1-save") || fail early_guard_inventory
    printf '%s\n' "$saved" | awk -v marker="$marker" -v wanted="$2" '
        /^\*/ {table=substr($1,2)}
        $1 == "-A" {
            output=(table == "filter" && $2 == "OUTPUT")
            forward=(table == "mangle" && $2 == "FORWARD")
            if (output) outputs++
            if (forward) forwards++
            for (i=3; i<NF; i++) {
                if ($i != "--comment" || ($(i+1) != marker && $(i+1) != "\"" marker "\"")) continue
                total++
                if (output && outputs == 1) first_output++
                if (forward && forwards == 1) first_forward++
            }
        }
        END {if ((wanted>=0 && total+0 != wanted+0) || (wanted+0 && (first_output != 1 || first_forward != 1))) exit 1}
    ' || fail early_guard_unexpected_rules
}

rule() {
    tool=$1
    table=$2
    chain=$3
    shift 3
    set -- "$@" -m comment --comment "$marker" -j DROP
    case "$mode" in
        arm|seal) "$tool" -w 2 -t "$table" -I "$chain" 1 "$@" ;;
        verify) "$tool" -w 2 -t "$table" -C "$chain" "$@" ;;
        disarm)
            while "$tool" -w 2 -t "$table" -C "$chain" "$@" 2>/dev/null; do
                "$tool" -w 2 -t "$table" -D "$chain" "$@"
            done ;;
        *) fail early_guard_operation ;;
    esac
}

rules() {
    for family in iptables-nft ip6tables-nft; do
        rule "$family" filter OUTPUT ! -o lo -m cgroup --path /
        rule "$family" mangle FORWARD ! -i eth0 -o eth0
    done
}

case "$mode" in
    arm|seal)
        if [ "$mode" = arm ]; then
            expected=$(printf '%s\n' "$3" "$4" "$5")
            inventory iptables-nft 0
            inventory ip6tables-nft 0
            count=2
        else
            # A retried stop can find a partial seal or stale cgroup.
            # Prepend fresh rules without ever withdrawing the old ones.
            expected=$(identity)
            count=-1
        fi
        check_identity
        rules
        mode=verify
        rules
        inventory iptables-nft "$count"
        inventory ip6tables-nft "$count"
        check_identity ;;
    disarm)
        rules
        inventory iptables-nft 0
        inventory ip6tables-nft 0 ;;
    *) fail early_guard_operation ;;
esac
echo ok
"#;

fn arguments(target: &host::Distro, extra: &[&str]) -> Result<Vec<String>, String> {
    if !super::uuid(&target.id, true) || target.version != 2 {
        return Err("early_invalid_registration".into());
    }
    Ok([
        "--distribution-id",
        &target.id,
        "--system",
        "--user",
        "root",
        "--exec",
        "/bin/sh",
        "-s",
    ]
    .into_iter()
    .chain(extra.iter().copied())
    .map(str::to_owned)
    .collect())
}

fn matches_registration(target: &host::Distro, current: &host::Distro, disarm: bool) -> bool {
    target == current
        || (disarm
            && current.id.eq_ignore_ascii_case(&target.id)
            && current.version == target.version
            && current.base_path == target.base_path)
}

fn run(target: &host::Distro, script: &str, extra: &[&str]) -> Result<String, String> {
    let args = arguments(target, extra)?;
    // Only the removal operation can tolerate a renamed registration. The
    // launcher always selects the original GUID, never the display name.
    let disarm = extra.first() == Some(&"disarm");
    if !host::distributions()?
        .iter()
        .any(|current| matches_registration(target, current, disarm))
    {
        return Err("early_target_registration_changed".into());
    }
    let stdin = [SYSTEM, script].concat();
    host::wsl_command(&args, Some(stdin.as_bytes()), Duration::from_secs(30))
        .map_err(|e| format!("early_guard_failed: {}", host::failure_tail(&e)))
}

fn parse_snapshot(target: &host::Distro, port: NonZeroU16, output: &str) -> Result<Plan, String> {
    let lines: Vec<_> = output.lines().collect();
    let [namespace, root, boot, gateway, guest, dns] = lines.as_slice() else {
        return Err("early_invalid_snapshot".into());
    };
    let plan = Plan {
        target: target.clone(),
        cgroup_ns: (*namespace).into(),
        cgroup_root: (*root).into(),
        boot_id: (*boot).into(),
        guest: guest.parse().map_err(|_| "early_invalid_source")?,
        ingress: SocketAddrV4::new(
            gateway.parse().map_err(|_| "early_invalid_gateway")?,
            port.get(),
        ),
        origins: Vec::new(),
        cookie: RandomState::new().hash_one(&target.id) as u32,
        system_dns: Some(dns.parse().map_err(|_| "early_invalid_resolver")?),
        ipv6: None,
    };
    // Also validates the kernel identity, endpoints and managed resolver.
    plan.validate()?;
    Ok(plan)
}

pub(crate) fn snapshot(target: &host::Distro, port: NonZeroU16) -> Result<Plan, String> {
    parse_snapshot(target, port, &run(target, SNAPSHOT, &[])?)
}

fn marker(p: &Plan) -> Result<String, String> {
    p.validate()?;
    if p.system_dns.is_none() {
        return Err("early_guard_needs_managed_mode".into());
    }
    Ok(format!(
        "wpl-early-{}-{:08x}",
        transition::scope(&p.target.id)?,
        p.cookie
    ))
}

/// The caller has persisted the pending intent. Partial installation stays
/// fenced until explicit recovery, even on an uncertain launcher timeout.
pub(crate) fn arm(p: &Plan) -> Result<(), String> {
    let tag = marker(p)?;
    let output = run(
        &p.target,
        GUARD,
        &["arm", &tag, &p.cgroup_ns, &p.cgroup_root, &p.boot_id],
    )?;
    if output.trim() != "ok" {
        return Err("early_guard_unverified".into());
    }
    Ok(())
}

/// Never require a stale boot or cgroup to come back for cleanup. Deletion
/// uses the complete rule specification for this registration and cookie.
pub(crate) fn disarm(p: &Plan) -> Result<(), String> {
    let output = run(&p.target, GUARD, &["disarm", &marker(p)?])?;
    if output.trim() != "ok" {
        return Err("early_guard_removal_unverified".into());
    }
    Ok(())
}

/// The stop marker is separate from the startup marker. A failed startup
/// can still own both, and cleanup must not open OUTPUT before termination.
pub(crate) struct StopGuard {
    target: host::Distro,
    tag: String,
}

impl StopGuard {
    pub(crate) fn arm(p: &Plan) -> Result<Self, String> {
        let target = host::distributions()?
            .into_iter()
            .find(|d| d.id.eq_ignore_ascii_case(&p.target.id) && d.version == 2)
            .ok_or("stop_target_registration_changed")?;
        let tag = format!(
            "wpl-stop-{}-{:08x}",
            transition::scope(&target.id)?,
            p.cookie
        );
        if run(&target, GUARD, &["seal", &tag])?.trim() != "ok" {
            return Err("stop_guard_unverified".into());
        }
        Ok(Self { target, tag })
    }

    // No Drop implementation: a failed termination must leave the seal
    // installed and the operation pending for explicit recovery.
    pub(crate) fn disarm(self) -> Result<(), String> {
        if run(&self.target, GUARD, &["disarm", &self.tag])?.trim() != "ok" {
            return Err("stop_guard_removal_unverified".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "cgroup:[334]\n25:233\n00000000-0000-0000-0000-000000000001\n\
                          172.20.0.1\n172.20.0.2\n10.0.0.1\n";

    fn fixture() -> host::Distro {
        host::Distro {
            id: "{01234567-89AB-CDEF-0123-456789ABCDEF}".into(),
            name: "Fixture $(exit 99)".into(),
            base_path: r"D:\WSL\Fixture".into(),
            version: 2,
        }
    }

    #[test]
    fn system_launcher_uses_only_a_registered_guid_as_the_selector() {
        let mut target = fixture();
        let args = arguments(&target, &[]).unwrap();
        assert_eq!(args[0], "--distribution-id");
        assert_eq!(args[1], target.id);
        assert_eq!(args[2], "--system");
        assert!(!args.contains(&target.name));
        assert!(!args.contains(&target.base_path));
        target.id.push_str(" --exec");
        assert!(arguments(&target, &[]).is_err());
    }

    #[test]
    fn only_disarm_accepts_the_same_registration_after_a_rename() {
        let target = fixture();
        let mut registered = target.clone();
        registered.name = "Renamed".into();
        assert!(matches_registration(&target, &registered, true));
        assert!(!matches_registration(&target, &registered, false));
        registered.id = "{00000000-0000-0000-0000-000000000003}".into();
        assert!(!matches_registration(&target, &registered, true));
        registered.id = target.id.clone();
        registered.base_path.push_str("-moved");
        assert!(!matches_registration(&target, &registered, true));
    }

    #[test]
    fn system_snapshot_requires_complete_unambiguous_managed_evidence() {
        let parse = |s: &str| parse_snapshot(&fixture(), NonZeroU16::new(43531).unwrap(), s);
        let p = parse(SAMPLE).unwrap();
        assert_eq!(p.ingress.to_string(), "172.20.0.1:43531");
        assert_eq!(p.guest.to_string(), "172.20.0.2");
        assert_eq!(p.system_dns.unwrap().to_string(), "10.0.0.1");
        assert!(p.ipv6.is_none());
        assert_ne!(p.cookie, 0);
        for invalid in [
            SAMPLE.replace("cgroup:[334]", "cgroup:[0]"),
            SAMPLE.replace("25:233", "25:0"),
            SAMPLE.replace("00000000-", "invalid-"),
            SAMPLE.replace("172.20.0.2", "172.20.0.1"),
            SAMPLE.replace("10.0.0.1", "127.0.0.1"),
            SAMPLE.replace("10.0.0.1\n", ""),
            format!("{SAMPLE}extra\n"),
        ] {
            assert!(parse(&invalid).is_err());
        }
    }

    #[test]
    fn cleanup_marker_survives_a_new_cgroup_but_never_a_new_owner() {
        let mut p = parse_snapshot(&fixture(), NonZeroU16::new(43531).unwrap(), SAMPLE).unwrap();
        p.cookie = 42;
        let original = marker(&p).unwrap();
        assert_eq!(
            original,
            "wpl-early-01234567-89ab-cdef-0123-456789abcdef-0000002a"
        );
        p.cgroup_root = "25:234".into();
        p.cgroup_ns = "cgroup:[335]".into();
        p.boot_id = "00000000-0000-0000-0000-000000000002".into();
        assert_eq!(marker(&p).unwrap(), original);
        p.cookie += 1;
        assert_ne!(marker(&p).unwrap(), original);
        p.cookie -= 1;
        p.target.id = "{00000000-0000-0000-0000-000000000003}".into();
        assert_ne!(marker(&p).unwrap(), original);
    }
}
