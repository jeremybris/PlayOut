use std::collections::HashMap;
use std::sync::LazyLock;

use chrono::{DateTime, Local, TimeZone, Timelike};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::difficulty::difficulty_label;
use crate::i18n::core::{js_trim, Translate, TranslateVar};
use crate::i18n::system_locale;
use crate::js_date::js_date_parse;
use crate::metadata_edit::{
    controls_picks, ControlsEdit, ControlsPick, MetadataEdit, MetadataEditField, VrSupport,
    METADATA_EDIT_FIELDS,
};
use crate::translate_vars;
use crate::types::string_enum;

/// The repository of the metadata cloud (`METADATA_REPO`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetadataRepo {
    pub owner: &'static str,
    pub repo: &'static str,
    pub branch: &'static str,
}

/// The PlayOut metadata cloud: the public GitHub repository jeremybris/PlayOut-metadata (one games/<key>.json per
/// corrected game, plus all.json, rebuilt by a GitHub Action on every push to main). Every PlayOut downloads all.json
/// without an account (the core's metadata cloud). The owner publishes with a fine-grained token; anyone else's edits
/// are suggested through the relay (metadata-relay/, a Cloudflare Worker that opens pull requests labelled
/// 'suggestion').
pub const METADATA_REPO: MetadataRepo = MetadataRepo {
    owner: "jeremybris",
    repo: "PlayOut-metadata",
    branch: "main",
};

pub const METADATA_REPO_URL: &str = "https://github.com/jeremybris/PlayOut-metadata";

/// The merged file every PlayOut reads.
pub const METADATA_ALL_JSON_URL: &str =
    "https://raw.githubusercontent.com/jeremybris/PlayOut-metadata/main/all.json";

/// Where the owner creates the fine-grained token (Settings › Metadata links here).
pub const GITHUB_TOKEN_URL: &str = "https://github.com/settings/personal-access-tokens/new";

string_enum! {
    /// The state of the owner token (Settings › Metadata › Cloud metadata).
    MetadataTokenState {
        /// No token saved: this PC suggests its edits.
        None => "none",
        /// Saved, not checked yet (or the check could not reach GitHub).
        Unchecked => "unchecked",
        /// GitHub accepted it and it may write to the metadata repository: this PC publishes.
        Ok => "ok",
        /// GitHub refused it (wrong, expired or revoked).
        Invalid => "invalid",
        /// Valid, but it cannot write to the metadata repository.
        NoAccess => "no-access",
    }
}

/// `MetadataCloudStatus.token`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MetadataCloudStatusToken {
    pub state: MetadataTokenState,
    /// The GitHub account the token belongs to (after a check).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MetadataCloudStatus {
    /// all.json is being downloaded now.
    pub syncing: bool,
    /// The last time all.json was checked successfully (downloaded or unchanged).
    #[serde(default)]
    pub last_sync_at: Option<String>,
    /// When the repository last rebuilt all.json (its generatedAt).
    #[serde(default)]
    pub generated_at: Option<String>,
    /// The last download error, until a download succeeds.
    #[serde(default)]
    pub last_error: Option<String>,
    /// Games in the cloud.
    pub cloud_games: i64,
    /// Games of this library the cloud corrects.
    pub library_games: i64,
    /// This PC's relay URL (Settings); '' = use the shared one.
    pub relay_url: String,
    /// The relay URL the repository announces (config.json -> all.json relayUrl); '' = none yet.
    pub shared_relay_url: String,
    /// Send this PC's edits as suggestions (anyone without the owner token).
    pub suggest_edits: bool,
    /// Suggestions saved here, waiting for the relay.
    pub queued: i64,
    /// Why the waiting edits wait, when the suggestion service limited them (it answered 429; see
    /// MetadataQueueLimit). null otherwise.
    #[serde(default)]
    pub queue_limit: Option<MetadataQueueLimit>,
    /// When PlayOut next sends the waiting edits (while it waits before sending again); null = no wait.
    #[serde(default)]
    pub queue_next_at: Option<String>,
    pub token: MetadataCloudStatusToken,
    /// A checked token that can write: edits are published, suggestions can be approved.
    pub owner: bool,
}

string_enum! {
    /// Why waiting suggestions wait (MetadataCloudStatus.queueLimit): 'client' = this PC's suggestions per hour,
    /// 'network' = the suggestions per hour from this PC's internet address (or its IPv6 /48), 'service' = everyone's
    /// per hour, 'backlog' = too many suggestions wait for the maintainer's review.
    MetadataQueueLimit {
        Client => "client",
        Network => "network",
        Service => "service",
        Backlog => "backlog",
    }
}

static LIMIT_BACKLOG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)wait for review").expect("static regex"));
static LIMIT_CLIENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\(client\)").expect("static regex"));
static LIMIT_NETWORK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\(ip(48)?\)").expect("static regex"));

/// The limit a relay 429 names in its error (metadata-relay index.ts): 'too many suggestions (client|ip|ip48|global);
/// try again later', or 'too many suggestions wait for review; try again later'. Anything else counts as 'service'.
pub fn relay_limit(error: &str) -> MetadataQueueLimit {
    if LIMIT_BACKLOG.is_match(error) {
        return MetadataQueueLimit::Backlog;
    }
    if LIMIT_CLIENT.is_match(error) {
        return MetadataQueueLimit::Client;
    }
    if LIMIT_NETWORK.is_match(error) {
        return MetadataQueueLimit::Network;
    }
    MetadataQueueLimit::Service
}

/// How many suggestions the relay accepts from one PC per clock hour. Not read from the relay: it has to equal
/// RATE_CLIENT_PER_HOUR in metadata-relay/wrangler.toml (what is deployed) and `DEFAULT_RATE_LIMITS.clientPerHour` in
/// metadata-relay/src/ratelimit.ts (the relay's default without it); the core's metadata cloud relay-limits test fails
/// when the three disagree.
pub const RELAY_SUGGESTIONS_PER_HOUR: i64 = 30;

/// How a language writes a clock time (an entry of assets/lib/clock-formats.json).
#[derive(Debug, Deserialize)]
struct ClockFormat {
    /// The digits 0-9, when they are others.
    #[serde(default)]
    digits: Option<String>,
    /// '{h}:{mm} {a}': {H} the hour 0-23, {h} 1-12, {K} 0-11 (doubled: two digits), {a} the part of the day.
    pattern: String,
    /// The word for the part of the day: morning and afternoon, or one for each hour.
    #[serde(default)]
    periods: Vec<String>,
}

/// The clock times of every language ICU knows, by lower case tag. tools/gen_clock_formats.mjs takes them from Node's
/// own Intl, so a time reads as `toLocaleTimeString` wrote it.
static CLOCK_FORMATS: LazyLock<HashMap<String, ClockFormat>> = LazyLock::new(|| {
    let formats: HashMap<String, ClockFormat> =
        serde_json::from_str(include_str!("../assets/lib/clock-formats.json"))
            .expect("the embedded clock-formats.json");
    formats
        .into_iter()
        .map(|(tag, format)| (tag.to_lowercase(), format))
        .collect()
});

/// The format of `locale`, else of its shorter tags ("es-CL" -> "es"), as Intl's lookup does; else English.
fn clock_format_of(locale: &str) -> &'static ClockFormat {
    let locale = locale.replace('_', "-").to_lowercase();
    // "de-DE-u-co-phonebk", "en-US.UTF-8": the language alone.
    let tag = locale.split("-u-").next().unwrap_or("");
    let mut tag = tag.split(['.', '@']).next().unwrap_or("");
    loop {
        if let Some(format) = CLOCK_FORMATS.get(tag) {
            return format;
        }
        match tag.rfind('-') {
            Some(cut) => tag = &tag[..cut],
            None => return &CLOCK_FORMATS["en"],
        }
    }
}

/// `date.toLocaleTimeString(locale, { hour: 'numeric', minute: '2-digit' })`: '1:12 AM', '13:12'. `locale` None: the
/// system's. Public because the core writes two more times this way.
pub fn locale_clock_time<Tz: TimeZone>(at: &DateTime<Tz>, locale: Option<&str>) -> String {
    let format = clock_format_of(locale.unwrap_or_else(|| system_locale()));
    let hour = at.hour();
    let number = |value: u32, width: usize| -> String {
        let text = format!("{value:0width$}");
        match format.digits.as_deref() {
            Some(digits) => text
                .chars()
                .map(|c| {
                    c.to_digit(10)
                        .and_then(|n| digits.chars().nth(n as usize))
                        .unwrap_or(c)
                })
                .collect(),
            None => text,
        }
    };
    let period = match format.periods.len() {
        24 => format.periods.get(hour as usize),
        _ => format.periods.get(usize::from(hour >= 12)),
    };
    let hour12 = if hour % 12 == 0 { 12 } else { hour % 12 };
    // The pattern has each field at most once.
    format
        .pattern
        .replace("{HH}", &number(hour, 2))
        .replace("{H}", &number(hour, 1))
        .replace("{hh}", &number(hour12, 2))
        .replace("{h}", &number(hour12, 1))
        .replace("{KK}", &number(hour % 12, 2))
        .replace("{K}", &number(hour % 12, 1))
        .replace("{mm}", &number(at.minute(), 2))
        .replace("{a}", period.map_or("", String::as_str))
}

/// A clock time as the user reads it ('1:12 AM'); '' when unreadable.
fn clock_time(iso: &str) -> String {
    match js_date_parse(iso) {
        Some(date) => locale_clock_time(&date.with_timezone(&Local), None),
        None => String::new(),
    }
}

/// What the waiting edits wait for while the suggestion service limits them, e.g. '19 edits waiting to be suggested.
/// The suggestion service accepts 30 per hour from one PC; PlayOut sends the rest automatically (next at 1:12 AM).'
/// Both the core and the UI show it, so the caller passes its translator.
pub fn queue_limit_text(
    queued: i64,
    limit: MetadataQueueLimit,
    next_at: Option<&str>,
    t: &Translate,
) -> String {
    let time = next_at
        .filter(|at| !at.is_empty())
        .map(clock_time)
        .unwrap_or_default();
    let timed = !time.is_empty();
    // Whole sentences per limit, with and without the time, so no language has to glue "(next at ...)" on.
    match limit {
        MetadataQueueLimit::Client => {
            if timed {
                t(
                    "metadataCloud.queueLimit.clientAt",
                    Some(&translate_vars! {
                        "count" => queued,
                        "perHour" => RELAY_SUGGESTIONS_PER_HOUR,
                        "time" => time,
                    }),
                )
            } else {
                t(
                    "metadataCloud.queueLimit.client",
                    Some(&translate_vars! {
                        "count" => queued,
                        "perHour" => RELAY_SUGGESTIONS_PER_HOUR,
                    }),
                )
            }
        }
        MetadataQueueLimit::Network => {
            if timed {
                t(
                    "metadataCloud.queueLimit.networkAt",
                    Some(&translate_vars! { "count" => queued, "time" => time }),
                )
            } else {
                t(
                    "metadataCloud.queueLimit.network",
                    Some(&translate_vars! { "count" => queued }),
                )
            }
        }
        MetadataQueueLimit::Backlog => {
            if timed {
                t(
                    "metadataCloud.queueLimit.backlogAt",
                    Some(&translate_vars! { "count" => queued, "time" => time }),
                )
            } else {
                t(
                    "metadataCloud.queueLimit.backlog",
                    Some(&translate_vars! { "count" => queued }),
                )
            }
        }
        MetadataQueueLimit::Service => {
            if timed {
                t(
                    "metadataCloud.queueLimit.serviceAt",
                    Some(&translate_vars! { "count" => queued, "time" => time }),
                )
            } else {
                t(
                    "metadataCloud.queueLimit.service",
                    Some(&translate_vars! { "count" => queued }),
                )
            }
        }
    }
}

/// Settings › Metadata › Cloud metadata: what the user can change (a field left out stays as it is).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MetadataCloudConfigPatch {
    /// '' clears it. Must be https (http only for localhost).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    /// The owner's fine-grained token; '' or null (`Some(None)`) removes it. Never sent back to the UI.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::types::deserialize_some"
    )]
    pub token: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggest_edits: Option<bool>,
}

/// One field of a suggestion: the cloud's value now and the suggested one, as text.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MetadataFieldChange {
    pub field: MetadataEditField,
    pub label: String,
    pub before: String,
    pub after: String,
}

/// An open suggestion (a pull request labelled 'suggestion'), for the owner's Approve / Reject list.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MetadataSuggestion {
    pub number: i64,
    pub url: String,
    /// The PR's title ('Suggestion: Portal 2').
    pub title: String,
    /// The game key of the file it changes; null when it changes something other than one games/<key>.json.
    #[serde(default)]
    pub key: Option<String>,
    /// The game's title (from the suggested file).
    pub game_title: String,
    pub created_at: String,
    /// The head commit shown here: Approve merges only this head (refused when the pull request moved on since).
    pub head_sha: String,
    /// The fields it changes, main's current value -> suggested value (only what approving would change).
    pub changes: Vec<MetadataFieldChange>,
    /// Why its changes could not be read (it can still be approved or rejected on GitHub).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

string_enum! {
    /// `MetadataCloudNotice.kind`.
    MetadataCloudNoticeKind {
        Published => "published",
        Suggested => "suggested",
        Queued => "queued",
        Unchanged => "unchanged",
        Error => "error",
    }
}

/// A publish or suggestion result, shown as a toast ('metadata-cloud:notice').
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MetadataCloudNotice {
    pub kind: MetadataCloudNoticeKind,
    /// The game's title.
    pub title: String,
    pub message: String,
}

/// A field's name as the Edit sheet and the suggestion list show it, in the caller's language: it goes into
/// translated sentences, so it must not stay English.
pub fn metadata_field_label(field: MetadataEditField, t: &Translate) -> String {
    match field {
        MetadataEditField::Title => t("metadataCloud.fields.title", None),
        MetadataEditField::Description => t("metadataCloud.fields.description", None),
        MetadataEditField::ShortDescription => t("metadataCloud.fields.shortDescription", None),
        MetadataEditField::ReleaseDate => t("metadataCloud.fields.releaseDate", None),
        MetadataEditField::Developers => t("metadataCloud.fields.developers", None),
        MetadataEditField::Publishers => t("metadataCloud.fields.publishers", None),
        MetadataEditField::Genres => t("metadataCloud.fields.genres", None),
        MetadataEditField::Tags => t("metadataCloud.fields.tags", None),
        MetadataEditField::LocalPlayers => t("metadataCloud.fields.localPlayers", None),
        MetadataEditField::Controls => t("metadataCloud.fields.controls", None),
        MetadataEditField::Hltb => t("metadataCloud.fields.hltb", None),
        MetadataEditField::ReviewScore => t("metadataCloud.fields.reviewScore", None),
        MetadataEditField::Difficulty => t("metadataCloud.fields.difficulty", None),
    }
}

/// One Controls pick's name (the Edit sheet's rows); VR reads "VR only" when a headset is needed and nothing else in
/// `picks` plays it (a hand-written `{ vr: 'only', keyboard: true }` reads "Mouse & Keyboard, VR", not "VR only").
fn controls_pick_text(
    pick: ControlsPick,
    c: &ControlsEdit,
    picks: &[ControlsPick],
    t: &Translate,
) -> String {
    match pick {
        ControlsPick::Full => t("metadataCloud.values.controlsFull", None),
        ControlsPick::Partial => t("metadataCloud.values.controlsPartial", None),
        ControlsPick::Keyboard => t("metadataCloud.values.controlsKeyboard", None),
        ControlsPick::Vr => {
            let alone = picks.iter().all(|p| {
                !matches!(
                    p,
                    ControlsPick::Full | ControlsPick::Partial | ControlsPick::Keyboard
                )
            });
            if c.vr == VrSupport::Only && alone {
                t("metadataCloud.values.vrOnly", None)
            } else {
                t("metadataCloud.values.controlsVr", None)
            }
        }
        ControlsPick::Touch => t("metadataCloud.values.controlsTouch", None),
        ControlsPick::Lightgun => t("metadataCloud.values.controlsLightgun", None),
    }
}

/// Controls as text: the names of what the Edit sheet's rows show for them (controls_picks), in the rows' order
/// ("Full Controller Support, Mouse & Keyboard, VR"). Any controls (scraped ones and older entries too) read as their
/// picks, and two controls with the same picks save the same, so a change always reads as one.
fn controls_text(c: &ControlsEdit, t: &Translate) -> String {
    let picks = controls_picks(c);
    picks
        .iter()
        .map(|pick| controls_pick_text(*pick, c, &picks, t))
        .collect::<Vec<_>>()
        .join(", ")
}

/// JS `String(number)`.
fn js_number(n: f64) -> String {
    TranslateVar::Number(n).to_string()
}

/// Hours with one decimal at most (`Math.round(h * 10) / 10`).
fn hours(h: f64) -> String {
    js_number((h * 10.0 + 0.5).floor() / 10.0)
}

/// A text of more than 160 UTF-16 units cut to its first 157 and '...'.
fn clipped(text: &str) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() > 160 {
        format!("{}...", String::from_utf16_lossy(&units[..157]))
    } else {
        text.to_string()
    }
}

/// A field's value as one line of text (the suggestion list); '(not set)' when absent, '(none)' when empty. The words
/// around the values are in the caller's language (`t`); the values themselves (names, genres) stay as written.
pub fn describe_metadata_value(
    edit: Option<&MetadataEdit>,
    field: MetadataEditField,
    t: &Translate,
) -> String {
    let Some(edit) = edit.filter(|e| e.has(field)) else {
        return t("metadataCloud.values.notSet", None);
    };
    let none = || t("metadataCloud.values.none", None);
    let list = |list: &Option<Vec<String>>| match list.as_deref() {
        Some(list) if !list.is_empty() => list.join(", "),
        _ => none(),
    };
    let text = |text: &Option<String>| match text.as_deref() {
        Some(text) if !text.is_empty() => clipped(text),
        _ => none(),
    };
    match field {
        MetadataEditField::Developers => list(&edit.developers),
        MetadataEditField::Publishers => list(&edit.publishers),
        MetadataEditField::Genres => list(&edit.genres),
        MetadataEditField::Tags => list(&edit.tags),
        MetadataEditField::LocalPlayers => match edit.local_players {
            Some(players) if players > 0 => players.to_string(),
            _ => none(),
        },
        MetadataEditField::Controls => match edit.controls.as_ref() {
            Some(controls) => controls_text(controls, t),
            None => none(),
        },
        MetadataEditField::Hltb => {
            let Some(h) = edit.hltb.as_ref() else {
                return none();
            };
            let mut parts: Vec<String> = Vec::new();
            let mut push = |key: &str, value: Option<f64>| {
                if let Some(value) = value {
                    parts.push(t(key, Some(&translate_vars! { "hours" => hours(value) })));
                }
            };
            push("metadataCloud.values.hltbMain", h.main);
            push("metadataCloud.values.hltbExtra", h.extra);
            push("metadataCloud.values.hltbCompletionist", h.completionist);
            push("metadataCloud.values.hltbSolo", h.solo);
            if parts.is_empty() {
                none()
            } else {
                parts.join(", ")
            }
        }
        MetadataEditField::ReviewScore => {
            let Some(score) = edit.review_score.as_ref().and_then(|r| r.score) else {
                return none();
            };
            let source = match edit
                .review_score
                .as_ref()
                .and_then(|r| r.source)
                .map(|s| s.as_str())
            {
                Some("steam") => "Steam".to_string(),
                Some("igdb") => "IGDB".to_string(),
                Some("gmr") => t("metadataCloud.values.reviewGmr", None),
                _ => String::new(),
            };
            if source.is_empty() {
                js_number(score)
            } else {
                format!("{} ({source})", js_number(score))
            }
        }
        MetadataEditField::Difficulty => match edit.difficulty.and_then(|d| d.level()) {
            Some(level) => difficulty_label(level.as_str()),
            None => t(
                "metadataCloud.values.defaultDifficulty",
                Some(&translate_vars! { "level" => difficulty_label("medium") }),
            ),
        },
        MetadataEditField::Title => text(&edit.title),
        MetadataEditField::Description => text(&edit.description),
        MetadataEditField::ShortDescription => text(&edit.short_description),
        MetadataEditField::ReleaseDate => text(&edit.release_date),
    }
}

/// `JSON.stringify` of a string.
fn json_string(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string())
}

/// Stable JSON for comparing two values (object keys sorted).
fn stable(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_string(),
        Some(Value::Array(items)) => {
            let parts: Vec<String> = items.iter().map(|item| stable(Some(item))).collect();
            format!("[{}]", parts.join(","))
        }
        Some(Value::Object(map)) => {
            let mut entries: Vec<(&String, &Value)> = map
                .iter()
                // A controls flag set to false (touch, keyboard) says the same as none.
                .filter(|(k, v)| {
                    !(**v == Value::Bool(false)
                        && (k.as_str() == "touch" || k.as_str() == "keyboard"))
                })
                .collect();
            // JS compares strings by UTF-16 unit.
            entries.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
            let parts: Vec<String> = entries
                .into_iter()
                .map(|(k, v)| format!("{}:{}", json_string(k), stable(Some(v))))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        // 8 and 8.0 are one number in JS.
        Some(Value::Number(n)) => match n.as_f64() {
            Some(f) if f.is_finite() => js_number(f),
            _ => n.to_string(),
        },
        Some(other) => other.to_string(),
    }
}

/// Whether two values of a field are the same (None: the field is absent, JS `undefined`).
pub fn same_metadata_value(a: Option<&Value>, b: Option<&Value>) -> bool {
    stable(a) == stable(b)
}

/// The fields whose value differs between two records, in the Edit sheet's order, as text in `t`'s language.
pub fn diff_metadata_fields(
    before: Option<&MetadataEdit>,
    after: Option<&MetadataEdit>,
    t: &Translate,
) -> Vec<MetadataFieldChange> {
    let mut out = Vec::new();
    for field in METADATA_EDIT_FIELDS.iter().copied() {
        let old = before.and_then(|e| e.value(field));
        let new = after.and_then(|e| e.value(field));
        if same_metadata_value(old.as_ref(), new.as_ref()) {
            continue;
        }
        out.push(MetadataFieldChange {
            field,
            label: metadata_field_label(field, t),
            before: describe_metadata_value(before, field, t),
            after: describe_metadata_value(after, field, t),
        });
    }
    out
}

/// `edit`'s fields laid over `base` (each field replaces the whole field, as in PlayOut).
pub fn merge_metadata_fields(base: Option<&MetadataEdit>, edit: &MetadataEdit) -> MetadataEdit {
    let mut out = base.cloned().unwrap_or_default();
    for field in METADATA_EDIT_FIELDS.iter().copied() {
        if edit.has(field) {
            out.copy_field_from(edit, field);
        }
    }
    out
}

/// Text the metadata repository refuses (metadata-repo/scripts/validate.mjs and the relay check the same): HTML tags,
/// script URLs and control characters other than tab / newline.
static UNSAFE_TEXT: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"<[a-zA-Z/!?]",
        // Only the ASCII letters ignore case and the white space is JS's (with U+FEFF, without U+0085), as in the JS
        // patterns the repository and the relay check with.
        r"(?i-u:javascript)[\s\x{feff}&&[^\x{85}]]*:",
        r"(?i-u:vbscript)[\s\x{feff}&&[^\x{85}]]*:",
        r"(?i-u:data)[\s\x{feff}&&[^\x{85}]]*:[\s\x{feff}&&[^\x{85}]]*(?i-u:text/html)",
        r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]",
    ]
    .iter()
    .map(|pattern| Regex::new(pattern).expect("static regex"))
    .collect()
});

/// The fields of `edit` whose text the metadata repository would refuse (empty when it can be shared).
pub fn unsafe_metadata_fields(edit: &MetadataEdit) -> Vec<MetadataEditField> {
    fn bad(value: &Value) -> bool {
        match value {
            Value::String(text) => UNSAFE_TEXT.iter().any(|re| re.is_match(text)),
            Value::Array(items) => items.iter().any(bad),
            _ => false,
        }
    }
    METADATA_EDIT_FIELDS
        .iter()
        .copied()
        .filter(|field| edit.value(*field).is_some_and(|value| bad(&value)))
        .collect()
}

static TRAILING_SLASHES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/+$").expect("static regex"));
static RELAY_ENDPOINT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i-u:/(suggest|health))$").expect("static regex"));

/// A relay URL as typed (with or without /suggest or /health, a trailing slash) reduced to its base; None when it is
/// not a usable URL (https only, http only for localhost; no credentials, query or fragment). '' stays ''.
pub fn normalize_relay_url(text: &str) -> Option<String> {
    let trimmed = js_trim(text);
    if trimmed.is_empty() {
        return Some(String::new());
    }
    let url = url::Url::parse(trimmed).ok()?;
    let host = url.host_str().unwrap_or("");
    let local = host == "localhost" || host == "127.0.0.1";
    if url.scheme() != "https" && !(url.scheme() == "http" && local) {
        return None;
    }
    let filled = |part: Option<&str>| part.is_some_and(|p| !p.is_empty());
    if !url.username().is_empty()
        || filled(url.password())
        || filled(url.query())
        || filled(url.fragment())
    {
        return None;
    }
    let path = TRAILING_SLASHES.replace(url.path(), "");
    let path = RELAY_ENDPOINT.replace(&path, "");
    Some(format!("{}{}", url.origin().ascii_serialization(), path))
}
