// Launch options: more than one way to start a game (Halo MCC with or without anti-cheat, Fallout: New Vegas's
// launcher or the game itself). The game's own `launch` stays the "default" entry; scans add store and folder entries
// (`Game.launchOptions`) and the user adds programs, renames, hides, orders and remembers a choice
// (`GameUserData.launch`). Pure functions shared by the core and the UI: no file system or process access here.
// See ARCHITECTURE.md §4.5 "Launch options".

use std::collections::{HashMap, HashSet};

use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::recomp_play::recomp_to_play;
use crate::types::{
    Game, GameLaunchUserData, LaunchOption, LaunchOptionSource, LaunchSpec, SourceId, TrackingSpec,
};

/// The id of the game's own `launch` entry.
pub const DEFAULT_OPTION_ID: &str = "default";

/// The id formats an option may have (IPC validation checks the same).
// JS `\w` is ASCII: [A-Za-z0-9_].
pub static OPTION_ID_PATTERN: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"^(default|gog:[0-9a-f]{10}|xbox:[A-Za-z0-9_.-]{1,64}|scan:[0-9a-f]{10}|user:[0-9a-f-]{8,40})$",
    )
    .expect("static regex")
});

/// One launch option as shown and started: the default entry, a scan's entry or a user's, with the user's edits laid
/// over.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedLaunchOption {
    pub id: String,
    /// The user's or store's name; null = an unnamed default entry (the screens label it).
    // Always written (`null` when unnamed), as in TS.
    #[serde(default)]
    pub name: Option<String>,
    pub spec: LaunchSpec,
    pub is_play: bool,
    pub source: LaunchOptionSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe_path: Option<String>,
    /// The user hid it (store/scan entries only).
    pub hidden: bool,
    /// It counts toward the chooser at Play (a play option, not hidden, and not a suggestion the user left off).
    pub offered: bool,
    /// A program found in the game folder, listed in the Play menu, offered at Play only once the user turns it on.
    pub suggested: bool,
}

/// Every option of the game in the user's order (the default entry, then the store's and folder's, then the user's).
pub fn resolve_launch_options(game: &Game) -> Vec<ResolvedLaunchOption> {
    let empty = GameLaunchUserData::default();
    let user = game.user.launch.as_ref().unwrap_or(&empty);
    let name_of = |id: &str| -> Option<String> {
        non_empty(
            user.names
                .as_ref()
                .and_then(|names| names.get(id))
                .map(String::as_str),
        )
    };
    let hidden: HashSet<&str> = user.hidden.iter().flatten().map(String::as_str).collect();
    let offered: HashSet<&str> = user.offered.iter().flatten().map(String::as_str).collect();
    let mut out: Vec<ResolvedLaunchOption> = vec![ResolvedLaunchOption {
        id: DEFAULT_OPTION_ID.to_string(),
        name: name_of(DEFAULT_OPTION_ID).or_else(|| non_empty(game.launch_name.as_deref())),
        spec: game.launch.clone(),
        is_play: true,
        source: LaunchOptionSource::Store,
        exe_path: None,
        hidden: false,
        offered: true,
        suggested: false,
    }];
    // Emulator games keep Play with <emulator>; their launch options would make no sense.
    if matches!(game.launch, LaunchSpec::Emulator { .. }) {
        return out;
    }
    let mut seen: HashSet<String> = HashSet::from([DEFAULT_OPTION_ID.to_string()]);
    let mut add = |option: &LaunchOption, can_hide: bool| {
        if seen.contains(&option.id) || option.id == DEFAULT_OPTION_ID {
            return;
        }
        seen.insert(option.id.clone());
        let is_hidden = can_hide && hidden.contains(option.id.as_str());
        let suggested = option.suggested == Some(true);
        out.push(ResolvedLaunchOption {
            id: option.id.clone(),
            name: Some(name_of(&option.id).unwrap_or_else(|| option.name.clone())),
            spec: option.spec.clone(),
            is_play: option.is_play,
            source: option.source,
            exe_path: option.exe_path.clone().filter(|exe| !exe.is_empty()),
            hidden: is_hidden,
            offered: option.is_play
                && !is_hidden
                && (!suggested || offered.contains(option.id.as_str())),
            suggested,
        });
    };
    for option in game.launch_options.iter().flatten() {
        if option.source != LaunchOptionSource::User {
            add(option, true);
        }
    }
    for option in user.added.iter().flatten() {
        if option.source == LaunchOptionSource::User {
            add(option, false);
        }
    }
    let order: &[String] = user.order.as_deref().unwrap_or(&[]);
    if order.is_empty() {
        return out;
    }
    let mut rank: HashMap<&str, usize> = HashMap::new();
    for (i, id) in order.iter().enumerate() {
        rank.entry(id.as_str()).or_insert(i);
    }
    // Ranked entries first, in the user's order; the rest keep their natural order (the sort is stable, as in JS).
    out.sort_by(
        |a, b| match (rank.get(a.id.as_str()), rank.get(b.id.as_str())) {
            (Some(ra), Some(rb)) => ra.cmp(rb),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        },
    );
    out
}

/// The options the chooser offers at Play.
pub fn play_choices(game: &Game) -> Vec<ResolvedLaunchOption> {
    resolve_launch_options(game)
        .into_iter()
        .filter(|o| o.offered)
        .collect()
}

/// The remembered choice, when it is still one of the play choices.
pub fn remembered_choice(game: &Game) -> Option<ResolvedLaunchOption> {
    let id = game
        .user
        .launch
        .as_ref()
        .and_then(|launch| launch.default_id.as_deref())
        .filter(|id| !id.is_empty())?;
    play_choices(game).into_iter().find(|o| o.id == id)
}

/// Play must ask which way to start the game (the launch chooser).
pub fn needs_chooser(game: &Game) -> bool {
    if game.remote.is_some() || !game.installed {
        return false;
    }
    if matches!(game.launch, LaunchSpec::Emulator { .. }) {
        return false;
    }
    if recomp_to_play(game).is_some_and(|id| !id.is_empty()) {
        return false;
    }
    if play_choices(game).len() < 2 {
        return false;
    }
    if game
        .user
        .launch
        .as_ref()
        .is_some_and(|launch| launch.always_ask == Some(true))
    {
        return true;
    }
    remembered_choice(game).is_none()
}

/// What a launch asks for (chosen_option's `ask`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ChosenOptionOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_option_id: Option<String>,
}

/// The name the TS parameter has.
pub type ChosenOptionAsk = ChosenOptionOptions;

/// Why chosen_option has no option to give (TS: `{ error: 'gone' }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ChosenOptionError {
    /// The option asked for is no longer one of the game's.
    #[error("gone")]
    Gone,
}

impl ChosenOptionError {
    /// The original `error` string.
    pub fn as_str(&self) -> &'static str {
        match self {
            ChosenOptionError::Gone => "gone",
        }
    }
}

/// The option a launch starts: the one asked for (it may be hidden or a tool; unknown = gone), else the remembered
/// choice, else the default entry. Launches with no id (a stream for a paired PC, a relaunch) never ask.
pub fn chosen_option(
    game: &Game,
    ask: &ChosenOptionOptions,
) -> Result<ResolvedLaunchOption, ChosenOptionError> {
    let all = resolve_launch_options(game);
    if let Some(id) = ask.launch_option_id.as_deref().filter(|id| !id.is_empty()) {
        return all
            .into_iter()
            .find(|o| o.id == id)
            .ok_or(ChosenOptionError::Gone);
    }
    // The default entry, never the first in the user's order (a tool, a hidden entry or a suggestion may be first).
    if let Some(remembered) = remembered_choice(game) {
        return Ok(remembered);
    }
    Ok(all
        .into_iter()
        .find(|o| o.id == DEFAULT_OPTION_ID)
        .expect("resolve_launch_options always lists the default entry"))
}

/// Where a launch runs: `streamed` for a stream to a paired PC (and the launches that cannot ask).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LaunchContext {
    pub streamed: bool,
}

/// game_with_option's `context`.
pub type GameWithOptionOptions = LaunchContext;
/// steam_dialog_uri's `context`.
pub type SteamDialogUriOptions = LaunchContext;

/// remembered_run's answer: the game to run and the id of the option it runs with.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RememberedRun {
    pub run: Game,
    pub option_id: String,
}

/// The game as a launch that cannot ask starts it outside the launcher (PeerParty): with the remembered choice
/// when there is one, else the game itself. Steam's launch menu never applies (these start the game's exe).
pub fn remembered_run(game: &Game) -> RememberedRun {
    let as_it_is = || RememberedRun {
        run: game.clone(),
        option_id: DEFAULT_OPTION_ID.to_string(),
    };
    if matches!(game.launch, LaunchSpec::Emulator { .. }) {
        return as_it_is();
    }
    match remembered_choice(game) {
        Some(remembered) if remembered.id != DEFAULT_OPTION_ID => RememberedRun {
            run: game_with_option(game, &remembered, LaunchContext { streamed: true }),
            option_id: remembered.id,
        },
        _ => as_it_is(),
    }
}

/// The game as the launcher starts it with this option: its `launch`, arguments, exe and tracking. The default entry
/// keeps the game's own; the Steam launch menu (user.launch.steamDialog) applies to it outside streams only.
pub fn game_with_option(
    game: &Game,
    option: &ResolvedLaunchOption,
    context: LaunchContext,
) -> Game {
    if option.id == DEFAULT_OPTION_ID {
        let mut run = game.clone();
        if let Some(dialog) = steam_dialog_uri(game, context) {
            run.launch = LaunchSpec::Uri { uri: dialog };
        }
        return run;
    }
    let spec = &option.spec;
    let mut run = game.clone();
    let args: Option<&String> = if option.source == LaunchOptionSource::User {
        None
    } else {
        game.user
            .launch
            .as_ref()
            .and_then(|launch| launch.args.as_ref())
            .and_then(|args| args.get(&option.id))
    };
    run.user.extra_args = args.filter(|args| !js_trim(args).is_empty()).cloned();
    let exe_path: Option<String> = match spec {
        LaunchSpec::Exec { file, .. } => Some(file.clone()),
        _ => option.exe_path.clone(),
    };
    run.tracking = option_tracking(game, spec);
    run.launch = spec.clone();
    run.exe_path = exe_path.filter(|exe| !exe.is_empty());
    run
}

/// The tracking of an option: the game's own when it starts in the same place, else the started program itself.
fn option_tracking(game: &Game, spec: &LaunchSpec) -> TrackingSpec {
    match spec {
        LaunchSpec::Uri { .. } => game.tracking.clone(),
        LaunchSpec::Uwp { aumid } => {
            let family = aumid.split('!').next().unwrap_or("");
            if let TrackingSpec::Uwp {
                package_family_name,
            } = &game.tracking
            {
                if package_family_name.to_lowercase() == family.to_lowercase() {
                    return game.tracking.clone();
                }
            }
            if family.is_empty() {
                TrackingSpec::None
            } else {
                TrackingSpec::Uwp {
                    package_family_name: family.to_string(),
                }
            }
        }
        LaunchSpec::Exec { file, .. } => {
            let inside = game
                .install_dir
                .as_deref()
                .is_some_and(|dir| !dir.is_empty() && is_inside_dir(dir, file));
            if inside {
                game.tracking.clone()
            } else {
                TrackingSpec::Spawned
            }
        }
        LaunchSpec::Emulator { .. } => TrackingSpec::Spawned,
    }
}

static STEAM_RUN_URI: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i-u)^steam://rungameid/([0-9]+)$").expect("static regex"));

/// Steam's own launch-option menu: steam://launch/<appid>/Dialog in place of rungameid, when the user turned it on.
pub fn steam_dialog_uri(game: &Game, context: LaunchContext) -> Option<String> {
    let steam_dialog = game
        .user
        .launch
        .as_ref()
        .is_some_and(|launch| launch.steam_dialog == Some(true));
    if game.source != SourceId::Steam || context.streamed || !steam_dialog {
        return None;
    }
    let LaunchSpec::Uri { uri } = &game.launch else {
        return None;
    };
    let m = STEAM_RUN_URI.captures(uri)?;
    Some(format!("steam://launch/{}/Dialog", &m[1]))
}

/// The program a resolved option runs, when known (the gate and the chooser's description read it).
pub fn option_exe(option: &ResolvedLaunchOption) -> Option<String> {
    match &option.spec {
        LaunchSpec::Exec { file, .. } => Some(file.clone()),
        _ => option.exe_path.clone(),
    }
}

/// The user's launch state with nothing left in it is no state: null clears it.
pub fn is_empty_launch_state(state: &GameLaunchUserData) -> bool {
    // Every value is absent, an empty list or an empty record. Whatever else GameLaunchUserData holds (a remembered
    // id, a flag) makes it a state, so the check goes over the state as the JSON it is stored as.
    match serde_json::to_value(state) {
        Ok(serde_json::Value::Object(fields)) => fields.values().all(|v| match v {
            serde_json::Value::Array(list) => list.is_empty(),
            serde_json::Value::Object(record) => record.is_empty(),
            _ => false,
        }),
        _ => false,
    }
}

/// What JavaScript's `\s` and `String.prototype.trim` count as white space (not Rust's: U+FEFF is, U+0085 is not).
fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'..='\u{000d}'
            | ' '
            | '\u{00a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

/// JavaScript's `text.trim()`.
fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_whitespace)
}

/// Split user-typed arguments like a Windows command line: whitespace separates arguments, double quotes group them
/// (quotes removed), `\"` is a literal quote. Other backslashes are kept as they are (paths).
pub fn tokenize_args(input: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quoted = false;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek() == Some(&'"') {
            current.push('"');
            in_token = true;
            chars.next();
        } else if ch == '"' {
            quoted = !quoted;
            in_token = true;
        } else if !quoted && is_js_whitespace(ch) {
            if in_token {
                out.push(std::mem::take(&mut current));
            }
            current.clear();
            in_token = false;
        } else {
            current.push(ch);
            in_token = true;
        }
    }
    if in_token {
        out.push(current);
    }
    out
}

/// The arguments back as one editable line (the inverse of tokenize_args for ordinary arguments).
pub fn join_args(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if a.is_empty() || a.chars().any(|c| is_js_whitespace(c) || c == '"') {
                format!("\"{}\"", a.replace('"', "\\\""))
            } else {
                a.clone()
            }
        })
        .collect::<Vec<String>>()
        .join(" ")
}

/// `p` starts with a drive: "c:\" or "c:/" (any case).
fn starts_with_drive(p: &str) -> bool {
    let b = p.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

/// `p` is a drive's root and nothing else: "c:\" (any case).
fn is_drive_root(p: &str) -> bool {
    let b = p.as_bytes();
    b.len() == 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\'
}

/// A path for comparing: Windows paths case-insensitive with backslashes, no trailing separator.
pub fn normalize_option_path(p: &str) -> String {
    let windows = starts_with_drive(p) || p.starts_with("\\\\") || p.contains('\\');
    let mut out = if windows {
        p.replace('/', "\\").to_lowercase()
    } else {
        p.to_string()
    };
    while out.len() > 1 && out.ends_with(['\\', '/']) && !is_drive_root(&out) {
        out.pop();
    }
    out
}

/// `file` lies inside `dir` (or is it).
pub fn is_inside_dir(dir: &str, file: &str) -> bool {
    let d = normalize_option_path(dir);
    let f = normalize_option_path(file);
    if f == d {
        return true;
    }
    // JS: /^[a-z]:/ without the i flag (a Windows path is lower case by now).
    let drive = {
        let b = d.as_bytes();
        b.len() >= 2 && b[0].is_ascii_lowercase() && b[1] == b':'
    };
    let sep = if d.contains('\\') || drive { '\\' } else { '/' };
    if d.ends_with(sep) {
        f.starts_with(&d)
    } else {
        f.starts_with(&format!("{d}{sep}"))
    }
}

/// The byte index of the last separator (either one) of a path.
fn last_separator(p: &str) -> Option<usize> {
    p.rfind(['\\', '/'])
}

/// The folder of a path (both separators).
pub fn dir_of(p: &str) -> String {
    let i = match last_separator(p) {
        Some(i) if i > 0 => i,
        _ => return p.to_string(),
    };
    let dir = &p[..i];
    let drive = {
        let b = dir.as_bytes();
        b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
    };
    if drive {
        // "C:" alone is not a folder: keep its separator ("C:\").
        p[..=i].to_string()
    } else {
        dir.to_string()
    }
}

/// The file name of a path without its extension ("FalloutNV" for ...\FalloutNV.exe).
pub fn file_stem(p: &str) -> String {
    let base = file_name(p);
    match base.rfind('.') {
        Some(dot) if dot > 0 => base[..dot].to_string(),
        _ => base,
    }
}

/// The file name of a path.
pub fn file_name(p: &str) -> String {
    match last_separator(p) {
        Some(i) => p[i + 1..].to_string(),
        None => p.to_string(),
    }
}

fn non_empty(s: Option<&str>) -> Option<String> {
    let t = js_trim(s?);
    (!t.is_empty()).then(|| t.to_string())
}
