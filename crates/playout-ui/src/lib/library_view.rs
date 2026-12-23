//! Pure selectors of the Library view (screens/library): tabs, filters and sort orders. They never touch stores or the
//! API; the ui store (state/ui.rs) holds the filter values they are called with.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;
use playout_shared::difficulty::{
    picked_difficulty, tag_difficulty, DifficultyId, EffectiveDifficulty, DEFAULT_DIFFICULTY,
    DIFFICULTY_IDS,
};
use playout_shared::genres::game_genres;
use playout_shared::js_date::date_parse_ms;
use playout_shared::recomp_play::playable_here;
use playout_shared::types::{Game, LibrarySortId, LibraryTabFilters, Platform};
use unicode_normalization::UnicodeNormalization;

use super::format::intl::{is_js_whitespace, js_trim};
use super::hltb::hltb_hours;
use super::install_size::install_size_bytes;
use super::library::{compare_by_title, display_title, PlatformGroup};
use super::library_tabs::TabNamePart;
use super::platforms::{base_collator, locale_compare};
use super::release_eras::release_time;
use super::reviews::{review_value_of, ReviewValue};
use super::steam_tags::has_tag_filter;
use crate::i18n::{current_language, t};

/// The Settings tab id: the first tab of the strip, left of All Games, holding the Settings menu
/// (screens/library/settings_tab.rs). Not a platform tab: it never counts towards MAX_PLATFORM_TABS and shows no
/// header, search or grid.
pub const LIBRARY_SETTINGS_TAB: &str = "settings";

/// The All Games tab id; every other tab id but LIBRARY_SETTINGS_TAB and LIBRARY_OTHER_TAB is a platform id.
pub const LIBRARY_ALL_TAB: &str = "all";

/// The Other tab id: the platforms that did not get a tab of their own (LibraryTab.platform_ids).
pub const LIBRARY_OTHER_TAB: &str = "other";

/// Most platforms with a tab of their own. With more platform groups than this plus one, the strip shows the
/// MAX_PLATFORM_TABS largest groups and folds the rest into Other: eight tabs at most (Settings, All Games, five
/// platforms, Other), so the band never overflows at 1080p (the reference strip spans ~800u).
pub const MAX_PLATFORM_TABS: usize = 5;

/// Most choices the Filters menu holds at once (genres, tags, stores, release dates, size and time bands, Hidden and
/// Favorites).
pub const MAX_FILTER_CHOICES: usize = 6;

/// How many choices the Filters menu holds: Platform's systems and its stores one each when any is picked, every
/// genre, tag, store, release date, size and time band picked, Hidden, Favorites, and every developer and publisher a
/// game page added (the pill's number; any of them shows Clear filters). Developers and publishers do not count toward
/// MAX_FILTER_CHOICES: limited_choice_count.
pub fn filter_choice_count(filters: &FilterChoiceInput) -> usize {
    limited_choice_count(filters) + filters.developers.len() + filters.publishers.len()
}

/// The choices that count toward MAX_FILTER_CHOICES: filter_choice_count without a game page's developers and
/// publishers.
pub fn limited_choice_count(filters: &FilterChoiceInput) -> usize {
    // Platform's systems and stores say what the tab is about (a migrated Other tab holds every system folded into
    // it): each counts as one choice however many are picked, so the other filters stay open on such a tab.
    filters.platforms.len().min(1)
        + filters.genres.len()
        + filters.tags.len()
        + filters.stores.len().min(1)
        + filters.eras.len()
        + filters.sizes.len()
        + filters.hltb.len()
        + filters.difficulty.len()
        + filters.reviews.len()
        + filters.controls.len()
        + filters.players.len()
        + filters.online.len()
        + usize::from(filters.hidden)
        + usize::from(filters.favorites)
        + usize::from(filters.recomp)
        + filters.custom.len()
}

/// The filters filter_choice_count counts. A list left out (`..Default::default()`) is an empty one.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FilterChoiceInput<'a> {
    pub platforms: &'a [String],
    pub genres: &'a [String],
    pub tags: &'a [String],
    pub stores: &'a [String],
    pub eras: &'a [String],
    pub sizes: &'a [String],
    pub hltb: &'a [String],
    pub difficulty: &'a [String],
    pub reviews: &'a [String],
    pub controls: &'a [String],
    pub players: &'a [String],
    pub online: &'a [String],
    pub hidden: bool,
    pub favorites: bool,
    pub recomp: bool,
    pub developers: &'a [String],
    pub publishers: &'a [String],
    /// Filters > Custom: the user's filters picked.
    pub custom: &'a [String],
}

impl<'a> From<&'a LibraryTabFilters> for FilterChoiceInput<'a> {
    fn from(filters: &'a LibraryTabFilters) -> Self {
        FilterChoiceInput {
            platforms: &filters.platforms,
            genres: &filters.genres,
            tags: &filters.tags,
            stores: &filters.stores,
            eras: &filters.eras,
            sizes: &filters.sizes,
            hltb: &filters.hltb,
            difficulty: filters.difficulty.as_deref().unwrap_or_default(),
            reviews: filters.reviews.as_deref().unwrap_or_default(),
            controls: &filters.controls,
            players: &filters.players,
            online: &filters.online,
            hidden: filters.hidden,
            favorites: filters.favorites,
            recomp: filters.recomp,
            developers: filters.developers.as_deref().unwrap_or_default(),
            publishers: filters.publishers.as_deref().unwrap_or_default(),
            custom: filters.custom.as_deref().unwrap_or_default(),
        }
    }
}

/// A choice picked again is turned off; a new one is added (in the order picked).
pub fn toggle_choice(list: &[String], value: &str) -> Vec<String> {
    if list.iter().any(|v| v == value) {
        list.iter().filter(|v| *v != value).cloned().collect()
    } else {
        list.iter()
            .cloned()
            .chain(std::iter::once(value.to_string()))
            .collect()
    }
}

/// A sort order in its own direction (the down arrow in the Sort menu): A to Z, most recent, most played, most players
/// online, best reviewed, largest, hardest, shortest to beat first. Picking the same order again reverses it
/// (LibraryFilters.sort_reversed): Z to A ending with '#', oldest, least played, fewest players, worst reviewed,
/// smallest, easiest, longest to beat first.
pub type LibrarySort = LibrarySortId;

/// One of `LIBRARY_SORT_OPTIONS`: a sort order whose name is read in the language shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LibrarySortEntry {
    pub value: LibrarySort,
    label_key: &'static str,
}

impl LibrarySortEntry {
    /// "Recently Added", in the language shown.
    pub fn label(&self) -> String {
        t(self.label_key)
    }
}

const fn sort_entry(value: LibrarySort, label_key: &'static str) -> LibrarySortEntry {
    LibrarySortEntry { value, label_key }
}

/// The sort orders; labels are read in the language shown. The menu shows them alphabetically (library_sort_options).
pub const LIBRARY_SORT_OPTIONS: &[LibrarySortEntry] = &[
    sort_entry(LibrarySort::TitleAsc, "lib.view.sort.title"),
    sort_entry(LibrarySort::Recent, "lib.view.sort.recent"),
    sort_entry(LibrarySort::MostPlayed, "lib.view.sort.mostPlayed"),
    sort_entry(LibrarySort::Players, "lib.view.sort.players"),
    sort_entry(LibrarySort::Reviews, "lib.view.sort.reviews"),
    sort_entry(LibrarySort::Added, "lib.view.sort.added"),
    sort_entry(LibrarySort::Release, "lib.view.sort.release"),
    sort_entry(LibrarySort::Size, "lib.view.sort.size"),
    sort_entry(LibrarySort::Difficulty, "lib.view.sort.difficulty"),
    sort_entry(LibrarySort::Hltb, "lib.view.sort.hltb"),
];

/// A sort order and its name, as the Sort menu shows it (library_sort_options).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibrarySortOption {
    pub value: LibrarySort,
    pub label: String,
}

/// The Sort menu's options as the menu shows them: alphabetical by their label in the language shown (case and accents
/// ignored), so Spanish is in Spanish order too. Build it when the menu is drawn (it reads the language then).
/// `language`: default, the language shown.
pub fn library_sort_options(language: Option<&str>) -> Vec<LibrarySortOption> {
    let language = language.map_or_else(current_language, str::to_string);
    let collator = base_collator(Some(&language));
    let mut options: Vec<LibrarySortOption> = LIBRARY_SORT_OPTIONS
        .iter()
        .map(|o| LibrarySortOption {
            value: o.value,
            label: o.label(),
        })
        .collect();
    options.sort_by(|a, b| collator.compare(&a.label, &b.label));
    options
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LibraryTab {
    /// LIBRARY_SETTINGS_TAB, LIBRARY_ALL_TAB, LIBRARY_OTHER_TAB or a platform id.
    pub id: String,
    pub label: String,
    pub platform: Option<Platform>,
    /// The Other tab only: the platform ids folded into it.
    pub platform_ids: Option<Vec<String>>,
    /// A user's tab (lib/library_tabs.rs strip_tabs): its active choices, one list per filter (tab_name_groups), which
    /// the strip draws as icons while Settings > Library "Icons for tabs" is on; [] for All Games.
    pub groups: Option<Vec<Vec<TabNamePart>>>,
}

/// A name without its trailing parenthetical (`name.replace(/\s*\([^)]*\)\s*$/, '').trim()`).
fn without_trailing_parenthetical(name: &str) -> &str {
    let stripped = name
        .trim_end_matches(is_js_whitespace)
        .strip_suffix(')')
        // The first "(" after which no other ")" comes, as the pattern takes the longest such part.
        .and_then(|inner| {
            let from = inner.rfind(')').map_or(0, |at| at + 1);
            inner[from..].find('(').map(|at| &inner[..from + at])
        });
    js_trim(stripped.unwrap_or(name))
}

/// The tab strip label of a platform: its short name when it has one ('SNES', 'Epic'), else its name without a trailing
/// parenthetical ('Nintendo SNES (Super Nintendo)' -> 'Nintendo SNES'). Short labels keep the strip within the
/// reference's ~800u before it has to scroll.
pub fn tab_label(platform: &Platform) -> String {
    let short = js_trim(platform.short_name.as_deref().unwrap_or_default());
    if !short.is_empty() {
        return short.to_string();
    }
    let stripped = without_trailing_parenthetical(&platform.name);
    if stripped.is_empty() {
        platform.name.clone()
    } else {
        stripped.to_string()
    }
}

/// 'Settings', 'All Games', then one tab per platform group, in group (platform sortOrder) order. With more than
/// MAX_PLATFORM_TABS + 1 groups, only the MAX_PLATFORM_TABS groups with the most games keep a tab (ties go to the
/// earlier group) and the rest are folded into a trailing Other tab.
pub fn library_tabs(groups: &[PlatformGroup]) -> Vec<LibraryTab> {
    let mut tabs = vec![
        LibraryTab {
            id: LIBRARY_SETTINGS_TAB.to_string(),
            label: t("lib.tabs.settings"),
            ..Default::default()
        },
        LibraryTab {
            id: LIBRARY_ALL_TAB.to_string(),
            label: t("lib.tabs.allGames"),
            ..Default::default()
        },
    ];
    let mut own: Vec<&PlatformGroup> = groups.iter().collect();
    let mut folded: Vec<&PlatformGroup> = Vec::new();
    if groups.len() > MAX_PLATFORM_TABS + 1 {
        let mut largest: Vec<usize> = (0..groups.len()).collect();
        // Stable: of two groups with as many games, the earlier one first.
        largest.sort_by_key(|index| std::cmp::Reverse(groups[*index].games.len()));
        let kept = &largest[..MAX_PLATFORM_TABS];
        own.clear();
        for (index, group) in groups.iter().enumerate() {
            if kept.contains(&index) {
                own.push(group);
            } else {
                folded.push(group);
            }
        }
    }
    for group in own {
        tabs.push(LibraryTab {
            id: group.platform.id.clone(),
            label: tab_label(&group.platform),
            platform: Some(group.platform.clone()),
            ..Default::default()
        });
    }
    if !folded.is_empty() {
        tabs.push(LibraryTab {
            id: LIBRARY_OTHER_TAB.to_string(),
            label: t("lib.view.other"),
            platform_ids: Some(folded.iter().map(|g| g.platform.id.clone()).collect()),
            ..Default::default()
        });
    }
    tabs
}

/// The tab `delta` steps from `current` in `tabs`, wrapping around the ends (LB on the first tab, Settings, goes to the
/// last; RB on the last goes to Settings). An unknown `current` counts as the first tab.
pub fn step_tab(tabs: &[LibraryTab], current: &str, delta: i32) -> String {
    if tabs.is_empty() {
        return current.to_string();
    }
    let index = tabs.iter().position(|tab| tab.id == current).unwrap_or(0);
    let next = (index as i64 + i64::from(delta)).rem_euclid(tabs.len() as i64);
    tabs[next as usize].id.clone()
}

/// Every genre present in `games`, trimmed, de-duplicated case-insensitively and sorted.
pub fn library_genres(games: &[Game]) -> Vec<String> {
    let mut seen: IndexMap<String, String> = IndexMap::new();
    for game in games {
        for genre in game_genres(game) {
            let trimmed = js_trim(&genre);
            if trimmed.is_empty() {
                continue;
            }
            seen.entry(trimmed.to_lowercase())
                .or_insert_with(|| trimmed.to_string());
        }
    }
    let mut genres: Vec<String> = seen.into_values().collect();
    genres.sort_by(|a, b| locale_compare(a, b));
    genres
}

/// Lower case, without accents.
fn normalize(text: &str) -> String {
    text.to_lowercase()
        .nfd()
        .filter(|c| !('\u{0300}'..='\u{036f}').contains(c))
        .collect()
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LibraryFilterInput {
    /// LIBRARY_ALL_TAB, LIBRARY_OTHER_TAB or a platform id (the Settings tab has no games to filter).
    pub tab: String,
    /// The platform ids of the Other tab (LibraryTab.platform_ids); nothing matches that tab without them.
    pub folded: Option<Vec<String>>,
    pub query: String,
    /// The genres a game must have one of (case-insensitive); empty = any genre.
    pub genres: Vec<String>,
    /// Filters > Tags: the TAG_FILTERS ids a game must have one of (lib/steam_tags.rs); empty or absent = any.
    pub tags: Option<Vec<String>>,
    /// Filters > Platform, below the line: the stores (source ids) a game must be from one of; empty or absent = any.
    pub stores: Option<Vec<String>>,
}

/// The games of a tab (a platform, or any of the folded platforms for Other) that match the query (every word found in
/// the title, a genre, a Steam tag or a developer, case- and accent-insensitive) and the genres (any one of them,
/// case-insensitive) the tags and the stores (any one of each). Order is preserved.
pub fn filter_library(games: &[Game], filters: &LibraryFilterInput) -> Vec<Game> {
    let query = normalize(&filters.query);
    let words: Vec<&str> = query
        .split(is_js_whitespace)
        .filter(|word| !word.is_empty())
        .collect();
    let wanted: HashSet<String> = filters
        .genres
        .iter()
        .map(|g| js_trim(g).to_lowercase())
        .collect();
    let folded = filters.folded.as_deref().unwrap_or_default();
    let tags = filters.tags.as_deref().unwrap_or_default();
    let stores = filters.stores.as_deref().unwrap_or_default();
    let matches = |game: &Game| -> bool {
        if filters.tab == LIBRARY_OTHER_TAB {
            if !folded.contains(&game.platform_id) {
                return false;
            }
        } else if filters.tab != LIBRARY_ALL_TAB && game.platform_id != filters.tab {
            return false;
        }
        let genres = game_genres(game);
        if !wanted.is_empty()
            && !genres
                .iter()
                .any(|g| wanted.contains(&js_trim(g).to_lowercase()))
        {
            return false;
        }
        if !tags.is_empty() && !has_tag_filter(game, tags) {
            return false;
        }
        if !stores.is_empty() && !stores.iter().any(|s| s == game.source.as_str()) {
            return false;
        }
        if words.is_empty() {
            return true;
        }
        let mut haystacks = vec![normalize(&display_title(game)), normalize(&game.title)];
        haystacks.extend(genres.iter().map(|g| normalize(g)));
        if let Some(steam_tags) = &game.metadata.steam_tags {
            haystacks.extend(steam_tags.tags.iter().map(|t| normalize(t)));
        }
        haystacks.extend(
            game.metadata
                .developers
                .iter()
                .flatten()
                .map(|d| normalize(d)),
        );
        words
            .iter()
            .all(|w| haystacks.iter().any(|h| h.contains(w)))
    };
    games.iter().filter(|game| matches(game)).cloned().collect()
}

fn time(iso: Option<&str>) -> i64 {
    iso.and_then(date_parse_ms).unwrap_or(0)
}

fn total_playtime(game: &Game) -> i64 {
    game.playtime_minutes + game.store_playtime_minutes.unwrap_or(0)
}

/// A game's size for the Install size sort; the Library passes one that also looks at the card's other copies.
pub type SizeOf<'a> = dyn Fn(&Game) -> Option<i64> + 'a;

/// When a game came out, for the Release Date sort (lib/release_eras.rs release_time); the Library's looks at copies
/// too.
pub type ReleaseOf<'a> = dyn Fn(&Game) -> Option<i64> + 'a;

/// A game's players online now for the Active Players sort; the Library's looks at the card's other copies too.
pub type PlayersOf<'a> = dyn Fn(&Game) -> Option<i64> + 'a;

/// A game's level for the Difficulty sort; the Library's looks at the card's other copies too (game_difficulty_of).
pub type DifficultyOf<'a> = dyn Fn(&Game) -> EffectiveDifficulty + 'a;

/// A game's level as Filters > Difficulty sees it (shared difficulty): the user's or the cloud's pick, else the level a
/// Steam tag gives it (or N/A (Tools) for a Utilities game), else Medium. The Library passes one that looks at the
/// card's other copies the way the filter does (lib/library_filter.rs difficulty_of_group).
pub fn game_difficulty_of(game: &Game) -> EffectiveDifficulty {
    picked_difficulty(game)
        .map(EffectiveDifficulty::from)
        .or_else(|| tag_difficulty(game).map(|rule| rule.level))
        .unwrap_or_else(|| DEFAULT_DIFFICULTY.into())
}

/// Hardest first: Impossible 0 ... Story 4. N/A (Tools) is no level: the Difficulty sort keeps it last both ways.
fn hardest_rank(level: DifficultyId) -> usize {
    DIFFICULTY_IDS
        .iter()
        .rev()
        .position(|id| *id == level)
        .unwrap_or(DIFFICULTY_IDS.len())
}

/// The Difficulty sort: hardest first (easiest first when `easiest_first`), alphabetical within a level, the N/A (Tools)
/// games after every level either way (alphabetical among themselves).
fn by_difficulty(of: &DifficultyOf, easiest_first: bool, a: &Game, b: &Game) -> Ordering {
    let by_level = match (of(a).level(), of(b).level()) {
        (Some(la), Some(lb)) => {
            let hardest_first = hardest_rank(la).cmp(&hardest_rank(lb));
            if easiest_first {
                hardest_first.reverse()
            } else {
                hardest_first
            }
        }
        (la, lb) => la.is_none().cmp(&lb.is_none()),
    };
    by_level.then_with(|| compare_by_title(a, b))
}

/// The players online now (the Active Players sort): SteamCharts' latest count or Steam's own, whichever is newer (the
/// core's scrapers/active_players, refreshed while that sort is shown). `None`: no count (not a Steam game, not read
/// yet, or a game SteamCharts does not track).
pub fn active_players_of(game: &Game) -> Option<i64> {
    let count = game.metadata.current_players.as_ref()?.count;
    (count >= 0).then_some(count)
}

/// A game's HowLongToBeat time in hours for the H.L.T.B. sort (lib/hltb.rs hltb_hours, the H.L.T.B. filter's time); the
/// Library's looks at the card's other copies too (lib/library_filter.rs hltb_of_group). `None`: no time (not looked up
/// yet, or HLTB has none).
pub type HltbOf<'a> = dyn Fn(&Game) -> Option<f64> + 'a;

/// The known values by `compare`, the unknown ones after every known one; alphabetical on a tie.
fn known_values_first<T>(
    va: Option<T>,
    vb: Option<T>,
    compare: impl Fn(&T, &T) -> Ordering,
    a: &Game,
    b: &Game,
) -> Ordering {
    match (&va, &vb) {
        (Some(va), Some(vb)) => compare(va, vb),
        _ => va.is_none().cmp(&vb.is_none()),
    }
    .then_with(|| compare_by_title(a, b))
}

/// Shortest first, alphabetical on a tie; games without a time after every timed one.
fn shortest_first(of: &HltbOf, a: &Game, b: &Game) -> Ordering {
    known_values_first(of(a), of(b), f64::total_cmp, a, b)
}

/// A game's review score (and its review count) for the Reviews sort; the Library's looks at the card's other copies
/// too.
pub type ReviewsOf<'a> = dyn Fn(&Game) -> Option<ReviewValue> + 'a;

/// The review score a game page shows, with its review count (lib/reviews.rs review_value_of), for the Reviews sort.
pub fn game_review_of(game: &Game) -> Option<ReviewValue> {
    review_value_of(&game.metadata)
}

/// Best reviewed first: the highest score, then (same score) the most reviews, then alphabetical; games without a score
/// after every scored one (sorted_by keeps them last when reversed too).
fn best_reviewed_first(of: &ReviewsOf, a: &Game, b: &Game) -> Ordering {
    known_values_first(
        of(a),
        of(b),
        |va, vb| {
            vb.score
                .total_cmp(&va.score)
                .then_with(|| vb.count.cmp(&va.count))
        },
        a,
        b,
    )
}

/// Newest (or largest) first, with unknown values after every known one.
fn known_first(of: &dyn Fn(&Game) -> Option<i64>, a: &Game, b: &Game) -> Ordering {
    known_values_first(of(a), of(b), |va, vb| vb.cmp(va), a, b)
}

/// What the sorts read of a game: each the caller's (one that looks at the card's other copies) or the game's own.
#[derive(Clone, Copy)]
struct Readers<'a> {
    size_of: &'a SizeOf<'a>,
    release_of: &'a ReleaseOf<'a>,
    players_of: &'a PlayersOf<'a>,
    reviews_of: &'a ReviewsOf<'a>,
    difficulty_of: &'a DifficultyOf<'a>,
    hltb_of: &'a HltbOf<'a>,
}

impl<'a> Readers<'a> {
    fn new(
        size_of: Option<&'a SizeOf<'a>>,
        release_of: Option<&'a ReleaseOf<'a>>,
        players_of: Option<&'a PlayersOf<'a>>,
        reviews_of: Option<&'a ReviewsOf<'a>>,
        difficulty_of: Option<&'a DifficultyOf<'a>>,
        hltb_of: Option<&'a HltbOf<'a>>,
    ) -> Self {
        Readers {
            size_of: size_of.unwrap_or(&install_size_bytes),
            release_of: release_of.unwrap_or(&release_time),
            players_of: players_of.unwrap_or(&active_players_of),
            reviews_of: reviews_of.unwrap_or(&game_review_of),
            difficulty_of: difficulty_of.unwrap_or(&game_difficulty_of),
            hltb_of: hltb_of.unwrap_or(&hltb_hours),
        }
    }

    fn compare(&self, sort: LibrarySort, a: &Game, b: &Game) -> Ordering {
        match sort {
            LibrarySort::Recent => time(b.last_played.as_deref())
                .cmp(&time(a.last_played.as_deref()))
                .then_with(|| compare_by_title(a, b)),
            LibrarySort::TitleAsc => compare_by_title(a, b),
            LibrarySort::MostPlayed => total_playtime(b)
                .cmp(&total_playtime(a))
                .then_with(|| compare_by_title(a, b)),
            LibrarySort::Added => time(Some(&b.added_at))
                .cmp(&time(Some(&a.added_at)))
                .then_with(|| compare_by_title(a, b)),
            // Newest first; games without a release date after every dated one (kept last when reversed too).
            LibrarySort::Release => known_first(self.release_of, a, b),
            // Largest first; games of unknown size after every known one (sort_library keeps them last when reversed).
            LibrarySort::Size => known_first(self.size_of, a, b),
            // Most players first; games without a count after every counted one (kept last when reversed too).
            LibrarySort::Players => known_first(self.players_of, a, b),
            // Highest score first (more reviews first on a tie); games without a score last (kept last when reversed
            // too).
            LibrarySort::Reviews => best_reviewed_first(self.reviews_of, a, b),
            // Hardest first (Impossible ... Story), alphabetical within a level (reversed: Story first, still A to Z);
            // N/A (Tools) last (kept last when reversed too).
            LibrarySort::Difficulty => by_difficulty(self.difficulty_of, false, a, b),
            // Shortest first, alphabetical on a tie; games without a time last (kept last when reversed too).
            LibrarySort::Hltb => shortest_first(self.hltb_of, a, b),
        }
    }
}

/// Comparator for a sort order; every order falls back to the alphabetical comparator so results are stable. A reader
/// left out (`None`) reads the game itself.
pub fn library_comparator<'a>(
    sort: LibrarySort,
    size_of: Option<&'a SizeOf<'a>>,
    release_of: Option<&'a ReleaseOf<'a>>,
    players_of: Option<&'a PlayersOf<'a>>,
    reviews_of: Option<&'a ReviewsOf<'a>>,
    difficulty_of: Option<&'a DifficultyOf<'a>>,
    hltb_of: Option<&'a HltbOf<'a>>,
) -> impl Fn(&Game, &Game) -> Ordering + 'a {
    let readers = Readers::new(
        size_of,
        release_of,
        players_of,
        reviews_of,
        difficulty_of,
        hltb_of,
    );
    move |a, b| readers.compare(sort, a, b)
}

/// Whether a card is playable on this PC now, for the Library's playable-first button: installed here (what the old
/// Playable First sort put first). A host's game (installed false until downloaded) is not.
pub fn is_playable(game: &Game) -> bool {
    // A ROM game whose file is gone but whose recompilation is installed plays it (shared recomp_play).
    playable_here(game)
}

/// The games being downloaded (state/downloads.rs downloading_ids) by card id, each with its place in the Downloads
/// part (0 = first: the active download, then the paused ones, then the waiting queue in queue order).
pub type DownloadRanks = HashMap<String, usize>;

/// A card in the Downloads part of a playable-first list: being downloaded and not playable here yet.
pub fn is_downloading_card(game: &Game, downloading: Option<&DownloadRanks>) -> bool {
    downloading.is_some_and(|ranks| ranks.contains_key(&game.id)) && !is_playable(game)
}

/// `games` in playable-first order: the games being downloaded (`downloading`, in its order), then the playable ones
/// (is_playable), then the rest, the last two parts keeping the sort's order. A playable game in `downloading` (a store
/// install that just finished) stays with the playable ones. The input is not changed.
pub fn playable_first_order(games: &[Game], downloading: Option<&DownloadRanks>) -> Vec<Game> {
    playable_first(games.iter().collect(), downloading)
        .into_iter()
        .cloned()
        .collect()
}

fn playable_first<'g>(games: Vec<&'g Game>, downloading: Option<&DownloadRanks>) -> Vec<&'g Game> {
    let mut active: Vec<&Game> = Vec::new();
    let mut playable: Vec<&Game> = Vec::new();
    let mut rest: Vec<&Game> = Vec::new();
    for game in games {
        if is_downloading_card(game, downloading) {
            active.push(game);
        } else if is_playable(game) {
            playable.push(game);
        } else {
            rest.push(game);
        }
    }
    active.sort_by_key(|game| {
        downloading
            .and_then(|ranks| ranks.get(&game.id))
            .copied()
            .unwrap_or(0)
    });
    active.append(&mut playable);
    active.append(&mut rest);
    active
}

/// A sorted copy of `games`; `reversed` (default false) turns the whole order around. Games of unknown size (Install
/// size), without a release date (Release Date), without a player count (Active Players), without a review score
/// (Reviews) or without a HowLongToBeat time (H.L.T.B.) stay last either way (alphabetical among themselves): reversed
/// means smallest, oldest, fewest players, lowest score or longest first, not unknown first. `playable_first` (default
/// false; the Library's playable-first button) puts the playable games (is_playable) before the rest, each part in the
/// sort's own order and direction, unknown values last within it; the games being downloaded (`downloading`, used only
/// with `playable_first`) come before both, in the queue's order. A reader left out (`None`) reads the game itself.
#[allow(clippy::too_many_arguments)]
pub fn sort_library(
    games: &[Game],
    sort: LibrarySort,
    reversed: impl Into<Option<bool>>,
    size_of: Option<&SizeOf>,
    release_of: Option<&ReleaseOf>,
    playable_first_on: impl Into<Option<bool>>,
    players_of: Option<&PlayersOf>,
    reviews_of: Option<&ReviewsOf>,
    difficulty_of: Option<&DifficultyOf>,
    hltb_of: Option<&HltbOf>,
    downloading: Option<&DownloadRanks>,
) -> Vec<Game> {
    let readers = Readers::new(
        size_of,
        release_of,
        players_of,
        reviews_of,
        difficulty_of,
        hltb_of,
    );
    let mut sorted = sorted_by(games, sort, reversed.into().unwrap_or(false), &readers);
    if playable_first_on.into().unwrap_or(false) {
        sorted = playable_first(sorted, downloading);
    }
    sorted.into_iter().cloned().collect()
}

/// `games` sorted: the ones `known` holds for by `compare`, then the rest A to Z.
fn known_then_title<'g>(
    games: Vec<&'g Game>,
    known: impl Fn(&Game) -> bool,
    compare: impl Fn(&Game, &Game) -> Ordering,
) -> Vec<&'g Game> {
    let (mut sorted, mut unknown): (Vec<&Game>, Vec<&Game>) =
        games.into_iter().partition(|game| known(game));
    sorted.sort_by(|a, b| compare(a, b));
    unknown.sort_by(|a, b| compare_by_title(a, b));
    sorted.append(&mut unknown);
    sorted
}

fn sorted_by<'g>(
    games: &'g [Game],
    sort: LibrarySort,
    reversed: bool,
    readers: &Readers,
) -> Vec<&'g Game> {
    let mut sorted: Vec<&Game> = games.iter().collect();
    if !reversed {
        sorted.sort_by(|a, b| readers.compare(sort, a, b));
        return sorted;
    }
    let backwards = |a: &Game, b: &Game| readers.compare(sort, b, a);
    match sort {
        // Easiest first, each level still alphabetical; N/A (Tools) games stay last (alphabetical).
        LibrarySort::Difficulty => {
            sorted.sort_by(|a, b| by_difficulty(readers.difficulty_of, true, a, b));
            sorted
        }
        // Longest first, still alphabetical on a tie; games without a time stay last (alphabetical).
        LibrarySort::Hltb => {
            let of = readers.hltb_of;
            known_then_title(
                sorted,
                |g| of(g).is_some(),
                |a, b| known_values_first(of(a), of(b), |va, vb| vb.total_cmp(va), a, b),
            )
        }
        LibrarySort::Size => {
            known_then_title(sorted, |g| (readers.size_of)(g).is_some(), backwards)
        }
        LibrarySort::Release => {
            known_then_title(sorted, |g| (readers.release_of)(g).is_some(), backwards)
        }
        LibrarySort::Players => {
            known_then_title(sorted, |g| (readers.players_of)(g).is_some(), backwards)
        }
        LibrarySort::Reviews => {
            known_then_title(sorted, |g| (readers.reviews_of)(g).is_some(), backwards)
        }
        LibrarySort::TitleAsc
        | LibrarySort::Recent
        | LibrarySort::MostPlayed
        | LibrarySort::Added => {
            sorted.sort_by(|a, b| backwards(a, b));
            sorted
        }
    }
}
