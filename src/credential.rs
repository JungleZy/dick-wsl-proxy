use std::fmt;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::Path;
use std::sync::atomic::{Ordering, compiler_fence};

const MAX_ENV: usize = 16 * 1024;

// Volatile stores prevent dead-store removal; all owned secret buffers use this on drop.
pub(crate) fn wipe(bytes: &mut [u8]) {
    for byte in bytes {
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

struct Secret(Vec<u8>);

impl Drop for Secret {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

/// How the residential proxy is spoken to. SOCKS5 carries TCP and UDP; an
/// HTTP proxy only tunnels TCP with CONNECT, so UDP through it is refused.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Protocol {
    #[default]
    Socks5,
    Http,
}

impl Protocol {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Socks5 => "socks5",
            Self::Http => "http",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "socks5" => Some(Self::Socks5),
            "http" => Some(Self::Http),
            _ => None,
        }
    }
}

/// Where the residential proxy listens. A host name stays a name: the first
/// hop resolves it on every connection, so a takeover never asks this
/// machine's own DNS for it. Deliberately not Debug, like `Residential`.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Endpoint {
    Address(SocketAddrV4),
    Name(String, u16),
}

impl Endpoint {
    fn parse(host: &str, port: u16) -> Result<Self, String> {
        let endpoint = match host.parse::<Ipv4Addr>() {
            Ok(ip) => Self::Address(SocketAddrV4::new(ip, port)),
            Err(_) if valid_host_name(host) => Self::Name(host.to_owned(), port),
            Err(_) => return Err("credential ip must be an IPv4 address or a host name".into()),
        };
        let valid = match &endpoint {
            Self::Address(address) => valid_address(*address),
            Self::Name(_, port) => *port != 0,
        };
        if !valid {
            return Err(
                "credential endpoint must be a unicast IPv4 address or a host name, with a port"
                    .into(),
            );
        }
        Ok(endpoint)
    }

    /// The literal address, or `None` for a host name.
    pub(crate) fn address(&self) -> Option<SocketAddrV4> {
        match self {
            Self::Address(address) => Some(*address),
            Self::Name(..) => None,
        }
    }

    fn host(&self) -> String {
        match self {
            Self::Address(address) => address.ip().to_string(),
            Self::Name(name, _) => name.clone(),
        }
    }

    fn port(&self) -> u16 {
        match self {
            Self::Address(address) => address.port(),
            Self::Name(_, port) => *port,
        }
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Address(address) => write!(f, "{address}"),
            Self::Name(name, port) => write!(f, "{name}:{port}"),
        }
    }
}

// Deliberately neither Debug nor Serialize: the endpoint is also credential material.
pub(crate) struct Residential {
    endpoint: Endpoint,
    protocol: Protocol,
    /// The username's and the password's length, one byte each, then both.
    blob: Secret,
}

/// A copy for the connection pool's background dialer. The copied bytes are
/// wiped on drop like the original.
impl Clone for Residential {
    fn clone(&self) -> Self {
        Self {
            endpoint: self.endpoint.clone(),
            protocol: self.protocol,
            blob: Secret(self.blob.0.clone()),
        }
    }
}

/// Builds the credential from the settings fields exactly as typed: the
/// username and password bytes go into the SOCKS5 packet or the HTTP Basic
/// header unchanged, quotes and surrounding spaces included. Only the address
/// is trimmed.
pub(crate) fn from_settings(
    settings: &crate::desktop_store::ResidentialSettings,
) -> Result<Residential, String> {
    build(
        settings.protocol,
        Endpoint::parse(settings.ip.trim(), settings.port)?,
        settings.username.as_bytes(),
        settings.password.as_bytes(),
    )
}

fn build(
    protocol: Protocol,
    endpoint: Endpoint,
    user: &[u8],
    password: &[u8],
) -> Result<Residential, String> {
    let length = |value: &[u8]| u8::try_from(value.len()).ok().filter(|n| *n > 0);
    let (Some(user_len), Some(pass_len)) = (length(user), length(password)) else {
        return Err("residential username and password must each contain 1–255 bytes".into());
    };
    // HTTP Basic joins the two with a colon, so the username cannot hold one.
    if protocol == Protocol::Http && user.contains(&b':') {
        return Err("HTTP proxy username must not contain a colon".into());
    }
    let mut blob = Secret(Vec::with_capacity(2 + user.len() + password.len()));
    blob.0.extend_from_slice(&[user_len, pass_len]);
    blob.0.extend_from_slice(user);
    blob.0.extend_from_slice(password);
    Ok(Residential {
        endpoint,
        protocol,
        blob,
    })
}

pub(crate) fn settings(residential: &Residential) -> crate::desktop_store::ResidentialSettings {
    let bytes = &residential.blob.0;
    let (user, password) = bytes[2..].split_at(bytes[0] as usize);
    crate::desktop_store::ResidentialSettings {
        protocol: residential.protocol,
        ip: residential.endpoint.host(),
        port: residential.endpoint.port(),
        username: String::from_utf8_lossy(user).into_owned(),
        password: String::from_utf8_lossy(password).into_owned(),
    }
}

impl Residential {
    pub(crate) fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub(crate) fn protocol(&self) -> Protocol {
        self.protocol
    }

    /// Appends `Basic <base64(user:password)>` for an HTTP proxy's
    /// `Proxy-Authorization` header. The caller wipes `out`.
    pub(crate) fn append_basic_authorization(&self, out: &mut Vec<u8>) {
        let b = &self.blob.0;
        let (user, password) = b[2..].split_at(b[0] as usize);
        let mut plain = Secret(Vec::with_capacity(b.len() - 1));
        plain.0.extend_from_slice(user);
        plain.0.push(b':');
        plain.0.extend_from_slice(password);
        out.extend_from_slice(b"Basic ");
        base64(&plain.0, out);
    }

    /// Length of what `append_basic_authorization` appends.
    pub(crate) fn basic_authorization_len(&self) -> usize {
        // The two length bytes are not sent; the colon is.
        let plain = self.blob.0.len() - 1;
        b"Basic ".len() + plain.div_ceil(3) * 4
    }

    /// The SOCKS5 username/password packet (RFC 1929). SOCKS5 only.
    pub(crate) fn auth_packet(&self, packet: &mut [u8; 513]) -> usize {
        let b = &self.blob.0;
        let user_len = b[0] as usize;
        let pass_len = b[1] as usize;
        let (user, password) = b[2..].split_at(user_len);
        packet[0] = 1;
        packet[1] = b[0];
        packet[2..2 + user_len].copy_from_slice(user);
        packet[2 + user_len] = b[1];
        packet[3 + user_len..3 + user_len + pass_len].copy_from_slice(password);
        3 + user_len + pass_len
    }
}

/// Standard base64 with padding (RFC 4648), appended to `out`.
fn base64(input: &[u8], out: &mut Vec<u8>) {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    for chunk in input.chunks(3) {
        let triple = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        out.push(TABLE[(triple >> 18) as usize & 63]);
        out.push(TABLE[(triple >> 12) as usize & 63]);
        out.push(if chunk.len() > 1 {
            TABLE[(triple >> 6) as usize & 63]
        } else {
            b'='
        });
        out.push(if chunk.len() > 2 {
            TABLE[triple as usize & 63]
        } else {
            b'='
        });
    }
}

/// A host name the first hop can be asked to connect to. A numeric last label
/// is a mistyped address (`192.168.1.300`), not a name; a scheme, a port or a
/// path is refused because `:` and `/` belong to no label.
fn valid_host_name(name: &str) -> bool {
    crate::policy::valid_chain_name(name)
        && name
            .rsplit('.')
            .next()
            .is_some_and(|label| !label.bytes().all(|b| b.is_ascii_digit()))
}

fn valid_address(address: SocketAddrV4) -> bool {
    let ip = address.ip();
    address.port() != 0
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !ip.is_broadcast()
        && !ip.is_link_local()
        && ip.octets()[0] != 0
        && ip.octets()[0] < 240
}

/// The profile keeps a credential label for compatibility; the settings live in
/// the local SQLite store, so only the label's shape is checked.
pub(crate) fn valid_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > 128
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err("credential name must contain 1–128 ASCII letters, digits, dots, underscores or hyphens".into());
    }
    Ok(())
}

/// Reads the literal `.env` file once into settings for the SQLite store; the
/// path is not retained and no Windows credential entry is created.
pub(crate) fn settings_from_file(
    path: &Path,
) -> Result<crate::desktop_store::ResidentialSettings, String> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|_| "cannot open credential import file")?;
    let mut bytes = Vec::with_capacity(MAX_ENV + 1);
    file.take((MAX_ENV + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| "cannot read credential import file")?;
    if bytes.len() > MAX_ENV {
        return Err("credential import file exceeds size limit".into());
    }
    let residential = parse_env(&bytes)?;
    wipe(&mut bytes);
    Ok(settings(&residential))
}

fn parse_env(bytes: &[u8]) -> Result<Residential, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "credential file must be UTF-8")?;
    let mut values: [Option<&str>; 4] = [None; 4];
    let mut protocol: Option<Protocol> = None;
    for line in text.trim_start_matches('\u{feff}').lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .ok_or("invalid credential file assignment")?;
        if key.trim() == "protocol" {
            if protocol.is_some() {
                return Err("credential file contains a duplicate key".into());
            }
            protocol = Some(
                Protocol::parse(value.trim())
                    .ok_or("credential protocol must be socks5 or http")?,
            );
            continue;
        }
        let index = match key.trim() {
            "ip" => 0,
            "port" => 1,
            "username" => 2,
            "password" => 3,
            _ => return Err("credential file contains an unsupported key".into()),
        };
        if values[index].is_some() {
            return Err("credential file contains a duplicate key".into());
        }
        let value = value.trim();
        let value = if value.starts_with('\'') || value.starts_with('"') {
            if value.len() < 2 || value.as_bytes().last() != value.as_bytes().first() {
                return Err("credential file has an unterminated quoted value".into());
            }
            &value[1..value.len() - 1]
        } else {
            value
        };
        if value.is_empty() || value.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n') {
            return Err("credential file contains an empty or invalid value".into());
        }
        values[index] = Some(value);
    }
    let [ip, port, user, password] = values
        .map(|value| value.ok_or("credential file must define ip, port, username and password"));
    let ip = ip?;
    let port: u16 = port?.parse().map_err(|_| "credential port is invalid")?;
    build(
        protocol.unwrap_or_default(),
        Endpoint::parse(ip, port)?,
        user?.as_bytes(),
        password?.as_bytes(),
    )
}

/// The fixture credential spoken to as an HTTP proxy.
#[cfg(test)]
pub(crate) fn http_fixture(endpoint: SocketAddrV4) -> Residential {
    Residential {
        protocol: Protocol::Http,
        ..fixture(endpoint)
    }
}

#[cfg(test)]
pub(crate) fn fixture(endpoint: SocketAddrV4) -> Residential {
    parse_env(
        format!(
            "ip={}\nport={}\nusername=fixture-user\npassword=fixture-password\n",
            endpoint.ip(),
            endpoint.port()
        )
        .as_bytes(),
    )
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_literal_credentials_without_expansion() {
        let credential = parse_env(b"# fixture\r\nip=127.0.0.1\r\nport=1080\r\nusername='user'\r\npassword=\"p$#=word\"\r\n").unwrap();
        let mut packet = [0; 513];
        let len = credential.auth_packet(&mut packet);
        assert_eq!(&packet[..len], b"\x01\x04user\x08p$#=word");
        wipe(&mut packet);
    }

    #[test]
    fn settings_reach_the_auth_packet_byte_for_byte() {
        for (username, password) in [("user", "\"q\""), ("'u'", "'lead"), (" spaced ", "p=a#ss ")] {
            let settings = crate::desktop_store::ResidentialSettings {
                protocol: Protocol::Socks5,
                ip: " 192.0.2.10 ".into(),
                port: 1080,
                username: username.into(),
                password: password.into(),
            };
            let credential = from_settings(&settings).unwrap();
            let mut packet = [0; 513];
            let len = credential.auth_packet(&mut packet);
            let mut expected = vec![1, username.len() as u8];
            expected.extend_from_slice(username.as_bytes());
            expected.push(password.len() as u8);
            expected.extend_from_slice(password.as_bytes());
            assert_eq!(&packet[..len], expected.as_slice());
            let back = super::settings(&credential);
            assert_eq!(
                (back.username.as_str(), back.password.as_str()),
                (username, password)
            );
            wipe(&mut packet);
        }
    }

    #[test]
    fn settings_reject_empty_or_oversized_fields() {
        let base = crate::desktop_store::ResidentialSettings {
            protocol: Protocol::Socks5,
            ip: "192.0.2.10".into(),
            port: 1080,
            username: "user".into(),
            password: "secret".into(),
        };
        for broken in [
            crate::desktop_store::ResidentialSettings {
                password: String::new(),
                ..base.clone()
            },
            crate::desktop_store::ResidentialSettings {
                username: "u".repeat(256),
                ..base.clone()
            },
            crate::desktop_store::ResidentialSettings {
                ip: "http://proxy.example".into(),
                ..base.clone()
            },
            crate::desktop_store::ResidentialSettings {
                port: 0,
                ..base.clone()
            },
        ] {
            assert!(from_settings(&broken).is_err());
        }
        assert!(from_settings(&base).is_ok());
    }

    #[test]
    fn the_server_may_be_a_host_name_and_is_kept_as_typed() {
        let settings = crate::desktop_store::ResidentialSettings {
            protocol: Protocol::Socks5,
            ip: "Gate-1.proxy.example".into(),
            port: 7777,
            username: "user".into(),
            password: "secret".into(),
        };
        let credential = from_settings(&settings).unwrap();
        assert_eq!(credential.endpoint().address(), None);
        assert_eq!(
            credential.endpoint().to_string(),
            "Gate-1.proxy.example:7777"
        );
        assert!(super::settings(&credential) == settings);
        assert!(super::settings(&credential.clone()) == settings);
        let imported = parse_env(b"ip=gate.example\nport=7777\nusername=u\npassword=p\n").unwrap();
        assert_eq!(imported.endpoint().to_string(), "gate.example:7777");
        let literal = parse_env(b"ip=192.0.2.10\nport=1080\nusername=u\npassword=p\n").unwrap();
        assert_eq!(
            literal.endpoint().address(),
            Some("192.0.2.10:1080".parse().unwrap())
        );
    }

    #[test]
    fn a_server_that_is_neither_an_address_nor_a_plain_host_name_is_refused() {
        for host in [
            "",
            "localhost",
            "192.168.1.300",
            "1.2.3",
            "::1",
            "gate.example:7777",
            "http://gate.example",
            "gate.example/path",
            "gate .example",
            "gate..example",
            "gate.example.",
            "\u{4ee3}\u{7406}.example",
        ] {
            assert!(Endpoint::parse(host, 1080).is_err(), "{host}");
        }
        for host in ["0.0.0.0", "224.0.0.1", "255.255.255.255", "169.254.1.1"] {
            assert!(Endpoint::parse(host, 1080).is_err(), "{host}");
        }
        assert!(Endpoint::parse("gate.example", 0).is_err());
        assert!(Endpoint::parse("gate.example", 1080).is_ok());
    }

    #[test]
    fn rejects_ambiguous_or_invalid_credentials_without_echoing_input() {
        for source in [
            "ip=127.0.0.1\nport=0\nusername=fixture\npassword=fixture",
            "ip=::1\nport=1080\nusername=fixture\npassword=fixture",
            "ip=127.0.0.1\nport=1080\nusername=fixture\npassword=fixture\npassword=other",
            "ip=127.0.0.1\nport=1080\nusername=fixture\npassword='unterminated",
            "ip=127.0.0.1\nport=1080\nusername=fixture\npassword=fixture\nextra=other",
        ] {
            assert!(parse_env(source.as_bytes()).is_err());
        }
        assert!(valid_name("../fixture").is_err());
    }

    #[test]
    fn base64_matches_rfc_4648_vectors() {
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            let mut out = Vec::new();
            base64(input.as_bytes(), &mut out);
            assert_eq!(out, expected.as_bytes());
        }
    }

    #[test]
    fn http_credentials_become_one_basic_header_value() {
        let settings = crate::desktop_store::ResidentialSettings {
            protocol: Protocol::Http,
            ip: "192.0.2.10".into(),
            port: 8080,
            username: "Aladdin".into(),
            password: "open sesame".into(),
        };
        let credential = from_settings(&settings).unwrap();
        assert_eq!(credential.protocol(), Protocol::Http);
        let mut header = Vec::new();
        credential.append_basic_authorization(&mut header);
        assert_eq!(header, b"Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ==");
        assert!(super::settings(&credential) == settings);
        // A colon in the username would split differently on the proxy.
        let colon = crate::desktop_store::ResidentialSettings {
            username: "a:b".into(),
            ..settings.clone()
        };
        assert!(from_settings(&colon).is_err());
        // SOCKS5 sends the username as its own field, so a colon is fine there.
        assert!(
            from_settings(&crate::desktop_store::ResidentialSettings {
                protocol: Protocol::Socks5,
                ..colon
            })
            .is_ok()
        );
    }

    #[test]
    fn an_import_file_may_name_the_protocol() {
        let http = parse_env(b"protocol=http\nip=192.0.2.10\nport=8080\nusername=u\npassword=p\n")
            .unwrap();
        assert_eq!(http.protocol(), Protocol::Http);
        let socks = parse_env(b"ip=192.0.2.10\nport=1080\nusername=u\npassword=p\n").unwrap();
        assert_eq!(socks.protocol(), Protocol::Socks5);
        assert!(
            parse_env(b"protocol=ftp\nip=192.0.2.10\nport=21\nusername=u\npassword=p\n").is_err()
        );
    }
}
