//! The window's input rules that need no Win32: sorting what the user dropped,
//! pasted or passed on the command line into things the client can add, which
//! folder to suggest for them, and how a click changes the selection.
//!
//! Kept apart from [`crate::window`] so the rules are plain functions with
//! tests, and the window only has to call them (NFR-45).

/// What a set of dropped, pasted or forwarded items holds.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Items {
    /// Paths that name `.torrent` files.
    pub torrents: Vec<String>,
    /// HTTP(S) links to torrent files.
    pub urls: Vec<String>,
    /// Magnet links, with bare info hashes already expanded.
    pub magnets: Vec<String>,
    /// Anything else, so the window can say it was ignored.
    pub ignored: Vec<String>,
}

impl Items {
    pub fn is_empty(&self) -> bool {
        self.count() == 0
    }
    pub fn count(&self) -> usize {
        self.torrents.len() + self.magnets.len() + self.urls.len()
    }
}

pub fn is_http_url(text: &str) -> bool {
    text.split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    })
}

/// Sort raw items (file paths, clipboard lines, command-line arguments) into
/// torrents, magnets and the rest.
///
/// Surrounding whitespace and the quotes Explorer's "Copy as path" adds are
/// stripped. A bare 40-hex info hash counts as a magnet, as the magnet prompt
/// already accepts one.
pub fn classify<S: AsRef<str>>(raw: &[S]) -> Items {
    let mut items = Items::default();
    for item in raw {
        let text = item.as_ref().trim().trim_matches('"').trim();
        if text.is_empty() {
            continue;
        }
        let lower = text.to_ascii_lowercase();
        if lower.starts_with("magnet:") {
            items.magnets.push(text.to_string());
        } else if text.len() == 40 && text.chars().all(|c| c.is_ascii_hexdigit()) {
            items.magnets.push(expand_magnet(text));
        } else if is_http_url(text) {
            items.urls.push(text.to_string());
        } else if lower.ends_with(".torrent") {
            items.torrents.push(text.to_string());
        } else {
            items.ignored.push(text.to_string());
        }
    }
    items
}

/// Split clipboard text into the lines [`classify`] looks at. A clipboard
/// larger than any plausible list of links is ignored rather than scanned.
pub fn clipboard_lines(text: &str) -> Vec<&str> {
    const MAX_CLIPBOARD: usize = 64 * 1024;
    if text.len() > MAX_CLIPBOARD {
        return Vec::new();
    }
    text.lines().map(str::trim).filter(|l| !l.is_empty()).collect()
}

/// The folder the add flow suggests when no default folder is set: the one
/// used last, else `fallback` (the user's Downloads folder). The folder the
/// `.torrent` sits in is not suggested: torrent files are often kept beside
/// other work, and the first add's folder becomes every later suggestion.
pub fn suggested_dir(last: Option<&str>, fallback: &str) -> String {
    last.map(str::trim)
        .filter(|d| !d.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

/// The item the "open folder" action reveals inside a torrent's download
/// folder: the first path component of its first file, which is the
/// torrent's own folder for a multi-file torrent and the file itself for a
/// single-file one. `None` when the file list is not known yet.
pub fn top_item(files: &[String]) -> Option<String> {
    files
        .first()
        .and_then(|f| f.split(['/', '\\']).find(|part| !part.is_empty()))
        .map(str::to_string)
}

/// The selection after a click on `target`, and the new anchor for a later
/// shift-click.
///
/// `order` is the list's row order. The clicked row is always first in the
/// result, because the first selected row is the one the piece map shows and
/// single-torrent actions use. A plain click selects only the target. Ctrl
/// toggles it. Shift selects the rows from the anchor to the target, and Ctrl
/// with Shift adds that range to the selection.
pub fn click_selection(
    current: &[i64],
    order: &[i64],
    anchor: Option<i64>,
    target: i64,
    ctrl: bool,
    shift: bool,
) -> (Vec<i64>, Option<i64>) {
    if shift {
        let pos = |id: i64| order.iter().position(|r| *r == id);
        let Some(to) = pos(target) else {
            return (current.to_vec(), anchor);
        };
        let from = anchor.and_then(pos).unwrap_or(to);
        let (lo, hi) = (from.min(to), from.max(to));
        let mut selected = vec![target];
        if ctrl {
            selected.extend(current.iter().copied().filter(|id| *id != target));
        }
        for id in &order[lo..=hi] {
            if !selected.contains(id) {
                selected.push(*id);
            }
        }
        // The anchor stays put, so successive shift-clicks pivot around it.
        return (selected, anchor.or(Some(target)));
    }
    if ctrl {
        if current.contains(&target) {
            let rest = current.iter().copied().filter(|id| *id != target).collect();
            return (rest, Some(target));
        }
        let mut selected = vec![target];
        selected.extend_from_slice(current);
        return (selected, Some(target));
    }
    (vec![target], Some(target))
}

/// Expand a bare 40-hex info hash into a magnet URI.
///
/// A user who copies an info hash rather than a full link should not get a
/// parse error, so the hash is wrapped in the canonical magnet form.
pub fn expand_magnet(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.starts_with("magnet:") {
        return trimmed.to_string();
    }
    // Exactly 40 hex digits, case-insensitive.
    let is_hash = trimmed.len() == 40 && trimmed.chars().all(|c| c.is_ascii_hexdigit());
    if is_hash {
        format!("magnet:?xt=urn:btih:{trimmed}")
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_are_sorted_by_kind() {
        let items = classify(&[
            r#""C:\dl\Big Buck Bunny.torrent""#,
            "  magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567  ",
            "0123456789ABCDEF0123456789abcdef01234567",
            r"C:\dl\movie.mkv",
            "",
            r"D:\x\UPPER.TORRENT",
            "HTTPS://example.test/file.torrent",
            "http://example.test/download?id=123",
        ]);
        assert_eq!(
            items.torrents,
            vec![r"C:\dl\Big Buck Bunny.torrent", r"D:\x\UPPER.TORRENT"]
        );
        assert_eq!(items.magnets.len(), 2);
        assert!(items.magnets[1].starts_with("magnet:?xt=urn:btih:0123456789ABCDEF"));
        assert_eq!(items.ignored, vec![r"C:\dl\movie.mkv"]);
        assert_eq!(items.urls, ["HTTPS://example.test/file.torrent", "http://example.test/download?id=123"]);
        assert_eq!(items.count(), 6);
        assert!(classify(&["notes.txt"]).is_empty());
    }

    #[test]
    fn clipboard_text_splits_into_lines_and_ignores_floods() {
        assert_eq!(clipboard_lines("a\r\n\r\n  b  \n"), vec!["a", "b"]);
        assert!(clipboard_lines(&"x".repeat(100_000)).is_empty());
    }

    #[test]
    fn the_last_folder_wins_then_downloads() {
        assert_eq!(suggested_dir(Some(r"E:\media"), r"C:\Users\u\Downloads"), r"E:\media");
        assert_eq!(suggested_dir(Some("  "), r"C:\Users\u\Downloads"), r"C:\Users\u\Downloads");
        assert_eq!(suggested_dir(None, r"C:\Users\u\Downloads"), r"C:\Users\u\Downloads");
    }

    #[test]
    fn the_top_item_is_the_first_path_component() {
        let files = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(top_item(&files(&["Show/ep1.mkv", "Show/ep2.mkv"])), Some("Show".into()));
        assert_eq!(top_item(&files(&[r"Show\ep1.mkv"])), Some("Show".into()));
        assert_eq!(top_item(&files(&["movie.mp4"])), Some("movie.mp4".into()));
        assert_eq!(top_item(&[]), None);
    }

    #[test]
    fn clicks_select_toggle_and_extend() {
        let order = [1, 2, 3, 4, 5];
        // A plain click selects one row and anchors there.
        assert_eq!(click_selection(&[2, 3], &order, Some(2), 4, false, false), (vec![4], Some(4)));
        // Ctrl adds a row, first, or takes it away.
        assert_eq!(click_selection(&[2], &order, Some(2), 4, true, false), (vec![4, 2], Some(4)));
        assert_eq!(click_selection(&[4, 2], &order, Some(4), 4, true, false), (vec![2], Some(4)));
        // Shift selects the range from the anchor, in either direction.
        assert_eq!(
            click_selection(&[2], &order, Some(2), 4, false, true),
            (vec![4, 2, 3], Some(2))
        );
        assert_eq!(
            click_selection(&[4], &order, Some(4), 2, false, true),
            (vec![2, 3, 4], Some(4))
        );
        // Ctrl+Shift adds the range to what was selected.
        assert_eq!(
            click_selection(&[5], &order, Some(1), 2, true, true),
            (vec![2, 5, 1], Some(1))
        );
        // With no anchor, shift selects just the target.
        assert_eq!(click_selection(&[], &order, None, 3, false, true), (vec![3], Some(3)));
    }
}
