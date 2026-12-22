//! Shared with the Windows unit tests. No shell commands or Docker state
//! are needed when a bridge or veth is created during a live session.
use std::net::Ipv4Addr;

pub const DNS: &str = "192.0.2.53";

pub struct Network {
    pub slot: u8,
    pub host: Ipv4Addr,
    pub guest: Ipv4Addr,
    pub port: u16,
}

pub fn uplink<'a>(mut devices: impl Iterator<Item = (&'a str, &'a str)>) -> Option<&'a str> {
    let (name, driver) = devices.next()?;
    (devices.next().is_none()
        && driver == "hv_netvsc"
        && name.starts_with('e')
        && name.len() <= 15
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    .then_some(name)
}

// A forwarded packet must have both NAT translations completed. The exact
// reply tuple, current mark and default zone are checked separately.
pub fn accepts_source(guest: Ipv4Addr, src: Ipv4Addr, status: u32, bridges: bool) -> bool {
    const CONFIRMED_DNAT: u32 = 0x008 | 0x020 | 0x100;
    const SNAT: u32 = 0x010 | 0x080;
    status & CONFIRMED_DNAT == CONFIRMED_DNAT
        && (src == guest
            || (bridges && status & SNAT == SNAT && !src.is_unspecified() && !src.is_loopback()))
}

impl Network {
    pub fn rules(&self, dev: &str, mark: u32, dns_uid: u32, active: bool, docker: bool) -> String {
        let (host, guest, port, base) = (self.host, self.guest, self.port, self.slot * 4);
        let uid = if active {
            String::new()
        } else {
            format!("meta skuid {{ 61077, {dns_uid} }} ")
        };
        let (mut bridge_nat, mut local, mut forward) = (String::new(), "", String::new());
        if active && docker {
            // Only capture flows whose original route uses the one Hyper-V
            // NIC. Leave local destinations and port publishing to Docker.
            // SNAT before Docker's MASQUERADE so the host always sees the
            // paired /30 guest, even with masquerading turned off.
            bridge_nat = format!(
                r#"
 chain bridge_ingress {{
  type nat hook prerouting priority dstnat - 5; policy accept;
  meta iifkind "bridge" fib daddr oifname "{dev}" jump redirect_business
 }}
 chain bridge_source {{
  type nat hook postrouting priority srcnat - 5; policy accept;
  ip saddr != {guest} oifname "{dev}" ct direction original ct status dnat ct mark {mark} ip daddr {host} meta l4proto {{ tcp, udp }} th dport {port} counter snat ip to {guest}
 }}"#
            );
            local = r#"meta oifkind "bridge" accept"#;
            forward = format!(
                r#"
  meta iifkind "bridge" meta oifkind "bridge" accept
  meta iifkind "bridge" oifname "{dev}" ct direction original ct status dnat ct mark {mark} ip daddr {host} meta l4proto {{ tcp, udp }} th dport {port} counter accept
  iifname "{dev}" meta oifkind "bridge" ct direction reply ct state established ct status dnat ct status snat ct mark {mark} ip saddr {host} meta l4proto {{ tcp, udp }} th sport {port} counter accept"#
            );
        }
        format!(
            r#"delete table inet hv0_lab
table inet hv0_lab {{
 chain redirect_business {{
  ip daddr {{ 0.0.0.0/8, 10.203.254.{base}/30, 127.0.0.0/8, 169.254.0.0/16, 224.0.0.0/4, 240.0.0.0/4 }} return
  ip daddr != {DNS} tcp dport 53 return
  ip daddr != {DNS} udp dport 53 return
  meta nfproto ipv4 meta l4proto tcp counter ct mark set {mark} dnat ip to {host}:{port}
  meta nfproto ipv4 meta l4proto udp counter ct mark set {mark} dnat ip to {host}:{port}
 }}
 chain vm_redirect {{
  type nat hook output priority dstnat; policy accept;
  oifname "{dev}" ip saddr {guest} {uid}jump redirect_business
 }}{bridge_nat}
 chain vm_guard {{
  type filter hook output priority filter; policy drop;
  oifname "lo" accept
  {local}
  oifname "{dev}" ip daddr {host} meta l4proto {{ tcp, udp }} th dport {port} ct status dnat ct mark {mark} counter accept
  counter drop
 }}
 chain forward_guard {{
  type filter hook forward priority filter; policy drop;{forward}
  counter drop
 }}
}}
"#
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net() -> Network {
        Network {
            slot: 1,
            host: Ipv4Addr::new(10, 203, 254, 5),
            guest: Ipv4Addr::new(10, 203, 254, 6),
            port: 46741,
        }
    }

    #[test]
    fn only_one_physical_hyperv_adapter_can_be_the_uplink() {
        let nic = ("eth0", "hv_netvsc");
        assert_eq!(uplink([nic].into_iter()), Some("eth0"));
        assert_eq!(uplink([nic, ("eth1", "hv_netvsc")].into_iter()), None);
        assert_eq!(uplink([("eth0", "veth")].into_iter()), None);
        assert_eq!(uplink([("eth*", "hv_netvsc")].into_iter()), None);
        assert_eq!(uplink(std::iter::empty()), None);
    }

    #[test]
    fn only_activated_docker_sessions_accept_confirmed_double_nat() {
        let guest = net().guest;
        let src = Ipv4Addr::new(172, 17, 0, 2);
        assert!(accepts_source(guest, guest, 0x128, false));
        assert!(accepts_source(guest, src, 0x1b8, true));
        assert!(!accepts_source(guest, src, 0x1b8, false));
        for bit in [8, 16, 32, 128, 256] {
            assert!(!accepts_source(guest, src, 0x1b8 ^ bit, true));
        }
    }

    #[test]
    fn bridge_rules_require_activation_and_restrict_both_directions() {
        for (active, docker) in [(false, false), (false, true), (true, false)] {
            let rules = net().rules("eth0", 17, 992, active, docker);
            assert!(!rules.contains("bridge"));
            assert!(rules.contains("hook forward priority filter; policy drop;\n  counter drop"));
            assert_eq!(rules.contains("meta skuid"), !active);
        }
        let rules = net().rules("eth0", 17, 992, true, true);
        assert!(rules.contains("ip daddr != 192.0.2.53 udp dport 53 return"));
        assert!(rules.contains("ip daddr != 192.0.2.53 tcp dport 53 return"));
        assert!(rules.contains("snat ip to 10.203.254.6"));
        assert!(rules.contains("dnat ip to 10.203.254.5:46741"));
        let forward = rules.split_once("chain forward_guard").unwrap().1;
        assert!(forward.contains("policy drop"));
        let crossing: Vec<_> = forward.lines().filter(|s| s.contains("eth0")).collect();
        assert_eq!(crossing.len(), 2);
        for line in &crossing {
            assert!(line.contains("ct mark 17") && line.contains("ct status dnat"));
            assert!(line.contains("10.203.254.5") && line.contains("46741"));
        }
        assert!(crossing[1].contains("ct direction reply ct state established"));
    }
}
