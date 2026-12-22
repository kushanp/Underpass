//! Pick a new torrent's folder from what it holds: the kind of file that makes
//! up more than half of its bytes decides, and each kind has its own folder.
#![forbid(unsafe_code)]
use std::path::Path;
use underpass_plugin::{
    DirectoryPolicy, HostCtx, NewTorrent, Plugin, PluginInfo, Registrar, Result, Setting,
    SettingKind,
};

/// A kind of content: its setting key, its label and its file extensions.
struct Kind {
    key: &'static str,
    label: &'static str,
    extensions: &'static [&'static str],
}

const KINDS: [Kind; 6] = [
    Kind {
        key: "video",
        label: "Video folder",
        extensions: &[
            "mkv", "mp4", "avi", "mov", "wmv", "webm", "m4v", "mpg", "mpeg", "ts", "m2ts", "flv",
            "vob", "ogv",
        ],
    },
    Kind {
        key: "audio",
        label: "Audio folder",
        extensions: &[
            "mp3", "flac", "m4a", "aac", "ogg", "opus", "wav", "wma", "ape", "alac", "aiff", "wv",
            "m4b",
        ],
    },
    Kind {
        key: "books",
        label: "Book and document folder",
        extensions: &[
            "pdf", "epub", "mobi", "azw3", "djvu", "cbz", "cbr", "fb2", "doc", "docx", "txt",
        ],
    },
    Kind {
        key: "images",
        label: "Picture folder",
        extensions: &[
            "jpg", "jpeg", "png", "gif", "webp", "bmp", "tif", "tiff", "heic", "raw", "psd",
        ],
    },
    Kind {
        key: "software",
        label: "Software and disc image folder",
        extensions: &["exe", "msi", "iso", "img", "dmg", "apk", "deb", "rpm", "appimage", "bin"],
    },
    Kind {
        key: "archives",
        label: "Archive folder",
        extensions: &["zip", "rar", "7z", "tar", "gz", "bz2", "xz", "zst"],
    },
];

const SETTINGS: [Setting; 6] = {
    let mut out = [Setting {
        key: "",
        label: "",
        kind: SettingKind::Folder,
    }; 6];
    let mut i = 0;
    while i < KINDS.len() {
        out[i].key = KINDS[i].key;
        out[i].label = KINDS[i].label;
        i += 1;
    }
    out
};

/// The index in `KINDS` of the kind a file name belongs to.
fn kind_of(path: &str) -> Option<usize> {
    let name = path.rsplit(['/', '\\']).next()?;
    let (stem, extension) = name.rsplit_once('.')?;
    if stem.is_empty() {
        return None;
    }
    let extension = extension.to_ascii_lowercase();
    KINDS
        .iter()
        .position(|k| k.extensions.contains(&extension.as_str()))
}

/// The kind that holds more than half of the torrent's bytes, if any does.
fn dominant(files: &[(String, u64)]) -> Option<usize> {
    let mut bytes = [0u64; KINDS.len()];
    let mut total = 0u64;
    for (path, length) in files {
        total = total.saturating_add(*length);
        if let Some(kind) = kind_of(path) {
            bytes[kind] = bytes[kind].saturating_add(*length);
        }
    }
    (0..KINDS.len()).find(|&kind| bytes[kind] > total / 2)
}

/// One folder per kind, in `KINDS` order; `None` leaves that kind alone.
#[derive(Default)]
struct Rules([Option<String>; KINDS.len()]);

impl DirectoryPolicy for Rules {
    fn directory(&self, torrent: &NewTorrent<'_>) -> Option<String> {
        self.0[dominant(torrent.files)?].clone()
    }
}

pub struct Builtin;

impl Plugin for Builtin {
    fn info(&self) -> PluginInfo {
        PluginInfo {
            id: "folder-rules",
            name: "Folders by content",
            version: env!("CARGO_PKG_VERSION"),
            default_enabled: false,
        }
    }
    fn settings(&self) -> &'static [Setting] {
        &SETTINGS
    }
    fn validate_setting(&self, _key: &str, value: &str) -> Result<()> {
        // A relative folder would depend on where Underpass was started.
        if Path::new(value.trim()).is_absolute() {
            Ok(())
        } else {
            Err("choose an absolute folder path".into())
        }
    }
    fn init(&mut self, reg: &mut Registrar, ctx: &mut HostCtx) -> Result<()> {
        let mut rules = Rules::default();
        for (slot, kind) in rules.0.iter_mut().zip(&KINDS) {
            let folder = ctx
                .setting(kind.key)?
                .and_then(|v| String::from_utf8(v).ok())
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty());
            match folder {
                // A relative folder would depend on where Underpass was started.
                Some(folder) if !Path::new(&folder).is_absolute() => {
                    ctx.log("ignored a folder that is not an absolute path", None, None);
                }
                folder => *slot = folder,
            }
        }
        reg.directory_policy = Some(std::sync::Arc::new(rules));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(list: &[(&str, u64)]) -> Vec<(String, u64)> {
        list.iter().map(|(p, n)| (p.to_string(), *n)).collect()
    }

    fn rules() -> Rules {
        let mut rules = Rules::default();
        rules.0[0] = Some(r"D:\Video".into());
        rules.0[1] = Some(r"D:\Music".into());
        rules
    }

    fn folder(list: &[(&str, u64)]) -> Option<String> {
        rules().directory(&NewTorrent {
            name: "t",
            files: &files(list),
        })
    }

    #[test]
    fn a_film_with_small_extras_goes_to_the_video_folder() {
        assert_eq!(
            folder(&[
                ("Film/Film.MKV", 4_000_000_000),
                ("Film/Film.srt", 90_000),
                ("Film/cover.jpg", 300_000),
            ])
            .as_deref(),
            Some(r"D:\Video")
        );
    }

    #[test]
    fn an_album_with_a_cover_goes_to_the_audio_folder() {
        assert_eq!(
            folder(&[("a/01.flac", 30_000_000), ("a/02.flac", 28_000_000), ("a/cover.png", 2_000_000)])
                .as_deref(),
            Some(r"D:\Music")
        );
    }

    #[test]
    fn mixed_or_unknown_content_is_left_alone() {
        assert_eq!(folder(&[("a.mkv", 100), ("b.flac", 100)]), None, "no majority");
        assert_eq!(folder(&[("data.xyz", 100), ("README", 5), (".mkv", 1)]), None);
        assert_eq!(folder(&[]), None);
    }

    #[test]
    fn a_kind_with_no_folder_set_is_left_alone() {
        assert_eq!(folder(&[("disc.iso", 700_000_000)]), None);
    }

    #[test]
    fn every_kind_has_a_setting_and_no_extension_is_listed_twice() {
        assert!(SETTINGS.iter().all(|s| !s.key.is_empty() && !s.label.is_empty()));
        let mut seen = std::collections::BTreeSet::new();
        for extension in KINDS.iter().flat_map(|k| k.extensions) {
            assert!(seen.insert(extension), "{extension} is listed twice");
        }
    }
}
