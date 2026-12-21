use super::*;
use std::net::Ipv4Addr;
use windows::{
    Win32::{Foundation::VARIANT_TRUE, NetworkManagement::WindowsFirewall::*},
    core::BSTR,
};
use winreg::{
    RegKey,
    enums::{HKEY_LOCAL_MACHINE, REG_CREATED_NEW_KEY},
};
const SERVICES: &str =
    r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Virtualization\GuestCommunicationServices";

pub(crate) struct Service {
    path: String,
    name: String,
    owned: bool,
}
impl Service {
    pub fn new(net: Network, name: &str) -> Self {
        Self {
            path: format!(
                r"{SERVICES}\{:08x}-facb-11e6-bd58-64006a7986d3",
                net.channel
            ),
            name: name.into(),
            owned: false,
        }
    }
    pub fn exists(&self) -> R<bool> {
        match RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey(&self.path) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
    pub fn register(&mut self) -> R<()> {
        let (key, status) = RegKey::predef(HKEY_LOCAL_MACHINE).create_subkey(&self.path)?;
        ensure(status == REG_CREATED_NEW_KEY, "occupied guest service")?;
        if let Err(e) = key.set_value("ElementName", &self.name) {
            let _ = RegKey::predef(HKEY_LOCAL_MACHINE).delete_subkey(&self.path);
            return Err(e.into());
        }
        self.owned = true;
        Ok(())
    }
    pub fn remove(&mut self, recover: bool) -> R<()> {
        if (self.owned || recover) && self.exists()? {
            let reg = RegKey::predef(HKEY_LOCAL_MACHINE);
            let key = reg.open_subkey(&self.path)?;
            ensure(
                key.get_value::<String, _>("ElementName")? == self.name,
                "guest service changed",
            )?;
            reg.delete_subkey(&self.path)?;
            ensure(!self.exists()?, "service cleanup unconfirmed")?;
        }
        self.owned = false;
        Ok(())
    }
}
impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.remove(false);
    }
}

// INetFwRule requires SAFEARRAY(VARIANT), unlike WMI's SAFEARRAY(BSTR).
pub(super) fn interfaces(alias: &str) -> R<windows::Win32::System::Variant::VARIANT> {
    use windows::Win32::System::{
        Ole::{SafeArrayCreateVector, SafeArrayPutElement},
        Variant::{VARIANT, VT_ARRAY, VT_VARIANT},
    };
    let item = VARIANT::from(alias);
    let mut value = VARIANT::default();
    // SAFETY: one VARIANT element, lower bound zero. Attaching the array
    // before filling it lets VariantClear free it on either exit path.
    unsafe {
        let array = SafeArrayCreateVector(VT_VARIANT, 0, 1);
        ensure(!array.is_null(), "missing firewall interface array")?;
        let inner = &mut *value.Anonymous.Anonymous;
        inner.vt = VT_ARRAY | VT_VARIANT;
        inner.Anonymous.parray = array;
        SafeArrayPutElement(array, &0, (&raw const item).cast())?;
    }
    Ok(value)
}

pub(crate) struct Firewall {
    rules: INetFwRules,
    prefix: String,
    program: String,
    owned: Vec<String>,
}
impl Firewall {
    pub fn new(name: &str, run: &str) -> R<Self> {
        let exe = wsl_proxyctl::paths::program_dir()?.join("wsl-proxyctl.exe");
        ensure(
            fs_same(&exe, &std::env::current_exe()?)?,
            "unexpected firewall application",
        )?;
        // SAFETY: HyperV::connect initialized COM on this thread.
        let rules = unsafe {
            let policy: INetFwPolicy2 =
                CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER)?;
            policy.Rules()?
        };
        Ok(Self {
            rules,
            prefix: format!("{name}-{run}"),
            program: exe.to_str().ok_or("application path")?.into(),
            owned: vec![],
        })
    }
    fn find(&self, name: &str) -> R<Option<INetFwRule>> {
        match unsafe { self.rules.Item(&BSTR::from(name)) } {
            Ok(rule) => Ok(Some(rule)),
            Err(e) if e.code().0 as u32 == 0x80070002 => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
    pub fn empty(&self) -> R<bool> {
        Ok(self.find(&format!("{}-TCP", self.prefix))?.is_none()
            && self.find(&format!("{}-UDP", self.prefix))?.is_none())
    }
    pub fn open(&mut self, alias: &str, net: Network) -> R<()> {
        ensure(self.empty()?, "pre-existing firewall rule")?;
        for (proto, number) in [("TCP", 6), ("UDP", 17)] {
            let name = format!("{}-{proto}", self.prefix);
            let aliases = interfaces(alias)?;
            // SAFETY: scoped COM interfaces with owned strings and SAFEARRAY.
            unsafe {
                let rule: INetFwRule = CoCreateInstance(&NetFwRule, None, CLSCTX_INPROC_SERVER)?;
                rule.SetName(&BSTR::from(&name))?;
                rule.SetApplicationName(&BSTR::from(&self.program))?;
                rule.SetProtocol(number)?;
                rule.SetDirection(NET_FW_RULE_DIR_IN)?;
                rule.SetLocalPorts(&BSTR::from(net.ingress.port().to_string()))?;
                rule.SetLocalAddresses(&BSTR::from(net.host.to_string()))?;
                rule.SetRemoteAddresses(&BSTR::from(net.guest.to_string()))?;
                rule.SetInterfaces(&aliases)?;
                rule.SetProfiles(NET_FW_PROFILE2_ALL.0)?;
                rule.SetAction(NET_FW_ACTION_ALLOW)?;
                rule.SetEnabled(VARIANT_TRUE)?;
                self.rules.Add(&rule)?;
            }
            self.owned.push(name);
        }
        Ok(())
    }
    pub fn remove(&mut self, recover: bool) -> R<()> {
        if recover {
            for proto in ["TCP", "UDP"] {
                self.owned.push(format!("{}-{proto}", self.prefix))
            }
        }
        let mut ok = true;
        for name in &self.owned {
            let Some(rule) = self.find(name)? else {
                continue;
            };
            // SAFETY: query and remove on the creating COM thread.
            unsafe {
                if !rule
                    .ApplicationName()?
                    .to_string()
                    .eq_ignore_ascii_case(&self.program)
                {
                    ok = false;
                    continue;
                }
                if self.rules.Remove(&BSTR::from(name)).is_err() || self.find(name)?.is_some() {
                    ok = false
                }
            }
        }
        ensure(ok, "firewall cleanup unconfirmed")?;
        self.owned.clear();
        Ok(())
    }
}
fn fs_same(a: &Path, b: &Path) -> R<bool> {
    Ok(std::fs::canonicalize(a)? == std::fs::canonicalize(b)?)
}
impl Drop for Firewall {
    fn drop(&mut self) {
        let _ = self.remove(false);
    }
}

// StandardCimv2 may leave this method's output unset. An explicit error
// always fails. In either success case verify_network must read back the
// exact interface, address and prefix before the VM can power on.
fn check_address_response(value: Variant) -> R<()> {
    match value {
        Variant::UI4(0) | Variant::Null | Variant::Empty => Ok(()),
        Variant::UI4(code) => Err(format!("address assignment failed: {code}").into()),
        _ => Err("invalid IP address creation response".into()),
    }
}

fn overlaps(prefix: &str, host: Ipv4Addr) -> R<bool> {
    let (base, bits) = prefix.split_once('/').ok_or("invalid prefix")?;
    if base.contains(':') {
        return Ok(false);
    }
    let mask = bits.parse::<u32>()?;
    ensure(mask <= 32, "invalid network mask")?;
    let shared = mask.min(30);
    Ok((u32::from(base.parse::<Ipv4Addr>()?) ^ u32::from(host)).leading_zeros() >= shared)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Rule {
    weight: u16,
    direction: u8,
    action: u8,
    protocol: String,
    local: String,
    remote: String,
    port: String,
}
pub(crate) fn acl_rules(net: Network) -> Vec<Rule> {
    [1, 2, 100, 101, 102, 103]
        .into_iter()
        .map(|weight| {
            let deny = weight < 100;
            Rule {
                weight,
                direction: if matches!(weight, 1 | 100 | 101) {
                    2
                } else {
                    1
                },
                action: if deny { 2 } else { 1 },
                protocol: if deny {
                    "ANY"
                } else if weight % 2 == 0 {
                    "TCP"
                } else {
                    "UDP"
                }
                .into(),
                local: if deny {
                    "ANY".into()
                } else {
                    net.guest.to_string()
                },
                remote: if deny {
                    "ANY".into()
                } else {
                    net.host.to_string()
                },
                port: if deny {
                    "ANY".into()
                } else {
                    net.ingress.port().to_string()
                },
            }
        })
        .collect()
}
impl Rule {
    pub fn feature(&self, h: &HyperV) -> R<Object> {
        let f = h.feature(ACL)?;
        f.put_property("Name", format!("WPL-{}", self.weight))?;
        // The provider's default timeout (255) is invalid for stateless
        // filters when the switch starts enforcing them at attach time.
        f.put_property("Stateful", false)?;
        f.put_property("IdleSessionTimeout", 0u16)?;
        f.put_property("Weight", self.weight)?;
        f.put_property("Action", self.action)?;
        f.put_property("Direction", self.direction)?;
        f.put_property("Protocol", self.protocol.clone())?;
        f.put_property("LocalIPAddress", self.local.clone())?;
        f.put_property("RemoteIPAddress", self.remote.clone())?;
        f.put_property("RemotePort", self.port.clone())?;
        Ok(f)
    }
    fn read(o: &Object) -> R<Self> {
        ensure(
            !o.value::<bool>("Stateful")? && o.string("LocalPort")?.eq_ignore_ascii_case("ANY"),
            "unsafe ACL scope",
        )?;
        let proto = o.string("Protocol")?.to_ascii_uppercase();
        Ok(Self {
            weight: o.value("Weight")?,
            action: o.value("Action")?,
            direction: o.value("Direction")?,
            protocol: match proto.as_str() {
                "6" => "TCP".into(),
                "17" => "UDP".into(),
                _ => proto,
            },
            local: o.string("LocalIPAddress")?.trim_end_matches("/32").into(),
            remote: o.string("RemoteIPAddress")?.trim_end_matches("/32").into(),
            port: o.string("RemotePort")?,
        })
    }
}

fn legacy_timeout(weight: u16, timeout: u16, name: &str) -> R<bool> {
    match timeout {
        0 => Ok(false),
        255 if name == format!("WPL-{weight}") => Ok(true),
        _ => Err("unexpected stateless ACL timeout".into()),
    }
}

impl HyperV {
    // Only called on a verified, powered-off, disconnected machine with
    // the original VM, disk and switch receipt. Never replace ACLs or
    // broaden their scope. Re-read the provider after the modification.
    pub fn prepare_stateless_rules(&self, port: &Object, net: Network) -> R<bool> {
        self.assert_rules(port, net)?;
        let assoc = "Msvm_EthernetPortSettingDataComponent";
        let mut rules = self.related(port, assoc, ACL)?;
        rules.sort_by_key(|r| r.value::<u16>("Weight").ok());
        let expected = acl_rules(net);
        ensure(rules.len() == expected.len(), "ACL count changed")?;
        let mut legacy = 0;
        for (rule, wanted) in rules.iter().zip(expected) {
            ensure(Rule::read(rule)? == wanted, "ACL changed")?;
            let timeout = rule.value::<u16>("IdleSessionTimeout")?;
            if timeout != 0 && legacy_timeout(wanted.weight, timeout, &rule.string("Name")?)? {
                legacy += 1;
            }
        }
        if legacy == 0 {
            return Ok(false);
        }
        ensure(legacy == rules.len(), "mixed ACL timeouts")?;
        for rule in &rules {
            rule.put_property("IdleSessionTimeout", 0u16)?;
        }
        self.resources("ModifyFeatureSettings", None, &rules)?;
        self.assert_rules(port, net)?;
        self.check_stateless_timeouts(port)?;
        Ok(true)
    }

    pub fn check_stateless_timeouts(&self, port: &Object) -> R<()> {
        let rules = self.related(port, "Msvm_EthernetPortSettingDataComponent", ACL)?;
        ensure(
            rules.len() == 6
                && rules
                    .iter()
                    .all(|r| r.value::<u16>("IdleSessionTimeout").ok() == Some(0)),
            "stateless ACL timeout not confirmed",
        )
    }

    pub fn assert_rules(&self, port: &Object, net: Network) -> R<()> {
        let assoc = "Msvm_EthernetPortSettingDataComponent";
        let sec = one(self.related(port, assoc, SECURITY)?)?;
        ensure(
            sec.value::<bool>("EnableDhcpGuard")?
                && sec.value::<bool>("EnableRouterGuard")?
                && !sec.value::<bool>("AllowMacSpoofing")?,
            "adapter guards changed",
        )?;
        let mut list = self
            .related(port, assoc, ACL)?
            .iter()
            .map(Rule::read)
            .collect::<R<Vec<_>>>()?;
        list.sort_by_key(|r| r.weight);
        ensure(list == acl_rules(net), "adapter ACL changed")
    }
    pub fn check_routes(&self, idx: Option<u32>, net: Network) -> R<()> {
        for r in query(
            &self.net,
            "SELECT InterfaceIndex, DestinationPrefix FROM MSFT_NetRoute",
        )? {
            let prefix = r.string("DestinationPrefix")?;
            if Some(r.value::<u32>("InterfaceIndex")?) == idx {
                ensure(
                    !matches!(prefix.as_str(), "0.0.0.0/0" | "::/0"),
                    "unexpected gateway",
                )?;
            } else if prefix != "0.0.0.0/0" {
                ensure(!overlaps(&prefix, net.host)?, "conflicting route")?;
            }
        }
        for n in query(
            &self.net,
            "SELECT InternalIPInterfaceAddressPrefix FROM MSFT_NetNat",
        )? {
            ensure(
                !overlaps(&n.string("InternalIPInterfaceAddressPrefix")?, net.host)?,
                "conflicting NAT",
            )?;
        }
        Ok(())
    }
    pub fn adapter(&self, alias: &str) -> R<Option<u32>> {
        ensure(!alias.contains(['\'', '"', '\\']), "adapter name")?;
        let rows = query(
            &self.net,
            &format!("SELECT InterfaceIndex FROM MSFT_NetAdapter WHERE Name='{alias}'"),
        )?;
        if rows.is_empty() {
            return Ok(None);
        }
        Ok(Some(one(rows)?.value("InterfaceIndex")?))
    }
    pub fn configure_network(&self, idx: u32, net: Network) -> R<()> {
        let interfaces = query(
            &self.net,
            &format!("SELECT * FROM MSFT_NetIPInterface WHERE InterfaceIndex={idx}"),
        )?;
        ensure(interfaces.len() == 2, "missing IP interface")?;
        for o in interfaces {
            o.put_property("Forwarding", 0u8)?;
            match o.value::<u16>("AddressFamily")? {
                2 => o.put_property("Dhcp", 0u8)?,
                23 => o.put_property("RouterDiscovery", 0u8)?,
                _ => return Err("unexpected address family".into()),
            }
            self.net.put_instance(&o)?;
        }
        let dns = one(query(
            &self.net,
            &format!("SELECT * FROM MSFT_DNSClient WHERE InterfaceIndex={idx}"),
        )?)?;
        dns.put_property("RegisterThisConnectionsAddress", false)?;
        self.net.put_instance(&dns)?;
        let class = "MSFT_NetIPAddress";
        let args = self
            .net
            .get_object(class)?
            .get_method("Create")?
            .ok_or("IP class unavailable")?
            .spawn_instance()?;
        args.put_property("AddressFamily", 2u16)?;
        args.put_property("InterfaceIndex", idx)?;
        args.put_property("IPAddress", net.host.to_string())?;
        args.put_property("PrefixLength", 30u8)?;
        let out = self
            .net
            .exec_method(class, "Create", Some(&args))?
            .ok_or("address creation failed")?;
        check_address_response(out.get_property("ReturnValue")?)
    }

    pub fn verify_network(
        &self,
        sw: &Object,
        idx: u32,
        net: Network,
        owner: Option<&Object>,
    ) -> R<()> {
        let alias = format!("vEthernet ({})", sw.string("ElementName")?);
        ensure(self.adapter(&alias)? == Some(idx), "interface changed")?;
        let mut management = 0;
        let id = sw.id()?.to_string();
        let allowed = owner.map(Object::path).transpose()?;
        // Host-facing ports identify the host computer. Reject external
        // uplinks, extra management ports and any other guest.
        for port in self.related(sw, "Msvm_SystemDevice", "Msvm_EthernetSwitchPort")? {
            let cfg = one(self.related(&port, "Msvm_ElementSettingData", PORT)?)?;
            let references = cfg.port_hosts()?;
            if let [path] = references.as_slice()
                && !path.is_empty()
            {
                let target = self.db.get_object(path)?;
                if target.class()?.eq_ignore_ascii_case(VM)
                    && target
                        .string("Name")?
                        .eq_ignore_ascii_case(&self.host.string("Name")?)
                {
                    management += 1;
                    continue;
                }
            }
            let parent = self.db.get_object(cfg.string("Parent")?)?.path()?;
            ensure(
                allowed
                    .as_ref()
                    .is_some_and(|a| a.eq_ignore_ascii_case(&parent)),
                "external or unrelated port",
            )?;
        }
        ensure(management == 1, "missing host port")?;
        for p in self.all(PORT)? {
            if p.port_hosts()?
                .iter()
                .any(|s| s.to_ascii_lowercase().contains(&id))
                && p.state()? != 3
            {
                let parent = self.db.get_object(p.string("Parent")?)?.path()?;
                ensure(
                    allowed
                        .as_ref()
                        .is_some_and(|a| a.eq_ignore_ascii_case(&parent)),
                    "shared switch",
                )?;
            }
        }
        let interfaces = query(
            &self.net,
            &format!(
                "SELECT AddressFamily, Forwarding FROM MSFT_NetIPInterface WHERE InterfaceIndex={idx}"
            ),
        )?;
        ensure(
            interfaces.len() == 2
                && interfaces
                    .iter()
                    .all(|r| r.value::<u8>("Forwarding").ok() == Some(0)),
            "forwarding enabled",
        )?;
        let ip = one(query(
            &self.net,
            &format!(
                "SELECT IPAddress, PrefixLength FROM MSFT_NetIPAddress WHERE InterfaceIndex={idx} AND AddressFamily=2"
            ),
        )?)?;
        ensure(
            ip.string("IPAddress")? == net.host.to_string()
                && ip.value::<u8>("PrefixLength")? == 30,
            "wrong internal IP",
        )?;
        self.check_routes(Some(idx), net)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_tagged_legacy_filters_qualify_for_timeout_correction() {
        assert!(!legacy_timeout(100, 0, "").unwrap());
        assert!(legacy_timeout(100, 255, "WPL-100").unwrap());
        assert!(legacy_timeout(100, 255, "WPL-101").is_err());
        assert!(legacy_timeout(100, 255, "").is_err());
        assert!(legacy_timeout(100, 30, "WPL-100").is_err());
    }

    #[test]
    fn address_creation_accepts_unset_output_but_rejects_method_errors() {
        for value in [Variant::Null, Variant::Empty, Variant::UI4(0)] {
            assert!(check_address_response(value).is_ok());
        }
        for value in [
            Variant::UI4(1),
            Variant::UI4(4096),
            Variant::Bool(false),
            Variant::String("0".into()),
        ] {
            assert!(check_address_response(value).is_err());
        }
    }

    #[test]
    fn every_slot_denies_by_default_and_only_opens_its_ingress() {
        for i in 0..=63 {
            let net = Network::for_slot(i).unwrap();
            let r = acl_rules(net);
            assert_eq!(r.len(), 6);
            assert_eq!((r[0].action, r[1].action), (2, 2));
            assert!(r[2..].iter().all(|x| x.action == 1
                && x.port == net.ingress.port().to_string()
                && x.local == net.guest.to_string()
                && x.remote == net.host.to_string()));
            assert!(overlaps("10.203.254.0/24", net.host).unwrap());
            assert!(!overlaps("10.203.253.0/24", net.host).unwrap());
        }
    }
}
