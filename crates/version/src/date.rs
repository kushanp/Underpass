//! Shared by `build.rs` and the tests.

/// Year, month, day, and hour * 100 + minute of a Unix time, in UTC.
pub fn parts(epoch: u64) -> [u64; 4] {
    // Days to a civil date, counting years from March so that the leap day
    // comes last (Howard Hinnant's algorithm).
    let z = epoch / 86_400 + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    let minutes = epoch % 86_400 / 60;
    [year, month, day, minutes / 60 * 100 + minutes % 60]
}
