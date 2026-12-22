//! When a finished torrent stops seeding: at a ratio, or after a time (FR-10).

/// One torrent's choice for a limit: follow the default from Settings, never
/// stop, or stop at its own value.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SeedLimit<T> {
    #[default]
    Default,
    Off,
    At(T),
}

impl<T> SeedLimit<T> {
    /// The limit in force, given the default; `None` is no limit.
    pub fn in_force(self, default: Option<T>) -> Option<T> {
        match self {
            Self::Default => default,
            Self::Off => None,
            Self::At(value) => Some(value),
        }
    }
}

/// One torrent's seeding limits.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct SeedLimits {
    /// Uploaded over downloaded.
    pub ratio: SeedLimit<f64>,
    /// Seconds spent seeding, not counting time paused or closed.
    pub seconds: SeedLimit<u64>,
}

impl SeedLimits {
    /// The limits from their database columns: null follows the default and a
    /// negative value is no limit.
    pub fn from_stored(ratio: Option<f64>, seconds: Option<i64>) -> Self {
        Self {
            ratio: match ratio {
                None => SeedLimit::Default,
                Some(r) if r < 0.0 => SeedLimit::Off,
                Some(r) => SeedLimit::At(r),
            },
            seconds: match seconds {
                None => SeedLimit::Default,
                Some(s) => u64::try_from(s).map_or(SeedLimit::Off, SeedLimit::At),
            },
        }
    }

    /// The database columns for these limits.
    pub fn to_stored(self) -> (Option<f64>, Option<i64>) {
        let ratio = match self.ratio {
            SeedLimit::Default => None,
            SeedLimit::Off => Some(-1.0),
            SeedLimit::At(r) => Some(r),
        };
        let seconds = match self.seconds {
            SeedLimit::Default => None,
            SeedLimit::Off => Some(-1),
            SeedLimit::At(s) => Some(i64::try_from(s).unwrap_or(i64::MAX)),
        };
        (ratio, seconds)
    }
}

/// The limits for torrents that follow the default; `None` is no limit.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct SeedDefaults {
    pub ratio: Option<f64>,
    pub seconds: Option<u64>,
}

impl SeedDefaults {
    /// Why a torrent with `limits` should stop seeding now, if it should.
    /// `ratio` is unknown while nothing has been downloaded.
    pub fn reached(&self, limits: SeedLimits, ratio: Option<f64>, seeded: u64) -> Option<String> {
        if let (Some(limit), Some(ratio)) = (limits.ratio.in_force(self.ratio), ratio) {
            if ratio >= limit {
                return Some(format!("ratio limit {limit} reached"));
            }
        }
        let limit = limits.seconds.in_force(self.seconds)?;
        (seeded >= limit).then(|| format!("seeding time limit {} h reached", hours(limit)))
    }
}

/// Seconds as hours with at most two decimals, e.g. "1.5".
pub fn hours(seconds: u64) -> String {
    ((seconds as f64 / 36.0).round() / 100.0).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_limits_read_back() {
        let cases = [
            SeedLimits::default(),
            SeedLimits { ratio: SeedLimit::Off, seconds: SeedLimit::Off },
            SeedLimits { ratio: SeedLimit::At(1.5), seconds: SeedLimit::At(5400) },
        ];
        for limits in cases {
            let (ratio, seconds) = limits.to_stored();
            assert_eq!(SeedLimits::from_stored(ratio, seconds), limits);
        }
        assert_eq!(SeedLimits::default().to_stored(), (None, None));
    }

    #[test]
    fn a_torrents_own_limit_replaces_the_default() {
        let defaults = SeedDefaults { ratio: Some(1.0), seconds: Some(3600) };
        let follows = SeedLimits::default();
        assert_eq!(defaults.reached(follows, Some(0.9), 3599), None);
        assert_eq!(defaults.reached(follows, Some(1.0), 0).unwrap(), "ratio limit 1 reached");
        assert_eq!(defaults.reached(follows, None, 3600).unwrap(), "seeding time limit 1 h reached");
        let never = SeedLimits { ratio: SeedLimit::Off, seconds: SeedLimit::Off };
        assert_eq!(defaults.reached(never, Some(9.0), 1_000_000), None);
        let own = SeedLimits { ratio: SeedLimit::At(2.0), seconds: SeedLimit::At(7200) };
        assert_eq!(defaults.reached(own, Some(1.5), 5400), None);
        assert_eq!(SeedDefaults::default().reached(own, Some(2.0), 0).unwrap(), "ratio limit 2 reached");
    }

    #[test]
    fn hours_are_short() {
        assert_eq!([3600, 5400, 86_400, 36].map(hours), ["1", "1.5", "24", "0.01"]);
    }
}
