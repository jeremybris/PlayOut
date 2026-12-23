//! What the Recompilation page and the game page's UP button show, worked out from the shared recomp types
//! (playout_shared::recomp): the button's state, the actions of a version, progress text, the facts rail, the
//! game-file and save lines. Pure (no components, no api calls) so the wording and the choices are unit tested.
//!
//! PORT-NOTE: the original's parameters were `Pick<..>`s of the shared types; here they are the types themselves.

use std::collections::HashMap;

use dioxus::prelude::EventHandler;
use icu_decimal::input::Decimal;
use icu_decimal::DecimalFormatter;
use icu_locale_core::Locale;
use indexmap::IndexMap;
use playout_shared::recomp::{
    GameFileAccepts, GameFileHow, GameFileNeed, GameFileSource, GameFileState, GameFileVerified,
    GameRecomps, InstalledRecomp, InstalledRecompVerified, RecompCloudConflict, RecompCloudState,
    RecompCompleteness, RecompEntry, RecompExecutable, RecompExecutableSource, RecompExecutables,
    RecompHost, RecompProgress, RecompProgressPhase, RecompRelease, RecompSaveSource, RecompTag,
    RecompTagKind,
};
use playout_shared::translate_vars;
use playout_shared::types::GameRecompInfo;

use super::version_view::installed_tag_text;
use crate::i18n::{t, tv};
use crate::lib::format::intl::{date_parse, js_round, system_locale};
use crate::lib::format::{format_bytes, format_date, DateStyle};
use crate::screens::game_detail::features::RecompFeatureState;
use crate::state::recomp::recomp_busy;

/// The text when there is some: an empty one counts as missing, as it was falsy in the original.
fn given(text: Option<&str>) -> Option<&str> {
    text.filter(|text| !text.is_empty())
}

/// `formatBytes(bytes)` of a size the shared types hold.
fn size_text(bytes: u64) -> String {
    format_bytes(i64::try_from(bytes).unwrap_or(i64::MAX))
}

/// `formatDate(value, 'medium')`: '' for no date.
fn medium_date(value: Option<&str>) -> String {
    format_date(value, Some(DateStyle::Medium), None)
}

/// `value.toLocaleString()`: a whole number grouped as the system's language writes it.
fn to_locale_string(value: u64) -> String {
    let locale = Locale::try_from_str(system_locale()).unwrap_or(icu_locale_core::locale!("en-US"));
    match DecimalFormatter::try_new((&locale).into(), Default::default()) {
        Ok(formatter) => formatter.format(&Decimal::from(value)).to_string(),
        Err(_) => value.to_string(),
    }
}

/// The UP button left of Play (ActionBar `recomp`).
///
/// `state` is the game page's own [`RecompFeatureState`] (the same three words), so the button takes it as it is.
#[derive(Clone, PartialEq)]
pub struct RecompButtonState {
    pub state: RecompFeatureState,
    pub on_press: EventHandler<()>,
    pub label: String,
}

/// The installed recompilation the UP button starts (and the play menu's "Delete recompilation" removes): the chosen
/// one when it is installed, else the first installed one. None = none is installed.
pub fn recomp_to_launch(info: Option<&GameRecompInfo>) -> Option<String> {
    let info = info?;
    if info.installed.contains(&info.preferred) {
        Some(info.preferred.clone())
    } else {
        info.installed.first().cloned()
    }
}

/// Whose progress the UP button shows: the installed one it would start (an update of it makes UP busy), else the
/// chosen one (its install). None = the game has no recompilation info.
pub fn recomp_progress_id(info: Option<&GameRecompInfo>) -> Option<String> {
    recomp_to_launch(info).or_else(|| info.map(|info| info.preferred.clone()))
}

/// The UP button's state (`progress` = [`recomp_progress_id`]'s): busy while that recompilation installs or updates
/// (it opens the page, which shows the progress), installed when any recompilation of the game is installed (UP starts
/// [`recomp_to_launch`]'s, by id), else available (UP opens the page). `names` (entry id -> name), when known, names
/// the one it starts. None = the game has no recompilation.
pub fn recomp_button(
    title: &str,
    info: Option<&GameRecompInfo>,
    progress: Option<&RecompProgress>,
    launch: EventHandler<String>,
    open: EventHandler<()>,
    names: Option<&IndexMap<String, String>>,
) -> Option<RecompButtonState> {
    let info = info.filter(|info| info.count >= 1)?;
    if let Some(progress) = progress.filter(|progress| recomp_busy(Some(*progress))) {
        return Some(RecompButtonState {
            state: RecompFeatureState::Busy,
            on_press: open,
            // Unpacking (an install's archive, or a setup's game disc before it runs) shows its percent, not
            // "Installing".
            label: if progress.phase == RecompProgressPhase::Extracting {
                progress_text(progress).title
            } else {
                t("recomp.button.installing")
            },
        });
    }
    if let Some(id) = recomp_to_launch(Some(info)).filter(|id| !id.is_empty()) {
        let name = given(names.and_then(|names| names.get(&id)).map(String::as_str));
        let label = match name {
            Some(name) => tv(
                "recomp.button.playWith",
                translate_vars! { "title" => title, "name" => name },
            ),
            None => tv("recomp.button.play", translate_vars! { "title" => title }),
        };
        return Some(RecompButtonState {
            state: RecompFeatureState::Installed,
            on_press: EventHandler::new(move |()| launch.call(id.clone())),
            label,
        });
    }
    Some(RecompButtonState {
        state: RecompFeatureState::Available,
        on_press: open,
        label: t("recomp.recompilations"),
    })
}

// ---- the program it starts ------------------------------------------------------------------------------------

/// Who chose the program, in words.
pub fn exe_source_text(source: RecompExecutableSource) -> String {
    match source {
        RecompExecutableSource::User => t("recomp.exe.chosenByYou"),
        RecompExecutableSource::Developer => t("recomp.exe.namedByDeveloper"),
        RecompExecutableSource::Auto => t("recomp.exe.playOutPick"),
    }
}

/// The program as shown: relative to the install folder, or the full path for one outside it.
pub fn exe_shown_path(view: &RecompExecutables) -> String {
    let Some(current) = given(view.current.as_deref()) else {
        return t("recomp.exe.noneFound");
    };
    if view.outside {
        view.current_full.as_deref().unwrap_or(current).to_string()
    } else {
        current.to_string()
    }
}

/// The file name of a program path.
pub fn exe_file_name(path: &str) -> String {
    given(path.rsplit(['\\', '/']).next())
        .unwrap_or(path)
        .to_string()
}

/// `ExeBadge.kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExeBadgeKind {
    Accent,
    Plain,
    Warn,
}

impl ExeBadgeKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            ExeBadgeKind::Accent => "accent",
            ExeBadgeKind::Plain => "plain",
            ExeBadgeKind::Warn => "warn",
        }
    }
}

/// A label on a program row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExeBadge {
    pub label: String,
    pub kind: ExeBadgeKind,
}

/// Why a program is probably not the game, as its badge.
fn note_badge(exe: &RecompExecutable) -> Option<ExeBadge> {
    given(exe.note.as_deref()).map(|note| ExeBadge {
        label: note.to_string(),
        kind: ExeBadgeKind::Warn,
    })
}

/// The labels of one program in the list: Current / PlayOut's pick / why it is probably not the game.
pub fn exe_badges(exe: &RecompExecutable) -> Vec<ExeBadge> {
    let mut out = Vec::new();
    if exe.current {
        out.push(ExeBadge {
            label: t("recomp.exe.inUse"),
            kind: ExeBadgeKind::Accent,
        });
    }
    if exe.auto {
        out.push(ExeBadge {
            label: t("recomp.exe.playOutPick"),
            kind: ExeBadgeKind::Plain,
        });
    }
    out.extend(note_badge(exe));
    out
}

/// What [`exe_choice_list`] lists.
#[derive(Debug, Clone, PartialEq)]
pub struct ExeChoiceList {
    /// Focused first; None when no program could be the game.
    pub best: Option<RecompExecutable>,
    pub list: Vec<RecompExecutable>,
}

/// The UP button's "Which program starts …?" chooser: the programs that could be the game first, PlayOut's best guess
/// (its pick, else the one in use, else the first that could be the game) first; then the ones that are probably not
/// the game (still pickable). `best` is focused first; None when no program could be the game.
pub fn exe_choice_list(view: &RecompExecutables) -> ExeChoiceList {
    let (mut games, others): (Vec<RecompExecutable>, Vec<RecompExecutable>) = view
        .candidates
        .iter()
        .cloned()
        .partition(|candidate| candidate.note.is_none());
    let best = games
        .iter()
        .position(|candidate| candidate.auto)
        .or_else(|| games.iter().position(|candidate| candidate.current))
        .or((!games.is_empty()).then_some(0))
        .map(|at| games.remove(at));
    ExeChoiceList {
        list: best.iter().cloned().chain(games).chain(others).collect(),
        best,
    }
}

/// A row's labels in the chooser: "Best guess" on PlayOut's guess, why a program is probably not the game.
pub fn exe_choice_badges(exe: &RecompExecutable, best: bool) -> Vec<ExeBadge> {
    let mut out = Vec::new();
    if best {
        out.push(ExeBadge {
            label: t("recomp.exe.bestGuess"),
            kind: ExeBadgeKind::Accent,
        });
    }
    out.extend(note_badge(exe));
    out
}

/// The versions in the title's order (recommended first), whatever order `entries` came in.
pub fn ordered_entries(data: &GameRecomps) -> Vec<RecompEntry> {
    let rank: HashMap<&str, usize> = data
        .title
        .entries
        .iter()
        .enumerate()
        .map(|(i, id)| (id.as_str(), i))
        .collect();
    let mut entries = data.entries.clone();
    entries.sort_by_key(|entry| rank.get(entry.id.as_str()).copied().unwrap_or(usize::MAX));
    entries
}

/// `VersionBadge.kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VersionBadgeKind {
    Accent,
    Plain,
    Update,
}

impl VersionBadgeKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            VersionBadgeKind::Accent => "accent",
            VersionBadgeKind::Plain => "plain",
            VersionBadgeKind::Update => "update",
        }
    }
}

/// A label on a version row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionBadge {
    pub label: String,
    pub kind: VersionBadgeKind,
}

/// The labels of a version row: Recommended / Installed / Your choice.
pub fn version_badges(entry: &RecompEntry, data: &GameRecomps) -> Vec<VersionBadge> {
    let mut out = Vec::new();
    let mut push = |key: &str, kind| {
        out.push(VersionBadge {
            label: t(key),
            kind,
        })
    };
    if entry.id == data.preferred {
        push("recomp.badge.yourChoice", VersionBadgeKind::Accent);
    }
    if entry.recommended {
        push("recomp.badge.recommended", VersionBadgeKind::Plain);
    }
    if data.installed.contains_key(&entry.id) {
        push("recomp.badge.installed", VersionBadgeKind::Plain);
    }
    if given(data.updates.get(&entry.id).map(String::as_str)).is_some() {
        push("recomp.badge.update", VersionBadgeKind::Update);
    }
    out
}

/// What the version's action row offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryActions {
    /// Install / update in progress (the progress block takes the primary slot).
    pub busy: bool,
    /// Not installed: the Install button's label ("Install · 120 MB").
    pub install: Option<String>,
    /// Installed: Play.
    pub play: bool,
    /// Installed with a newer release: its tag.
    pub update: Option<String>,
    /// Installed and kept on an older release (Change version): its tag. The update slot shows "Pinned to <tag>" and
    /// Back to latest instead of an update.
    pub pinned: Option<String>,
    /// The last install / update failed: why.
    pub failed: Option<String>,
    /// The last install / update finished with a warning (no checksum to verify against).
    pub warning: Option<String>,
}

pub fn entry_actions(
    entry: &RecompEntry,
    installed: Option<&InstalledRecomp>,
    update: Option<&str>,
    progress: Option<&RecompProgress>,
) -> EntryActions {
    let busy = recomp_busy(progress);
    let failed = progress
        .filter(|progress| !busy && progress.phase == RecompProgressPhase::Failed)
        .map(|progress| {
            given(progress.message.as_deref())
                .map_or_else(|| t("recomp.actions.notFinished"), str::to_string)
        });
    if let Some(installed) = installed {
        let pinned = installed.pinned_tag.clone().filter(|_| !busy);
        let held = given(pinned.as_deref()).is_some();
        return EntryActions {
            busy,
            install: None,
            play: !busy,
            update: update.filter(|_| !busy && !held).map(str::to_string),
            pinned,
            failed,
            warning: progress.and_then(|progress| progress.warning.clone()),
        };
    }
    let size = entry
        .download_bytes
        .filter(|bytes| *bytes != 0)
        .map(size_text);
    let install = match (failed.is_some(), size) {
        (true, Some(size)) => tv(
            "recomp.actions.retrySize",
            translate_vars! { "size" => size },
        ),
        (true, None) => t("recomp.actions.retry"),
        (false, Some(size)) => tv(
            "recomp.actions.installSize",
            translate_vars! { "size" => size },
        ),
        (false, None) => t("recomp.actions.install"),
    };
    EntryActions {
        busy,
        install: (!busy).then_some(install),
        play: false,
        update: None,
        pinned: None,
        failed,
        // The unverified-download warning is about the files on disk: none once the version is uninstalled.
        warning: None,
    }
}

/// A phase in words, in the current language.
fn phase_text(phase: RecompProgressPhase) -> String {
    match phase {
        RecompProgressPhase::Queued => t("recomp.phase.queued"),
        RecompProgressPhase::Checking => t("recomp.phase.checking"),
        RecompProgressPhase::Downloading => t("recomp.phase.downloading"),
        RecompProgressPhase::Verifying => t("recomp.phase.verifying"),
        RecompProgressPhase::Extracting => t("recomp.phase.extracting"),
        RecompProgressPhase::Installing => t("recomp.phase.installing"),
        RecompProgressPhase::Done => t("recomp.phase.done"),
        RecompProgressPhase::Failed => t("recomp.phase.failed"),
    }
}

/// The progress block's lines ([`progress_text`]).
#[derive(Debug, Clone, PartialEq)]
pub struct ProgressText {
    pub title: String,
    pub detail: String,
    /// 0..100; None when there is nothing to measure.
    pub percent: Option<f64>,
}

/// The progress block's lines: the phase (with the percent while downloading, or unpacking when the core tells one: a
/// setup program's game being unpacked before it runs) and the bytes or the core's message.
pub fn progress_text(p: &RecompProgress) -> ProgressText {
    let measured = matches!(
        p.phase,
        RecompProgressPhase::Downloading | RecompProgressPhase::Extracting
    );
    let percent = p
        .progress
        .filter(|progress| measured && progress.is_finite())
        .map(|progress| (progress * 100.0).min(100.0).max(0.0));
    let title = match percent {
        None => phase_text(p.phase),
        Some(percent) => tv(
            if p.phase == RecompProgressPhase::Downloading {
                "recomp.phase.downloadingPercent"
            } else {
                "recomp.phase.extractingPercent"
            },
            translate_vars! { "percent" => js_round(percent) },
        ),
    };
    let detail = p.message.clone().unwrap_or_else(|| {
        p.bytes
            .zip(p.total)
            .filter(|(_, total)| *total > 0)
            .map(|(done, total)| {
                tv(
                    "recomp.phase.bytes",
                    translate_vars! { "done" => size_text(done), "total" => size_text(total) },
                )
            })
            .unwrap_or_default()
    });
    ProgressText {
        title,
        detail,
        percent,
    }
}

/// How complete a recompilation is, in words.
pub fn completeness_text(completeness: RecompCompleteness) -> String {
    match completeness {
        RecompCompleteness::Playable => t("recomp.completeness.playable"),
        RecompCompleteness::Mostly => t("recomp.completeness.mostly"),
        RecompCompleteness::Partial => t("recomp.completeness.partial"),
        RecompCompleteness::Wip => t("recomp.completeness.wip"),
    }
}

/// "GitHub" / "GitLab" / "Codeberg", for "View on …".
///
/// PORT-NOTE: the original answered `recomp.theWeb` for a host its table did not have; [`RecompHost`] has no others.
pub fn host_name(host: RecompHost) -> String {
    match host {
        RecompHost::Github => "GitHub",
        RecompHost::Gitlab => "GitLab",
        RecompHost::Codeberg => "Codeberg",
    }
    .to_string()
}

/// How a tag, a badge or a line is coloured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tone {
    Accent,
    Plain,
    Warn,
}

impl Tone {
    pub const fn as_str(self) -> &'static str {
        match self {
            Tone::Accent => "accent",
            Tone::Plain => "plain",
            Tone::Warn => "warn",
        }
    }
}

/// One line of the facts rail. `tone` [`Tone::Warn`] for an unverified download, else None.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fact {
    pub label: String,
    pub value: String,
    pub tone: Option<Tone>,
}

/// The dates that can be read, with their time.
fn read_dates<'a>(
    dates: impl IntoIterator<Item = Option<&'a str>>,
) -> impl Iterator<Item = (&'a str, i64)> {
    dates
        .into_iter()
        .filter_map(|date| {
            let date = given(date)?;
            Some((date, date_parse(date)?.timestamp_millis()))
        })
        .collect::<Vec<_>>()
        .into_iter()
}

/// The release dates of a project, its test builds left out.
fn release_dates(releases: &[RecompRelease]) -> impl Iterator<Item = Option<&str>> {
    releases
        .iter()
        .filter(|r| !r.prerelease)
        .map(|r| r.published_at.as_deref())
}

/// When the project last put out a release (ISO): the newest release date of its release list when it is at hand
/// (test builds left out, as the update check does), else what the catalogs know (the project's last release, the
/// catalog version's date). None when nothing tells.
pub fn last_updated(entry: &RecompEntry, releases: Option<&[RecompRelease]>) -> Option<String> {
    let dates: Vec<Option<&str>> = match releases.filter(|releases| !releases.is_empty()) {
        Some(releases) => release_dates(releases).collect(),
        None => vec![entry.updated_at.as_deref(), entry.released.as_deref()],
    };
    // The first of equal ones.
    read_dates(dates)
        .reduce(|a, b| if b.1 > a.1 { b } else { a })
        .map(|(date, _)| date.to_string())
}

/// The date of a project's first release (test builds left out), from its release list; None without one.
pub fn first_released(releases: Option<&[RecompRelease]>) -> Option<String> {
    read_dates(release_dates(releases.unwrap_or_default()))
        .reduce(|a, b| if b.1 < a.1 { b } else { a })
        .map(|(date, _)| date.to_string())
}

/// The facts rail: only what is known.
///
/// `releases`: the project's releases, when loaded: Last updated goes by them (newer than the catalogs may know).
pub fn entry_facts(
    entry: &RecompEntry,
    installed: Option<&InstalledRecomp>,
    update: Option<&str>,
    releases: Option<&[RecompRelease]>,
) -> Vec<Fact> {
    let mut facts = Vec::new();
    let mut push = |key: &str, value: String| {
        facts.push(Fact {
            label: t(key),
            value,
            tone: None,
        });
    };
    let latest = given(update.or(entry.latest_tag.as_deref()));
    if let Some(installed) = installed {
        push(
            "recomp.facts.installedVersion",
            installed_tag_text(installed),
        );
    }
    if let Some(latest) =
        latest.filter(|latest| Some(*latest) != installed.map(|installed| installed.tag.as_str()))
    {
        push("recomp.facts.latestVersion", latest.to_string());
    }
    // Released: the project's first release when its releases are at hand (Last updated is its newest), else the
    // catalog version's date, as before.
    let released = medium_date(
        first_released(releases)
            .as_deref()
            .or(entry.released.as_deref()),
    );
    if !released.is_empty() {
        push("recomp.facts.released", released);
    }
    let updated = medium_date(last_updated(entry, releases).as_deref());
    if !updated.is_empty() {
        push("recomp.facts.lastUpdated", updated);
    }
    if let Some(bytes) = entry.download_bytes.filter(|bytes| *bytes != 0) {
        push("recomp.facts.downloadSize", size_text(bytes));
    }
    if let Some(bytes) = installed
        .and_then(|installed| installed.disk_bytes)
        .filter(|bytes| *bytes != 0)
    {
        push("recomp.facts.sizeOnDisk", size_text(bytes));
    }
    if let Some(completeness) = entry.completeness {
        push("recomp.facts.completeness", completeness_text(completeness));
    }
    push("recomp.facts.original", entry.console.clone());
    if let Some(stars) = entry.stars {
        push("recomp.facts.stars", to_locale_string(stars));
    }
    if let Some(downloads) = entry.downloads {
        push("recomp.facts.downloads", to_locale_string(downloads));
    }
    if let Some(license) = given(entry.license.as_deref()) {
        push("recomp.facts.license", license.to_string());
    }
    if !entry.author.is_empty() {
        push("recomp.facts.by", entry.author.clone());
    }
    if let Some(installed) = installed {
        let (value, tone) = match installed.verified {
            InstalledRecompVerified::Unverified => ("recomp.facts.noChecksum", Some(Tone::Warn)),
            InstalledRecompVerified::Scanned => ("recomp.facts.scannedMatch", None),
            InstalledRecompVerified::Github => ("recomp.facts.checksumMatched", None),
        };
        facts.push(Fact {
            label: t("recomp.facts.downloadCheck"),
            value: t(value),
            tone,
        });
    }
    facts
}

/// Tag chip tone: catalog features plain, status accent, setup plain, warnings red.
pub fn tag_tone(tag: &RecompTag) -> Tone {
    match tag.kind {
        RecompTagKind::Status => Tone::Accent,
        RecompTagKind::Warning => Tone::Warn,
        RecompTagKind::Feature | RecompTagKind::Setup => Tone::Plain,
    }
}

/// The game-file lines when the core sent none for this version (it sends them for the chosen one): the version's
/// needs, nothing picked yet. 'self' / 'none' and optional needs never hold a start back.
pub fn needs_as_states(entry: &RecompEntry) -> Vec<GameFileState> {
    entry
        .needs
        .iter()
        .map(|need| GameFileState {
            path: None,
            source: None,
            verified: None,
            ready: need.optional || matches!(need.how, GameFileHow::Self_ | GameFileHow::None),
            need: need.clone(),
        })
        .collect()
}

/// The needs that matter on the page ('none' asks for nothing).
pub fn shown_needs(states: &[GameFileState]) -> Vec<GameFileState> {
    states
        .iter()
        .filter(|s| s.need.how != GameFileHow::None)
        .cloned()
        .collect()
}

/// Whether a game-file need lets PlayOut hand over a file (else the recompilation asks for it itself).
pub fn need_pickable(need: &GameFileNeed) -> bool {
    matches!(
        need.how,
        GameFileHow::Folder | GameFileHow::Flag | GameFileHow::Env
    )
}

/// How the file reaches the recompilation, in words.
pub fn need_how_text(need: &GameFileNeed, recomp_name: &str) -> String {
    match need.how {
        GameFileHow::Self_ => tv(
            "recomp.need.self",
            translate_vars! { "name" => recomp_name },
        ),
        GameFileHow::Folder => {
            // '.', './' or '' = the install folder itself.
            let folder = need
                .folder
                .as_deref()
                .filter(|folder| !folder.trim_matches(['.', '\\', '/']).is_empty());
            let file = given(need.file_name.as_deref());
            match (folder, file) {
                (Some(folder), Some(file)) => tv(
                    "recomp.need.folderAs",
                    translate_vars! { "folder" => folder, "file" => file },
                ),
                (Some(folder), None) => {
                    tv("recomp.need.folder", translate_vars! { "folder" => folder })
                }
                (None, Some(file)) => tv(
                    "recomp.need.nextToGameAs",
                    translate_vars! { "file" => file },
                ),
                (None, None) => t("recomp.need.nextToGame"),
            }
        }
        GameFileHow::Flag | GameFileHow::Env => tv(
            "recomp.need.handsTo",
            translate_vars! { "name" => recomp_name },
        ),
        GameFileHow::None => String::new(),
    }
}

/// "Accepts .z64, .n64 · USA · SLUS-01013": what a good file looks like.
pub fn need_spec_text(need: &GameFileNeed) -> String {
    let mut parts = Vec::new();
    if !need.formats.is_empty() {
        parts.push(tv(
            "recomp.need.accepts",
            translate_vars! { "formats" => need.formats.join(", ") },
        ));
    } else if need.accepts == GameFileAccepts::Folder {
        parts.push(t("recomp.need.aFolder"));
    }
    for spec in [&need.region, &need.serial] {
        parts.extend(given(spec.as_deref()).map(str::to_string));
    }
    parts.join(" · ")
}

/// What [`verified_badge`] shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedBadge {
    pub label: String,
    pub tone: Tone,
}

/// The verified badge of a picked file.
pub fn verified_badge(state: &GameFileState) -> Option<VerifiedBadge> {
    given(state.path.as_deref())?;
    let (key, tone) = match state.verified? {
        GameFileVerified::Match => ("recomp.verified.match", Tone::Accent),
        GameFileVerified::Mismatch => ("recomp.verified.mismatch", Tone::Warn),
        GameFileVerified::Unverified => ("recomp.verified.unverified", Tone::Plain),
    };
    Some(VerifiedBadge {
        label: t(key),
        tone,
    })
}

pub fn source_text(source: Option<GameFileSource>) -> String {
    match source {
        Some(GameFileSource::Library) => t("recomp.fileSource.library"),
        Some(GameFileSource::Picked) => t("recomp.fileSource.picked"),
        None => String::new(),
    }
}

/// Where the save folders came from.
pub fn save_source_text(source: Option<RecompSaveSource>) -> String {
    match source {
        Some(RecompSaveSource::User) => t("recomp.saveSource.user"),
        Some(RecompSaveSource::Developer) => t("recomp.saveSource.developer"),
        Some(RecompSaveSource::Catalog) => t("recomp.saveSource.catalog"),
        Some(RecompSaveSource::Detected) => t("recomp.saveSource.detected"),
        Some(RecompSaveSource::Install) => t("recomp.saveSource.install"),
        None => String::new(),
    }
}

/// What [`cloud_status_text`] says. `tone` is [`Tone::Warn`] for a problem, else None.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudStatusText {
    pub text: String,
    pub tone: Option<Tone>,
}

/// The save-copy line of the Saves section (the copy in the Emulation folder).
pub fn cloud_status_text(cloud: &RecompCloudState) -> CloudStatusText {
    let plain = |text| CloudStatusText { text, tone: None };
    let warn = |text| CloudStatusText {
        text,
        tone: Some(Tone::Warn),
    };
    if !cloud.enabled {
        return plain(t("recomp.cloud.off"));
    }
    if let Some(conflict) = &cloud.conflict {
        return warn(t(if conflict.gone == Some(true) {
            "recomp.cloud.gone"
        } else {
            "recomp.cloud.conflict"
        }));
    }
    if let Some(error) = given(cloud.error.as_deref()) {
        return warn(tv(
            "recomp.cloud.error",
            translate_vars! { "error" => error },
        ));
    }
    if cloud.pending {
        return plain(t("recomp.cloud.pending"));
    }
    if let Some(synced_at) = given(cloud.synced_at.as_deref()) {
        return plain(tv(
            "recomp.cloud.syncedAt",
            translate_vars! { "date" => medium_date(Some(synced_at)) },
        ));
    }
    plain(t("recomp.cloud.on"))
}

/// The conflict banner's sentence (also "the saves are gone from this PC", conflict.gone).
pub fn conflict_text(conflict: &RecompCloudConflict) -> String {
    // The dates are optional "(date)" after each side: punctuation only, so they are filled in here.
    let side = |at: &str| {
        let date = medium_date(Some(at));
        if date.is_empty() {
            date
        } else {
            format!(" ({date})")
        }
    };
    let (local_at, cloud_at) = (side(&conflict.local_at), side(&conflict.cloud_at));
    let device = given(Some(&conflict.cloud_device));
    match (conflict.gone == Some(true), device) {
        (true, Some(device)) => tv(
            "recomp.conflict.goneTextDevice",
            translate_vars! { "cloudAt" => cloud_at, "device" => device },
        ),
        (true, None) => tv(
            "recomp.conflict.goneText",
            translate_vars! { "cloudAt" => cloud_at },
        ),
        (false, Some(device)) => tv(
            "recomp.conflict.textDevice",
            translate_vars! { "localAt" => local_at, "cloudAt" => cloud_at, "device" => device },
        ),
        (false, None) => tv(
            "recomp.conflict.text",
            translate_vars! { "localAt" => local_at, "cloudAt" => cloud_at },
        ),
    }
}

/// What a release row's button does ([`release_install_kind`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReleaseInstallKind {
    Install,
    Update,
    Back,
}

impl ReleaseInstallKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            ReleaseInstallKind::Install => "install",
            ReleaseInstallKind::Update => "update",
            ReleaseInstallKind::Back => "back",
        }
    }
}

/// What a release row's button does. With the installed tag in the host's list (newest first), the rows above it are
/// updates and the rest go back. Without it (the release was deleted, renamed or made a draft), only a release
/// published after the installed build was put on this PC is surely newer; for the others, say neither ('install').
pub fn release_install_kind(
    release: &RecompRelease,
    releases: &[RecompRelease],
    installed: Option<&InstalledRecomp>,
) -> ReleaseInstallKind {
    let Some(installed) = installed else {
        return ReleaseInstallKind::Install;
    };
    let place = |tag: &str| releases.iter().position(|r| r.tag == tag);
    if let Some(at) = place(&installed.tag) {
        return if place(&release.tag).is_some_and(|index| index < at) {
            ReleaseInstallKind::Update
        } else {
            ReleaseInstallKind::Back
        };
    }
    let published = given(release.published_at.as_deref()).and_then(date_parse);
    let put = date_parse(given(Some(&installed.updated_at)).unwrap_or(&installed.installed_at));
    match (published, put) {
        (Some(published), Some(put)) if published > put => ReleaseInstallKind::Update,
        _ => ReleaseInstallKind::Install,
    }
}

/// A release row's install label ([`release_install_kind`] in words).
pub fn release_install_label(
    release: &RecompRelease,
    releases: &[RecompRelease],
    installed: Option<&InstalledRecomp>,
) -> String {
    match release_install_kind(release, releases, installed) {
        ReleaseInstallKind::Update => t("recomp.releaseLabel.update"),
        ReleaseInstallKind::Back => t("recomp.releaseLabel.back"),
        ReleaseInstallKind::Install => t("recomp.releaseLabel.install"),
    }
}

/// The release list shown: newest first, at most `limit` (10 when left out).
pub fn shown_releases<T: Clone>(releases: &[T], limit: Option<usize>) -> Vec<T> {
    releases.iter().take(limit.unwrap_or(10)).cloned().collect()
}
