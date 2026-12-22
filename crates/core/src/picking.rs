//! The piece-picking settings (see PLAN-picking.md).
//!
//! They are plain values here so the window, the engine and the settings
//! table share one definition. What each one does is in `underpass-select`.

/// The built-in piece order: rarest first.
pub const ORDER_RAREST: &str = "rarest";
/// The built-in piece order: from the start of the torrent, in windows.
pub const ORDER_SEQUENTIAL: &str = "sequential";

/// How every torrent picks its pieces, unless a torrent says otherwise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickerSettings {
    /// The id of the piece order (strategy): [`ORDER_RAREST`],
    /// [`ORDER_SEQUENTIAL`] or one a plugin registered.
    pub order: String,
    /// Pieces per window in the sequential order. Within a window the rarest
    /// piece goes first, so a window of 1 is strictly in order.
    pub sequential_window: u32,
    /// How many pieces are picked at random, ignoring rarity, before rarest
    /// first starts, so there is something to upload early. 0 turns it off.
    pub random_first: u32,
    /// Break ties between equally good pieces at random rather than by the
    /// lowest index, so peers running this client do not all ask for the
    /// same piece.
    pub random_ties: bool,
    /// Count availability exactly, one counter per piece, rather than
    /// estimating it from a bounded sample of recent sightings.
    pub exact_availability: bool,
    /// Fetch the first and last pieces of every wanted file before the rest
    /// (1% of the file at each end, at least one piece), so a video can be
    /// previewed early. The chosen order decides the rest.
    pub first_last: bool,
    /// Sort peers into fast, medium and slow by how long a piece would take
    /// them, and leave a started piece to the class that started it.
    pub speed_classes: bool,
    /// Offer the fast extension (BEP 6) on new connections: `have all` and
    /// `have none`, rejected requests instead of silence, pieces a peer may
    /// fetch while choked, and suggestions.
    pub fast_extension: bool,
    /// Stream: give the `read_ahead` pieces from the first missing one
    /// deadlines, so they arrive in order and soon enough to play.
    pub stream: bool,
    pub read_ahead: u32,
    /// Super-seed (BEP 16) while holding every piece: show each peer one
    /// or two pieces at a time, so a new torrent's first seed sends each
    /// piece out about once. Set per torrent; there is no global setting.
    pub super_seed: bool,
}

impl Default for PickerSettings {
    fn default() -> Self {
        Self {
            order: ORDER_RAREST.to_string(),
            sequential_window: 8,
            random_first: 4,
            random_ties: true,
            exact_availability: false,
            first_last: false,
            speed_classes: false,
            fast_extension: true,
            stream: false,
            read_ahead: 16,
            super_seed: false,
        }
    }
}

impl PickerSettings {
    /// The largest sequential window and random-first count the settings
    /// accept.
    pub const MAX_WINDOW: u32 = 4096;
    pub const MAX_RANDOM_FIRST: u32 = 64;
    pub const MAX_READ_AHEAD: u32 = 1024;

    /// Keep every number in its range.
    pub fn clamped(mut self) -> Self {
        self.sequential_window = self.sequential_window.clamp(1, Self::MAX_WINDOW);
        self.random_first = self.random_first.min(Self::MAX_RANDOM_FIRST);
        self.read_ahead = self.read_ahead.clamp(1, Self::MAX_READ_AHEAD);
        if self.order.trim().is_empty() {
            self.order = ORDER_RAREST.to_string();
        }
        self
    }
}

/// What one torrent sets differently from the global settings. `None`
/// follows the global setting.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TorrentPicking {
    pub order: Option<String>,
    pub first_last: Option<bool>,
    pub stream: Option<bool>,
    pub super_seed: Option<bool>,
}

impl TorrentPicking {
    /// True when the torrent follows every global setting.
    pub fn is_empty(&self) -> bool {
        self.order.is_none() && self.first_last.is_none() && self.stream.is_none() && self.super_seed.is_none()
    }

    /// The settings this torrent picks by.
    pub fn apply(&self, global: &PickerSettings) -> PickerSettings {
        let mut settings = global.clone();
        if let Some(order) = &self.order {
            settings.order = order.clone();
        }
        if let Some(first_last) = self.first_last {
            settings.first_last = first_last;
        }
        if let Some(stream) = self.stream {
            settings.stream = stream;
        }
        if let Some(super_seed) = self.super_seed {
            settings.super_seed = super_seed;
        }
        settings
    }

    /// The stored form: `order`, `first_last`, `stream` and `super_seed`,
    /// tab separated, each empty when it follows the global setting.
    pub fn to_text(&self) -> String {
        let flag = |v: Option<bool>| match v {
            Some(true) => "1",
            Some(false) => "0",
            None => "",
        };
        format!(
            "{}\t{}\t{}\t{}",
            self.order.as_deref().unwrap_or(""),
            flag(self.first_last),
            flag(self.stream),
            flag(self.super_seed)
        )
    }

    pub fn parse(text: &str) -> Self {
        let mut fields = text.split('\t');
        let order = fields.next().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
        let mut flag = || match fields.next().map(str::trim) {
            Some("1") => Some(true),
            Some("0") => Some(false),
            _ => None,
        };
        let first_last = flag();
        let stream = flag();
        let super_seed = flag();
        Self { order, first_last, stream, super_seed }
    }
}

/// A piece order the user can choose, as the settings dialog lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderChoice {
    pub id: String,
    pub name: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_override_round_trips_and_applies() {
        let o = TorrentPicking {
            order: Some(ORDER_SEQUENTIAL.into()),
            first_last: Some(true),
            stream: Some(false),
            super_seed: Some(true),
        };
        assert_eq!(
            TorrentPicking::parse("rarest\t1\t"),
            TorrentPicking { order: Some("rarest".into()), first_last: Some(true), ..Default::default() },
            "a line saved before super-seeding still parses"
        );
        assert_eq!(TorrentPicking::parse(&o.to_text()), o);
        let empty = TorrentPicking::default();
        assert_eq!(TorrentPicking::parse(&empty.to_text()), empty);
        assert!(empty.is_empty());
        let applied = o.apply(&PickerSettings::default());
        assert_eq!(applied.order, ORDER_SEQUENTIAL);
        assert!(applied.first_last);
        assert!(applied.super_seed);
        assert_eq!(applied.random_first, PickerSettings::default().random_first);
    }
}
