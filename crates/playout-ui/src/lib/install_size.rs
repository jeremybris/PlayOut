use std::sync::LazyLock;

use playout_shared::recomp_play::recomp_in_place_of;
use playout_shared::translate_vars;
use playout_shared::types::{Game, GameInstallSize, GameMetadataStorageHow};
use regex::Regex;

use super::format::format_bytes;
use super::format::intl::{js_round, js_trim};
use crate::i18n::{t, tv};

/// The size measured on this PC: an installed game's, or for a game played from its recompilation (its disc image
/// deleted or moved: recomp_in_place_of) the recompilation folder's, else the disc image's last size until that is
/// measured. None when there is none (a folder that could not be added up counts as none).
pub fn measured_size(game: &Game) -> Option<&GameInstallSize> {
    let in_place = recomp_in_place_of(game).is_some();
    if !game.installed && !in_place {
        return None;
    }
    let disc_image = || {
        let removed = game.rom_removed.as_ref().filter(|_| in_place)?;
        removed.install_size.as_ref()
    };
    game.install_size
        .as_ref()
        .or_else(disc_image)
        .filter(|size| size.unmeasurable != Some(true))
}

/// The game is played on this PC (installed, or through its recompilation) and its size can be measured.
fn measurable(game: &Game) -> bool {
    if game.installed {
        return !game
            .install_size
            .as_ref()
            .is_some_and(|size| size.unmeasurable == Some(true));
    }
    recomp_in_place_of(game).is_some()
}

/// The size the user entered (0: cleared).
fn entered_size(game: &Game) -> Option<i64> {
    game.user.install_size.filter(|bytes| *bytes != 0)
}

/// What [`install_size_text`] answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallSizeText {
    pub label: String,
    pub value: String,
    pub estimate: bool,
}

/// The size shown right of Play / Install: what the installed game takes on disk, or for a game that is not installed
/// the store's storage requirement, marked as an estimate. None when neither is known (the stat is left out).
pub fn install_size_text(game: &Game) -> Option<InstallSizeText> {
    let text = |value: String, estimate: bool| {
        Some(InstallSizeText {
            label: t("lib.installSize.label"),
            value,
            estimate,
        })
    };
    // The size the user entered wins over anything PlayOut found.
    if let Some(bytes) = entered_size(game) {
        return text(format_bytes(bytes), false);
    }
    if measurable(game) {
        let value = match measured_size(game) {
            Some(size) => format_bytes(size.bytes),
            None => "—".to_string(),
        };
        return text(value, false);
    }
    let storage = game.metadata.storage.as_ref()?;
    let bytes = storage.bytes.filter(|bytes| *bytes != 0)?;
    // What Steam or Epic installs for this very game is exact; another store's copy, an installer or a requirement is
    // not.
    let exact = matches!(
        storage.how,
        Some(GameMetadataStorageHow::Steam | GameMetadataStorageHow::Epic)
    );
    if exact && storage.approximate != Some(true) {
        return text(format_bytes(bytes), false);
    }
    let about = tv(
        "lib.installSize.about",
        translate_vars! { "size" => format_bytes(bytes) },
    );
    text(about, true)
}

/// A size the user typed ("45 GB", "800mb", "1.5 TB", "45" = GB) in bytes; None for an empty field, NaN for text that
/// is not a size.
pub fn parse_size_input(text: &str) -> Option<f64> {
    // A unit is k / m / g / t with an optional b ("45 GB", "45g"); a bare "b" is not one. No unit means GB.
    static SIZE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"^(?:([0-9]{1,3}(?:,[0-9]{3})+(?:\.[0-9]+)?)|([0-9]+(?:[.,][0-9]+)?))[\s\x{feff}]*(?:([kmgt])b?)?$",
        )
        .expect("static regex")
    });
    let t = js_trim(text).to_lowercase();
    if t.is_empty() {
        return None;
    }
    let Some(m) = SIZE.captures(&t) else {
        return Some(f64::NAN);
    };
    let unit = match m.get(3).map_or("g", |unit| unit.as_str()) {
        "k" => 1024f64,
        "m" => 1024f64.powi(2),
        "g" => 1024f64.powi(3),
        _ => 1024f64.powi(4),
    };
    // "1,200 MB" groups thousands; "1,5 GB" is a decimal comma.
    let digits = match m.get(1) {
        Some(grouped) => grouped.as_str().replace(',', ""),
        None => m[2].replace(',', "."),
    };
    let bytes = js_round(digits.parse::<f64>().unwrap_or(f64::NAN) * unit);
    Some(if bytes > 0.0 { bytes } else { f64::NAN })
}

const GB: f64 = 1024.0 * 1024.0 * 1024.0;

/// The size the Library sorts and filters by: the one the user entered, else what the installed game takes on disk,
/// else the store's size of the game (also for an installed game whose folder could not be measured). None when none
/// is known.
pub fn install_size_bytes(game: &Game) -> Option<i64> {
    if let Some(bytes) = entered_size(game) {
        return Some(bytes);
    }
    // A folder measured at 0 bytes (a stub) says nothing: the store's size, if any, stands in.
    if let Some(size) = measured_size(game).filter(|size| size.bytes > 0) {
        return Some(size.bytes);
    }
    let storage = game.metadata.storage.as_ref()?;
    storage.bytes.filter(|bytes| *bytes != 0)
}

/// The Filters > Size sub-menu's "All Sizes" value; every other value is a SIZE_BUCKETS id.
pub const ALL_SIZES: &str = "all";

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SizeBucket {
    pub id: &'static str,
    pub label: &'static str,
    pub short: &'static str,
    pub min: f64,
    pub max: f64,
}

const fn band(
    id: &'static str,
    label: &'static str,
    short: &'static str,
    min: f64,
    max: f64,
) -> SizeBucket {
    SizeBucket {
        id,
        label,
        short,
        min,
        max,
    }
}

/// Size bands of Filters > Size and of the Install size sort's sections, smallest first; `max` is exclusive.
pub const SIZE_BUCKETS: &[SizeBucket] = &[
    band("gb-0-1", "0-1 GB", "<1 GB", 0.0, 1.0 * GB),
    band("gb-1-5", "1-5 GB", "1 GB", 1.0 * GB, 5.0 * GB),
    band("gb-5-15", "5-15 GB", "5 GB", 5.0 * GB, 15.0 * GB),
    band("gb-15-30", "15-30 GB", "15 GB", 15.0 * GB, 30.0 * GB),
    band("gb-30-60", "30-60 GB", "30 GB", 30.0 * GB, 60.0 * GB),
    band("gb-60-100", "60-99 GB", "60 GB", 60.0 * GB, 100.0 * GB),
    band("gb-100", "100+ GB", "100 GB", 100.0 * GB, f64::INFINITY),
];

/// The SIZE_BUCKETS id of a size in bytes; None for an unknown size.
pub fn size_bucket_of(bytes: Option<i64>) -> Option<&'static str> {
    let bytes = bytes.filter(|bytes| *bytes > 0)? as f64;
    SIZE_BUCKETS
        .iter()
        .find(|b| bytes >= b.min && bytes < b.max)
        .map(|b| b.id)
}
