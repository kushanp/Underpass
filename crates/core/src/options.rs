//! Choices the engine, the store and the window share: priorities and the
//! encryption mode.

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TorrentPriority {
    #[default]
    Normal = 0,
    High = 1,
    Low = 2,
}

impl TorrentPriority {
    /// Scheduling order. Discriminants are used by stored sessions.
    pub const ALL: [Self; 3] = [Self::High, Self::Normal, Self::Low];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "Normal",
            Self::High => "High",
            Self::Low => "Low",
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FilePriority {
    #[default]
    Normal = 0,
    High = 1,
    DoNotDownload = 2,
    Low = 3,
}

impl FilePriority {
    /// Display order. Discriminants retain their meaning in the database.
    pub const ALL: [Self; 4] = [Self::High, Self::Normal, Self::Low, Self::DoNotDownload];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "Normal",
            Self::High => "High",
            Self::Low => "Low",
            Self::DoNotDownload => "Do Not Download",
        }
    }

    pub fn wanted(self) -> bool {
        self != Self::DoNotDownload
    }
}

/// How peer connections use protocol encryption (MSE).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum EncryptionMode {
    /// Plain connections only; an encrypted peer is refused.
    Off = 0,
    /// Try encrypted first and fall back to plain; accept both.
    #[default]
    Preferred = 1,
    /// Encrypted connections only, in both directions.
    Required = 2,
}

impl EncryptionMode {
    pub const ALL: [Self; 3] = [Self::Preferred, Self::Required, Self::Off];

    /// The name used in the settings table and on the command line.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Preferred => "preferred",
            Self::Required => "required",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.as_str() == s.trim())
    }
}
