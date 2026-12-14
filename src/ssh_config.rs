//! Reading OpenSSH's `~/.ssh/config`, to import its hosts as saved sessions.
//!
//! Every name on a `Host` line without wildcards becomes a session, with the
//! settings OpenSSH would use for it: blocks are read in order and the first
//! value found for an option wins, so `Host *` at the end supplies
//! defaults. Read: `HostName`, `User`, `Port`, `IdentityFile`, `ProxyJump`,
//! `LocalForward`, `RemoteForward`, `DynamicForward`, and `Include`.
//! `Match` blocks can't be evaluated here and are skipped. Options Oxterm
//! has no equivalent for are reported as notes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::config::{Protocol, SavedSession};
use crate::forward::{self, Forward, Kind};
use crate::jump::Jump;

/// One host from the file, as a session ready to save (no folder yet).
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigHost {
    pub session: SavedSession,
    /// What couldn't be carried over, for the import list.
    pub notes: Vec<String>,
}

/// `~/.ssh/config`.
pub fn default_path() -> Option<PathBuf> {
    std::env::home_dir().map(|h| h.join(".ssh").join("config"))
}

/// Read the file at `path`. `~` and relative `Include`s are resolved
/// against the user's home folder, as OpenSSH does.
pub fn load(path: &Path) -> Result<Vec<ConfigHost>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("could not read {}", path.display()))?;
    let home = std::env::home_dir().unwrap_or_default();
    Ok(parse(&text, &home))
}

/// Parse a config file's text. `home` is used for `~`, `%d` and relative
/// `Include` paths (relative to `home/.ssh`).
pub fn parse(text: &str, home: &Path) -> Vec<ConfigHost> {
    let mut reader = Reader {
        home: home.to_path_buf(),
        // Options before the first Host line apply to every host.
        blocks: vec![Block {
            patterns: vec!["*".into()],
            options: Vec::new(),
        }],
        aliases: Vec::new(),
    };
    reader.read(text, 0);
    let mut hosts = Vec::new();
    for alias in &reader.aliases {
        hosts.push(reader.host(alias));
    }
    hosts
}

/// A `Host` (or `Match`) block: who it applies to and its options in order.
struct Block {
    /// `Host` patterns; empty for a `Match` block, which never applies.
    patterns: Vec<String>,
    options: Vec<(String, Vec<String>)>,
}

impl Block {
    /// OpenSSH's rule: some pattern matches and no negated one does.
    fn applies_to(&self, alias: &str) -> bool {
        let mut matched = false;
        for pattern in &self.patterns {
            match pattern.strip_prefix('!') {
                Some(negated) if glob(negated, alias) => return false,
                Some(_) => {}
                None => matched |= glob(pattern, alias),
            }
        }
        matched
    }
}

struct Reader {
    home: PathBuf,
    blocks: Vec<Block>,
    /// Host names without wildcards, in the order first seen.
    aliases: Vec<String>,
}

/// How deep `Include`s may nest, against include loops.
const MAX_INCLUDE_DEPTH: usize = 8;

impl Reader {
    fn read(&mut self, text: &str, depth: usize) {
        for line in text.lines() {
            let Some((keyword, args)) = split_line(line) else {
                continue;
            };
            match keyword.as_str() {
                "host" => {
                    for pattern in &args {
                        let plain = !pattern.starts_with('!')
                            && !pattern.contains(['*', '?'])
                            && !pattern.is_empty();
                        if plain && !self.aliases.iter().any(|a| a == pattern) {
                            self.aliases.push(pattern.clone());
                        }
                    }
                    self.blocks.push(Block {
                        patterns: args,
                        options: Vec::new(),
                    });
                }
                "match" => self.blocks.push(Block {
                    patterns: Vec::new(),
                    options: Vec::new(),
                }),
                "include" if depth < MAX_INCLUDE_DEPTH => {
                    for pattern in &args {
                        for file in self.include_files(pattern) {
                            if let Ok(text) = std::fs::read_to_string(&file) {
                                self.read(&text, depth + 1);
                            }
                        }
                    }
                }
                _ => {
                    if let Some(block) = self.blocks.last_mut() {
                        block.options.push((keyword, args));
                    }
                }
            }
        }
    }

    /// The files an `Include` names: `~` expanded, relative to `~/.ssh`,
    /// with `*` and `?` allowed in the file name, sorted like OpenSSH.
    fn include_files(&self, pattern: &str) -> Vec<PathBuf> {
        let expanded = self.expand_tilde(pattern);
        let path = if expanded.is_absolute() {
            expanded
        } else {
            self.home.join(".ssh").join(expanded)
        };
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !name.contains(['*', '?']) {
            return vec![path];
        }
        let Some(dir) = path.parent() else {
            return Vec::new();
        };
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| glob(&name, &e.file_name().to_string_lossy()))
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .collect();
        files.sort();
        files
    }

    fn expand_tilde(&self, text: &str) -> PathBuf {
        match text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\")) {
            Some(rest) => self.home.join(rest),
            None if text == "~" => self.home.clone(),
            None => PathBuf::from(text),
        }
    }

    /// The settings OpenSSH would use for `alias`.
    fn host(&self, alias: &str) -> ConfigHost {
        let mut first: HashMap<&str, &[String]> = HashMap::new();
        let mut identities: Vec<&[String]> = Vec::new();
        let mut forwards: Vec<(Kind, &[String])> = Vec::new();
        for block in self.blocks.iter().filter(|b| b.applies_to(alias)) {
            for (keyword, args) in &block.options {
                match keyword.as_str() {
                    "identityfile" => identities.push(args.as_slice()),
                    "localforward" => forwards.push((Kind::Local, args.as_slice())),
                    "remoteforward" => forwards.push((Kind::Remote, args.as_slice())),
                    "dynamicforward" => forwards.push((Kind::Dynamic, args.as_slice())),
                    other => {
                        first.entry(other).or_insert(args.as_slice());
                    }
                }
            }
        }
        let value = |key: &str| first.get(key).and_then(|a| a.first()).map(String::as_str);
        let mut notes = Vec::new();

        let host = value("hostname")
            .map(|h| h.replace("%h", alias).replace("%%", "%"))
            .unwrap_or_else(|| alias.to_string());
        let user = value("user").unwrap_or_default().to_string();
        let port = match value("port") {
            None => 22,
            Some(p) => match p.parse::<u16>() {
                Ok(n) if n > 0 => n,
                _ => {
                    notes.push(format!("port '{p}' isn't valid; using 22"));
                    22
                }
            },
        };

        let expand = |text: &str| -> PathBuf {
            let text = text
                .replace("%d", &self.home.display().to_string())
                .replace("%h", &host)
                .replace("%r", &user)
                .replace("%%", "%");
            self.expand_tilde(&text)
        };
        let identity = identities
            .first()
            .and_then(|args| args.first())
            .filter(|f| !f.eq_ignore_ascii_case("none"))
            .map(|f| expand(f));
        if identities.len() > 1 {
            notes.push("several IdentityFile lines: only the first is used".into());
        }

        let jump = match value("proxyjump") {
            None => None,
            Some(j) if j.eq_ignore_ascii_case("none") => None,
            Some(j) => {
                let first_hop = j.split(',').next().unwrap_or_default();
                if j.contains(',') {
                    notes.push(format!("ProxyJump {j}: only the first jump host is used"));
                }
                match first_hop.parse::<Jump>() {
                    Ok(jump) => Some(jump),
                    Err(e) => {
                        notes.push(format!("ProxyJump {j} left out: {e}"));
                        None
                    }
                }
            }
        };
        if value("proxycommand").is_some_and(|c| !c.eq_ignore_ascii_case("none")) {
            notes.push("ProxyCommand isn't supported: the connection is made directly".into());
        }

        let mut list = Vec::new();
        for (kind, args) in forwards {
            let (source, destination) = match (kind, args) {
                (Kind::Dynamic, [source, ..]) => (source.as_str(), ""),
                (_, [source, destination, ..]) => (source.as_str(), destination.as_str()),
                (Kind::Remote, [_]) => {
                    notes.push("a RemoteForward without a destination isn't supported".into());
                    continue;
                }
                _ => continue,
            };
            match Forward::from_parts(kind, source, destination) {
                Ok(f) => list.push(f),
                Err(e) => notes.push(format!("a {} forward left out: {e}", kind.letter())),
            }
        }
        // Later forwards that clash with earlier ones are dropped, like the
        // session editor would refuse them.
        let mut forwards: Vec<Forward> = Vec::new();
        for f in list {
            let mut candidate = forwards.clone();
            candidate.push(f.clone());
            match forward::check_list(&candidate) {
                Ok(()) => forwards.push(f),
                Err(e) => notes.push(format!("forward {f} left out: {e}")),
            }
        }

        ConfigHost {
            session: SavedSession {
                name: alias.to_string(),
                folder: String::new(),
                protocol: Protocol::Ssh,
                host,
                port,
                user,
                identity,
                jump,
                forwards,
                serial: None,
                on_login: String::new(),
            },
            notes,
        }
    }
}

/// A line's keyword (lowercased) and arguments, or `None` for blank lines
/// and comments. `Keyword value`, `Keyword=value` and `Keyword = value` are
/// all allowed; arguments may be double-quoted.
fn split_line(line: &str) -> Option<(String, Vec<String>)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let end = line
        .find(|c: char| c.is_whitespace() || c == '=')
        .unwrap_or(line.len());
    let keyword = line[..end].to_ascii_lowercase();
    let rest = line[end..].trim_start();
    let rest = rest.strip_prefix('=').unwrap_or(rest).trim_start();

    let mut args = Vec::new();
    let mut current = String::new();
    let (mut quoted, mut any) = (false, false);
    for c in rest.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any {
                    args.push(std::mem::take(&mut current));
                    any = false;
                }
            }
            c => {
                current.push(c);
                any = true;
            }
        }
    }
    if any {
        args.push(current);
    }
    Some((keyword, args))
}

/// `*` and `?` wildcards, ignoring case, as in `Host` patterns.
fn glob(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    // Classic backtracking matcher: remember the last `*` and retry from it.
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = r#"
# Global options apply to every host.
ServerAliveInterval 30

Host web web-staging
    HostName %h.example.com
    User deploy
    IdentityFile ~/.ssh/deploy_ed25519
    IdentityFile ~/.ssh/other
    LocalForward 8080 localhost:80
    LocalForward 8080 localhost:81
    DynamicForward 1080

Host db
    HostName=10.0.0.5
    Port = 2222
    ProxyJump ops@bastion.example.com:2200
    RemoteForward 9000 localhost:3000
    RemoteForward 9001

Host legacy
    ProxyCommand ssh -W %h:%p gateway
    Port nope

Match host *.corp
    User ignored

Host "quoted name" !web *.internal
    HostName q.example.com
    User q

Host *
    User fallback
    IdentityFile "~/.ssh/id_ed25519"
"#;

    fn by_name<'a>(hosts: &'a [ConfigHost], name: &str) -> &'a ConfigHost {
        hosts.iter().find(|h| h.session.name == name).unwrap()
    }

    #[test]
    fn reads_hosts_like_openssh() {
        let home = Path::new("/home/ann");
        let hosts = parse(CONFIG, home);
        let names: Vec<_> = hosts.iter().map(|h| h.session.name.as_str()).collect();
        assert_eq!(names, ["web", "web-staging", "db", "legacy", "quoted name"]);

        let web = by_name(&hosts, "web");
        assert_eq!(web.session.host, "web.example.com");
        assert_eq!(web.session.user, "deploy", "first value wins over Host *");
        assert_eq!(web.session.port, 22);
        assert_eq!(
            web.session.identity.as_deref(),
            Some(home.join(".ssh/deploy_ed25519").as_path())
        );
        let forwards: Vec<String> = web.session.forwards.iter().map(|f| f.to_string()).collect();
        assert_eq!(forwards, ["L 8080:localhost:80", "D 1080"]);
        assert!(web.notes.iter().any(|n| n.contains("IdentityFile")));
        assert!(
            web.notes.iter().any(|n| n.contains("left out")),
            "clashing 8080"
        );

        let staging = by_name(&hosts, "web-staging");
        assert_eq!(staging.session.host, "web-staging.example.com");

        let db = by_name(&hosts, "db");
        assert_eq!(
            (db.session.host.as_str(), db.session.port),
            ("10.0.0.5", 2222)
        );
        assert_eq!(db.session.user, "fallback");
        assert_eq!(
            db.session.jump.as_ref().unwrap().to_string(),
            "ops@bastion.example.com:2200"
        );
        let forwards: Vec<String> = db.session.forwards.iter().map(|f| f.to_string()).collect();
        assert_eq!(forwards, ["R 9000:localhost:3000"]);
        assert!(db.notes.iter().any(|n| n.contains("without a destination")));
        assert_eq!(
            db.session.identity.as_deref(),
            Some(home.join(".ssh/id_ed25519").as_path()),
            "quoted value, from Host *"
        );

        let legacy = by_name(&hosts, "legacy");
        assert_eq!(legacy.session.host, "legacy");
        assert_eq!(legacy.session.port, 22);
        assert!(legacy.notes.iter().any(|n| n.contains("ProxyCommand")));
        assert!(legacy.notes.iter().any(|n| n.contains("port 'nope'")));

        // The Match block is skipped; the quoted name is a host.
        assert_eq!(by_name(&hosts, "quoted name").session.user, "q");
        for host in &hosts {
            assert!(host.session.validate().is_ok(), "{:?}", host.session);
        }
    }

    #[test]
    fn negated_patterns_exclude() {
        let block = Block {
            patterns: vec!["*.lan".into(), "!printer.lan".into()],
            options: Vec::new(),
        };
        assert!(block.applies_to("nas.lan"));
        assert!(block.applies_to("NAS.LAN"));
        assert!(!block.applies_to("printer.lan"));
        assert!(!block.applies_to("example.com"));
    }

    #[test]
    fn globs() {
        assert!(glob("*", "anything"));
        assert!(glob("web-?", "web-1"));
        assert!(!glob("web-?", "web-10"));
        assert!(glob("*.example.*", "a.example.com"));
        assert!(glob("a*b*c", "aXbYbZc"));
        assert!(!glob("a*b*c", "aXbYbZ"));
        assert!(glob("", ""));
        assert!(!glob("", "x"));
    }

    #[test]
    fn includes_are_followed() {
        let home = tempfile::tempdir().unwrap();
        let ssh = home.path().join(".ssh");
        std::fs::create_dir_all(ssh.join("conf.d")).unwrap();
        std::fs::write(ssh.join("conf.d/b.conf"), "Host b\n  HostName b.lan\n").unwrap();
        std::fs::write(ssh.join("conf.d/a.conf"), "Host a\n  User ann\n").unwrap();
        std::fs::write(ssh.join("conf.d/notes.txt"), "Host ignored\n").unwrap();
        // An include of itself stops at the depth limit instead of looping.
        std::fs::write(ssh.join("loop"), "Include loop\nHost looped\n").unwrap();
        let text = "Include conf.d/*.conf\nInclude ~/.ssh/loop\nHost main\n";
        let hosts = parse(text, home.path());
        let names: Vec<_> = hosts.iter().map(|h| h.session.name.as_str()).collect();
        assert_eq!(names, ["a", "b", "looped", "main"]);
        assert_eq!(by_name(&hosts, "a").session.user, "ann");
        assert_eq!(by_name(&hosts, "b").session.host, "b.lan");
    }
}
