//! Reading and editing `~/.ssh/known_hosts`, the host keys Oxterm (and
//! OpenSSH) trust. The connection code adds keys; this lets people see and
//! remove them, e.g. after a server was reinstalled and its key changed.
//!
//! Lines are kept exactly as they are; removing an entry deletes its line
//! and nothing else.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use russh::keys::{self, HashAlg};

/// One host key line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The line as it is in the file, to find it again when removing.
    pub line: String,
    /// The host names or addresses, as written. Hashed names (OpenSSH's
    /// `HashKnownHosts`) can't be shown and appear as "(hashed)".
    pub hosts: String,
    /// E.g. "ssh-ed25519".
    pub key_type: String,
    /// "SHA256:…", the form servers and OpenSSH show; empty if the key
    /// can't be read.
    pub fingerprint: String,
    /// "@cert-authority" or "@revoked" lines.
    pub marker: Option<String>,
}

impl Entry {
    /// Whether `text` matches this entry's hosts, key type or fingerprint.
    pub fn matches(&self, text: &str) -> bool {
        let text = text.trim().to_lowercase();
        text.is_empty()
            || [&self.hosts, &self.key_type, &self.fingerprint]
                .iter()
                .any(|f| f.to_lowercase().contains(&text))
    }
}

/// The file the connection code uses.
pub fn default_path() -> Option<PathBuf> {
    std::env::home_dir().map(|home| home.join(".ssh").join("known_hosts"))
}

/// Read the entries of `path`. A missing file has none.
pub fn load(path: &Path) -> Result<Vec<Entry>> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("could not read {}", path.display())),
    };
    Ok(text.lines().filter_map(parse_line).collect())
}

fn parse_line(line: &str) -> Option<Entry> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let mut fields = trimmed.split_whitespace();
    let mut first = fields.next()?;
    let marker = if first.starts_with('@') {
        let marker = first.to_string();
        first = fields.next()?;
        Some(marker)
    } else {
        None
    };
    let key_type = fields.next()?.to_string();
    let key = fields.next()?;
    let hosts = if first.starts_with("|1|") {
        "(hashed)".to_string()
    } else {
        first.replace(',', ", ")
    };
    let fingerprint = keys::parse_public_key_base64(key)
        .map(|k| k.fingerprint(HashAlg::Sha256).to_string())
        .unwrap_or_default();
    Some(Entry {
        line: line.to_string(),
        hosts,
        key_type,
        fingerprint,
        marker,
    })
}

/// Remove `entries` from `path`. The file is read again first, and only
/// lines that are still exactly as they were are removed, so an edit made
/// meanwhile (by Oxterm or OpenSSH) isn't lost.
pub fn remove(path: &Path, entries: &[Entry]) -> Result<usize> {
    let text =
        fs::read_to_string(path).with_context(|| format!("could not read {}", path.display()))?;
    let mut removed = 0;
    let mut kept = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let bare = line.trim_end_matches(['\r', '\n']);
        if entries.iter().any(|e| e.line == bare) {
            removed += 1;
        } else {
            kept.push_str(line);
        }
    }
    if removed == 0 {
        bail!("the entry is no longer in the file");
    }
    // Write next to it and rename over it, so a crash can't leave half a file.
    let tmp = path.with_extension("oxterm-tmp");
    fs::write(&tmp, kept).with_context(|| format!("could not write {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("could not replace {}", path.display()))?;
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    // A well-formed ed25519 public key blob (its 32 key bytes are arbitrary).
    const KEY: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIGkJ5fXc8/fyDv2M+6Ibi6xmlCzKb5ZzKnxo8ftAAZ4H";

    fn file(lines: &[String]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        fs::write(&path, lines.join("\n") + "\n").unwrap();
        (dir, path)
    }

    #[test]
    fn entries_are_read() {
        let (_dir, path) = file(&[
            "# a comment".into(),
            format!("example.com,192.0.2.1 ssh-ed25519 {KEY}"),
            String::new(),
            format!("|1|c2FsdA==|aGFzaA== ssh-ed25519 {KEY} comment"),
            format!("@revoked [old.example]:2222 ssh-ed25519 {KEY}"),
            "broken-line".into(),
        ]);
        let entries = load(&path).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].hosts, "example.com, 192.0.2.1");
        assert_eq!(entries[0].key_type, "ssh-ed25519");
        assert!(
            entries[0].fingerprint.starts_with("SHA256:"),
            "{:?}",
            entries[0]
        );
        assert_eq!(entries[1].hosts, "(hashed)");
        assert_eq!(entries[2].marker.as_deref(), Some("@revoked"));
        assert_eq!(entries[2].hosts, "[old.example]:2222");
        assert!(entries[0].matches("192.0.2"));
        assert!(!entries[0].matches("nothing"));
    }

    #[test]
    fn removing_keeps_every_other_line() {
        let lines = vec![
            "# keep me".to_string(),
            format!("a.example ssh-ed25519 {KEY}"),
            format!("b.example ssh-ed25519 {KEY}"),
        ];
        let (_dir, path) = file(&lines);
        let entries = load(&path).unwrap();
        assert_eq!(remove(&path, &entries[..1]).unwrap(), 1);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("# keep me\nb.example ssh-ed25519 {KEY}\n")
        );
        // Already gone: reported, file untouched.
        assert!(remove(&path, &entries[..1]).is_err());
    }

    #[test]
    fn missing_file_has_no_entries() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(&dir.path().join("none")).unwrap().is_empty());
    }
}
