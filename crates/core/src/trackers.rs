//! A torrent's tracker list as the user edits it and the session stores it:
//! one URL per line, with a blank line between tiers (FR-72).

use std::collections::HashSet;

/// Tracker URLs with the tier each belongs to, lower tiers first.
pub type TrackerList = Vec<(String, usize)>;

/// Write a list as text. A URL listed twice is kept once, and one holding a
/// control character, which no announce could be sent to, is left out.
pub fn format(trackers: &[(String, usize)]) -> String {
    let mut seen = HashSet::new();
    let mut text = String::new();
    let mut last = None;
    for (url, tier) in trackers {
        let url = url.trim();
        if url.is_empty() || url.chars().any(char::is_control) || !seen.insert(url) {
            continue;
        }
        if last.is_some_and(|last| last != *tier) {
            text.push('\n');
        }
        last = Some(*tier);
        text.push_str(url);
        text.push('\n');
    }
    text
}

/// Read [`format`]'s text back, with the tiers numbered from 0. It takes any
/// line as a URL; [`check`] says whether one can be announced to.
pub fn parse(text: &str) -> TrackerList {
    let mut seen = HashSet::new();
    let mut trackers = TrackerList::new();
    let (mut tier, mut gap) = (0, false);
    for line in text.lines().map(str::trim) {
        if line.is_empty() {
            gap = true;
        } else if seen.insert(line) {
            if gap && !trackers.is_empty() {
                tier += 1;
            }
            gap = false;
            trackers.push((line.to_string(), tier));
        }
    }
    trackers
}

/// Whether `url` is one this client can announce to, or what is wrong with it.
pub fn check(url: &str) -> Result<(), &'static str> {
    const SCHEME: &str = "A tracker URL starts with http://, https:// or udp://.";
    let (scheme, rest) = url.split_once("://").ok_or(SCHEME)?;
    if !["http", "https", "udp"].iter().any(|known| scheme.eq_ignore_ascii_case(known)) {
        return Err(SCHEME);
    }
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("A tracker URL has no spaces in it. Put each URL on its own line.");
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    if host.is_empty() || host.starts_with(':') {
        return Err("The URL names no server.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(items: &[(&str, usize)]) -> TrackerList {
        items.iter().map(|(url, tier)| (url.to_string(), *tier)).collect()
    }

    #[test]
    fn tiers_are_separated_by_blank_lines() {
        // A torrent's `announce` is usually the first of its tiers as well.
        let trackers = list(&[("http://a/x", 0), ("http://a/x", 1), ("udp://b:1", 1), ("http://c/", 4)]);
        let text = format(&trackers);
        assert_eq!(text, "http://a/x\n\nudp://b:1\n\nhttp://c/\n");
        assert_eq!(parse(&text), list(&[("http://a/x", 0), ("udp://b:1", 1), ("http://c/", 2)]));
        assert_eq!(format(&parse(&text)), text);
    }

    #[test]
    fn typed_text_is_tidied() {
        let text = "\r\n\r\n  http://a/ \r\nhttp://b/\r\n\r\n\r\nhttp://a/\r\nhttp://c/\r\n\r\n";
        assert_eq!(parse(text), list(&[("http://a/", 0), ("http://b/", 0), ("http://c/", 1)]));
        assert!(parse(" \r\n\r\n").is_empty());
        assert_eq!(format(&[]), "");
        // A NUL would cut the text short in the editor.
        assert_eq!(format(&list(&[("http://a/\0", 0), ("http://b/", 0)])), "http://b/\n");
    }

    #[test]
    fn only_a_usable_url_passes() {
        for url in ["http://a/announce", "HTTPS://a:443/x?passkey=1", "udp://[2001:db8::1]:6969", "udp://a:1/announce"] {
            assert_eq!(check(url), Ok(()), "{url}");
        }
        for url in ["", "a.example/announce", "wss://a/", "http://", "http:///announce", "udp://:80", "http://a/ http://b/"] {
            assert!(check(url).is_err(), "{url}");
        }
    }
}
