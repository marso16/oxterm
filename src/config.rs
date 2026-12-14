//! Saved sessions and settings, stored in a TOML file people can read and edit.
//!
//! Location:
//! - **Portable mode:** `oxterm.toml` next to the executable, if that file exists.
//! - Otherwise the platform's config folder: `%APPDATA%\Oxterm\config.toml` on
//!   Windows, `~/.config/oxterm/config.toml` on Linux.
//!
//! Safety rules:
//! - Passwords are never stored.
//! - A file that fails to parse is never overwritten: saving is disabled and
//!   the error is shown, so a typo can't wipe out someone's sessions.
//! - Every change re-reads the file before writing, so two Oxterm windows
//!   don't silently undo each other's edits.
//! - Writes go to a temporary file that is then renamed over the original,
//!   so a crash mid-write can't leave a half-written file.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::forward::{self, Forward};
use crate::jump::Jump;
use crate::serial::SerialConfig;

pub const PORTABLE_FILE_NAME: &str = "oxterm.toml";

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Config {
    pub settings: Settings,
    #[serde(rename = "session", skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<SavedSession>,
    /// Saved commands, sent to a terminal from the snippets list.
    #[serde(rename = "snippet", skip_serializing_if = "Vec::is_empty")]
    pub snippets: Vec<Snippet>,
}

/// A saved command. Sent as if typed; `enter` presses Enter after it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Snippet {
    pub name: String,
    pub command: String,
    #[serde(default = "yes")]
    pub enter: bool,
}

fn yes() -> bool {
    true
}

impl Snippet {
    /// The bytes to send to the terminal. Each line ends with Enter (CR);
    /// the last only if `enter` is set.
    pub fn bytes(&self) -> Vec<u8> {
        let mut text = self.command.replace("\r\n", "\n").replace('\n', "\r");
        if self.enter {
            text.push('\r');
        }
        text.into_bytes()
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    /// Terminal font size in points.
    pub font_size: f32,
    /// Lines of history kept per terminal.
    pub scrollback_lines: usize,
    /// Last window size, restored on start.
    pub window_width: f32,
    pub window_height: f32,
    /// Reconnect automatically when a connection drops.
    pub auto_reconnect: bool,
    /// Look for a newer release when Oxterm starts (Windows only).
    pub check_updates: bool,
    /// The terminal's colour scheme, by name (see the GUI's schemes).
    pub color_scheme: String,
    /// The terminal font's name; empty picks the best installed one.
    pub font: String,
}

impl Settings {
    pub const MIN_FONT_SIZE: f32 = 8.0;
    pub const MAX_FONT_SIZE: f32 = 36.0;
    pub const DEFAULT_FONT_SIZE: f32 = 14.0;
    pub const MAX_SCROLLBACK: usize = 200_000;

    /// Clamp values someone may have hand-edited out of range.
    pub fn sanitized(mut self) -> Self {
        let d = Settings::default();
        if !self.font_size.is_finite() {
            self.font_size = d.font_size;
        }
        self.font_size = self
            .font_size
            .clamp(Self::MIN_FONT_SIZE, Self::MAX_FONT_SIZE);
        self.scrollback_lines = self.scrollback_lines.min(Self::MAX_SCROLLBACK);
        if !(self.window_width.is_finite() && self.window_width >= 200.0) {
            self.window_width = d.window_width;
        }
        if !(self.window_height.is_finite() && self.window_height >= 150.0) {
            self.window_height = d.window_height;
        }
        self
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            font_size: Self::DEFAULT_FONT_SIZE,
            scrollback_lines: 10_000,
            window_width: 760.0,
            window_height: 470.0,
            auto_reconnect: true,
            check_updates: true,
            color_scheme: String::new(),
            font: String::new(),
        }
    }
}

/// How a session connects.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    Ssh,
    Telnet,
    Serial,
}

impl Protocol {
    pub const ALL: [Protocol; 3] = [Protocol::Ssh, Protocol::Telnet, Protocol::Serial];

    pub fn label(self) -> &'static str {
        match self {
            Protocol::Ssh => "SSH",
            Protocol::Telnet => "Telnet",
            Protocol::Serial => "Serial",
        }
    }

    pub fn default_port(self) -> u16 {
        match self {
            Protocol::Telnet => 23,
            _ => 22,
        }
    }

    fn is_ssh(&self) -> bool {
        *self == Protocol::Ssh
    }
}

/// A saved connection. Names are unique (case-insensitively); the folder only
/// groups sessions in the list, with `/` separating nested folders.
///
/// For serial sessions, `host` holds the serial line ("COM3") and `serial`
/// its settings; `port`, `user`, `identity` and `forwards` are unused.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SavedSession {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub folder: String,
    #[serde(default, skip_serializing_if = "Protocol::is_ssh")]
    pub protocol: Protocol,
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// Empty means "ask when connecting", like PuTTY's "login as:" prompt.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<PathBuf>,
    /// Reach the server through this SSH server first (OpenSSH's
    /// `ProxyJump`), e.g. `jump = "ann@bastion.example.com"`. SSH only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jump: Option<Jump>,
    /// Port forwards started with every connection, written like OpenSSH's
    /// options: `forwards = ["L 8080:localhost:80", "D 1080"]`. See
    /// [`crate::forward`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forwards: Vec<Forward>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<SerialConfig>,
    /// Typed into the shell once it's open, one command per line, e.g.
    /// `cd /var/www`. Not for passwords: the file isn't encrypted.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub on_login: String,
}

fn default_port() -> u16 {
    22
}

impl SavedSession {
    /// Check the fields a connection needs. Returns a message for the user.
    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("Enter a session name.".into());
        }
        if self.protocol == Protocol::Serial {
            if self.host.trim().is_empty() {
                return Err("Enter the serial line, e.g. COM3.".into());
            }
            return self.serial.unwrap_or_default().validate();
        }
        if self.host.trim().is_empty() {
            return Err("Enter a host name.".into());
        }
        if self.host.chars().any(char::is_whitespace) {
            return Err("The host name can't contain spaces.".into());
        }
        if self.user.chars().any(char::is_whitespace) {
            return Err("The user name can't contain spaces.".into());
        }
        if self.port == 0 {
            return Err("Port 0 is not valid.".into());
        }
        forward::check_list(&self.forwards)
    }
}

impl Config {
    pub fn find(&self, name: &str) -> Option<&SavedSession> {
        self.sessions
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(name))
    }

    fn position(&self, name: &str) -> Option<usize> {
        self.sessions
            .iter()
            .position(|s| s.name.eq_ignore_ascii_case(name))
    }

    /// Save `session`. `original_name` is the name it had when the user
    /// started editing (None for a new session), so a rename replaces the
    /// old entry instead of duplicating it.
    pub fn upsert(&mut self, original_name: Option<&str>, session: SavedSession) -> Result<()> {
        if let Err(msg) = session.validate() {
            bail!(msg);
        }
        let existing = original_name.and_then(|n| self.position(n));
        if let Some(clash) = self.position(&session.name)
            && Some(clash) != existing
        {
            bail!(
                "A session named '{}' already exists.",
                self.sessions[clash].name
            );
        }
        match existing {
            Some(i) => self.sessions[i] = session,
            None => self.sessions.push(session),
        }
        Ok(())
    }

    pub fn remove(&mut self, name: &str) -> bool {
        match self.position(name) {
            Some(i) => {
                self.sessions.remove(i);
                true
            }
            None => false,
        }
    }
}

/// The config file on disk plus its last loaded contents.
pub struct ConfigStore {
    path: PathBuf,
    config: Config,
    /// Why the file couldn't be read. While set, nothing is written.
    load_error: Option<String>,
}

impl ConfigStore {
    /// Load from the default location (see the module docs).
    pub fn load_default() -> Self {
        Self::load(default_path())
    }

    /// Load from `path`. A missing file is fine (first run); a broken one
    /// disables saving.
    pub fn load(path: PathBuf) -> Self {
        match read(&path) {
            Ok(config) => Self {
                path,
                config,
                load_error: None,
            },
            Err(e) => Self {
                load_error: Some(format!(
                    "Could not read {}: {e:#}. Fix or remove the file; until then changes are not saved.",
                    path.display()
                )),
                path,
                config: Config::default(),
            },
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    pub fn is_portable(&self) -> bool {
        self.path
            .file_name()
            .is_some_and(|n| n == PORTABLE_FILE_NAME)
    }

    /// Re-read the file, apply `change`, and write it back. On any error the
    /// file and the in-memory copy are left as they were.
    pub fn update(&mut self, change: impl FnOnce(&mut Config) -> Result<()>) -> Result<()> {
        if let Some(e) = &self.load_error {
            bail!("{e}");
        }
        // Pick up edits from other Oxterm windows or a text editor.
        let mut fresh = read(&self.path)?;
        change(&mut fresh)?;
        write(&self.path, &fresh)?;
        self.config = fresh;
        Ok(())
    }
}

fn read(path: &Path) -> Result<Config> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(e) => return Err(e).context("could not open the file"),
    };
    let mut config: Config = toml::from_str(&text)?;
    config.settings = config.settings.sanitized();
    Ok(config)
}

fn write(path: &Path, config: &Config) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
    }
    let body = toml::to_string_pretty(config).context("could not encode settings")?;
    let text = format!(
        "# Oxterm settings and saved sessions. Safe to edit while Oxterm is closed.\n\
         # Passwords are never stored here.\n\n{body}"
    );
    let tmp = path.with_extension("toml.tmp");
    fs::write(&tmp, text).with_context(|| format!("could not write {}", tmp.display()))?;
    // `rename` replaces the destination atomically on both Windows and Unix.
    fs::rename(&tmp, path).with_context(|| format!("could not replace {}", path.display()))?;
    Ok(())
}

/// Portable file next to the executable if present, else the platform folder.
pub fn default_path() -> PathBuf {
    if let Some(portable) = std::env::current_exe()
        .ok()
        .map(|exe| exe.with_file_name(PORTABLE_FILE_NAME))
        .filter(|p| p.is_file())
    {
        return portable;
    }
    platform_dir().join("config.toml")
}

fn platform_dir() -> PathBuf {
    let env_dir = |var: &str| {
        std::env::var_os(var)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let home = || std::env::home_dir().unwrap_or_else(|| PathBuf::from("."));
    if cfg!(windows) {
        env_dir("APPDATA")
            .unwrap_or_else(|| home().join("AppData").join("Roaming"))
            .join("Oxterm")
    } else if cfg!(target_os = "macos") {
        home().join("Library/Application Support/Oxterm")
    } else {
        env_dir("XDG_CONFIG_HOME")
            .unwrap_or_else(|| home().join(".config"))
            .join("oxterm")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(name: &str) -> SavedSession {
        SavedSession {
            name: name.into(),
            folder: String::new(),
            host: "example.com".into(),
            port: 22,
            user: "ubuntu".into(),
            identity: None,
            forwards: Vec::new(),
            protocol: Protocol::Ssh,
            serial: None,
            on_login: String::new(),
            jump: None,
        }
    }

    #[test]
    fn missing_file_gives_defaults_and_first_save_creates_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("config.toml");
        let mut store = ConfigStore::load(path.clone());
        assert!(store.load_error().is_none());
        assert_eq!(store.config(), &Config::default());

        store.update(|c| c.upsert(None, session("web"))).unwrap();
        assert!(path.is_file());
        assert!(!path.with_extension("toml.tmp").exists());
        assert_eq!(
            ConfigStore::load(path).config().sessions,
            vec![session("web")]
        );
    }

    #[test]
    fn round_trip_keeps_everything() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut store = ConfigStore::load(path.clone());
        let mut s = session("db");
        s.folder = "work/prod".into();
        s.port = 2222;
        s.identity = Some(PathBuf::from(r"C:\Users\me\key.pem"));
        s.forwards = vec![
            "L 8080:localhost:80".parse().unwrap(),
            "D 1080".parse().unwrap(),
        ];
        store
            .update(|c| {
                c.settings.font_size = 18.0;
                c.upsert(None, s.clone())
            })
            .unwrap();
        let loaded = ConfigStore::load(path);
        assert_eq!(loaded.config().settings.font_size, 18.0);
        assert_eq!(loaded.config().sessions, vec![s]);
    }

    #[test]
    fn broken_file_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "[[session]]\nname = \"web\"\nhost = \"x\"\nuser = oops-no-quotes\n";
        fs::write(&path, original).unwrap();

        let mut store = ConfigStore::load(path.clone());
        assert!(store.load_error().is_some());
        assert!(store.update(|c| c.upsert(None, session("new"))).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn update_merges_changes_made_by_another_window() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut a = ConfigStore::load(path.clone());
        let mut b = ConfigStore::load(path.clone());
        a.update(|c| c.upsert(None, session("from-a"))).unwrap();
        // `b` still has the old copy in memory, but must not drop `from-a`.
        b.update(|c| c.upsert(None, session("from-b"))).unwrap();
        let names: Vec<_> = ConfigStore::load(path)
            .config()
            .sessions
            .iter()
            .map(|s| s.name.clone())
            .collect();
        assert_eq!(names, ["from-a", "from-b"]);
    }

    #[test]
    fn names_are_unique_and_renames_replace() {
        let mut c = Config::default();
        c.upsert(None, session("web")).unwrap();
        assert!(
            c.upsert(None, session("WEB")).is_err(),
            "case-insensitive clash"
        );

        // Editing "web" and renaming it to "web2" replaces it.
        c.upsert(Some("web"), session("web2")).unwrap();
        assert_eq!(c.sessions.len(), 1);
        assert_eq!(c.sessions[0].name, "web2");

        // Saving with an unchanged name updates in place.
        let mut changed = session("web2");
        changed.port = 2200;
        c.upsert(Some("web2"), changed).unwrap();
        assert_eq!(c.find("WEB2").unwrap().port, 2200);

        assert!(c.remove("web2"));
        assert!(c.sessions.is_empty());
    }

    #[test]
    fn invalid_sessions_are_rejected() {
        let mut c = Config::default();
        let mut s = session("x");
        s.host = "bad host".into();
        assert!(c.upsert(None, s).is_err());
        let mut s = session("x");
        s.user = "two words".into();
        assert!(c.upsert(None, s).is_err());
        let mut s = session("x");
        s.forwards = vec![
            "L 8080:a:80".parse().unwrap(),
            "L 8080:b:80".parse().unwrap(),
        ];
        assert!(c.upsert(None, s).is_err(), "same local port twice");
        assert!(c.sessions.is_empty());

        // An empty user is allowed: it is asked for when connecting.
        let mut s = session("x");
        s.user = String::new();
        c.upsert(None, s).unwrap();
    }

    #[test]
    fn minimal_hand_written_file_parses_with_defaults() {
        let text = "[[session]]\nname = \"pi\"\nhost = \"192.168.1.5\"\nuser = \"pi\"\n";
        let c: Config = toml::from_str(text).unwrap();
        assert_eq!(c.sessions[0].port, 22);
        assert_eq!(c.settings, Settings::default());
    }

    #[test]
    fn forwards_are_read_from_the_file() {
        let text = "[[session]]\nname = \"db\"\nhost = \"h\"\n\
                    forwards = [\"L 5432:localhost:5432\", \"R 9000:localhost:3000\"]\n";
        let c: Config = toml::from_str(text).unwrap();
        let f = &c.sessions[0].forwards;
        assert_eq!(f.len(), 2);
        assert_eq!(f[1].to_string(), "R 9000:localhost:3000");
        // A mistyped forward is reported, not silently dropped.
        let bad = "[[session]]\nname = \"db\"\nhost = \"h\"\nforwards = [\"L 5432\"]\n";
        assert!(toml::from_str::<Config>(bad).is_err());
    }

    #[test]
    fn telnet_serial_and_snippets_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut store = ConfigStore::load(path.clone());
        let mut telnet = session("switch");
        telnet.protocol = Protocol::Telnet;
        telnet.port = 23;
        let mut console = session("console");
        console.protocol = Protocol::Serial;
        console.host = "COM3".into();
        console.serial = Some(SerialConfig {
            speed: 115_200,
            ..Default::default()
        });
        let snippet = Snippet {
            name: "Disk".into(),
            command: "df -h".into(),
            enter: true,
        };
        store
            .update(|c| {
                c.upsert(None, telnet.clone())?;
                c.upsert(None, console.clone())?;
                c.snippets.push(snippet.clone());
                Ok(())
            })
            .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("protocol = \"telnet\""), "{text}");
        let loaded = ConfigStore::load(path);
        assert_eq!(loaded.config().sessions, vec![telnet, console]);
        assert_eq!(loaded.config().snippets, vec![snippet]);
        // SSH, the default, isn't written out.
        let mut ssh = session("x");
        ssh.on_login = "cd /srv".into();
        let text = toml::to_string(&ssh).unwrap();
        assert!(!text.contains("protocol"), "{text}");
        assert!(!text.contains("jump"), "{text}");
    }

    #[test]
    fn jump_host_round_trips() {
        let mut s = session("inner");
        s.jump = Some("ann@bastion:2222".parse().unwrap());
        let text = toml::to_string(&s).unwrap();
        assert!(text.contains("jump = \"ann@bastion:2222\""), "{text}");
        let back: SavedSession = toml::from_str(&text).unwrap();
        assert_eq!(back, s);
        // A broken value is an error, not silently dropped.
        let broken = text.replace("ann@bastion:2222", "bastion:http");
        assert!(toml::from_str::<SavedSession>(&broken).is_err());
    }

    #[test]
    fn snippets_become_keystrokes() {
        let s = Snippet {
            name: "x".into(),
            command: "cd /tmp\nls".into(),
            enter: true,
        };
        assert_eq!(s.bytes(), b"cd /tmp\rls\r");
        let s = Snippet {
            enter: false,
            command: "a\r\nb".into(),
            ..s
        };
        assert_eq!(s.bytes(), b"a\rb");
        let parsed: Config =
            toml::from_str("[[snippet]]\nname = \"up\"\ncommand = \"uptime\"\n").unwrap();
        assert!(parsed.snippets[0].enter, "Enter is on unless turned off");
    }

    #[test]
    fn out_of_range_settings_are_clamped() {
        let text =
            "[settings]\nfont_size = 400.0\nwindow_width = -5.0\nscrollback_lines = 99999999\n";
        let s = toml::from_str::<Config>(text).unwrap().settings.sanitized();
        assert_eq!(s.font_size, Settings::MAX_FONT_SIZE);
        assert_eq!(s.window_width, Settings::default().window_width);
        assert_eq!(s.scrollback_lines, Settings::MAX_SCROLLBACK);
    }
}
