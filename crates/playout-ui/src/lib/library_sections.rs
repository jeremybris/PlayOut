//! Pure section headers of the Library grid and the entries of its right-side scroll rail. The games are already
//! sorted (sort_library); sections are contiguous runs of the same bucket (a letter, a day, a playtime band) and never
//! reorder anything.
//!
//! With the playable-first button on, the list is two parts (the playable games, then the rest) and each part gets the
//! sort's own sections: the playable part's letters (days, bands...) first, then the not-installed part's, each
//! section tagged with its part (`group`). The rail then marks where the not-installed part starts ([`rail_entries`]).
//! The games being downloaded (and the waiting install queue) come first, as one Downloads section of their own
//! (group 'downloading', "DL" on the rail).

use std::borrow::Borrow;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::LazyLock;

use chrono::{DateTime, Datelike, Local, Utc};
use icu_collator::CollatorBorrowed;
use playout_shared::difficulty::{DifficultyId, EffectiveDifficulty};
use playout_shared::translate_vars;
use playout_shared::types::{DifficultyLevel, Game};

use crate::i18n::{t, tv};
use crate::lib::format::intl::{date_parse, system_locale};
use crate::lib::hltb::{hltb_bucket_of, hltb_hours, HLTB_BUCKETS};
use crate::lib::install_size::{install_size_bytes, size_bucket_of, SIZE_BUCKETS};
use crate::lib::library::sort_key;
use crate::lib::library_view::{
    active_players_of, game_difficulty_of, game_review_of, is_downloading_card, is_playable,
    DifficultyOf, DownloadRanks, HltbOf, LibrarySort, PlayersOf, ReleaseOf, ReviewsOf, SizeOf,
};
use crate::lib::platforms::base_collator;
use crate::lib::release_eras::release_time;
use crate::lib::reviews::{review_band_of, REVIEW_BANDS};
use crate::rt;
use crate::window_local::WindowLocal;

/// Which part of a playable-first list a section is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SectionGroup {
    Downloading,
    Playable,
    NotInstalled,
}

impl SectionGroup {
    /// The original string.
    pub const fn as_str(&self) -> &'static str {
        match self {
            SectionGroup::Downloading => "downloading",
            SectionGroup::Playable => "playable",
            SectionGroup::NotInstalled => "not-installed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibrarySection {
    /// Unique within one result: the bucket id, suffixed `~2`, `~3`... when an unsorted input repeats a bucket; the
    /// not-installed part's prefixed `uninstalled/`.
    pub key: String,
    pub label: String,
    /// A compact label for the narrow rail.
    pub short: String,
    /// Index of the section's first game.
    pub start: usize,
    pub size: usize,
    /// Set when the playable-first button splits the list: the part the section is in.
    pub group: Option<SectionGroup>,
}

/// The rail entry that jumps to the not-installed part of a playable-first list, in the language shown.
///
/// PORT-NOTE: `NOT_INSTALLED_RAIL`, `PLAYABLE_RAIL` and `DOWNLOADING_RAIL` were `let`s reassigned when the language
/// changed; they are read from the language here.
pub fn not_installed_rail() -> String {
    t("lib.sections.rail.notInstalled")
}

/// The rail entry that jumps back to the playable part of a playable-first list.
pub fn playable_rail() -> String {
    t("lib.sections.rail.playable")
}

/// The rail entry of the Downloads part at the top of a playable-first list.
pub fn downloading_rail() -> String {
    t("lib.sections.rail.downloading")
}

/// What importing this module did in the renderer (it subscribed the rail's labels above to the language).
pub fn init() {
    // Nothing is left to start: the functions above read the language themselves. Kept for `app`'s list of modules.
}

struct Bucket {
    id: String,
    label: String,
    short: String,
}

impl Bucket {
    fn new(id: impl Into<String>, label: impl Into<String>, short: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            short: short.into(),
        }
    }
}

/// A month's short name (0 = "Jan"), in the language shown.
fn month_name(month: u32) -> String {
    t(match month {
        0 => "lib.sections.months.jan",
        1 => "lib.sections.months.feb",
        2 => "lib.sections.months.mar",
        3 => "lib.sections.months.apr",
        4 => "lib.sections.months.may",
        5 => "lib.sections.months.jun",
        6 => "lib.sections.months.jul",
        7 => "lib.sections.months.aug",
        8 => "lib.sections.months.sep",
        9 => "lib.sections.months.oct",
        10 => "lib.sections.months.nov",
        _ => "lib.sections.months.dec",
    })
}

const LETTERS: [&str; 26] = [
    "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P", "Q", "R", "S",
    "T", "U", "V", "W", "X", "Y", "Z",
];

/// Titles that sort after Z (other scripts, and letters a locale places after Z such as Danish Ø): one bucket.
pub const OTHER_SCRIPTS: &str = "…";

/// What sorts before A: digits and symbols.
const BEFORE_LETTERS: &str = "#";

/// The collator compare_by_title's `localeCompare` uses (the default locale), compared at base strength so case and
/// accents do not split a letter. Bucketing with it keeps every letter section contiguous whatever the locale.
static BASE_COLLATOR: LazyLock<CollatorBorrowed<'static>> =
    LazyLock::new(|| base_collator(Some(system_locale())));

/// How a title's first character compares with the letter a..z at `index`.
fn compare_with_letter(first: &str, index: usize) -> Ordering {
    BASE_COLLATOR.compare(first, &LETTERS[index].to_lowercase())
}

/// The letter bucket of a title sort: the last of A..Z that the title's first character sorts at or after under the
/// same collation as the sort. Anything before A (digits, symbols) is '#'; anything after Z that is not a Z is '…'. Æ
/// lands with A and Ø with O where the locale sorts them there, after Z where it does not.
fn letter_of(game: &Game) -> &'static str {
    static BUCKET_CACHE: WindowLocal<RefCell<HashMap<char, &'static str>>> =
        WindowLocal::new(|| RefCell::new(HashMap::new()));
    let key = sort_key(game);
    let Some(first) = key.chars().next() else {
        return BEFORE_LETTERS;
    };
    if let Some(cached) = BUCKET_CACHE.with_ref(|cache| cache.get(&first).copied()) {
        return cached;
    }
    let text = &key[..first.len_utf8()];
    let bucket = if compare_with_letter(text, 0) == Ordering::Less {
        BEFORE_LETTERS
    } else if compare_with_letter(text, LETTERS.len() - 1) == Ordering::Greater {
        OTHER_SCRIPTS
    } else {
        let mut lo = 0;
        let mut hi = LETTERS.len() - 1;
        while lo < hi {
            let mid = (lo + hi + 1) / 2;
            if compare_with_letter(text, mid) != Ordering::Less {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        LETTERS[lo]
    };
    BUCKET_CACHE.with_mut(|cache| cache.insert(first, bucket));
    bucket
}

/// A saved timestamp as a local time; None when it is missing, unreadable or the epoch.
fn parse(iso: Option<&str>) -> Option<DateTime<Local>> {
    let at = date_parse(iso.filter(|iso| !iso.is_empty())?)?;
    (at.timestamp_millis() != 0).then(|| at.with_timezone(&Local))
}

/// A local calendar day: "Today", "Yesterday", "3 Nov" this year, "3 Nov 2024" otherwise.
fn day_bucket(date: DateTime<Local>, now: DateTime<Local>) -> Bucket {
    let day = date.date_naive();
    let today = now.date_naive();
    let id = format!("day:{}-{}-{}", day.year(), day.month(), day.day());
    if day == today {
        let label = t("lib.sections.today");
        return Bucket::new(id, label.clone(), label);
    }
    if Some(day) == today.pred_opt() {
        return Bucket::new(
            id,
            t("lib.sections.yesterday"),
            t("lib.sections.yesterdayShort"),
        );
    }
    let month = month_name(day.month0());
    if day.year() == today.year() {
        let day_month = tv(
            "lib.sections.dayMonth",
            translate_vars! { "day" => day.day(), "month" => month },
        );
        return Bucket::new(id, day_month.clone(), day_month);
    }
    Bucket::new(
        id,
        tv(
            "lib.sections.dayMonthYear",
            translate_vars! { "day" => day.day(), "month" => month.as_str(), "year" => day.year() },
        ),
        tv(
            "lib.sections.monthYearShort",
            translate_vars! { "month" => month.as_str(), "year" => format!("{:02}", day.year() % 100) },
        ),
    )
}

/// Days a game's "added" day keeps its own section; older ones share a month, those of earlier years a year.
const ADDED_DAY_SECTIONS: f64 = 30.0;

/// Sort > Recently added: a store's own dates (Steam's "Date Added to Library") reach back years, so only the recent
/// ones are sectioned by day: then one section a month this year ("October"), one a year before that ("2024").
fn added_bucket(date: DateTime<Local>, now: DateTime<Local>) -> Bucket {
    let days = (now.timestamp_millis() - date.timestamp_millis()) as f64 / 86_400_000.0;
    if days < ADDED_DAY_SECTIONS {
        return day_bucket(date, now);
    }
    let year = date.year();
    if year != now.year() {
        let label = year.to_string();
        return Bucket::new(format!("added-year:{label}"), label.clone(), label);
    }
    let month = month_name(date.month0());
    Bucket::new(
        format!("added-month:{year}-{}", date.month()),
        month.clone(),
        month,
    )
}

/// The Most played sort's bands: least minutes, label, rail label.
const PLAYTIME_BANDS: [(i64, &str, &str); 6] = [
    (100 * 60, "100+ h", "100h+"),
    (50 * 60, "50–100 h", "50h"),
    (20 * 60, "20–50 h", "20h"),
    (10 * 60, "10–20 h", "10h"),
    (5 * 60, "5–10 h", "5h"),
    (60, "1–5 h", "1h"),
];

/// Same as library_view's comparator input: PlayOut's minutes plus the store's.
fn total_playtime(game: &Game) -> i64 {
    game.playtime_minutes + game.store_playtime_minutes.unwrap_or(0)
}

fn playtime_bucket(game: &Game) -> Bucket {
    let minutes = total_playtime(game);
    for (min, label, short) in PLAYTIME_BANDS {
        if minutes >= min {
            return Bucket::new(format!("h:{min}"), label, short);
        }
    }
    if minutes > 0 {
        return Bucket::new("h:under1", t("lib.sections.underOneHour"), "<1h");
    }
    Bucket::new("h:0", t("lib.sections.notPlayed"), "0h")
}

/// The Active Players sort's sections, most players first: 100K+, 10K–100K, 1K–10K, 100–1K, under 100, no one playing
/// (a count of 0) and unknown (no count, last). Labels in the language shown.
fn players_bucket(count: Option<i64>) -> Bucket {
    let (id, label, short) = match count {
        None => ("players:unknown", "lib.sections.activePlayers.unknown", "?"),
        Some(100_000..) => ("players:100k", "lib.sections.activePlayers.k100", "100K+"),
        Some(10_000..) => ("players:10k", "lib.sections.activePlayers.k10", "10K"),
        Some(1_000..) => ("players:1k", "lib.sections.activePlayers.k1", "1K"),
        Some(100..) => ("players:100", "lib.sections.activePlayers.h100", "100"),
        Some(1..) => (
            "players:under100",
            "lib.sections.activePlayers.under100",
            "<100",
        ),
        Some(_) => ("players:none", "lib.sections.activePlayers.none", "0"),
    };
    Bucket::new(id, t(label), short)
}

/// The Reviews sort's sections, best first: one per Filters > Reviews band ("95-100" ... "0-40", the band's lower
/// bound on the rail), then games without a score (last).
fn reviews_bucket(score: Option<f64>) -> Bucket {
    let band = review_band_of(score).and_then(|id| REVIEW_BANDS.iter().find(|b| b.id == id));
    match band {
        Some(band) => Bucket::new(
            format!("reviews:{}", band.id),
            band.label,
            band.min.to_string(),
        ),
        None => Bucket::new("reviews:none", t("lib.sections.noScore"), "?"),
    }
}

/// A level's name in the language shown ("Hard").
fn difficulty_name(level: DifficultyId) -> String {
    t(match level {
        DifficultyLevel::Story => "lib.sections.difficulty.story",
        DifficultyLevel::Easy => "lib.sections.difficulty.easy",
        DifficultyLevel::Medium => "lib.sections.difficulty.medium",
        DifficultyLevel::Hard => "lib.sections.difficulty.hard",
        DifficultyLevel::Impossible => "lib.sections.difficulty.impossible",
    })
}

/// The Difficulty sort's sections: one per level (hardest first), the rail showing the name's first letter, then the
/// N/A (Tools) games (last, "N/A" on the rail).
fn difficulty_bucket(level: EffectiveDifficulty) -> Bucket {
    let id = format!("difficulty:{}", level.as_str());
    let Some(level) = level.level() else {
        return Bucket::new(
            id,
            t("lib.sections.difficulty.tools"),
            t("lib.sections.difficulty.toolsShort"),
        );
    };
    let label = difficulty_name(level);
    let short: String = label.chars().next().unwrap_or('?').to_uppercase().collect();
    Bucket::new(id, label, short)
}

/// The H.L.T.B. sort's sections, shortest first: one per Filters > H.L.T.B. band ("0-3 Hours" ... "100+ Hours", its
/// range on the rail), then the games without a time yet (last; times are looked up while the sort is shown).
fn hltb_bucket(hours: Option<f64>) -> Bucket {
    let band = hltb_bucket_of(hours).and_then(|id| HLTB_BUCKETS.iter().find(|b| b.id == id));
    let Some(band) = band else {
        return Bucket::new("hltb:none", t("lib.sections.noTime"), "?");
    };
    let short = if band.max.is_finite() {
        format!("{}-{}h", band.min, band.max)
    } else {
        format!("{}h+", band.min)
    };
    Bucket::new(format!("hltb:{}", band.id), band.label(), short)
}

/// What the sorts read of a game, each possibly from another copy of the card.
struct Accessors<'a> {
    size_of: &'a SizeOf<'a>,
    release_of: &'a ReleaseOf<'a>,
    players_of: &'a PlayersOf<'a>,
    reviews_of: &'a ReviewsOf<'a>,
    difficulty_of: &'a DifficultyOf<'a>,
    hltb_of: &'a HltbOf<'a>,
}

fn bucket_for(game: &Game, sort: LibrarySort, now: DateTime<Local>, of: &Accessors) -> Bucket {
    match sort {
        LibrarySort::TitleAsc => {
            let letter = letter_of(game);
            Bucket::new(format!("letter:{letter}"), letter, letter)
        }
        LibrarySort::Recent => match parse(game.last_played.as_deref()) {
            Some(played) => day_bucket(played, now),
            None => Bucket::new(
                "never",
                t("lib.sections.neverPlayed"),
                t("lib.sections.never"),
            ),
        },
        LibrarySort::Added => match parse(Some(&game.added_at)) {
            Some(added) => added_bucket(added, now),
            None => Bucket::new("unknown", t("lib.sections.unknown"), "?"),
        },
        LibrarySort::MostPlayed => playtime_bucket(game),
        LibrarySort::Players => players_bucket((of.players_of)(game)),
        LibrarySort::Reviews => reviews_bucket((of.reviews_of)(game).map(|value| value.score)),
        LibrarySort::Difficulty => difficulty_bucket((of.difficulty_of)(game)),
        LibrarySort::Hltb => hltb_bucket((of.hltb_of)(game)),
        LibrarySort::Release => {
            // One section per year ("2024"); games without a release date at the end.
            let year = (of.release_of)(game)
                .and_then(DateTime::<Utc>::from_timestamp_millis)
                .map(|at| at.year().to_string());
            match year {
                Some(year) => Bucket::new(format!("release:{year}"), year.clone(), year),
                None => Bucket::new("release:unknown", t("lib.sections.unknownDate"), "?"),
            }
        }
        LibrarySort::Size => {
            let band = size_bucket_of((of.size_of)(game))
                .and_then(|id| SIZE_BUCKETS.iter().find(|b| b.id == id));
            match band {
                Some(band) => Bucket::new(format!("size:{}", band.id), band.label, band.short),
                None => Bucket::new("size:unknown", t("lib.sections.unknownSize"), "?"),
            }
        }
    }
}

/// The sections of `games` (already sorted by `sort`): contiguous runs covering every index once, in order. An input
/// that is not actually sorted still yields contiguous runs; a bucket seen again later becomes a section of its own
/// with the same label. `now` (default: the current time) decides Today / Yesterday. `playable_first`: the games are in
/// playable-first order (sort_library): the playable part and the not-installed part each get the sort's sections,
/// tagged with their `group` (the part ends at the first game that is not playable). `downloading` (the same ranks the
/// sort used): the leading run of games being downloaded is one Downloads section (group 'downloading') before them.
/// The accessors default to the game's own values, as sort_library's do.
///
/// `games` may be games, `&Game`s or `Rc<Game>`s.
#[allow(clippy::too_many_arguments)]
pub fn library_sections<G: Borrow<Game>>(
    games: &[G],
    sort: LibrarySort,
    now: Option<DateTime<Utc>>,
    size_of: Option<&SizeOf>,
    release_of: Option<&ReleaseOf>,
    playable_first: bool,
    players_of: Option<&PlayersOf>,
    reviews_of: Option<&ReviewsOf>,
    difficulty_of: Option<&DifficultyOf>,
    hltb_of: Option<&HltbOf>,
    downloading: Option<&DownloadRanks>,
) -> Vec<LibrarySection> {
    let now = now
        .or_else(|| DateTime::from_timestamp_millis(rt::date_now()))
        .unwrap_or_default()
        .with_timezone(&Local);
    let of = Accessors {
        size_of: size_of.unwrap_or(&install_size_bytes),
        release_of: release_of.unwrap_or(&release_time),
        players_of: players_of.unwrap_or(&active_players_of),
        reviews_of: reviews_of.unwrap_or(&game_review_of),
        difficulty_of: difficulty_of.unwrap_or(&game_difficulty_of),
        hltb_of: hltb_of.unwrap_or(&hltb_hours),
    };
    if !playable_first {
        return sections_of(games, 0, sort, now, &of, None);
    }
    let k = games
        .iter()
        .take_while(|game| is_downloading_card((*game).borrow(), downloading))
        .count();
    let mut sections = Vec::new();
    if k > 0 {
        sections.push(LibrarySection {
            key: "downloading/".to_string(),
            label: t("lib.sections.downloading"),
            short: downloading_rail(),
            start: 0,
            size: k,
            group: Some(SectionGroup::Downloading),
        });
    }
    let rest = &games[k..];
    let cut = rest
        .iter()
        .position(|game| !is_playable(game.borrow()))
        .unwrap_or(rest.len());
    let (playable, not_installed) = rest.split_at(cut);
    sections.extend(sections_of(
        playable,
        k,
        sort,
        now,
        &of,
        Some(SectionGroup::Playable),
    ));
    sections.extend(sections_of(
        not_installed,
        k + cut,
        sort,
        now,
        &of,
        Some(SectionGroup::NotInstalled),
    ));
    sections
}

fn sections_of<G: Borrow<Game>>(
    games: &[G],
    offset: usize,
    sort: LibrarySort,
    now: DateTime<Local>,
    of: &Accessors,
    group: Option<SectionGroup>,
) -> Vec<LibrarySection> {
    let mut sections: Vec<LibrarySection> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    let prefix = if group == Some(SectionGroup::NotInstalled) {
        "uninstalled/"
    } else {
        ""
    };
    let mut current: Option<String> = None;
    for (index, game) in games.iter().enumerate() {
        let bucket = bucket_for(game.borrow(), sort, now, of);
        if current.as_ref() == Some(&bucket.id) {
            if let Some(section) = sections.last_mut() {
                section.size += 1;
            }
            continue;
        }
        let count = seen.entry(bucket.id.clone()).or_insert(0);
        *count += 1;
        let key = if *count == 1 {
            format!("{prefix}{}", bucket.id)
        } else {
            format!("{prefix}{}~{count}", bucket.id)
        };
        sections.push(LibrarySection {
            key,
            label: bucket.label,
            short: bucket.short,
            start: offset + index,
            size: 1,
            group,
        });
        current = Some(bucket.id);
    }
    sections
}

/// The index of the section containing game `index` (binary search over starts). An index before the first section
/// gives 0, one past the last gives the last section; None when there are no sections (the original's -1).
pub fn section_index_at(sections: &[LibrarySection], index: usize) -> Option<usize> {
    if sections.is_empty() {
        return None;
    }
    Some(
        sections
            .partition_point(|section| section.start <= index)
            .saturating_sub(1),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RailEntry {
    pub label: String,
    /// The game index to scroll to; None when no game falls in that entry (a missing letter).
    pub target: Option<usize>,
}

/// The index of the first section of the not-installed part when a playable-first list has both parts (a Downloads
/// section alone does not make a playable part); else None.
fn not_installed_start(sections: &[LibrarySection]) -> Option<usize> {
    let has_playable = sections
        .iter()
        .any(|section| section.group == Some(SectionGroup::Playable));
    sections
        .iter()
        .position(|section| section.group == Some(SectionGroup::NotInstalled))
        .filter(|index| *index > 0 && has_playable)
}

/// The first game of each label in `sections`, a Downloads section left out.
fn label_starts(sections: &[LibrarySection]) -> HashMap<&str, usize> {
    let mut starts = HashMap::new();
    for section in sections {
        if section.group != Some(SectionGroup::Downloading) {
            starts
                .entry(section.label.as_str())
                .or_insert(section.start);
        }
    }
    starts
}

/// `entries` evenly down-sampled to at most `limit`, keeping the first and last.
fn sample(entries: &[RailEntry], limit: usize) -> Vec<RailEntry> {
    if entries.len() <= limit {
        return entries.to_vec();
    }
    match limit {
        0 => Vec::new(),
        1 => vec![entries[0].clone()],
        _ => (0..limit)
            .map(|i| {
                let at = (i * (entries.len() - 1)) as f64 / (limit - 1) as f64;
                entries[at.round() as usize].clone()
            })
            .collect(),
    }
}

/// The right-side scroll rail. Title sorts always show all 27 entries in display order ('#' sorts before letters: '#',
/// A..Z ascending, Z..A, '#' reversed), missing letters without a target. Other sorts show the sections' short labels,
/// evenly down-sampled to at most `max` (default 27) entries, keeping the first and last.
///
/// A playable-first list with both parts (sections tagged `group`): title sorts jump to a letter within the part
/// `current` (the section at the top of the view, [`section_index_at`]; default the first) is in, else to the other
/// part's, and end with one more entry that jumps to the other part ("Not inst" from the playable part, "Play" back).
/// Other sorts label the first not-installed section "Not inst" and keep it, sharing the `max` entries between the two
/// parts.
///
/// A Downloads section at the top (group 'downloading') is the rail's first entry ("DL") in every sort; title sorts
/// leave it out of the letters, and their "Play" entry jumps to the first playable section.
pub fn rail_entries(
    sections: &[LibrarySection],
    sort: LibrarySort,
    max: Option<usize>,
    reversed: bool,
    current: Option<usize>,
) -> Vec<RailEntry> {
    let limit = max.unwrap_or(27);
    let current = current.unwrap_or(0);
    let boundary = not_installed_start(sections);
    if sort == LibrarySort::TitleAsc {
        let in_rest = boundary.is_some_and(|boundary| current >= boundary);
        let (above, below) = sections.split_at(boundary.unwrap_or(sections.len()));
        let (here, there) = if in_rest {
            (below, above)
        } else {
            (above, below)
        };
        let starts = label_starts(here);
        let others = label_starts(there);
        let mut order: Vec<&str> = vec![BEFORE_LETTERS];
        order.extend(LETTERS);
        // '…' (other scripts, after Z) only when some title has it: most libraries never do.
        if starts.contains_key(OTHER_SCRIPTS) || others.contains_key(OTHER_SCRIPTS) {
            order.push(OTHER_SCRIPTS);
        }
        if reversed {
            order.reverse();
        }
        let mut entries = Vec::new();
        if let Some(downloads) = sections
            .first()
            .filter(|section| section.group == Some(SectionGroup::Downloading))
        {
            entries.push(RailEntry {
                label: downloading_rail(),
                target: Some(downloads.start),
            });
        }
        entries.extend(order.into_iter().map(|label| RailEntry {
            label: label.to_string(),
            target: starts.get(label).or_else(|| others.get(label)).copied(),
        }));
        if let Some(boundary) = boundary {
            entries.push(if in_rest {
                let playable = sections
                    .iter()
                    .find(|section| section.group == Some(SectionGroup::Playable))
                    .unwrap_or(&sections[0]);
                RailEntry {
                    label: playable_rail(),
                    target: Some(playable.start),
                }
            } else {
                RailEntry {
                    label: not_installed_rail(),
                    target: Some(sections[boundary].start),
                }
            });
        }
        return entries;
    }
    let all: Vec<RailEntry> = sections
        .iter()
        .enumerate()
        .map(|(i, section)| RailEntry {
            label: if Some(i) == boundary {
                not_installed_rail()
            } else if section.group == Some(SectionGroup::Downloading) {
                downloading_rail()
            } else {
                section.short.clone()
            },
            target: Some(section.start),
        })
        .collect();
    let Some(boundary) = boundary.filter(|_| all.len() > limit && limit >= 2) else {
        return sample(&all, limit);
    };
    // Each part gets a share of the entries (at least one), so the "Not inst" entry is always kept.
    let share = ((limit * boundary) as f64 / all.len() as f64).round() as usize;
    let head = share.max(1).min(limit - 1);
    let (above, below) = all.split_at(boundary);
    let mut entries = sample(above, head);
    entries.extend(sample(below, limit - head));
    entries
}
