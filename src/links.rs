//! Finding web addresses in terminal text, for Ctrl+click.
//!
//! Only `http://` and `https://` links are ever opened, including links that
//! programs mark explicitly (OSC 8): a terminal shouldn't launch `file:` or
//! other handlers because some output said so.

use std::ops::Range;

const SCHEMES: [&str; 2] = ["https://", "http://"];

/// Whether Oxterm is willing to open this address.
pub fn is_openable(url: &str) -> bool {
    SCHEMES.iter().any(|scheme| {
        url.get(..scheme.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(scheme))
            && url.len() > scheme.len()
    }) && !url.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// The web addresses in `text`, as ranges of indexes into it.
///
/// Works on characters rather than a string because each one is a cell on
/// screen. Punctuation that usually ends a sentence is left out, and so is a
/// closing bracket without an opening one inside the address, so
/// `(see https://example.com/a_(b)).` gives `https://example.com/a_(b)`.
pub fn find_urls(text: &[char]) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut i = 0;
    while i < text.len() {
        let Some(scheme_len) = scheme_at(text, i) else {
            i += 1;
            continue;
        };
        // Not part of a longer word, e.g. "xhttp://".
        if i > 0 && text[i - 1].is_alphanumeric() {
            i += 1;
            continue;
        }
        let start = i;
        let mut end = start + scheme_len;
        while end < text.len() && is_url_char(text[end]) {
            end += 1;
        }
        end = trim_end(&text[start..end], scheme_len) + start;
        if end > start + scheme_len {
            found.push(start..end);
            i = end;
        } else {
            i = start + scheme_len;
        }
    }
    found
}

/// The length of the scheme starting at `i`, if one does.
fn scheme_at(text: &[char], i: usize) -> Option<usize> {
    SCHEMES.iter().find_map(|scheme| {
        let matches = scheme.len() <= text.len() - i
            && scheme
                .chars()
                .zip(&text[i..])
                .all(|(a, b)| a.eq_ignore_ascii_case(b));
        matches.then_some(scheme.len())
    })
}

fn is_url_char(c: char) -> bool {
    !(c.is_whitespace()
        || c.is_control()
        || matches!(c, '<' | '>' | '"' | '`' | '\u{2500}'..='\u{257f}'))
}

/// Where the address really ends: without trailing punctuation or
/// unmatched closing brackets.
fn trim_end(url: &[char], scheme_len: usize) -> usize {
    let mut end = url.len();
    while end > scheme_len {
        let c = url[end - 1];
        let unmatched = match c {
            ')' => unbalanced(&url[..end], '(', ')'),
            ']' => unbalanced(&url[..end], '[', ']'),
            '}' => unbalanced(&url[..end], '{', '}'),
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '*' => true,
            _ => false,
        };
        if !unmatched {
            break;
        }
        end -= 1;
    }
    end
}

fn unbalanced(text: &[char], open: char, close: char) -> bool {
    let opens = text.iter().filter(|&&c| c == open).count();
    let closes = text.iter().filter(|&&c| c == close).count();
    closes > opens
}

#[cfg(test)]
mod tests {
    use super::*;

    fn urls(text: &str) -> Vec<String> {
        let chars: Vec<char> = text.chars().collect();
        find_urls(&chars)
            .into_iter()
            .map(|r| chars[r].iter().collect())
            .collect()
    }

    #[test]
    fn finds_addresses_in_text() {
        assert_eq!(
            urls("see https://example.com/a?b=1&c=2#d now"),
            ["https://example.com/a?b=1&c=2#d"]
        );
        assert_eq!(
            urls("http://a.b and HTTPS://C.D/x"),
            ["http://a.b", "HTTPS://C.D/x"]
        );
        assert_eq!(
            urls("https://example.com/ü/日本"),
            ["https://example.com/ü/日本"]
        );
    }

    #[test]
    fn leaves_out_surrounding_punctuation() {
        assert_eq!(urls("Go to https://example.com."), ["https://example.com"]);
        assert_eq!(
            urls("(see https://example.com/a_(b))."),
            ["https://example.com/a_(b)"]
        );
        assert_eq!(
            urls("[docs](https://example.com/x)"),
            ["https://example.com/x"]
        );
        assert_eq!(urls("\"https://example.com\""), ["https://example.com"]);
        assert_eq!(urls("<https://example.com>"), ["https://example.com"]);
        assert_eq!(
            urls("'https://example.com/it's'"),
            ["https://example.com/it's"]
        );
        assert_eq!(urls("│https://example.com│"), ["https://example.com"]);
    }

    #[test]
    fn ignores_non_addresses() {
        assert!(urls("http:// alone").is_empty());
        assert!(urls("https://.").is_empty());
        assert!(urls("xhttps://example.com").is_empty());
        assert!(urls("ftp://example.com file:///etc/passwd").is_empty());
        assert!(urls("").is_empty());
    }

    #[test]
    fn only_web_links_open() {
        assert!(is_openable("https://example.com"));
        assert!(is_openable("HTTP://example.com/x"));
        assert!(!is_openable("https://"));
        assert!(!is_openable("file:///etc/passwd"));
        assert!(!is_openable("javascript:alert(1)"));
        assert!(!is_openable("https://exa mple.com"));
        assert!(!is_openable("https://example.com/\n"));
    }
}
