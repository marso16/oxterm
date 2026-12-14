//! Import saved sessions from PuTTY.
//!
//! PuTTY stores sessions in the Windows registry under
//! `HKEY_CURRENT_USER\Software\SimonTatham\PuTTY\Sessions\<name>`, with the
//! name %-escaped (see PuTTY's `windows/utils/escape_registry_key.c`).
//! Sessions can be read from the registry directly (Windows only) or from a
//! `.reg` file exported with `regedit`, e.g. to move them from another PC.

use std::path::PathBuf;

use anyhow::{Result, bail};

use crate::config::{Config, Protocol, SavedSession};
use crate::forward::{Forward, Kind};
use crate::jump::Jump;
use crate::serial::{Flow, Parity, SerialConfig, StopBits};

/// The registry path PuTTY uses (`PUTTY_REG_POS` + `\Sessions`).
pub const SESSIONS_KEY: &str = r"Software\SimonTatham\PuTTY\Sessions";
/// PuTTY's template for new sessions; not a real session.
const DEFAULT_SETTINGS: &str = "Default Settings";
/// PuTTY's `ProxyMethod` for an SSH proxy with port forwarding.
const PROXY_SSH_TCPIP: u32 = 6;

/// One PuTTY session, with just the fields Oxterm uses.
#[derive(Debug, Clone, PartialEq)]
pub struct PuttySession {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    /// PuTTY's protocol name: "ssh", "telnet", "serial", "raw", ...
    pub protocol: String,
    pub key_file: Option<PathBuf>,
    /// Port forwards PuTTY could start; ones Oxterm can't read are skipped.
    pub forwards: Vec<Forward>,
    /// For serial sessions: the line (e.g. "COM3") and its settings.
    pub serial: Option<(String, SerialConfig)>,
    /// PuTTY's "SSH to proxy and use port forwarding" proxy, which is a
    /// jump host.
    pub jump: Option<Jump>,
}

impl PuttySession {
    pub fn is_ssh(&self) -> bool {
        self.protocol == "ssh"
    }

    /// The Oxterm protocol for this session, if Oxterm has it.
    fn oxterm_protocol(&self) -> Option<Protocol> {
        match self.protocol.as_str() {
            "ssh" => Some(Protocol::Ssh),
            "telnet" => Some(Protocol::Telnet),
            "serial" => Some(Protocol::Serial),
            _ => None,
        }
    }

    /// Build from raw registry values. `get_str`/`get_u32` look up a value
    /// by name. Returns `None` for entries that aren't usable sessions.
    fn from_values(
        raw_name: &str,
        get_str: impl Fn(&str) -> Option<String>,
        get_u32: impl Fn(&str) -> Option<u32>,
    ) -> Option<Self> {
        let name = unescape_name(raw_name);
        if name == DEFAULT_SETTINGS {
            return None;
        }
        // PuTTY accepts "user@host" in the host field; a separate user
        // name wins if both are set.
        let host_field = get_str("HostName").unwrap_or_default();
        let (user_in_host, host) = match host_field.trim().rsplit_once('@') {
            Some((u, h)) => (u.to_string(), h.to_string()),
            None => (String::new(), host_field.trim().to_string()),
        };
        let user = get_str("UserName")
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty())
            .unwrap_or(user_in_host);
        // A missing protocol means PuTTY's default, SSH.
        let protocol = get_str("Protocol")
            .map(|p| p.trim().to_ascii_lowercase())
            .filter(|p| !p.is_empty() && p != "default")
            .unwrap_or_else(|| "ssh".to_string());
        let default_port = if protocol == "telnet" { 23 } else { 22 };
        let port = get_u32("PortNumber")
            .and_then(|p| u16::try_from(p).ok())
            .filter(|&p| p != 0)
            .unwrap_or(default_port);
        // PuTTY's serial settings, with its defaults when missing.
        let serial = (protocol == "serial").then(|| {
            let line = get_str("SerialLine").unwrap_or_default().trim().to_string();
            let config = SerialConfig {
                speed: get_u32("SerialSpeed").filter(|&s| s > 0).unwrap_or(9600),
                data_bits: get_u32("SerialDataBits")
                    .and_then(|b| u8::try_from(b).ok())
                    .filter(|b| (5..=8).contains(b))
                    .unwrap_or(8),
                // Stored in half bits: 2 = 1, 3 = 1.5, 4 = 2.
                stop_bits: match get_u32("SerialStopHalfbits") {
                    Some(3) => StopBits::OneAndHalf,
                    Some(4) => StopBits::Two,
                    _ => StopBits::One,
                },
                parity: match get_u32("SerialParity") {
                    Some(1) => Parity::Odd,
                    Some(2) => Parity::Even,
                    Some(3) => Parity::Mark,
                    Some(4) => Parity::Space,
                    _ => Parity::None,
                },
                flow: match get_u32("SerialFlowControl") {
                    Some(0) => Flow::None,
                    Some(2) => Flow::RtsCts,
                    Some(3) => Flow::DsrDtr,
                    _ => Flow::XonXoff,
                },
            };
            (line, config)
        });
        let key_file = get_str("PublicKeyFile")
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .map(PathBuf::from);
        let forwards = get_str("PortForwardings")
            .map(|list| parse_port_forwardings(&list))
            .unwrap_or_default();
        // Proxy type 6 is PuTTY's PROXY_SSH_TCPIP: log in to the proxy
        // over SSH and forward the connection through it. Other proxy
        // types (SOCKS, HTTP, ...) have no Oxterm equivalent.
        let jump = (get_u32("ProxyMethod") == Some(PROXY_SSH_TCPIP))
            .then(|| {
                let host = get_str("ProxyHost")?.trim().to_string();
                if host.is_empty() {
                    return None;
                }
                Some(Jump {
                    user: get_str("ProxyUsername")
                        .map(|u| u.trim().to_string())
                        .unwrap_or_default(),
                    host,
                    port: get_u32("ProxyPort")
                        .and_then(|p| u16::try_from(p).ok())
                        .filter(|&p| p != 0)
                        .unwrap_or(22),
                })
            })
            .flatten();
        Some(Self {
            name,
            host,
            port,
            user,
            protocol,
            key_file,
            forwards,
            serial,
            jump,
        })
    }

    /// Why this session can't be imported, if it can't.
    pub fn problem(&self) -> Option<String> {
        match self.oxterm_protocol() {
            None => Some(format!("{} sessions aren't supported", self.protocol)),
            Some(Protocol::Serial) => match &self.serial {
                Some((line, _)) if !line.is_empty() => None,
                _ => Some("no serial line".into()),
            },
            Some(_) if self.host.is_empty() => Some("no host name".into()),
            Some(_) => None,
        }
    }

    /// Convert to an Oxterm session in `folder`, choosing a name that
    /// doesn't clash with `config` or with names in `taken`.
    pub fn to_saved(&self, folder: &str, config: &Config, taken: &[String]) -> SavedSession {
        let free =
            |n: &str| config.find(n).is_none() && !taken.iter().any(|t| t.eq_ignore_ascii_case(n));
        let mut name = self.name.clone();
        let mut n = 2;
        while !free(&name) {
            name = format!("{} ({n})", self.name);
            n += 1;
        }
        let protocol = self.oxterm_protocol().unwrap_or_default();
        let ssh = protocol == Protocol::Ssh;
        let (host, serial) = match (&self.serial, protocol) {
            (Some((line, config)), Protocol::Serial) => (line.clone(), Some(*config)),
            _ => (self.host.clone(), None),
        };
        SavedSession {
            name,
            folder: folder.to_string(),
            protocol,
            host,
            port: if protocol == Protocol::Serial {
                22
            } else {
                self.port
            },
            user: if ssh {
                self.user.clone()
            } else {
                String::new()
            },
            identity: if ssh { self.key_file.clone() } else { None },
            forwards: if ssh {
                self.forwards.clone()
            } else {
                Vec::new()
            },
            serial,
            on_login: String::new(),
            jump: if ssh { self.jump.clone() } else { None },
        }
    }
}

/// Read PuTTY's `PortForwardings` value (see `gppmap`/`wmap` in PuTTY's
/// `settings.c`): comma-separated `key=value` entries with `\` escaping
/// `,` `=` and `\`. The key is an optional `4`/`6` (IP version), a type
/// letter `L`/`R`/`D` and the source `[address:]port`; the value is the
/// destination `host:port`, empty for `D`. For example
/// `L8080=localhost:80,R9000=localhost:3000,4D1080`.
///
/// Entries that don't make sense, or that would clash with an earlier one,
/// are skipped.
pub fn parse_port_forwardings(list: &str) -> Vec<Forward> {
    let mut entries: Vec<(String, String)> = Vec::new();
    let (mut key, mut value, mut in_value) = (String::new(), String::new(), false);
    let mut chars = list.chars();
    while let Some(c) = chars.next() {
        match c {
            ',' => {
                entries.push((std::mem::take(&mut key), std::mem::take(&mut value)));
                in_value = false;
            }
            '=' if !in_value => in_value = true,
            c => {
                let c = if c == '\\' {
                    chars.next().unwrap_or(c)
                } else {
                    c
                };
                if in_value {
                    value.push(c);
                } else {
                    key.push(c);
                }
            }
        }
    }
    entries.push((key, value));

    let mut forwards: Vec<Forward> = Vec::new();
    for (key, value) in entries {
        // The IP version prefix: Oxterm picks it from the address instead.
        let key = key.strip_prefix(['4', '6']).unwrap_or(&key);
        let mut key_chars = key.chars();
        let Some(kind) = key_chars.next().and_then(Kind::from_letter) else {
            continue;
        };
        let destination = if kind == Kind::Dynamic {
            ""
        } else {
            value.as_str()
        };
        let Ok(forward) = Forward::from_parts(kind, key_chars.as_str(), destination) else {
            continue;
        };
        let mut with_it = forwards.clone();
        with_it.push(forward);
        if crate::forward::check_list(&with_it).is_ok() {
            forwards = with_it;
        }
    }
    forwards
}

/// Undo PuTTY's %-escaping of session names (`My%20server` -> `My server`).
pub fn unescape_name(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = raw.get(i + 1..i + 3)
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Sort for display: case-insensitively by name.
fn sorted(mut sessions: Vec<PuttySession>) -> Vec<PuttySession> {
    sessions.sort_by_key(|s| s.name.to_lowercase());
    sessions
}

// ---------------------------------------------------------------- .reg files

/// Parse a `.reg` file exported by `regedit` (UTF-16 with BOM, or the older
/// 8-bit `REGEDIT4` format) and return the PuTTY sessions in it.
pub fn parse_reg_file(bytes: &[u8]) -> Result<Vec<PuttySession>> {
    let text = decode_reg_text(bytes);
    let first = text.lines().next().unwrap_or("").trim();
    if !(first.starts_with("Windows Registry Editor") || first.starts_with("REGEDIT4")) {
        bail!("this is not a registry export (.reg) file");
    }

    let prefix = format!(r"[HKEY_CURRENT_USER\{SESSIONS_KEY}\").to_ascii_lowercase();
    let mut sessions = Vec::new();
    // (raw session name, values) of the section being read.
    let mut current: Option<(String, Vec<(String, RegValue)>)> = None;
    let mut finish = |current: Option<(String, Vec<(String, RegValue)>)>| {
        if let Some((raw, values)) = current {
            let find = |key: &str| {
                values
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(key))
                    .map(|(_, v)| v)
            };
            let session = PuttySession::from_values(
                &raw,
                |k| match find(k) {
                    Some(RegValue::Str(s)) => Some(s.clone()),
                    _ => None,
                },
                |k| match find(k) {
                    Some(RegValue::Dword(d)) => Some(*d),
                    _ => None,
                },
            );
            sessions.extend(session);
        }
    };

    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            finish(current.take());
            // Only direct children of ...\Sessions are sessions.
            if line.to_ascii_lowercase().starts_with(&prefix) && line.ends_with(']') {
                let raw = &line[prefix.len()..line.len() - 1];
                if !raw.is_empty() && !raw.contains('\\') {
                    current = Some((raw.to_string(), Vec::new()));
                }
            }
        } else if let Some((_, values)) = current.as_mut()
            && let Some(kv) = parse_value_line(line)
        {
            values.push(kv);
        }
    }
    finish(current.take());
    Ok(sorted(sessions))
}

#[derive(Debug)]
enum RegValue {
    Str(String),
    Dword(u32),
}

fn decode_reg_text(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

/// Parse `"Name"="value"` or `"Name"=dword:0000abcd`. Other value types
/// (hex, multi-string, ...) aren't needed and are skipped.
fn parse_value_line(line: &str) -> Option<(String, RegValue)> {
    let (name, rest) = parse_quoted(line)?;
    let rest = rest.strip_prefix('=')?;
    if let Some(hex) = rest.strip_prefix("dword:") {
        return Some((
            name,
            RegValue::Dword(u32::from_str_radix(hex.trim(), 16).ok()?),
        ));
    }
    let (value, _) = parse_quoted(rest)?;
    Some((name, RegValue::Str(value)))
}

/// Read a `"..."` string with `\\` and `\"` escapes; return it and the rest.
fn parse_quoted(s: &str) -> Option<(String, &str)> {
    let mut chars = s.strip_prefix('"')?.char_indices();
    let mut out = String::new();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => out.push(chars.next()?.1),
            '"' => return Some((out, &s[i + 2..])),
            c => out.push(c),
        }
    }
    None
}

// ----------------------------------------------------------------- registry

/// Read PuTTY's sessions from this PC's registry.
#[cfg(windows)]
pub fn read_registry() -> Result<Vec<PuttySession>> {
    use anyhow::Context;
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;

    let root = match RegKey::predef(HKEY_CURRENT_USER).open_subkey(SESSIONS_KEY) {
        Ok(key) => key,
        // PuTTY never saved a session on this PC.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).context("could not open PuTTY's registry key"),
    };
    let mut sessions = Vec::new();
    for raw in root.enum_keys().filter_map(|k| k.ok()) {
        let Ok(key) = root.open_subkey(&raw) else {
            continue;
        };
        sessions.extend(PuttySession::from_values(
            &raw,
            |name| key.get_value::<String, _>(name).ok(),
            |name| key.get_value::<u32, _>(name).ok(),
        ));
    }
    Ok(sorted(sessions))
}

/// Reading the registry only works on Windows.
#[cfg(not(windows))]
pub fn read_registry() -> Result<Vec<PuttySession>> {
    bail!("PuTTY's registry can only be read on Windows; import a .reg file instead")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `.reg` export as regedit writes it: UTF-16LE with a BOM, CRLF.
    fn utf16_reg(text: &str) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xFE];
        for unit in text.replace('\n', "\r\n").encode_utf16() {
            bytes.extend(unit.to_le_bytes());
        }
        bytes
    }

    const EXPORT: &str = r#"Windows Registry Editor Version 5.00

[HKEY_CURRENT_USER\Software\SimonTatham\PuTTY\Sessions]

[HKEY_CURRENT_USER\Software\SimonTatham\PuTTY\Sessions\Default%20Settings]
"HostName"=""
"PortNumber"=dword:00000016

[HKEY_CURRENT_USER\Software\SimonTatham\PuTTY\Sessions\Web%20server]
"Present"=dword:00000001
"HostName"="web.example.com"
"PortNumber"=dword:00000016
"UserName"="deploy"
"Protocol"="ssh"
"PublicKeyFile"="C:\\Users\\me\\.ssh\\web key.ppk"
"PortForwardings"="L8080=localhost:80,4D1080,R0.0.0.0:9000=127.0.0.1:3000"
"TerminalModes"="CS7=A,CS8=A"

[HKEY_CURRENT_USER\Software\SimonTatham\PuTTY\Sessions\pi]
"HostName"="pi@192.168.1.20"
"PortNumber"=dword:000008ae
"ProxyMethod"=dword:00000006
"ProxyHost"="bastion.example.com"
"ProxyPort"=dword:00000016
"ProxyUsername"="ann"

[HKEY_CURRENT_USER\Software\SimonTatham\PuTTY\Sessions\old%20switch]
"HostName"="10.0.0.2"
"Protocol"="telnet"
"PortNumber"=dword:00000017
"ProxyMethod"=dword:00000002
"ProxyHost"="socks.example.com"

[HKEY_CURRENT_USER\Software\SimonTatham\PuTTY\Sessions\x-console]
"Protocol"="serial"
"SerialLine"="COM4"
"SerialSpeed"=dword:0001c200
"SerialParity"=dword:00000002
"SerialStopHalfbits"=dword:00000004
"SerialFlowControl"=dword:00000000

[HKEY_CURRENT_USER\Software\SimonTatham\PuTTY\Sessions\y-raw]
"HostName"="10.0.0.3"
"Protocol"="raw"

[HKEY_CURRENT_USER\Software\SimonTatham\PuTTY\Jumplist]
"Recent sessions"="pi"
"#;

    #[test]
    fn parses_regedit_export() {
        let sessions = parse_reg_file(&utf16_reg(EXPORT)).unwrap();
        let names: Vec<_> = sessions.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            ["old switch", "pi", "Web server", "x-console", "y-raw"],
            "sorted, defaults skipped"
        );

        let web = &sessions[2];
        assert_eq!(web.host, "web.example.com");
        assert_eq!(web.port, 22);
        assert_eq!(web.user, "deploy");
        assert_eq!(
            web.key_file.as_deref(),
            Some(std::path::Path::new(r"C:\Users\me\.ssh\web key.ppk"))
        );
        assert!(web.problem().is_none());
        let forwards: Vec<String> = web.forwards.iter().map(|f| f.to_string()).collect();
        assert_eq!(
            forwards,
            [
                "L 8080:localhost:80",
                "D 1080",
                "R 0.0.0.0:9000:127.0.0.1:3000"
            ]
        );
        assert!(sessions[1].forwards.is_empty());

        // "user@host" in HostName, no protocol (= SSH), port 2222.
        let pi = &sessions[1];
        assert_eq!(
            (pi.user.as_str(), pi.host.as_str(), pi.port),
            ("pi", "192.168.1.20", 2222)
        );
        assert!(pi.is_ssh());
        // PuTTY's SSH proxy becomes a jump host; a SOCKS proxy doesn't.
        let saved = pi.to_saved("PuTTY", &Config::default(), &[]);
        assert_eq!(saved.jump.unwrap().to_string(), "ann@bastion.example.com");
        assert!(web.jump.is_none());
        assert!(sessions[0].jump.is_none());

        let telnet = &sessions[0];
        assert!(telnet.problem().is_none());
        let saved = telnet.to_saved("PuTTY", &Config::default(), &[]);
        assert_eq!(saved.protocol, Protocol::Telnet);
        assert_eq!((saved.host.as_str(), saved.port), ("10.0.0.2", 23));

        let console = &sessions[3];
        assert!(console.problem().is_none());
        let saved = console.to_saved("PuTTY", &Config::default(), &[]);
        assert_eq!(saved.protocol, Protocol::Serial);
        assert_eq!(saved.host, "COM4");
        assert_eq!(saved.serial.unwrap().to_string(), "115200 8E2");

        assert!(sessions[4].problem().unwrap().contains("raw"));
    }

    #[test]
    fn accepts_utf8_regedit4_files() {
        let text = "REGEDIT4\n\n[HKEY_CURRENT_USER\\Software\\SimonTatham\\PuTTY\\Sessions\\box]\n\"HostName\"=\"box.lan\"\n";
        let sessions = parse_reg_file(text.as_bytes()).unwrap();
        assert_eq!(sessions[0].host, "box.lan");
        assert_eq!(sessions[0].user, "", "no user: asked when connecting");
    }

    #[test]
    fn rejects_other_files() {
        assert!(parse_reg_file(b"[[session]]\nname = \"x\"").is_err());
    }

    #[test]
    fn unescapes_names_like_putty() {
        assert_eq!(unescape_name("My%20server"), "My server");
        assert_eq!(unescape_name("a%5Cb%2A%3F%25"), r"a\b*?%");
        assert_eq!(unescape_name("%2Ehidden"), ".hidden");
        assert_eq!(unescape_name("caf%C3%A9"), "café");
        assert_eq!(unescape_name("50%"), "50%", "a stray % is kept");
    }

    #[test]
    fn reads_putty_port_forwardings() {
        let list = |text: &str| -> Vec<String> {
            parse_port_forwardings(text)
                .iter()
                .map(|f| f.to_string())
                .collect()
        };
        assert!(list("").is_empty());
        assert_eq!(
            list("6L[::1]:8080=[::1]:80,D1080="),
            ["L [::1]:8080:[::1]:80", "D 1080"]
        );
        // Escaped characters, a broken entry and a clashing port are skipped
        // without losing the rest.
        assert_eq!(
            list(r"L80\=x=h:80,Lnope=h:1,L2222=a:22,D2222,R9000=b:3000"),
            ["L 2222:a:22", "R 9000:b:3000"]
        );
    }

    #[test]
    fn imported_names_never_clash() {
        let s = PuttySession {
            name: "Web".into(),
            host: "h".into(),
            port: 22,
            user: String::new(),
            protocol: "ssh".into(),
            key_file: None,
            forwards: Vec::new(),
            serial: None,
            jump: None,
        };
        let mut config = Config::default();
        assert_eq!(s.to_saved("PuTTY", &config, &[]).name, "Web");
        config
            .upsert(None, s.to_saved("PuTTY", &config, &[]))
            .unwrap();
        assert_eq!(s.to_saved("PuTTY", &config, &[]).name, "Web (2)");
        let taken = vec!["web (2)".to_string()];
        assert_eq!(s.to_saved("PuTTY", &config, &taken).name, "Web (3)");
    }
}
