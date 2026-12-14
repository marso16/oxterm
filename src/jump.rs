//! Jump hosts ("bastions"): reaching a server through another SSH server,
//! like OpenSSH's `ssh -J bastion target`.
//!
//! A jump host is written `[user@]host[:port]`, with IPv6 addresses in
//! brackets (`[2001:db8::1]:2222`), and saved in that form:
//! `jump = "ann@bastion.example.com"`.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Jump {
    /// Empty means "ask when connecting".
    pub user: String,
    pub host: String,
    pub port: u16,
}

impl Jump {
    /// For messages: `user@host`, or `host`, plus `:port` when not 22.
    pub fn label(&self) -> String {
        self.to_string()
    }
}

impl fmt::Display for Jump {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.user.is_empty() {
            write!(f, "{}@", self.user)?;
        }
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == 22 {
            write!(f, "{host}")
        } else {
            write!(f, "{host}:{}", self.port)
        }
    }
}

impl FromStr for Jump {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("Enter the jump host, e.g. ann@bastion.example.com.".into());
        }
        if text.contains(',') {
            return Err("Only one jump host is supported.".into());
        }
        if text.chars().any(char::is_whitespace) {
            return Err("The jump host can't contain spaces.".into());
        }
        // ssh://user@host:port, as OpenSSH also accepts.
        let text = text.strip_prefix("ssh://").unwrap_or(text);
        let (user, rest) = match text.rsplit_once('@') {
            Some((user, rest)) => (user, rest),
            None => ("", text),
        };
        let (host, port) = if let Some(inner) = rest.strip_prefix('[') {
            // [IPv6] or [IPv6]:port
            let (host, after) = inner
                .split_once(']')
                .ok_or_else(|| format!("'{rest}': missing ']'."))?;
            match after {
                "" => (host, None),
                _ => match after.strip_prefix(':') {
                    Some(port) => (host, Some(port)),
                    None => return Err(format!("'{rest}' is not a valid jump host.")),
                },
            }
        } else {
            match rest.matches(':').count() {
                0 => (rest, None),
                1 => {
                    let (host, port) = rest.split_once(':').unwrap_or((rest, ""));
                    (host, Some(port))
                }
                // A bare IPv6 address.
                _ => (rest, None),
            }
        };
        if host.is_empty() {
            return Err("The jump host needs a host name.".into());
        }
        let port = match port {
            None => 22,
            Some(p) => match p.parse::<u16>() {
                Ok(n) if n > 0 => n,
                _ => return Err(format!("'{p}' is not a valid port for the jump host.")),
            },
        };
        Ok(Jump {
            user: user.to_string(),
            host: host.to_string(),
            port,
        })
    }
}

impl TryFrom<String> for Jump {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        text.parse()
    }
}

impl From<Jump> for String {
    fn from(jump: Jump) -> Self {
        jump.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jump(user: &str, host: &str, port: u16) -> Jump {
        Jump {
            user: user.into(),
            host: host.into(),
            port,
        }
    }

    #[test]
    fn parses_like_openssh() {
        assert_eq!("bastion".parse(), Ok(jump("", "bastion", 22)));
        assert_eq!("ann@bastion".parse(), Ok(jump("ann", "bastion", 22)));
        assert_eq!(
            " ann@bastion.example.com:2222 ".parse(),
            Ok(jump("ann", "bastion.example.com", 2222))
        );
        assert_eq!("ssh://ann@b:23".parse(), Ok(jump("ann", "b", 23)));
        assert_eq!(
            "[2001:db8::1]:2200".parse(),
            Ok(jump("", "2001:db8::1", 2200))
        );
        assert_eq!("ann@[::1]".parse(), Ok(jump("ann", "::1", 22)));
        assert_eq!("2001:db8::1".parse(), Ok(jump("", "2001:db8::1", 22)));
    }

    #[test]
    fn rejects_what_it_cannot_use() {
        for bad in [
            "",
            "a,b",
            "a b",
            "host:0",
            "host:http",
            "ann@",
            "[::1",
            "[::1]x",
            ":22",
        ] {
            assert!(bad.parse::<Jump>().is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn writes_back_the_same() {
        for text in [
            "bastion",
            "ann@bastion:2222",
            "[::1]:2200",
            "ann@[2001:db8::1]",
        ] {
            assert_eq!(text.parse::<Jump>().unwrap().to_string(), text);
        }
    }
}
