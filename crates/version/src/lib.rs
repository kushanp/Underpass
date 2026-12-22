//! The build version, numbered automatically from a date.
//!
//! The form is `YYYY.M.D.HHMM` in UTC, without leading zeros. `build.rs`
//! takes the time from `SOURCE_DATE_EPOCH`, then the current commit, then the
//! clock. The first two make the same commit give the same version, which
//! reproducible builds need (NFR-43).
#![forbid(unsafe_code)]

/// The full build version, such as `2026.12.14.1323`.
pub const VERSION: &str = env!("UNDERPASS_VERSION");
/// The date part alone, such as `2026.12.14`. This is what trackers see.
pub const DATE: &str = env!("UNDERPASS_VERSION_DATE");

/// The project's page.
pub const PROJECT_URL: &str = "https://github.com/kushanp/Underpass";
/// Where releases are published.
pub const RELEASES_URL: &str = "https://github.com/kushanp/Underpass/releases";

#[cfg(test)]
mod date;

#[cfg(test)]
mod tests {
    use super::{date::parts, DATE, VERSION};

    #[test]
    fn a_time_becomes_a_date_and_a_clock_number() {
        assert_eq!(parts(0), [1970, 1, 1, 0]);
        assert_eq!(parts(951_782_399), [2000, 2, 28, 2359]);
        assert_eq!(parts(951_782_400), [2000, 2, 29, 0]);
        assert_eq!(parts(1_798_761_599), [2026, 12, 31, 2359]);
        assert_eq!(parts(1_798_761_600), [2027, 1, 1, 0]);
    }

    #[test]
    fn the_version_fits_the_windows_version_resource() {
        let fields: Vec<u16> = VERSION.split('.').map(|f| f.parse().unwrap()).collect();
        assert_eq!(fields.len(), 4);
        assert!(VERSION.starts_with(&format!("{DATE}.")));
    }
}
