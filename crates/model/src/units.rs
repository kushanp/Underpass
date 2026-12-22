//! The units sizes and speeds are shown in, as chosen in Settings.
//!
//! Values are kept in bytes everywhere; only their text depends on this.

use std::sync::atomic::{AtomicU8, Ordering};

/// How sizes are scaled and labelled.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SizeUnits {
    /// 1024-based with the short labels, as Explorer shows sizes.
    #[default]
    Windows,
    /// 1024-based with the IEC labels.
    Binary,
    /// 1000-based with the SI labels.
    Decimal,
}

impl SizeUnits {
    /// Display order.
    pub const ALL: [Self; 3] = [Self::Windows, Self::Binary, Self::Decimal];

    /// The name used in the settings table.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::Binary => "binary",
            Self::Decimal => "decimal",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|u| u.as_str() == s.trim())
    }
}

/// How speeds are shown.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SpeedUnits {
    /// The size units, per second.
    #[default]
    SameAsSize,
    /// Bits per second, 1000-based, as connections are sold.
    Bits,
}

impl SpeedUnits {
    /// Display order.
    pub const ALL: [Self; 2] = [Self::SameAsSize, Self::Bits];

    /// The name used in the settings table.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SameAsSize => "size",
            Self::Bits => "bits",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|u| u.as_str() == s.trim())
    }
}

/// Both choices together.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Units {
    pub size: SizeUnits,
    pub speed: SpeedUnits,
}

impl Units {
    /// A byte count, e.g. "1.4 GB".
    pub fn format_size(self, bytes: u64) -> String {
        match self.size {
            SizeUnits::Windows => scaled(bytes as f64, 1024.0, ["B", "KB", "MB", "GB", "TB"]),
            SizeUnits::Binary => scaled(bytes as f64, 1024.0, ["B", "KiB", "MiB", "GiB", "TiB"]),
            SizeUnits::Decimal => scaled(bytes as f64, 1000.0, ["B", "kB", "MB", "GB", "TB"]),
        }
    }

    /// A rate given in bytes per second, e.g. "1.4 MB/s" or "11.7 Mbps".
    pub fn format_speed(self, bytes: u64) -> String {
        match self.speed {
            SpeedUnits::SameAsSize => format!("{}/s", self.format_size(bytes)),
            SpeedUnits::Bits => scaled(bytes as f64 * 8.0, 1000.0, ["bps", "kbps", "Mbps", "Gbps", "Tbps"]),
        }
    }

    /// The unit speed limits are typed in: its label, and its bytes per
    /// second.
    pub fn limit_unit(self) -> (&'static str, u64) {
        match (self.speed, self.size) {
            (SpeedUnits::Bits, _) => ("kbps", 125),
            (_, SizeUnits::Windows) => ("KB/s", 1024),
            (_, SizeUnits::Binary) => ("KiB/s", 1024),
            (_, SizeUnits::Decimal) => ("kB/s", 1000),
        }
    }
}

fn scaled(mut value: f64, base: f64, labels: [&str; 5]) -> String {
    if value < base {
        return format!("{value:.0} {}", labels[0]);
    }
    let mut unit = 0;
    while value >= base && unit < labels.len() - 1 {
        value /= base;
        unit += 1;
    }
    format!("{value:.1} {}", labels[unit])
}

/// The units in use, as `size * 2 + speed`, each its position in `ALL`.
static CURRENT: AtomicU8 = AtomicU8::new(0);

/// The units chosen in Settings.
pub fn current() -> Units {
    let value = usize::from(CURRENT.load(Ordering::Relaxed));
    Units {
        size: SizeUnits::ALL.get(value / 2).copied().unwrap_or_default(),
        speed: SpeedUnits::ALL[value % 2],
    }
}

/// Show sizes and speeds in `units` from now on. True when that is a change.
pub fn set_current(units: Units) -> bool {
    let value = units.size as u8 * 2 + units.speed as u8;
    CURRENT.swap(value, Ordering::Relaxed) != value
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units(size: SizeUnits, speed: SpeedUnits) -> Units {
        Units { size, speed }
    }

    #[test]
    fn sizes_follow_the_chosen_units() {
        let show = |size, n| units(size, SpeedUnits::SameAsSize).format_size(n);
        assert_eq!(show(SizeUnits::Windows, 1_500_000_000), "1.4 GB");
        assert_eq!(show(SizeUnits::Binary, 1_500_000_000), "1.4 GiB");
        assert_eq!(show(SizeUnits::Decimal, 1_500_000_000), "1.5 GB");
        assert_eq!(show(SizeUnits::Windows, 1000), "1000 B");
        assert_eq!(show(SizeUnits::Decimal, 1000), "1.0 kB");
    }

    #[test]
    fn speeds_follow_the_sizes_or_are_in_bits() {
        let show = |size, speed| units(size, speed).format_speed(5_000_000);
        assert_eq!(show(SizeUnits::Windows, SpeedUnits::SameAsSize), "4.8 MB/s");
        assert_eq!(show(SizeUnits::Binary, SpeedUnits::SameAsSize), "4.8 MiB/s");
        assert_eq!(show(SizeUnits::Decimal, SpeedUnits::SameAsSize), "5.0 MB/s");
        for size in SizeUnits::ALL {
            assert_eq!(show(size, SpeedUnits::Bits), "40.0 Mbps");
            assert_eq!(units(size, SpeedUnits::Bits).format_speed(0), "0 bps");
        }
    }

    #[test]
    fn saved_names_read_back() {
        assert!(SizeUnits::ALL.into_iter().all(|u| SizeUnits::parse(u.as_str()) == Some(u)));
        assert!(SpeedUnits::ALL.into_iter().all(|u| SpeedUnits::parse(u.as_str()) == Some(u)));
        assert_eq!(SizeUnits::parse("furlongs"), None);
    }
}
