//! Metadata corrections (the game page's Edit sheet). A game's metadata comes in three layers, per field:
//!
//!   scraped (game.metadata, written by the scrapers)  <  cloud (the PlayOut-metadata repository)  <  local edit
//!
//! The scraped layer stays as the scrapers left it in library.json: every metadata writer keeps updating it, so a
//! field whose edit is removed falls straight back to fresh scraped values. The other two layers are laid over it when
//! a game leaves the core (LibraryService.view / effective_game): the game page, the filters and the search all see
//! the effective values, and nothing a scraper writes can replace a field a cloud entry or a local edit sets.
//!
//! Media (cover, hero, logo) is not part of this: it stays local, with the custom artwork pickers.

use std::borrow::Cow;
use std::sync::LazyLock;

use indexmap::{IndexMap, IndexSet};
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use unicode_normalization::UnicodeNormalization;

use crate::convert::without_xiso_suffix;
use crate::genres::game_genres;
use crate::i18n::core::{js_trim, TranslateVar};
use crate::types::{
    string_enum, DifficultyLevel, Game, GameMetadata, GameMetadataReviewScore,
    GameMetadataReviewScoreSource, GameMetadataSteamTags, GameUserData, SourceId, SteamControls,
    SteamControlsController, SteamControlsKeyboard, SteamControlsLightgun, SteamControlsTouch,
    SteamControlsVr,
};

string_enum! {
    /// An editable field (one of `METADATA_EDIT_FIELDS`).
    MetadataEditField {
        Title => "title",
        Description => "description",
        ShortDescription => "shortDescription",
        ReleaseDate => "releaseDate",
        Developers => "developers",
        Publishers => "publishers",
        Genres => "genres",
        Tags => "tags",
        LocalPlayers => "localPlayers",
        Controls => "controls",
        Hltb => "hltb",
        ReviewScore => "reviewScore",
        Difficulty => "difficulty",
    }
}

/// Every editable field, in the Edit sheet's order.
pub const METADATA_EDIT_FIELDS: &[MetadataEditField] = MetadataEditField::ALL;

string_enum! {
    ControllerSupport {
        Full => "full",
        Partial => "partial",
        None => "none",
    }
}

string_enum! {
    VrSupport {
        Only => "only",
        Supported => "supported",
        None => "none",
    }
}

/// 'gmr': Game Mag Ratings' Final Score (ROM games); local only, never sent to the cloud (forCloud).
///
/// PORT-NOTE: the same three values as `GameMetadata.reviewScore.source`, so it is that enum (no conversion between
/// an edit's source and the metadata's).
pub type ReviewSource = GameMetadataReviewScoreSource;

/// A game's controls as an edit sets them (MetadataEdit.controls): Steam's controller and VR support, plus `touch`
/// (touch screen support), `lightgun` (played with a light gun) and `keyboard` (full mouse and keyboard support where
/// it is not already implied: beside a controller, or beside touch / a light gun), each only present when true. An
/// entry without them (one an older PlayOut wrote) has none.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ControlsEdit {
    pub controller: ControllerSupport,
    pub vr: VrSupport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub touch: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyboard: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lightgun: Option<bool>,
}

impl ControlsEdit {
    /// Controls with a controller and VR support only (no touch, keyboard or light gun flag).
    pub fn new(controller: ControllerSupport, vr: VrSupport) -> Self {
        ControlsEdit {
            controller,
            vr,
            touch: None,
            keyboard: None,
            lightgun: None,
        }
    }

    fn has_touch(&self) -> bool {
        self.touch == Some(true)
    }

    fn has_keyboard(&self) -> bool {
        self.keyboard == Some(true)
    }

    fn has_lightgun(&self) -> bool {
        self.lightgun == Some(true)
    }
}

string_enum! {
    /// One option of the Edit sheet's Controls rows ('none' = the row picks nothing).
    ControlsOption {
        None => "none",
        Full => "full",
        Partial => "partial",
        Keyboard => "keyboard",
        Vr => "vr",
        Touch => "touch",
        Lightgun => "lightgun",
    }
}

/// The options of each of the Edit sheet's three Controls rows, in their order ('none' = the row picks nothing). The
/// rows together pick a set of controls (ControlsPick, the non-None picks; repeats collapse and the rows' order does
/// not matter).
pub const CONTROLS_OPTIONS: &[ControlsOption] = ControlsOption::ALL;

string_enum! {
    /// One control the rows can pick.
    ControlsPick {
        Full => "full",
        Partial => "partial",
        Keyboard => "keyboard",
        Vr => "vr",
        Touch => "touch",
        Lightgun => "lightgun",
    }
}

impl AsRef<str> for ControlsOption {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for ControlsPick {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl From<ControlsPick> for ControlsOption {
    fn from(pick: ControlsPick) -> Self {
        match pick {
            ControlsPick::Full => ControlsOption::Full,
            ControlsPick::Partial => ControlsOption::Partial,
            ControlsPick::Keyboard => ControlsOption::Keyboard,
            ControlsPick::Vr => ControlsOption::Vr,
            ControlsPick::Touch => ControlsOption::Touch,
            ControlsPick::Lightgun => ControlsOption::Lightgun,
        }
    }
}

impl ControlsOption {
    /// The pick this option is; None for 'none'.
    pub fn as_pick(&self) -> Option<ControlsPick> {
        match self {
            ControlsOption::None => None,
            ControlsOption::Full => Some(ControlsPick::Full),
            ControlsOption::Partial => Some(ControlsPick::Partial),
            ControlsOption::Keyboard => Some(ControlsPick::Keyboard),
            ControlsOption::Vr => Some(ControlsPick::Vr),
            ControlsOption::Touch => Some(ControlsPick::Touch),
            ControlsOption::Lightgun => Some(ControlsPick::Lightgun),
        }
    }
}

/// How many Controls rows the Edit sheet has.
pub const CONTROLS_ROWS: usize = 3;

/// A set of picks in CONTROLS_OPTIONS order, repeats left out (the canonical form the form keeps and compares).
pub fn sort_controls_picks<S: AsRef<str>>(picks: &[S]) -> Vec<ControlsPick> {
    CONTROLS_OPTIONS
        .iter()
        .filter_map(|o| o.as_pick())
        .filter(|pick| picks.iter().any(|p| p.as_ref() == pick.as_str()))
        .collect()
}

/// Whether mouse and keyboard play goes without saying for these controls (no `keyboard` flag needed): a game with no
/// controller that is not VR only and not a touch-screen / light-gun game (a plain keyboard and mouse game, or one
/// with VR as an option, as the controls badge has always read them).
fn keyboard_implied(c: &ControlsEdit) -> bool {
    if c.controller != ControllerSupport::None || c.vr == VrSupport::Only {
        return false;
    }
    !(c.vr == VrSupport::None && (c.has_touch() || c.has_lightgun()))
}

/// The controls a set of picks saves (the Edit sheet's rows). Every set reads back as itself (controls_picks), except
/// that Full and Partial Controller Support together are Full, and no picks at all is not saved (the sheet treats
/// three None rows as Reset):
///
/// - controller: 'full' with Full, else 'partial' with Partial, else 'none';
/// - vr: with VR, 'only' when neither a controller nor Mouse & Keyboard is picked (a headset is needed), else
///   'supported'; without it 'none';
/// - touch / lightgun: picked or not;
/// - keyboard: Mouse & Keyboard is picked and not already implied (keyboard_implied): beside a controller (the old
///   "Mouse & Keyboard + Controller"), or beside Touch / Lightgun without a controller or VR.
pub fn controls_from_picks<S: AsRef<str>>(picks: &[S]) -> ControlsEdit {
    let has = |pick: &str| picks.iter().any(|p| p.as_ref() == pick);
    let controller = if has("full") {
        ControllerSupport::Full
    } else if has("partial") {
        ControllerSupport::Partial
    } else {
        ControllerSupport::None
    };
    let vr = if !has("vr") {
        VrSupport::None
    } else if controller == ControllerSupport::None && !has("keyboard") {
        VrSupport::Only
    } else {
        VrSupport::Supported
    };
    let mut c = ControlsEdit {
        controller,
        vr,
        touch: has("touch").then_some(true),
        keyboard: None,
        lightgun: has("lightgun").then_some(true),
    };
    if has("keyboard") && !keyboard_implied(&c) {
        c.keyboard = Some(true);
    }
    c
}

/// The picks that describe a game's controls (any controls: scraped ones and entries older PlayOuts wrote too), in
/// CONTROLS_OPTIONS order: Full / Partial from the controller, VR when it is supported or needed, Touch, Lightgun,
/// and Mouse & Keyboard when the `keyboard` flag says so or it is implied (keyboard_implied). Partial support alone
/// shows Partial (Filters > Controls still counts it as mouse and keyboard too, as before).
pub fn controls_picks(c: &ControlsEdit) -> Vec<ControlsPick> {
    let mut picks: Vec<ControlsPick> = Vec::new();
    if c.controller == ControllerSupport::Full {
        picks.push(ControlsPick::Full);
    }
    if c.controller == ControllerSupport::Partial {
        picks.push(ControlsPick::Partial);
    }
    if c.has_keyboard() || keyboard_implied(c) {
        picks.push(ControlsPick::Keyboard);
    }
    if c.vr != VrSupport::None {
        picks.push(ControlsPick::Vr);
    }
    if c.has_touch() {
        picks.push(ControlsPick::Touch);
    }
    if c.has_lightgun() {
        picks.push(ControlsPick::Lightgun);
    }
    sort_controls_picks(&picks)
}

/// Controls with `touch` / `keyboard` / `lightgun` only when true (a false one says the same as none).
pub fn normalize_controls(c: &ControlsEdit) -> ControlsEdit {
    ControlsEdit {
        controller: c.controller,
        vr: c.vr,
        touch: c.has_touch().then_some(true),
        keyboard: c.has_keyboard().then_some(true),
        lightgun: c.has_lightgun().then_some(true),
    }
}

/// `MetadataEdit.hltb`: HowLongToBeat hours; a time left out has none.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MetadataEditHltb {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "crate::types::js_num::serialize"
    )]
    pub main: Option<f64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "crate::types::js_num::serialize"
    )]
    pub extra: Option<f64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "crate::types::js_num::serialize"
    )]
    pub completionist: Option<f64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "crate::types::js_num::serialize"
    )]
    pub solo: Option<f64>,
}

/// `MetadataEdit.reviewScore`: the rating stat: 0-100 and whose wording it uses (Steam's percent positive or IGDB's
/// rating).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MetadataEditReviewScore {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "crate::types::js_num::serialize"
    )]
    pub score: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ReviewSource>,
}

/// `MetadataEdit.difficulty`: a level, or '' = Default (Medium): no pick.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DifficultyEdit {
    /// '' (Default): no pick, the game is Medium.
    Default,
    Level(DifficultyLevel),
}

impl DifficultyEdit {
    /// The original string: '' for Default, else the level's id.
    pub fn as_str(&self) -> &'static str {
        match self {
            DifficultyEdit::Default => "",
            DifficultyEdit::Level(level) => level.as_str(),
        }
    }

    /// The level picked; None for Default.
    pub fn level(&self) -> Option<DifficultyLevel> {
        match self {
            DifficultyEdit::Default => None,
            DifficultyEdit::Level(level) => Some(*level),
        }
    }
}

impl From<DifficultyLevel> for DifficultyEdit {
    fn from(level: DifficultyLevel) -> Self {
        DifficultyEdit::Level(level)
    }
}

impl From<Option<DifficultyLevel>> for DifficultyEdit {
    fn from(level: Option<DifficultyLevel>) -> Self {
        level.map_or(DifficultyEdit::Default, DifficultyEdit::Level)
    }
}

impl std::str::FromStr for DifficultyEdit {
    type Err = crate::types::ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.is_empty() {
            return Ok(DifficultyEdit::Default);
        }
        s.parse::<DifficultyLevel>().map(DifficultyEdit::Level)
    }
}

impl std::fmt::Display for DifficultyEdit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for DifficultyEdit {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for DifficultyEdit {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

/// A set of corrected fields (a local edit or a cloud entry). A field that is present replaces the scraped value; an
/// empty one ('' / [] / 0 / no times / no score) says "the game has none" and hides the scraped value.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MetadataEdit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short_description: Option<String>,
    /// 'YYYY-MM-DD', 'YYYY-MM' or 'YYYY'; '' = no date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub developers: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publishers: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genres: Option<Vec<String>>,
    /// The game page's tag chips and Filters › Tags (metadata.steamTags.tags).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    /// Most local players (metadata.localPlayers.max); 0 = none shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_players: Option<i64>,
    /// The controls badge and Filters > Controls (metadata.steamTags.controls): what the Edit sheet's three Controls
    /// rows pick (controls_from_picks). A console game (ROM) always shows "Pad".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controls: Option<ControlsEdit>,
    /// HowLongToBeat hours; a time left out has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hltb: Option<MetadataEditHltb>,
    /// The rating stat: 0-100 and whose wording it uses (Steam's percent positive or IGDB's rating).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_score: Option<MetadataEditReviewScore>,
    /// Filters > Difficulty's level for the game (shared difficulty). '' = Default (Medium): no pick. Saved as a local
    /// edit it still hides a cloud pick, as an empty value hides any other field, so the user can put a game back to
    /// Medium.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub difficulty: Option<DifficultyEdit>,
}

/// Run `$body` with `$f` bound to a reference to the `Option` holding `$field` of `$edit` (the TS `edit[field]`).
macro_rules! with_field {
    ($edit:expr, $field:expr, $f:ident => $body:expr) => {
        match $field {
            MetadataEditField::Title => {
                let $f = &$edit.title;
                $body
            }
            MetadataEditField::Description => {
                let $f = &$edit.description;
                $body
            }
            MetadataEditField::ShortDescription => {
                let $f = &$edit.short_description;
                $body
            }
            MetadataEditField::ReleaseDate => {
                let $f = &$edit.release_date;
                $body
            }
            MetadataEditField::Developers => {
                let $f = &$edit.developers;
                $body
            }
            MetadataEditField::Publishers => {
                let $f = &$edit.publishers;
                $body
            }
            MetadataEditField::Genres => {
                let $f = &$edit.genres;
                $body
            }
            MetadataEditField::Tags => {
                let $f = &$edit.tags;
                $body
            }
            MetadataEditField::LocalPlayers => {
                let $f = &$edit.local_players;
                $body
            }
            MetadataEditField::Controls => {
                let $f = &$edit.controls;
                $body
            }
            MetadataEditField::Hltb => {
                let $f = &$edit.hltb;
                $body
            }
            MetadataEditField::ReviewScore => {
                let $f = &$edit.review_score;
                $body
            }
            MetadataEditField::Difficulty => {
                let $f = &$edit.difficulty;
                $body
            }
        }
    };
}

/// As `with_field!`, over two edits: `$a` is a mutable reference into `$target`, `$b` a shared one into `$from`.
macro_rules! with_field_pair {
    ($target:expr, $from:expr, $field:expr, ($a:ident, $b:ident) => $body:expr) => {
        match $field {
            MetadataEditField::Title => {
                let ($a, $b) = (&mut $target.title, &$from.title);
                $body
            }
            MetadataEditField::Description => {
                let ($a, $b) = (&mut $target.description, &$from.description);
                $body
            }
            MetadataEditField::ShortDescription => {
                let ($a, $b) = (&mut $target.short_description, &$from.short_description);
                $body
            }
            MetadataEditField::ReleaseDate => {
                let ($a, $b) = (&mut $target.release_date, &$from.release_date);
                $body
            }
            MetadataEditField::Developers => {
                let ($a, $b) = (&mut $target.developers, &$from.developers);
                $body
            }
            MetadataEditField::Publishers => {
                let ($a, $b) = (&mut $target.publishers, &$from.publishers);
                $body
            }
            MetadataEditField::Genres => {
                let ($a, $b) = (&mut $target.genres, &$from.genres);
                $body
            }
            MetadataEditField::Tags => {
                let ($a, $b) = (&mut $target.tags, &$from.tags);
                $body
            }
            MetadataEditField::LocalPlayers => {
                let ($a, $b) = (&mut $target.local_players, &$from.local_players);
                $body
            }
            MetadataEditField::Controls => {
                let ($a, $b) = (&mut $target.controls, &$from.controls);
                $body
            }
            MetadataEditField::Hltb => {
                let ($a, $b) = (&mut $target.hltb, &$from.hltb);
                $body
            }
            MetadataEditField::ReviewScore => {
                let ($a, $b) = (&mut $target.review_score, &$from.review_score);
                $body
            }
            MetadataEditField::Difficulty => {
                let ($a, $b) = (&mut $target.difficulty, &$from.difficulty);
                $body
            }
        }
    };
}

/// Access by field name (the TS code reads and writes `edit[field]`).
impl MetadataEdit {
    /// Whether `field` is present (`edit[field] !== undefined`).
    pub fn has(&self, field: MetadataEditField) -> bool {
        with_field!(self, field, f => f.is_some())
    }

    /// The field's value as JSON (`edit[field]`); None when absent.
    pub fn value(&self, field: MetadataEditField) -> Option<Value> {
        with_field!(self, field, f => f.as_ref().and_then(|v| serde_json::to_value(v).ok()))
    }

    /// Remove the field (`delete edit[field]`).
    pub fn clear(&mut self, field: MetadataEditField) {
        let empty = MetadataEdit::default();
        with_field_pair!(self, empty, field, (a, b) => *a = b.clone());
    }

    /// Set the field to `from`'s value, absent included (`edit[field] = from[field]`).
    pub fn copy_field_from(&mut self, from: &MetadataEdit, field: MetadataEditField) {
        with_field_pair!(self, from, field, (a, b) => *a = b.clone());
    }

    /// The fields present, in the Edit sheet's order.
    pub fn fields(&self) -> Vec<MetadataEditField> {
        METADATA_EDIT_FIELDS
            .iter()
            .copied()
            .filter(|f| self.has(*f))
            .collect()
    }

    /// No field is present (`Object.keys(edit).length === 0`).
    pub fn is_empty(&self) -> bool {
        METADATA_EDIT_FIELDS.iter().all(|f| !self.has(*f))
    }
}

string_enum! {
    /// Where the value of a field the game page shows comes from.
    MetadataOrigin {
        Scraped => "scraped",
        Cloud => "cloud",
        Local => "local",
    }
}

/// One game's three layers, for the Edit sheet (api.getMetadataLayers).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MetadataLayers {
    /// The game's cloud key (game_metadata_key); null when it has none (no title).
    #[serde(default)]
    pub key: Option<String>,
    /// The scraped values of the editable fields.
    pub scraped: MetadataEdit,
    /// The cloud entry's fields; null when the cloud has none for the game.
    #[serde(default)]
    pub cloud: Option<MetadataEdit>,
    /// This PC's own edit (local_metadata_edit).
    pub local: MetadataEdit,
}

// ---------------------------------------------------------------------------
// Game key: the same game on every PC
// ---------------------------------------------------------------------------

/// Runs of characters other than a-z 0-9 become one '-'.
fn dashed(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_run = false;
    for c in text.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
            in_run = false;
        } else if !in_run {
            out.push('-');
            in_run = true;
        }
    }
    out
}

/// The first `max` characters of an ASCII string.
fn ascii_prefix(text: &str, max: usize) -> &str {
    if text.len() <= max {
        text
    } else {
        // Only ever called on ASCII text; fall back to a char boundary all the same.
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        &text[..end]
    }
}

/// Lower case ASCII words joined by '-' ("Pokémon: Red & Blue" -> "pokemon-red-and-blue"); at most 120 characters.
pub fn normalize_key_text(text: &str) -> String {
    let lowered: String = text
        .chars()
        .filter(|c| !matches!(c, '™' | '®' | '©'))
        .nfkd()
        // The combining marks NFKD splits off (accents).
        .filter(|c| !('\u{0300}'..='\u{036f}').contains(c))
        .flat_map(char::to_lowercase)
        .collect();
    let dashed = dashed(&lowered.replace('&', " and "));
    let trimmed = dashed.trim_matches('-');
    ascii_prefix(trimmed, 120).trim_end_matches('-').to_string()
}

static KEY_ID_OTHER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^a-z0-9._-]+").expect("static regex"));
static KEY_ID_DOTS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\.{2,}").expect("static regex"));

/// An id as a key part: lower case, characters other than a-z 0-9 . _ - become '-'.
fn key_id(id: &str) -> String {
    let lowered = js_trim(id).to_lowercase();
    let dashed = KEY_ID_OTHER.replace_all(&lowered, "-");
    let dotted = KEY_ID_DOTS.replace_all(&dashed, ".");
    let trimmed = dotted.trim_matches(|c| c == '-' || c == '.');
    ascii_prefix(trimmed, 120).to_string()
}

/// Systems whose discs carry a PlayStation-family serial (SLUS-20777, ULUS-10336, NPUB-30001).
const PLAYSTATION_SYSTEMS: &[&str] = &[
    "psx",
    "ps1",
    "ps2",
    "psp",
    "ps3",
    "playstation",
    "playstation2",
];
/// Systems whose discs carry a GameCube / Wii GameID (GALE01, RMGE01).
const DOLPHIN_SYSTEMS: &[&str] = &["gc", "gamecube", "ngc", "wii"];

/// A PlayStation-family serial at the start of the text (JS: case-insensitive, ASCII letters and digits).
static PS_SERIAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([SUNBPsunbp][A-Za-z]{3})[-_ .]?([0-9]{3})[._ ]?([0-9]{2})")
        .expect("static regex")
});
static DOLPHIN_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\[(]([GDRS][A-Z0-9]{2}[A-Z](?:[0-9][0-9A-Z]|[A-Z][0-9]))[\])]")
        .expect("static regex")
});

/// A disc serial in a ROM's file name, looked for only on the systems that have one: a PlayStation-family serial
/// (four letters, five digits: SLUS-20777, SLUS_207.77) or a bracketed GameCube / Wii GameID ([GALE01]: G/D/R/S, two
/// characters, a region letter and a maker code with a digit), so a tag like "(GERMAN)" or "(EUROPE)" is never one.
fn serial_from_name(system: &str, name: &str) -> Option<String> {
    if PLAYSTATION_SYSTEMS.contains(&system) {
        // The JS pattern has a look-behind (no letter or digit before) and a look-ahead (no digit after), which the
        // regex crate lacks: try every start, checking the characters around the match by hand. The first start that
        // passes is the match, as in JS.
        let mut previous: Option<char> = None;
        for (start, c) in name.char_indices() {
            let before_ok = !previous.is_some_and(|p| p.is_ascii_alphanumeric());
            previous = Some(c);
            if !before_ok {
                continue;
            }
            let Some(m) = PS_SERIAL.captures(&name[start..]) else {
                continue;
            };
            let end = start + m.get(0).map_or(0, |all| all.end());
            if name[end..]
                .chars()
                .next()
                .is_some_and(|n| n.is_ascii_digit())
            {
                continue;
            }
            return Some(format!("{}{}{}", &m[1], &m[2], &m[3]).to_uppercase());
        }
        return None;
    }
    if DOLPHIN_SYSTEMS.contains(&system) {
        return DOLPHIN_ID.captures(name).map(|m| m[1].to_string());
    }
    None
}

const STORE_KEY_SOURCES: &[&str] = &["gog", "epic", "ea", "ubisoft", "battlenet", "xbox"];

/// Key prefixes other forms own: a ROM system id that is one of them is keyed 'rom-<systemId>-…' instead.
fn is_reserved_key_prefix(system: &str) -> bool {
    matches!(system, "steam" | "manual" | "rom") || STORE_KEY_SOURCES.contains(&system)
}

/// A file name without its extension (`name.replace(/\.[^.]*$/, '')`).
fn without_extension(name: &str) -> &str {
    match name.rfind('.') {
        Some(dot) => &name[..dot],
        None => name,
    }
}

/// A path's last part without its extension.
fn file_stem(path: &str) -> String {
    let slashed = path.replace('\\', "/");
    let name = slashed
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("");
    let stem = without_extension(name);
    if stem.is_empty() { name } else { stem }.to_string()
}

static ROM_TAGS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\([^)]*\)|\[[^\]]*\]").expect("static regex"));

/// A ROM file name as key text: tags in () and [] left out ("Zelda, The (USA) [!].sfc" -> "zelda-the"), and a trimmed
/// Xbox image's ".xiso" too (its key is the full dump's: "Halo (USA).xiso.iso" -> "halo").
fn rom_name_key_text(file_name: &str) -> String {
    let stem: String = match game_folder_of(file_name) {
        Some(folder) => folder,
        None => without_xiso_suffix(&file_stem(file_name)).to_string(),
    };
    let text = normalize_key_text(&ROM_TAGS.replace_all(&stem, " "));
    if text.is_empty() {
        normalize_key_text(&stem)
    } else {
        text
    }
}

/// File names a game folder's executable or launcher always has: the folder names the game (the same list as the
/// core's streaming remote library GENERIC_ROM_FILES).
const GENERIC_ROM_FILES: &[&str] = &["eboot", "default", "boot", "main", "game", "index", "start"];
/// Extensions of executables, launchers and scripts (never a disc or cartridge image), as in the remote library.
const LAUNCHER_EXTENSIONS: &[&str] = &[
    ".exe", ".bat", ".cmd", ".com", ".lnk", ".url", ".conf", ".sh", ".html", ".htm", ".xbe",
    ".xex", ".dol", ".elf", ".self", ".rpx",
];
/// Exact launch files whose extension is also used by images (.bin): a PS4 or PS5 dump's eboot.bin.
const GAME_FOLDER_EXECUTABLES: &[&str] = &["eboot.bin", "boot.bin"];

/// The game folder's name when a ROM is a game folder's fixed executable or launcher (a PS4 dump's
/// "ps4/Bloodborne/eboot.bin", an Xbox game's "xbox/Halo/default.xbe"): every such game has the same file name, so the
/// folder is what tells them apart. None for every other ROM, and for an executable lying directly in a system folder
/// ("ps4/eboot.bin"), whose folder is not a game.
fn game_folder_of(path: &str) -> Option<String> {
    let slashed = path.replace('\\', "/");
    let mut parts: Vec<&str> = slashed.split('/').filter(|p| !p.is_empty()).collect();
    let file = parts.pop().unwrap_or("");
    let name = without_extension(file);
    let ext = file[name.len()..].to_lowercase();
    if !GENERIC_ROM_FILES.contains(&name.to_lowercase().as_str()) {
        return None;
    }
    if !LAUNCHER_EXTENSIONS.contains(&ext.as_str())
        && !GAME_FOLDER_EXECUTABLES.contains(&file.to_lowercase().as_str())
    {
        return None;
    }
    if parts.len() <= 1 {
        return None;
    }
    parts.pop().map(str::to_string)
}

/// Folders an executable sits in that do not name the game (Game/Binaries/Win64/Game-Win64-Shipping.exe).
const GENERIC_FOLDERS: &[&str] = &[
    "bin", "bin32", "bin64", "binaries", "win32", "win64", "windows", "x86", "x64", "x86-64",
    "release", "retail", "shipping", "game", "games", "app", "program", "exe",
];

static FOLDER_TAGS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[[^\]]*\]|\([^)]*\)").expect("static regex"));
static FOLDER_VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\s+v?[0-9]+(\.[0-9]+)+\s*$").expect("static regex"));

/// A manual game's key text from where it is installed, not its title (scrapers and rescans rewrite that): the name of
/// the nearest folder above the executable that is not a generic one (bin, x64, Binaries…), with tags and a version
/// left out, then the executable's name ("Hollow Knight/hollow_knight.exe" -> "hollow-knight", "To the Moon/Game.exe"
/// -> "to-the-moon-game").
fn manual_key_text(exe_path: &str) -> String {
    let slashed = exe_path.replace('\\', "/");
    let mut parts: Vec<&str> = slashed.split('/').filter(|p| !p.is_empty()).collect();
    let stem = normalize_key_text(&file_stem(parts.pop().unwrap_or("")));
    let mut folder = String::new();
    while parts.len() > 1 {
        let name = parts.pop().unwrap_or("").replace('_', " ");
        let untagged = FOLDER_TAGS.replace_all(&name, " ");
        let text = normalize_key_text(&FOLDER_VERSION.replace(&untagged, ""));
        if !text.is_empty() && !GENERIC_FOLDERS.contains(&text.as_str()) {
            folder = text;
            break;
        }
    }
    if folder.is_empty() {
        return stem;
    }
    if stem.is_empty() || stem == folder || GENERIC_FOLDERS.contains(&stem.as_str()) {
        return folder;
    }
    // 'hollow-knight' + 'hollow-knight' / 'hollowknight': the folder alone.
    if stem.replace('-', "") == folder.replace('-', "") {
        return folder;
    }
    normalize_key_text(&format!("{folder} {stem}"))
}

/// JS `String(value)` of one of a game's extras (a string, a number or a boolean); None for null.
fn extra_text(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        // 620.0 is written "620" in JS (Rust's "620.0" would read as the app id 6200).
        Value::Number(n) => Some(match n.as_f64() {
            Some(f) => TranslateVar::Number(f).to_string(),
            None => n.to_string(),
        }),
        other => Some(other.to_string()),
    }
}

/// The game's key in the metadata cloud, the same on every PC:
///
/// - 'steam-<appid>' when a Steam app id is known;
/// - a store game's '<source>-<externalId>';
/// - a ROM's '<systemId>-<serial>' when a disc serial is known (extra.serial, or in the file name on the systems that
///   have one), else '<systemId>-<file name>' (the ROM file's name without its tags); a system id that another form
///   owns (steam, xbox…) gets 'rom-' in front;
/// - a manual game's 'manual-<install folder and executable name>'.
///
/// Only scan-time identity goes in: never the title, which scrapers, rescans and edits rewrite. None when there is
/// nothing to go by.
pub fn game_metadata_key(game: &Game) -> Option<String> {
    let extra = game.extra.as_ref();
    let raw_app_id: Option<String> = extra
        .and_then(|e| e.get("steamAppId"))
        .and_then(extra_text)
        .or_else(|| (game.source == SourceId::Steam).then(|| game.external_id.clone()));
    let app_id: String = raw_app_id
        .unwrap_or_default()
        .chars()
        .filter(char::is_ascii_digit)
        .collect();
    // `Number(appId) > 0`, written back as a number: without its leading zeros.
    let app_number = app_id.trim_start_matches('0');
    if !app_number.is_empty() {
        return Some(format!("steam-{app_number}"));
    }
    let source = game.source.as_str();
    if STORE_KEY_SOURCES.contains(&source) {
        let id = key_id(&game.external_id);
        return (!id.is_empty()).then(|| format!("{source}-{id}"));
    }
    if game.source == SourceId::Rom {
        let system = key_id(&game.platform_id);
        if system.is_empty() {
            return None;
        }
        let prefix = if is_reserved_key_prefix(&system) {
            format!("rom-{system}")
        } else {
            system.clone()
        };
        let file: &str = match game.rom_path.as_deref() {
            Some(path) if !path.is_empty() => path,
            _ => &game.external_id,
        };
        let extra_serial = extra
            .and_then(|e| e.get("serial"))
            .and_then(Value::as_str)
            .filter(|s| !js_trim(s).is_empty())
            .map(str::to_string);
        let serial = extra_serial.or_else(|| {
            let slashed = file.replace('\\', "/");
            serial_from_name(&system, slashed.rsplit('/').next().unwrap_or(""))
        });
        if let Some(serial) = serial {
            let id = key_id(&serial.replace(['-', '_', '.', ' '], ""));
            if !id.is_empty() {
                return Some(format!("{prefix}-{id}"));
            }
        }
        let name = rom_name_key_text(file);
        return (!name.is_empty()).then(|| format!("{prefix}-{name}"));
    }
    if game.source == SourceId::Manual {
        let path: &str = match game.exe_path.as_deref() {
            Some(path) if !path.is_empty() => path,
            _ => &game.external_id,
        };
        let text = manual_key_text(path);
        return (!text.is_empty()).then(|| format!("manual-{text}"));
    }
    None
}

// ---------------------------------------------------------------------------
// Layers
// ---------------------------------------------------------------------------

fn present(edit: Option<&MetadataEdit>, key: MetadataEditField) -> bool {
    edit.is_some_and(|e| e.has(key))
}

/// This PC's own edit of a game. The title edit is `user.titleOverride` (the scrapers look the game up by it), every
/// other field `user.metadataEdits`.
pub fn local_metadata_edit(game: &Game) -> MetadataEdit {
    local_metadata_edit_of_user(&game.user)
}

/// `local_metadata_edit` for a game's user data alone (the TS function takes any object with a `user`).
pub fn local_metadata_edit_of_user(user: &GameUserData) -> MetadataEdit {
    let mut edit = user.metadata_edits.clone().unwrap_or_default();
    edit.title = user
        .title_override
        .as_deref()
        .map(js_trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    edit
}

/// A number JS takes as true (`if (h.main)`): not 0 and not NaN.
fn truthy(n: Option<f64>) -> Option<f64> {
    n.filter(|n| *n != 0.0 && !n.is_nan())
}

/// The values of the editable fields as `game.metadata` (and `game.title`) has them; fields it lacks are left out.
pub fn editable_values(game: &Game) -> MetadataEdit {
    let meta = &game.metadata;
    let mut out = MetadataEdit::default();
    if !game.title.is_empty() {
        out.title = Some(game.title.clone());
    }
    out.description = meta.description.clone().filter(|d| !js_trim(d).is_empty());
    out.short_description = meta
        .short_description
        .clone()
        .filter(|d| !js_trim(d).is_empty());
    out.release_date = meta.release_date.clone().filter(|d| !d.is_empty());
    out.developers = meta.developers.clone().filter(|l| !l.is_empty());
    out.publishers = meta.publishers.clone().filter(|l| !l.is_empty());
    let genres = game_genres(game);
    if !genres.is_empty() {
        out.genres = Some(genres);
    }
    let steam_tags = meta.steam_tags.as_ref();
    out.tags = steam_tags
        .map(|st| st.tags.clone())
        .filter(|tags| !tags.is_empty());
    out.local_players = meta.local_players.as_ref().and_then(|lp| lp.max);
    if let Some(c) = steam_tags.and_then(|st| st.controls.as_ref()) {
        out.controls = Some(ControlsEdit {
            controller: match c.controller {
                Some(SteamControlsController::Full) => ControllerSupport::Full,
                Some(SteamControlsController::Partial) => ControllerSupport::Partial,
                None => ControllerSupport::None,
            },
            vr: match c.vr {
                Some(SteamControlsVr::Only) => VrSupport::Only,
                Some(SteamControlsVr::Supported) => VrSupport::Supported,
                None => VrSupport::None,
            },
            touch: (c.touch == Some(SteamControlsTouch::Supported)).then_some(true),
            keyboard: (c.keyboard == Some(SteamControlsKeyboard::Full)).then_some(true),
            lightgun: (c.lightgun == Some(SteamControlsLightgun::Supported)).then_some(true),
        });
    }
    if let Some(h) = meta.hltb.as_ref() {
        let hltb = MetadataEditHltb {
            main: truthy(h.main),
            extra: truthy(h.extra),
            completionist: truthy(h.completionist),
            solo: truthy(h.solo),
        };
        if hltb != MetadataEditHltb::default() {
            out.hltb = Some(hltb);
        }
    }
    if let Some(r) = meta.review_score.as_ref() {
        if let Some(score) = r.score {
            out.review_score = Some(MetadataEditReviewScore {
                score: Some(score),
                source: r.source,
            });
        }
    }
    // No `difficulty`: nothing scrapes it, so without a pick it is Default (Medium), the Edit sheet's '' choice.
    out
}

/// The fields a cloud entry or a local edit sets: their effective value is not the scraped one, so nothing a metadata
/// writer stores shows for them (writers may skip the work for them).
pub fn locked_metadata_fields(
    game: &Game,
    cloud: Option<&MetadataEdit>,
) -> IndexSet<MetadataEditField> {
    let local = local_metadata_edit(game);
    METADATA_EDIT_FIELDS
        .iter()
        .copied()
        .filter(|f| local.has(*f) || present(cloud, *f))
        .collect()
}

/// Whether `field` of the game is locked (locked_metadata_fields).
pub fn is_metadata_field_locked(
    game: &Game,
    cloud: Option<&MetadataEdit>,
    field: MetadataEditField,
) -> bool {
    local_metadata_edit(game).has(field) || present(cloud, field)
}

/// Where each field's effective value comes from: the local edit, else the cloud, else the scrapers.
pub fn metadata_origins(
    game: &Game,
    cloud: Option<&MetadataEdit>,
) -> IndexMap<MetadataEditField, MetadataOrigin> {
    let local = local_metadata_edit(game);
    METADATA_EDIT_FIELDS
        .iter()
        .map(|f| {
            let origin = if local.has(*f) {
                MetadataOrigin::Local
            } else if present(cloud, *f) {
                MetadataOrigin::Cloud
            } else {
                MetadataOrigin::Scraped
            };
            (*f, origin)
        })
        .collect()
}

static SORT_ARTICLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(the|a|an)\s+").expect("static regex"));
static SORT_PUNCTUATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^\p{L}\p{N}\s]").expect("static regex"));
static SORT_SPACES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").expect("static regex"));

/// `sortTitle` of the core's text utilities (shared copy: the overlay re-sorts a cloud title).
fn sort_key(title: &str) -> String {
    let lowered = title.to_lowercase();
    let without_article = SORT_ARTICLE.replace(&lowered, "");
    let spaced = SORT_PUNCTUATION.replace_all(&without_article, " ");
    js_trim(&SORT_SPACES.replace_all(&spaced, " ")).to_string()
}

fn clean_list(list: &[String]) -> Vec<String> {
    list.iter()
        .map(|s| js_trim(s).to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// A text field of an edit laid over the metadata's: present and not blank sets it, present and blank removes it.
fn apply_text(target: &mut Option<String>, value: &Option<String>) {
    if let Some(value) = value {
        *target = (!js_trim(value).is_empty()).then(|| value.clone());
    }
}

/// A list field of an edit laid over the metadata's: the cleaned list, removed when nothing is left.
fn apply_list(target: &mut Option<Vec<String>>, value: &Option<Vec<String>>) {
    if let Some(value) = value {
        let list = clean_list(value);
        *target = (!list.is_empty()).then_some(list);
    }
}

/// Lay `edit` over a metadata object (returns a new one; `metadata` is not changed).
pub fn apply_edit_to_metadata(
    metadata: &GameMetadata,
    edit: &MetadataEdit,
    source: Option<SourceId>,
) -> GameMetadata {
    let mut m = metadata.clone();
    apply_text(&mut m.description, &edit.description);
    apply_text(&mut m.short_description, &edit.short_description);
    apply_text(&mut m.release_date, &edit.release_date);
    apply_list(&mut m.developers, &edit.developers);
    apply_list(&mut m.publishers, &edit.publishers);
    if let Some(genres) = edit.genres.as_ref() {
        let list = clean_list(genres);
        let genres = (!list.is_empty()).then_some(list);
        m.genres = genres.clone();
        // A ROM shows LaunchBox's genres first (shared genres): the edit replaces those too.
        if m.launchbox_genres.is_some() || source == Some(SourceId::Rom) {
            let mut lb = m.launchbox_genres.take().unwrap_or_default();
            lb.genres = genres;
            m.launchbox_genres = Some(lb);
        }
    }
    if edit.tags.is_some() || edit.controls.is_some() {
        let mut st: GameMetadataSteamTags = m.steam_tags.take().unwrap_or_default();
        if let Some(tags) = edit.tags.as_ref() {
            st.tags = clean_list(tags);
        }
        if let Some(controls) = edit.controls.as_ref() {
            st.controls = Some(SteamControls {
                controller: match controls.controller {
                    ControllerSupport::Full => Some(SteamControlsController::Full),
                    ControllerSupport::Partial => Some(SteamControlsController::Partial),
                    ControllerSupport::None => None,
                },
                vr: match controls.vr {
                    VrSupport::Only => Some(SteamControlsVr::Only),
                    VrSupport::Supported => Some(SteamControlsVr::Supported),
                    VrSupport::None => None,
                },
                // Touch, light gun and full mouse and keyboard come from the edit too: an edit without them clears
                // them.
                touch: controls
                    .has_touch()
                    .then_some(SteamControlsTouch::Supported),
                keyboard: controls
                    .has_keyboard()
                    .then_some(SteamControlsKeyboard::Full),
                lightgun: controls
                    .has_lightgun()
                    .then_some(SteamControlsLightgun::Supported),
            });
        }
        m.steam_tags = Some(st);
    }
    if let Some(local_players) = edit.local_players {
        let mut lp = m.local_players.take().unwrap_or_default();
        lp.max = (local_players > 0).then_some(local_players);
        m.local_players = Some(lp);
    }
    if let Some(hltb) = edit.hltb.as_ref() {
        let mut h = m.hltb.take().unwrap_or_default();
        let positive = |value: Option<f64>| value.filter(|v| *v > 0.0);
        h.main = positive(hltb.main);
        h.extra = positive(hltb.extra);
        h.completionist = positive(hltb.completionist);
        h.solo = positive(hltb.solo);
        h.combined = None;
        h.missed_at = None;
        m.hltb = Some(h);
    }
    if let Some(review) = edit.review_score.as_ref() {
        let before = m.review_score.take();
        let mut r = GameMetadataReviewScore::default();
        r.updated_at = before
            .as_ref()
            .and_then(|b| b.updated_at.clone())
            .filter(|at| !at.is_empty());
        // An edit without a source (the cloud carries a Game Mag Ratings score without one, the core's metadata-edits
        // schema forCloud) keeps the source of the score it replaces, never reads as Steam's.
        r.source = review.source.or(before.as_ref().and_then(|b| b.source));
        r.score = review.score;
        m.review_score = Some(r);
    }
    if let Some(difficulty) = edit.difficulty {
        // '' (Default) is no pick: the game is Medium, even over a cloud pick laid on before it.
        m.difficulty = difficulty.level();
    }
    m
}

/// The game as PlayOut shows it: the cloud entry, then the local edit, laid over the scraped metadata (see the top of
/// this file). Returns `game` itself (borrowed) when neither has anything for it; otherwise a copy (the stored game is
/// untouched). The local title stays `user.titleOverride` (displayTitle); a cloud title becomes `title` / `sortTitle`.
pub fn effective_game<'a>(game: &'a Game, cloud: Option<&MetadataEdit>) -> Cow<'a, Game> {
    let local = game.user.metadata_edits.as_ref().filter(|l| !l.is_empty());
    let cloud = cloud.filter(|c| !c.is_empty());
    if local.is_none() && cloud.is_none() {
        return Cow::Borrowed(game);
    }
    let mut out = game.clone();
    let mut metadata = Cow::Borrowed(&game.metadata);
    if let Some(cloud) = cloud {
        metadata = Cow::Owned(apply_edit_to_metadata(&metadata, cloud, Some(game.source)));
        if let Some(title) = cloud
            .title
            .as_deref()
            .map(js_trim)
            .filter(|t| !t.is_empty())
        {
            out.title = title.to_string();
            out.sort_title = sort_key(title);
        }
    }
    if let Some(local) = local {
        let mut rest = local.clone();
        rest.title = None;
        metadata = Cow::Owned(apply_edit_to_metadata(&metadata, &rest, Some(game.source)));
    }
    out.metadata = metadata.into_owned();
    Cow::Owned(out)
}

// ---------------------------------------------------------------------------
// Changing a local edit
// ---------------------------------------------------------------------------

/// The user data with `edit` merged into the game's local edit (fields of `edit` replace the same fields; the title
/// goes to `titleOverride`, an empty title removes it). Returns a new object.
pub fn with_metadata_edit(user: &GameUserData, edit: &MetadataEdit) -> GameUserData {
    let mut next = user.clone();
    let mut edits = user.metadata_edits.clone().unwrap_or_default();
    for field in METADATA_EDIT_FIELDS.iter().copied() {
        if !edit.has(field) {
            continue;
        }
        if field == MetadataEditField::Title {
            next.title_override = edit
                .title
                .as_deref()
                .map(js_trim)
                .filter(|t| !t.is_empty())
                .map(str::to_string);
            continue;
        }
        edits.copy_field_from(edit, field);
    }
    edits.title = None;
    next.metadata_edits = (!edits.is_empty()).then_some(edits);
    next
}

/// The user data without the local edit of `fields` (all of them when absent). Returns a new object.
pub fn without_metadata_edit(
    user: &GameUserData,
    fields: Option<&[MetadataEditField]>,
) -> GameUserData {
    let mut next = user.clone();
    let drop = fields.unwrap_or(METADATA_EDIT_FIELDS);
    let mut edits = user.metadata_edits.clone().unwrap_or_default();
    for field in drop.iter().copied() {
        if field == MetadataEditField::Title {
            next.title_override = None;
        }
        edits.clear(field);
    }
    next.metadata_edits = (!edits.is_empty()).then_some(edits);
    next
}

/// The game's layers for the Edit sheet.
pub fn metadata_layers(game: &Game, cloud: Option<&MetadataEdit>) -> MetadataLayers {
    MetadataLayers {
        key: game_metadata_key(game),
        scraped: editable_values(game),
        cloud: cloud.filter(|c| !c.is_empty()).cloned(),
        local: local_metadata_edit(game),
    }
}
