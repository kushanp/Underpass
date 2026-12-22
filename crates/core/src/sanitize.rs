//! Path sanitisation for filenames taken from a `.torrent` (NFR-33, NFR-24).
//!
//! A torrent is untrusted input. Every path component it supplies is treated as
//! hostile: `..` traversal, absolute paths, reserved Windows device names, and
//! trailing dots or spaces must not escape the chosen download directory.

/// A sanitised path: a sequence of safe components, no root, no separators.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafePath {
    components: Vec<String>,
}

impl SafePath {
    /// Sanitise a torrent-supplied relative path.
    ///
    /// - `..` and `.` components are dropped.
    /// - A component that is a Windows device name (`CON`, `NUL`, `COM1`, ...)
    ///   is prefixed with `_`.
    /// - A component with a reserved character is escaped to `_`.
    /// - A component that would be empty after sanitising becomes `_`.
    /// - A component longer than 200 bytes is truncated on a UTF-8 boundary
    ///   before the reserved-name fix, so truncation cannot create a device name.
    pub fn sanitize(raw: &str) -> Self {
        let mut components = Vec::new();
        for part in raw.split(['/', '\\']) {
            if part.is_empty() || part == "." || part == ".." {
                continue;
            }
            components.push(Self::sanitize_component(part));
        }
        if components.is_empty() {
            components.push("_".to_string());
        }
        Self { components }
    }

    fn sanitize_component(part: &str) -> String {
        // Truncate first, then escape, so the escape pass sees the final text.
        let truncated = Self::truncate_utf8(part, 200);
        // Windows treats "nul.txt" as the device NUL: the reserved check
        // applies to the stem before the first dot.
        let stem = truncated.split('.').next().unwrap_or(&truncated);
        let is_device = !stem.is_empty() && is_windows_device_name(stem);

        let mut out = String::with_capacity(truncated.len() + 1);
        for ch in truncated.chars() {
            let bad = matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*') || (ch as u32) < 0x20;
            out.push(if bad { '_' } else { ch });
        }

        // Windows silently strips trailing dots and spaces, which would let two
        // distinct torrent entries collapse onto one path. Each trailing dot or
        // space becomes '_' so the name stays distinct. Interior dots are
        // untouched.
        let trailing = out.len() - out.trim_end_matches(['.', ' ']).len();
        if trailing > 0 {
            let keep = out.len() - trailing;
            let mut fixed: String = out[..keep].to_string();
            for _ in 0..trailing {
                fixed.push('_');
            }
            out = fixed;
        }

        if is_device {
            out.insert(0, '_');
        }
        if out.is_empty() {
            out.push('_');
        }
        out
    }

    /// Truncate to at most `max` bytes without splitting a UTF-8 sequence.
    fn truncate_utf8(s: &str, max: usize) -> String {
        if s.len() <= max {
            return s.to_string();
        }
        let mut end = max;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        s[..end].to_string()
    }

    pub fn components(&self) -> &[String] {
        &self.components
    }

    /// The single final component, which is the torrent's display name.
    pub fn file_name(&self) -> &str {
        self.components.last().map(String::as_str).unwrap_or("_")
    }

    /// Depth relative to the download root. A single-file torrent is depth 1.
    pub fn depth(&self) -> usize {
        self.components.len()
    }
}

/// Windows reserved device names (NFR-33). Matching is case-insensitive and
/// ignores a trailing extension, matching Win32 path parsing.
pub fn is_windows_device_name(name: &str) -> bool {
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
        "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let upper = name.to_ascii_uppercase();
    RESERVED.contains(&upper.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_traversal_components() {
        let p = SafePath::sanitize("../../etc/passwd");
        assert_eq!(p.components(), &["etc".to_string(), "passwd".to_string()]);
        assert!(!p.components().iter().any(|c| c == ".."));
    }

    #[test]
    fn strips_absolute_prefixes() {
        let p = SafePath::sanitize("C:\\Windows\\System32\\evil.dll");
        assert_eq!(
            p.components(),
            &["C_".to_string(), "Windows".into(), "System32".into(), "evil.dll".into()]
        );
    }

    #[test]
    fn escapes_reserved_device_names() {
        assert_eq!(SafePath::sanitize("CON").components(), &["_CON".to_string()]);
        assert_eq!(SafePath::sanitize("nul.txt").components(), &["_nul.txt".to_string()]);
        assert_eq!(SafePath::sanitize("COM1").components(), &["_COM1".to_string()]);
        // A name that merely contains a device name is untouched.
        assert_eq!(SafePath::sanitize("console.log").components(), &["console.log".to_string()]);
    }

    #[test]
    fn escapes_reserved_characters() {
        assert_eq!(
            SafePath::sanitize("a<b>c:d\"e|f?g*h").components(),
            &["a_b_c_d_e_f_g_h".to_string()]
        );
    }

    #[test]
    fn handles_empty_and_dot_only_paths() {
        assert_eq!(SafePath::sanitize("").components(), &["_".to_string()]);
        assert_eq!(SafePath::sanitize(".").components(), &["_".to_string()]);
        assert_eq!(SafePath::sanitize("../..").components(), &["_".to_string()]);
    }

    #[test]
    fn truncates_long_components_on_utf8_boundary() {
        let long = "é".repeat(400); // 800 bytes
        let p = SafePath::sanitize(&long);
        assert!(p.file_name().len() <= 200);
        // Still valid UTF-8 by construction; assert we did not split a char.
        assert!(p.file_name().chars().all(|c| c == 'é'));
    }

    #[test]
    fn preserves_non_ascii_names() {
        let p = SafePath::sanitize("视频/日本語.mkv");
        assert_eq!(p.components(), &["视频".to_string(), "日本語.mkv".to_string()]);
    }

    #[test]
    fn strips_trailing_dots_and_spaces() {
        // "name." -> one trailing dot, "name.  " -> a dot and two spaces.
        assert_eq!(SafePath::sanitize("name.  ").components(), &["name___".to_string()]);
        assert_eq!(SafePath::sanitize("name.").components(), &["name_".to_string()]);
        assert_eq!(SafePath::sanitize("name ").components(), &["name_".to_string()]);
        // An interior dot is preserved; only the trailing run is replaced.
        assert_eq!(SafePath::sanitize("a.b.txt").components(), &["a.b.txt".to_string()]);
    }

    #[test]
    fn multi_file_torrent_layout() {
        let p = SafePath::sanitize("Season 1/Episode 1.mkv");
        assert_eq!(p.depth(), 2);
        assert_eq!(p.file_name(), "Episode 1.mkv");
    }
}
