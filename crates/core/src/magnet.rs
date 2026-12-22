//! Magnet link parsing (FR-2).
//!
//! Kept in its own module so `torrent.rs` stays focused on `.torrent` files.

pub use crate::torrent::{parse_magnet, Magnet, MagnetError};

#[cfg(test)]
/// A 40-hex-digit v1 info hash.
const V1_HASH: &str = "0123456789abcdef0123456789abcdef01234567";
#[cfg(test)]
/// A 64-hex-digit v2 hash, as it appears after the "1220" multihash prefix.
const V2_HASH: &str = concat!(
    "fedcba9876543210fedcba9876543210",
    "fedcba9876543210fedcba9876543210"
);

#[cfg(test)]
mod tests {
    use super::*;

    /// A URI with the v1 URN and any extra parameters already interpolated.
    /// `concat!` is used throughout because a Rust string continuation keeps
    /// the backslash and would corrupt the hex payload.
    fn v1_uri(extra: &str) -> String {
        format!("magnet:?xt=urn:btih:{V1_HASH}{extra}")
    }

    fn tr(a: &str) -> String {
        format!("&tr=udp%3A%2F%2F{a}%3A80")
    }

    #[test]
    fn parses_classic_magnet() {
        let uri = concat!(
            "magnet:?xt=urn:btih:",
            "c12fe1c06bba254a9dc9f519b335aa7c1367a88a",
            "&dn=Ubuntu+ISO&tr=udp%3A%2F%2Ftracker.example%3A6969%2Fannounce"
        );
        let m = parse_magnet(uri).unwrap();
        assert_eq!(
            m.info_hash,
            Some([
                0xc1, 0x2f, 0xe1, 0xc0, 0x6b, 0xba, 0x25, 0x4a, 0x9d, 0xc9, 0xf5, 0x19, 0xb3,
                0x35, 0xaa, 0x7c, 0x13, 0x67, 0xa8, 0x8a
            ])
        );
        assert_eq!(m.display_name.as_deref(), Some("Ubuntu ISO"));
        assert_eq!(m.trackers, vec!["udp://tracker.example:6969/announce"]);
    }

    #[test]
    fn parses_hybrid_and_v2_urns() {
        // Hybrid: a v1 URN plus a BEP 53 v2 URN, where the "1220" is the
        // multihash prefix and part of the hex payload.
        let hybrid = parse_magnet(&format!(
            "magnet:?xt=urn:btih:{V1_HASH}&xt=urn:btmh:1220{V2_HASH}"
        ))
        .unwrap();
        assert!(hybrid.info_hash.is_some());
        assert!(hybrid.info_hash_v2.is_some());

        // A v2-only link is joined under its truncated v2 hash (BEP 52).
        let v2 = parse_magnet(&format!("magnet:?xt=urn:btmh:1220{V2_HASH}")).unwrap();
        assert!(v2.info_hash_v2.is_some());
        assert_eq!(v2.info_hash, v2.info_hash_v2);
        // Only sha2-256 ("1220") is a BEP 52 info hash.
        assert!(parse_magnet(&format!("magnet:?xt=urn:btih:{V1_HASH}&xt=urn:btmh:1320{V2_HASH}")).is_err());
    }

    #[test]
    fn collects_multiple_trackers_and_web_seeds() {
        let m = parse_magnet(&v1_uri(&format!(
            "{}{}&ws=http%3A%2F%2Fw.example%2Ff",
            tr("a.example"),
            tr("b.example")
        )))
        .unwrap();
        assert_eq!(m.trackers, vec!["udp://a.example:80", "udp://b.example:80"]);
        assert_eq!(m.web_seeds, vec!["http://w.example/f"]);
    }

    #[test]
    fn rejects_malformed_links() {
        assert_eq!(
            parse_magnet("http://example.com").unwrap_err(),
            MagnetError::NotAMagnet
        );
        assert_eq!(
            parse_magnet("magnet:?dn=NoHash").unwrap_err(),
            MagnetError::NoInfoHash
        );
        // 4 hex chars where 40 (v1) or 64 (v2) are required.
        assert_eq!(
            parse_magnet("magnet:?xt=urn:btih:abcd").unwrap_err(),
            MagnetError::BadHashLength
        );
        assert_eq!(
            parse_magnet("magnet:?xt=urn:btmh:1220abcd").unwrap_err(),
            MagnetError::BadHashLength
        );
    }

    #[test]
    fn percent_decodes_display_name() {
        let m = parse_magnet(&v1_uri("&dn=A%20Film%20%282011%29")).unwrap();
        assert_eq!(m.display_name.as_deref(), Some("A Film (2011)"));
    }
}

