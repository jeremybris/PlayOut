//! The VR mod browser's search, filters, sort and the words it shows (vr_browser.rs, Settings › VR): pure, so they are
//! tested on their own.

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;
use std::sync::LazyLock;

use icu_decimal::input::Decimal;
use icu_decimal::DecimalFormatter;
use icu_locale_core::Locale;
use indexmap::IndexMap;
use playout_shared::recomp::{RecompProgress, RecompProgressPhase};
use playout_shared::translate_vars;
use playout_shared::vr_mods::{
    vr_mod_kind_label, vr_mod_repo, InstalledVrMod, InstalledVrModVerified, VrModEntry, VrModKind,
    VrModProgress, VrModProgressPhase,
};
use regex::Regex;
use url::Url;

use crate::components::select_field::SelectOption;
use crate::i18n::{t, tv};
use crate::lib::format::format_bytes;
use crate::lib::format::intl::system_locale;
use crate::lib::platforms::{base_collator, locale_compare};
use crate::screens::recomp::browse_view::fold_text;
use crate::screens::settings::sections::recomp_text::progress_text;

/// The text when there is some: an empty one counts as missing, as it was falsy in the original.
fn given(text: Option<&str>) -> Option<&str> {
    text.filter(|text| !text.is_empty())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum VrFilter {
    #[default]
    All,
    Debut,
    Alpha,
    Tool,
    Profile,
    Quest,
    Installed,
}

impl VrFilter {
    /// Every filter, in the order of the chips.
    pub const ALL: &'static [VrFilter] = &[
        VrFilter::All,
        VrFilter::Debut,
        VrFilter::Alpha,
        VrFilter::Tool,
        VrFilter::Profile,
        VrFilter::Quest,
        VrFilter::Installed,
    ];

    pub const fn as_str(&self) -> &'static str {
        match self {
            VrFilter::All => "all",
            VrFilter::Debut => "debut",
            VrFilter::Alpha => "alpha",
            VrFilter::Tool => "tool",
            VrFilter::Profile => "profile",
            VrFilter::Quest => "quest",
            VrFilter::Installed => "installed",
        }
    }
}

impl fmt::Display for VrFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for VrFilter {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        VrFilter::ALL
            .iter()
            .copied()
            .find(|filter| filter.as_str() == s)
            .ok_or_else(|| anyhow::anyhow!("unknown VR mod filter: {s}"))
    }
}

/// The filter chips, labelled in the current language (built when shown, never kept).
pub fn vr_filters() -> Vec<SelectOption<VrFilter>> {
    vec![
        SelectOption::new(VrFilter::All, t("vrMods.filters.all")),
        SelectOption::new(VrFilter::Debut, t("vrMods.filters.debut")),
        SelectOption::new(VrFilter::Alpha, t("vrMods.filters.alpha")),
        SelectOption::new(VrFilter::Tool, t("vrMods.filters.tool")),
        SelectOption::new(VrFilter::Profile, t("vrMods.filters.profile")),
        SelectOption::new(VrFilter::Quest, t("vrMods.filters.quest")),
        SelectOption::new(VrFilter::Installed, t("vrMods.filters.installed")),
    ]
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum VrSort {
    #[default]
    Newest,
    Oldest,
    Title,
}

impl VrSort {
    pub const ALL: &'static [VrSort] = &[VrSort::Newest, VrSort::Oldest, VrSort::Title];

    pub const fn as_str(&self) -> &'static str {
        match self {
            VrSort::Newest => "newest",
            VrSort::Oldest => "oldest",
            VrSort::Title => "title",
        }
    }
}

impl fmt::Display for VrSort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for VrSort {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        VrSort::ALL
            .iter()
            .copied()
            .find(|sort| sort.as_str() == s)
            .ok_or_else(|| anyhow::anyhow!("unknown VR mod sort: {s}"))
    }
}

/// The sort choices, labelled in the current language.
pub fn vr_sorts() -> Vec<SelectOption<VrSort>> {
    vec![
        SelectOption::new(VrSort::Newest, t("vrMods.sorts.newest")),
        SelectOption::new(VrSort::Oldest, t("vrMods.sorts.oldest")),
        SelectOption::new(VrSort::Title, t("vrMods.sorts.title")),
    ]
}

/// A mod's kind in words (the chip and the row); the shared English labels stay for search.
pub fn kind_label(kind: VrModKind) -> String {
    match kind {
        VrModKind::Debut => t("vrMods.kind.debut"),
        VrModKind::Alpha => t("vrMods.kind.alpha"),
        VrModKind::Tool => t("vrMods.kind.tool"),
        VrModKind::Profile => t("vrMods.kind.profile"),
    }
}

/// Plays on a Quest by itself (an .apk or a port), by the list's tags.
pub fn is_quest_mod(entry: &VrModEntry) -> bool {
    // JS `\b` is ASCII, and `.` stops at every line end.
    static QUEST: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i-u:\bquest\b)[^\n\r\x{2028}\x{2029}]*(?i-u:\b(?:standalone|apk)\b)")
            .expect("static regex")
    });
    entry.tags.iter().any(|tag| QUEST.is_match(tag))
}

/// A PC VR build is mentioned in the list's tags ("PCVR", "Windows build", "OpenXR", "SteamVR", "Quest Link").
fn has_pc_build(entry: &VrModEntry) -> bool {
    static PC: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i-u:\bpc ?vr\b|\bwindows\b|\bopenxr\b|\bsteamvr\b|\bquest link\b)")
            .expect("static regex")
    });
    entry.tags.iter().any(|tag| PC.is_match(tag))
}

/// Only for a Quest by itself: nothing PlayOut could keep on this PC, so its page is the way to get it.
pub fn is_quest_only_mod(entry: &VrModEntry) -> bool {
    is_quest_mod(entry) && !has_pc_build(entry)
}

struct Haystack {
    words: String,
    compact: String,
}

/// What a mod is searched by: title, author, status, tags, summary, highlights and its GitHub repository.
fn haystack(entry: &VrModEntry) -> Haystack {
    let repo = vr_mod_repo(entry).unwrap_or_default();
    let mut parts = vec![
        entry.title.as_str(),
        &entry.author,
        &entry.status,
        vr_mod_kind_label(entry.kind),
    ];
    parts.extend(entry.tags.iter().map(String::as_str));
    parts.push(&entry.summary);
    parts.extend(entry.highlights.iter().map(String::as_str));
    parts.push(&repo);
    let words = fold_text(&parts.join(" "));
    let compact = words.replace(' ', "");
    Haystack { words, compact }
}

/// Every word of the query must be found (as words, or with the spaces removed).
pub fn search_mods(mods: &[VrModEntry], query: &str) -> Vec<VrModEntry> {
    let q = fold_text(query);
    if q.is_empty() {
        return mods.to_vec();
    }
    let parts: Vec<&str> = q.split(' ').collect();
    mods.iter()
        .filter(|m| {
            let h = haystack(m);
            parts
                .iter()
                .all(|p| h.words.contains(p) || h.compact.contains(p))
        })
        .cloned()
        .collect()
}

/// Whether `filter` shows this mod. `installed`: the downloaded mods, by id.
fn in_filter<V>(entry: &VrModEntry, filter: VrFilter, installed: &IndexMap<String, V>) -> bool {
    match filter {
        VrFilter::All => true,
        VrFilter::Debut => entry.kind == VrModKind::Debut,
        VrFilter::Alpha => entry.kind == VrModKind::Alpha,
        VrFilter::Tool => entry.kind == VrModKind::Tool,
        VrFilter::Profile => entry.kind == VrModKind::Profile,
        VrFilter::Quest => is_quest_mod(entry),
        VrFilter::Installed => installed.contains_key(&entry.id),
    }
}

pub fn filter_mods<V>(
    mods: &[VrModEntry],
    filter: VrFilter,
    installed: &IndexMap<String, V>,
) -> Vec<VrModEntry> {
    mods.iter()
        .filter(|m| in_filter(m, filter, installed))
        .cloned()
        .collect()
}

/// Newest / oldest by the list's date (the list's own order within a day), or by name.
pub fn sort_mods(mods: &[VrModEntry], sort: VrSort) -> Vec<VrModEntry> {
    let mut sorted = mods.to_vec();
    // A stable sort: equal ones keep the list's order (the original compared the indices).
    match sort {
        VrSort::Title => {
            let collator = base_collator(Some(system_locale()));
            sorted.sort_by(|a, b| collator.compare(&a.title, &b.title));
        }
        VrSort::Newest => sorted.sort_by(|a, b| by_date(b, a)),
        VrSort::Oldest => sorted.sort_by(by_date),
    }
    sorted
}

fn by_date(a: &VrModEntry, b: &VrModEntry) -> Ordering {
    locale_compare(
        a.date.as_deref().unwrap_or_default(),
        b.date.as_deref().unwrap_or_default(),
    )
}

/// What [`shown_mods`] lists.
#[derive(Clone, Copy, Debug)]
pub struct ShownModsOptions<'a, V> {
    pub query: &'a str,
    pub filter: VrFilter,
    pub sort: VrSort,
    pub installed: &'a IndexMap<String, V>,
}

/// The list shown: searched, filtered and sorted.
pub fn shown_mods<V>(mods: &[VrModEntry], opts: ShownModsOptions<'_, V>) -> Vec<VrModEntry> {
    sort_mods(
        &filter_mods(&search_mods(mods, opts.query), opts.filter, opts.installed),
        opts.sort,
    )
}

/// How many mods each filter would show (for the chips).
pub fn filter_counts<V>(
    mods: &[VrModEntry],
    installed: &IndexMap<String, V>,
) -> IndexMap<VrFilter, usize> {
    VrFilter::ALL
        .iter()
        .map(|&filter| {
            let count = mods
                .iter()
                .filter(|m| in_filter(m, filter, installed))
                .count();
            (filter, count)
        })
        .collect()
}

/// What the mod's main button does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VrModAction {
    Download,
    Update,
    Busy,
    Downloaded,
    /// Not on GitHub, or only for a Quest by itself: only its page can be opened.
    Page,
}

impl VrModAction {
    pub const fn as_str(&self) -> &'static str {
        match self {
            VrModAction::Download => "download",
            VrModAction::Update => "update",
            VrModAction::Busy => "busy",
            VrModAction::Downloaded => "downloaded",
            VrModAction::Page => "page",
        }
    }
}

pub fn mod_action(
    entry: &VrModEntry,
    installed: Option<&InstalledVrMod>,
    update: Option<&str>,
    busy: bool,
) -> VrModAction {
    if busy {
        VrModAction::Busy
    } else if installed.is_some() {
        if given(update).is_some() {
            VrModAction::Update
        } else {
            VrModAction::Downloaded
        }
    } else if entry.github.is_some() && !is_quest_only_mod(entry) {
        VrModAction::Download
    } else {
        VrModAction::Page
    }
}

/// The words for a download's progress: VR mods are only saved, never installed or run.
pub fn vr_progress_text(p: &VrModProgress) -> String {
    let phase = match p.phase {
        VrModProgressPhase::Removing => return t("vrMods.progress.removing"),
        VrModProgressPhase::Installing => return t("vrMods.progress.saving"),
        VrModProgressPhase::Queued => RecompProgressPhase::Queued,
        VrModProgressPhase::Checking => RecompProgressPhase::Checking,
        VrModProgressPhase::Downloading => RecompProgressPhase::Downloading,
        VrModProgressPhase::Verifying => RecompProgressPhase::Verifying,
        VrModProgressPhase::Extracting => RecompProgressPhase::Extracting,
        VrModProgressPhase::Done => RecompProgressPhase::Done,
        VrModProgressPhase::Failed => RecompProgressPhase::Failed,
    };
    let size = |bytes: Option<i64>| bytes.and_then(|bytes| u64::try_from(bytes).ok());
    progress_text(&RecompProgress {
        id: p.id.clone(),
        phase,
        progress: p.progress,
        bytes: size(p.bytes),
        total: size(p.total),
        message: p.message.clone(),
        warning: p.warning.clone(),
    })
}

/// The site a mod's page is on, in words ("GitHub", "Nexus Mods", "itch.io", …).
pub fn site_name(url: Option<&str>) -> String {
    let Some(url) = given(url).and_then(|url| Url::parse(url).ok()) else {
        return String::new();
    };
    let host = url.host_str().unwrap_or_default().to_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    let known = match host {
        "github.com" => "GitHub",
        "nexusmods.com" => "Nexus Mods",
        "discord.com" => "Discord",
        "reddit.com" => "Reddit",
        "gitlab.com" => "GitLab",
        "moddb.com" => "ModDB",
        "patreon.com" => "Patreon",
        "youtube.com" | "youtu.be" => "YouTube",
        _ if host == "itch.io" || host.ends_with(".itch.io") => "itch.io",
        _ => host,
    };
    known.to_string()
}

/// One of a mod's extra links ([`mod_links`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModLink {
    /// "video", "reddit" or "thread".
    pub id: &'static str,
    pub label: String,
    pub url: String,
}

/// The mod's links besides its page: video, Reddit post and the thread the list found it in.
pub fn mod_links(entry: &VrModEntry) -> Vec<ModLink> {
    let mut out = Vec::new();
    if let Some(video) = given(entry.video.as_deref()) {
        out.push(ModLink {
            id: "video",
            label: t("vrMods.links.video"),
            url: video.to_string(),
        });
    }
    if let Some(reddit) = given(entry.reddit.as_deref()) {
        out.push(ModLink {
            id: "reddit",
            label: t("vrMods.links.reddit"),
            url: reddit.to_string(),
        });
    }
    if let Some(thread) = given(entry.thread.as_deref()) {
        let site = site_name(Some(thread));
        out.push(ModLink {
            id: "thread",
            label: if site.is_empty() {
                t("vrMods.links.sourceThread")
            } else {
                tv(
                    "vrMods.links.sourceThreadOn",
                    translate_vars! { "site" => site },
                )
            },
            url: thread.to_string(),
        });
    }
    out
}

/// The detail's facts line: the list's status, and what is downloaded (the kind is a chip and the date is in the
/// header).
pub fn mod_facts(entry: &VrModEntry, installed: Option<&InstalledVrMod>) -> Vec<String> {
    let mut parts = Vec::new();
    if !entry.status.is_empty() {
        parts.push(tv(
            "vrMods.facts.status",
            translate_vars! { "status" => &entry.status },
        ));
    }
    if let Some(installed) = installed {
        parts.push(tv(
            if installed.verified == InstalledVrModVerified::Unverified {
                "vrMods.facts.downloadedUnverified"
            } else {
                "vrMods.facts.downloaded"
            },
            translate_vars! { "tag" => &installed.tag },
        ));
        if let Some(bytes) = installed.disk_bytes {
            parts.push(tv(
                "vrMods.facts.onDisk",
                translate_vars! { "size" => format_bytes(bytes) },
            ));
        }
    }
    parts.retain(|part| !part.is_empty());
    parts
}

/// `count.toLocaleString()`: the number grouped as the system's language writes it.
fn to_locale_string(count: usize) -> String {
    system_locale()
        .parse::<Locale>()
        .ok()
        .and_then(|locale| DecimalFormatter::try_new((&locale).into(), Default::default()).ok())
        .map_or_else(
            || count.to_string(),
            |formatter| formatter.format(&Decimal::from(count)).to_string(),
        )
}

/// Settings › VR's lead line.
pub fn vr_lead(count: usize, github: usize, updated: Option<&str>) -> String {
    if count == 0 {
        return t("vrMods.lead.empty");
    }
    let mut vars = translate_vars! {
        "mods" => to_locale_string(count),
        "github" => to_locale_string(github),
    };
    match given(updated) {
        Some(updated) => {
            vars.extend(translate_vars! { "updated" => updated });
            tv("vrMods.lead.countListed", vars)
        }
        None => tv("vrMods.lead.count", vars),
    }
}

/// A finished download's warning or error is still worth showing.
pub fn progress_worth_showing(p: Option<&VrModProgress>, busy: bool) -> bool {
    p.is_some_and(|p| {
        busy || p.phase == VrModProgressPhase::Failed || given(p.warning.as_deref()).is_some()
    })
}
