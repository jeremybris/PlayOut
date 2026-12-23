//! The recompilation browser's search and sort (recomp_browser.rs): pure, so it is tested on its own.

use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::fmt;
use std::rc::Rc;
use std::str::FromStr;
use std::sync::LazyLock;

use playout_shared::recomp::{
    AddedRecompState, RecompBrowseEntry, RecompBrowseSort, RecompBrowseTitle, RecompNotSent,
    RecompRepoCheckOk,
};
use playout_shared::translate_vars;
use regex::Regex;
use unicode_normalization::UnicodeNormalization;

use crate::components::select_field::SelectOption;
use crate::i18n::{t, tv};
use crate::lib::format::intl::{date_parse, js_trim, system_locale};
use crate::lib::platforms::locale_compare;

/// The sort choices, labelled in the current language (built when shown, never kept).
pub fn browse_sorts() -> Vec<SelectOption<RecompBrowseSort>> {
    vec![
        SelectOption::new(RecompBrowseSort::Added, t("recomp.browser.sorts.added")),
        SelectOption::new(RecompBrowseSort::Updated, t("recomp.browser.sorts.updated")),
        SelectOption::new(RecompBrowseSort::Stars, t("recomp.browser.sorts.stars")),
    ]
}

/// The browser's filter: every recompilation, or only the favourited ones.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RecompBrowseFilter {
    #[default]
    All,
    Favorites,
}

impl RecompBrowseFilter {
    pub const fn as_str(&self) -> &'static str {
        match self {
            RecompBrowseFilter::All => "all",
            RecompBrowseFilter::Favorites => "favorites",
        }
    }
}

impl fmt::Display for RecompBrowseFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RecompBrowseFilter {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "all" => Ok(RecompBrowseFilter::All),
            "favorites" => Ok(RecompBrowseFilter::Favorites),
            other => Err(anyhow::anyhow!("unknown browse filter: {other}")),
        }
    }
}

/// The filter choices, labelled in the current language.
pub fn browse_filters() -> Vec<SelectOption<RecompBrowseFilter>> {
    vec![
        SelectOption::new(RecompBrowseFilter::All, t("recomp.browser.filters.all")),
        SelectOption::new(
            RecompBrowseFilter::Favorites,
            t("recomp.browser.filters.favorites"),
        ),
    ]
}

/// Favorites: only the games with a favourited recompilation, each with only its favourited recompilations. `ids` are
/// the favourites to show (a snapshot, so a heart pressed now does not make the row vanish under the focus).
pub fn favorite_titles(
    titles: &[RecompBrowseTitle],
    ids: &HashSet<String>,
) -> Vec<RecompBrowseTitle> {
    titles
        .iter()
        .filter(|title| title.entries.iter().any(|e| ids.contains(&e.id)))
        .cloned()
        .map(|mut title| {
            title.entries.retain(|e| ids.contains(&e.id));
            title
        })
        .collect()
}

/// Lowercase, accents and punctuation removed ("Pokémon: Red" -> "pokemon red").
pub fn fold_text(s: &str) -> String {
    static OTHER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("[^a-z0-9]+").expect("static regex"));
    let plain: String = s
        .nfkd()
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .collect();
    OTHER
        .replace_all(&plain.to_lowercase(), " ")
        .trim()
        .to_string()
}

/// "WWFNoMercyRecomp" -> "WWF No Mercy Recomp", "zelda64" -> "zelda 64" (repository names run words together).
///
/// PORT-NOTE: the original's last pattern read `(d)` where `(\d)` was meant, so it split words before every letter d
/// ("Zel da64") and never before a number.
fn split_words(s: &str) -> String {
    static CASE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("([a-z])([A-Z])").expect("static regex"));
    static ACRONYM: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("([A-Z]+)([A-Z][a-z])").expect("static regex"));
    static NUMBER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("([A-Za-z])([0-9])").expect("static regex"));
    let s = CASE.replace_all(s, "$1 $2");
    let s = ACRONYM.replace_all(&s, "$1 $2");
    NUMBER.replace_all(&s, "$1 $2").into_owned()
}

struct Haystack {
    words: String,
    compact: String,
}

/// What a game is searched by: the game's name (the title's and each project's own), the console, and each
/// recompilation's project name, GitHub repository (owner/repo, words split), author and tags. Held twice: as words,
/// and with spaces removed, so "zelda64" finds "Zelda 64" and "shipwright" finds HarbourMasters/Shipwright.
fn haystack(title: &RecompBrowseTitle) -> Haystack {
    let mut parts = vec![title.game.clone(), title.console.clone()];
    for e in &title.entries {
        let repo_name = e.repo.rsplit('/').next().unwrap_or(&e.repo);
        parts.extend([
            e.game.clone(),
            e.name.clone(),
            e.repo.clone(),
            split_words(repo_name),
            e.author.clone(),
        ]);
        parts.extend(e.tags.iter().map(|tag| tag.label.clone()));
    }
    let words = fold_text(&parts.join(" | "));
    let compact = words.replace(' ', "");
    Haystack { words, compact }
}

/// Titles that hold every word of `query` in the game's name, a recompilation's project or repository name, the
/// console, an author or a tag. The whole query run together also matches ("zelda 64" finds "Zelda64Recomp").
pub fn search_titles(titles: &[RecompBrowseTitle], query: &str) -> Vec<RecompBrowseTitle> {
    let folded = fold_text(query);
    let words: Vec<&str> = folded.split(' ').filter(|word| !word.is_empty()).collect();
    if words.is_empty() {
        return titles.to_vec();
    }
    let joined = folded.replace(' ', "");
    titles
        .iter()
        .filter(|title| {
            let h = haystack(title);
            words.iter().all(|word| h.words.contains(word)) || h.compact.contains(&joined)
        })
        .cloned()
        .collect()
}

/// An entry's sort value (bigger = first); None = unknown, sorted last.
pub fn entry_value(e: &RecompBrowseEntry, sort: RecompBrowseSort) -> Option<i64> {
    let iso = match sort {
        RecompBrowseSort::Stars => return e.stars.map(|stars| stars as i64),
        RecompBrowseSort::Added => &e.added_at,
        RecompBrowseSort::Updated => &e.updated_at,
    };
    iso.as_deref()
        .and_then(date_parse)
        .map(|date| date.timestamp_millis())
}

fn title_value(title: &RecompBrowseTitle, sort: RecompBrowseSort) -> Option<i64> {
    title
        .entries
        .iter()
        .filter_map(|e| entry_value(e, sort))
        .max()
}

/// The biggest first, unknown last (None is the smallest).
fn by_value(a: Option<i64>, b: Option<i64>) -> Ordering {
    b.cmp(&a)
}

/// Games ordered by their best recompilation for `sort` (newest added / updated, most stars; unknown last, then by
/// name), each game's recompilations in the same order with the recommended one first.
pub fn sort_titles(titles: &[RecompBrowseTitle], sort: RecompBrowseSort) -> Vec<RecompBrowseTitle> {
    let mut sorted: Vec<(RecompBrowseTitle, Option<i64>)> = titles
        .iter()
        .map(|title| {
            let mut title = title.clone();
            title.entries.sort_by(|a, b| {
                b.recommended
                    .cmp(&a.recommended)
                    .then_with(|| by_value(entry_value(a, sort), entry_value(b, sort)))
                    .then_with(|| locale_compare(&a.name, &b.name))
            });
            let value = title_value(&title, sort);
            (title, value)
        })
        .collect();
    sorted.sort_by(|(a, value_a), (b, value_b)| {
        by_value(*value_a, *value_b).then_with(|| locale_compare(&a.game, &b.game))
    });
    sorted.into_iter().map(|(title, _)| title).collect()
}

/// What [`added_mark`] says of a recompilation added on this PC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddedMark {
    pub label: String,
    pub awaiting: Option<String>,
    /// "not sent": sending is off, or the metadata cloud refused it.
    pub not_sent: Option<String>,
    /// The chip's tooltip: why it was not sent.
    pub title: Option<String>,
}

/// The browser's mark of a recompilation added on this PC: "Added by you", and "awaiting approval" while it is queued
/// or suggested; None for every other recompilation.
pub fn added_mark(entry: &RecompBrowseEntry) -> Option<AddedMark> {
    entry.added?;
    Some(AddedMark {
        label: t("recomp.browser.addedByYou"),
        awaiting: (entry.awaiting == Some(true)).then(|| t("recomp.browser.awaitingApproval")),
        not_sent: entry.not_sent.map(|_| t("recomp.browser.notSent")),
        title: entry.not_sent.map(|why| match why {
            RecompNotSent::Refused => tv(
                "recomp.browser.notSentRefused",
                translate_vars! { "reason" => entry.refused_reason.as_deref().unwrap_or_default() },
            ),
            RecompNotSent::Off => t("recomp.browser.notSentOff"),
        }),
    })
}

/// The text of the chip added_mark describes: "Added by you", with "awaiting approval" or "not sent" after it.
pub fn added_mark_text(mark: &AddedMark) -> String {
    match mark.awaiting.as_ref().or(mark.not_sent.as_ref()) {
        Some(extra) if !extra.is_empty() => format!("{} · {extra}", mark.label),
        _ => mark.label.clone(),
    }
}

/// Remove's question for a recompilation added here: one already sent for approval (or published) is not withdrawn by
/// removing it, and comes back with PlayOut's list once it is approved.
pub fn remove_added_message(entry: &RecompBrowseEntry) -> String {
    let sent = matches!(
        entry.added,
        Some(AddedRecompState::Suggested | AddedRecompState::Published)
    );
    tv(
        if sent {
            "recomp.browser.removeAddedMessageSent"
        } else {
            "recomp.browser.removeAddedMessage"
        },
        translate_vars! { "name" => &entry.name },
    )
}

/// Which Check's answer the Add dialog may still show. Each Check gets a number; changing the link cancels the one
/// running, so an answer about an older link is dropped instead of being shown (and added) under the new one.
/// Clones share their state.
#[derive(Clone, Debug, Default)]
pub struct CheckGate {
    seq: Rc<Cell<u64>>,
    active: Rc<Cell<Option<u64>>>,
}

impl CheckGate {
    /// A Check starts: its number.
    pub fn begin(&self) -> u64 {
        let n = self.seq.get() + 1;
        self.seq.set(n);
        self.active.set(Some(n));
        n
    }

    /// The link changed: the running Check's answer is dropped.
    pub fn cancel(&self) {
        self.seq.set(self.seq.get() + 1);
        self.active.set(None);
    }

    /// Whether Check `n`'s answer may be shown.
    pub fn is_current(&self, n: u64) -> bool {
        self.active.get() == Some(n) && self.seq.get() == n
    }

    /// Check `n` ended; true when it was the running one (its spinner stops).
    pub fn finish(&self, n: u64) -> bool {
        if self.active.get() != Some(n) {
            return false;
        }
        self.active.set(None);
        true
    }

    /// Whether a Check runs.
    pub fn pending(&self) -> bool {
        self.active.get().is_some()
    }
}

pub fn create_check_gate() -> CheckGate {
    CheckGate::default()
}

/// Whether a checked repository can be added with this game name (one is needed, at most 200 characters). `_check`:
/// the repository passed its check.
pub fn can_add_checked(_check: &RecompRepoCheckOk, game: &str) -> bool {
    let name = js_trim(game);
    !name.is_empty() && name.encode_utf16().count() <= 200
}

/// Where [`title_index_of`] found a recompilation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TitleIndex {
    pub key: String,
    pub index: usize,
}

/// The title (key) that holds the recompilation `id` in `titles`, and where it is in the list; None when none does.
pub fn title_index_of(titles: &[RecompBrowseTitle], id: &str) -> Option<TitleIndex> {
    let index = titles
        .iter()
        .position(|title| title.key == id || title.entries.iter().any(|e| e.id == id))?;
    Some(TitleIndex {
        key: titles[index].key.clone(),
        index,
    })
}

/// `count.toLocaleString()`: the number grouped as the system's language writes it.
pub(super) fn to_locale_string(count: u64) -> String {
    use icu_decimal::{input::Decimal, DecimalFormatter};
    system_locale()
        .parse::<icu_locale_core::Locale>()
        .ok()
        .and_then(|locale| DecimalFormatter::try_new(locale.into(), Default::default()).ok())
        .map_or_else(
            || count.to_string(),
            |formatter| formatter.format(&Decimal::from(count)).to_string(),
        )
}
