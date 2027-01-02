//! Pure grouping of the copies of one game into a single library card: owned in several PC stores (Steam and GOG),
//! and as ROMs of the systems in GROUPED_SYSTEMS (PS3, PS2, GameCube, Xbox 360, Xbox). The card shows one copy (the
//! user's preferred one, else the best-ranked, COPY_PREFERENCE) merged with the facts of every copy, so sorting and
//! badges treat the game as one. ROMs of every other system (GBA, GBC, Wii, ...) never group: always a card each. The
//! port of lib/copies.ts.
//!
//! PORT-NOTE: the TypeScript read `completed` and `user.preferredCopy` through a defensive `CopyFacts` type, for the
//! time when shared/types.ts did not have them yet; they are fields of `Game` here.

use std::borrow::Borrow;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use playout_shared::js_date::date_parse_ms;
use playout_shared::recomp_play::recomp_to_play;
use playout_shared::types::{Game, SourceId};
use regex::Regex;
use unicode_normalization::UnicodeNormalization;

use crate::lib::library::display_title;

/// The ROM systems whose games group with the same game elsewhere (the others always show on their own).
pub const GROUPED_SYSTEMS: &[&str] = &["ps3", "ps2", "gc", "xbox360", "xbox"];

/// Which copy a card shows, best first: a copy with a recompilation (an installed one before one only available, see
/// recomp_rank), then by where it is from, in this order (a PC store is its source, a ROM "rom:<system>"), then every
/// other PC store (the Xbox app, EA, Ubisoft, Battle.net, manual games).
pub const COPY_PREFERENCE: &[&str] = &[
    "steam",
    "gog",
    "epic",
    "rom:ps3",
    "rom:ps2",
    "rom:gc",
    "rom:xbox360",
    "rom:xbox",
];

/// The PC stores in the order they rank (the ones COPY_PREFERENCE does not name come after it, in this order).
pub const STORE_PREFERENCE: &[&str] = &["steam", "gog", "epic", "xbox"];

/// JS `\s`, and what `trim` strips.
fn is_js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{0085}') || c == '\u{FEFF}'
}

// Marks other than Latin accents (Indic vowel signs, kana voicing) belong to their letters: kept.
static NOT_A_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^\p{L}\p{M}\p{N}]+").expect("static regex"));

/// The grouping key of a game: its display title lowercased, accents and ™ ® © removed, a leading "the",
/// "a" or "an" dropped, every run of other characters than letters and digits made one space. `None` for an empty
/// title, for a favourite (a copy the user favourited always shows as its own card), and for a ROM of a system outside
/// GROUPED_SYSTEMS (it always shows on its own). A ROM's title is already
/// without its region and dump tags ("(USA)", "[!]"), so the same game on several systems shares a key.
pub fn copy_key(game: &Game, options: CopyOptions) -> Option<String> {
    if game.favorite {
        return None;
    }
    // Show duplicates: no ROM shares a card (only PC store copies do).
    if game.source == SourceId::Rom
        && (options.shows_duplicates() || !GROUPED_SYSTEMS.contains(&game.platform_id.as_str()))
    {
        return None;
    }
    let title: String = display_title(game)
        .to_lowercase()
        .nfd()
        .filter(|c| !matches!(c, '\u{0300}'..='\u{036F}' | '™' | '®' | '©'))
        .collect();
    let title = without_article(title.trim_matches(is_js_space));
    let key = NOT_A_WORD.replace_all(title, " ").trim().to_string();
    (!key.is_empty()).then_some(key)
}

/// `title.replace(/^(the|a|an)\s+/, '')`.
fn without_article(title: &str) -> &str {
    for article in ["the", "a", "an"] {
        if let Some(rest) = title.strip_prefix(article) {
            if rest.starts_with(is_js_space) {
                return rest.trim_start_matches(is_js_space);
            }
        }
    }
    title
}

#[derive(Debug, Clone, PartialEq)]
pub struct CopyGroup {
    /// The shown copy merged with the group's facts; the input game as it is when the group has one copy.
    pub game: Game,
    /// Every copy: the shown one first, then the rest by preference.
    pub copies: Vec<Game>,
}

pub fn release_year(game: &Game) -> Option<i64> {
    let date = game.metadata.release_date.as_deref()?;
    let year = date.get(..4)?;
    if !year.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    year.parse().ok()
}

/// Where a copy is from, as COPY_PREFERENCE names it: a PC store ('steam', 'xbox' for the Xbox app), or a ROM's system
/// ('rom:xbox' for the original Xbox). Two copies of one group never share it.
pub fn copy_origin(game: &Game) -> String {
    if game.source == SourceId::Rom {
        format!("rom:{}", game.platform_id)
    } else {
        game.source.as_str().to_string()
    }
}

/// 0: a recompilation of it is installed; 1: one is available; 2: none (Game.metadata.recomp, the core's recomp).
fn recomp_rank(game: &Game) -> usize {
    match &game.metadata.recomp {
        None => 2,
        Some(recomp) if recomp.installed.is_empty() => 1,
        Some(_) => 0,
    }
}

/// STORE_PREFERENCE's rank of a copy's store; every other one alike, after them.
fn store_rank(game: &Game) -> usize {
    let source = game.source.as_str();
    STORE_PREFERENCE
        .iter()
        .position(|store| *store == source)
        .unwrap_or(STORE_PREFERENCE.len())
}

fn origin_rank(game: &Game) -> usize {
    let origin = copy_origin(game);
    COPY_PREFERENCE
        .iter()
        .position(|preferred| *preferred == origin)
        // Every other PC store: the Xbox app first (as before), then the rest alike.
        .unwrap_or_else(|| COPY_PREFERENCE.len() + store_rank(game))
}

/// A copy whose Play and folder are an installed recompilation's. A recompilation is made from one version of the game,
/// the copy's own system (the PC one for a store copy): another console's ROM is not what it plays.
fn plays_recomp(game: &Game) -> bool {
    recomp_to_play(game).is_some()
}

/// Two copies that must not share a card: a console's ROM, and an installed recompilation of another version (another
/// console's, or the PC one a store copy plays). A store copy without one of its own may share a recompilation's card.
fn recomp_of_other_version(a: &Game, b: &Game) -> bool {
    match (a.source == SourceId::Rom, b.source == SourceId::Rom) {
        (true, true) => plays_recomp(a) || plays_recomp(b),
        (true, false) => plays_recomp(b),
        (false, true) => plays_recomp(a),
        (false, false) => false,
    }
}

/// How copies group (Settings › Library › Show duplicates).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct CopyOptions {
    /// Only PC store copies share a card, ranked Steam > GOG > Epic > Xbox > the rest (as before 0.1.125); every ROM
    /// has its own card. Default false: COPY_PREFERENCE across stores and the GROUPED_SYSTEMS.
    pub show_duplicates: Option<bool>,
}

impl CopyOptions {
    fn shows_duplicates(&self) -> bool {
        self.show_duplicates == Some(true)
    }
}

/// Installed first, then by id (JS string order: by UTF-16 code unit).
fn compare_installed_then_id(a: &Game, b: &Game) -> Ordering {
    b.installed
        .cmp(&a.installed)
        .then_with(|| a.id.encode_utf16().cmp(b.id.encode_utf16()))
}

/// Preference order: recompilation, COPY_PREFERENCE rank, installed first, then id.
fn compare_preference(a: &Game, b: &Game) -> Ordering {
    recomp_rank(a)
        .cmp(&recomp_rank(b))
        .then_with(|| origin_rank(a).cmp(&origin_rank(b)))
        .then_with(|| compare_installed_then_id(a, b))
}

/// Show duplicates' order (PC store copies only): STORE_PREFERENCE rank, installed first, then id.
fn compare_store_preference(a: &Game, b: &Game) -> Ordering {
    store_rank(a)
        .cmp(&store_rank(b))
        .then_with(|| compare_installed_then_id(a, b))
}

/// The copies in display order: the first user-preferred copy, else the best-ranked; then the rest ranked.
fn order_copies<'a>(mut copies: Vec<&'a Game>, options: CopyOptions) -> Vec<&'a Game> {
    let preferred = copies
        .iter()
        .position(|copy| copy.user.preferred_copy == Some(true))
        .map(|index| copies.remove(index));
    if options.shows_duplicates() {
        copies.sort_by(|a, b| compare_store_preference(a, b));
    } else {
        copies.sort_by(|a, b| compare_preference(a, b));
    }
    preferred.into_iter().chain(copies).collect()
}

/// `Date.parse` of a timestamp, `None` when it is missing or no date.
fn time(iso: Option<&str>) -> Option<i64> {
    iso.filter(|iso| !iso.is_empty()).and_then(date_parse_ms)
}

/// The shown copy with the group's facts: latest lastPlayed, summed playtimes, earliest addedAt, any flag. `copies`
/// (never empty) is in display order.
pub fn merge_copies<G: Borrow<Game>>(copies: &[G]) -> Game {
    let shown: &Game = copies[0].borrow();
    if copies.len() == 1 {
        return shown.clone();
    }
    let mut last_played: Option<(i64, &str)> = None;
    let mut added_at = shown.added_at.as_str();
    let mut added_at_time = time(Some(added_at)).unwrap_or(i64::MAX);
    let mut playtime_minutes = 0;
    let mut store_playtime_minutes: Option<i64> = None;
    for copy in copies {
        let copy: &Game = copy.borrow();
        if let Some(text) = copy.last_played.as_deref() {
            if let Some(played) = time(Some(text)) {
                if last_played.is_none_or(|(latest, _)| played > latest) {
                    last_played = Some((played, text));
                }
            }
        }
        if let Some(added) = time(Some(&copy.added_at)) {
            if added < added_at_time {
                added_at_time = added;
                added_at = &copy.added_at;
            }
        }
        playtime_minutes += copy.playtime_minutes;
        if let Some(minutes) = copy.store_playtime_minutes {
            store_playtime_minutes = Some(store_playtime_minutes.unwrap_or(0) + minutes);
        }
    }
    let any = |fact: fn(&Game) -> bool| copies.iter().any(|copy| fact(copy.borrow()));
    Game {
        last_played: last_played.map(|(_, text)| text.to_string()),
        playtime_minutes,
        store_playtime_minutes,
        added_at: added_at.to_string(),
        favorite: any(|copy| copy.favorite),
        completed: any(|copy| copy.completed.is_some())
            .then(|| any(|copy| copy.completed == Some(true))),
        ..shown.clone()
    }
}

struct Cluster<'a> {
    /// With each member's place in the input.
    members: Vec<(usize, &'a Game)>,
    sources: HashSet<String>,
    years: Vec<i64>,
    /// The ROM members matched to an IGDB game: that game, and the member's release year when it is known.
    roms: Vec<RomMatch<'a>>,
}

struct RomMatch<'a> {
    igdb: &'a str,
    year: Option<i64>,
}

/// How many years apart the releases of two ROMs matched to two IGDB records may be and still be one game (a port a
/// year or two later, one of them matched to an edition's record).
const ROM_YEAR_WINDOW: i64 = 2;

/// Two ROMs of one title are two games only on evidence: IGDB, which has one record for a game on all its consoles,
/// matched them to two records, and their years do not say otherwise ("SSX" of 2000 and "SSX" of 2012). Years alone
/// say nothing: ScreenScraper and TheGamesDB date a game per console ("Chrono Trigger": 1995, 1999, 2008), and IGDB
/// is optional.
fn other_game(a: &RomMatch, b: &RomMatch) -> bool {
    if a.igdb == b.igdb {
        return false;
    }
    match (a.year, b.year) {
        (Some(a), Some(b)) => (a - b).abs() > ROM_YEAR_WINDOW,
        _ => true,
    }
}

/// The groups of [`collapse_copies`] before anything is copied: each group's copies in display order.
fn group_copies<G: Borrow<Game>>(games: &[G], options: CopyOptions) -> Vec<Vec<&Game>> {
    let mut clusters: Vec<Cluster> = Vec::new();
    let mut by_key: HashMap<String, Vec<usize>> = HashMap::new();
    // The installed recompilations first: a PC copy shares the recompilation's card, not that of another console's ROM,
    // whatever the order of the library.
    let in_order = games.iter().map(Borrow::borrow).enumerate();
    let (recomps, others): (Vec<(usize, &Game)>, Vec<(usize, &Game)>) =
        in_order.partition(|(_, game)| plays_recomp(game));
    for (place, game) in recomps.into_iter().chain(others) {
        let is_rom = game.source == SourceId::Rom;
        let origin = copy_origin(game);
        // The release-year check is between PC store copies only (DOOM 1993 vs DOOM 2016): a ROM's date is the console
        // original's, years before a PC port's (Bayonetta: Xbox 360 2009, Steam 2017), which still groups.
        let year = if is_rom { None } else { release_year(game) };
        // Between two ROMs only their IGDB matches tell two games of one title apart.
        let igdb = game
            .metadata
            .sources
            .as_ref()
            .filter(|_| is_rom)
            .and_then(|sources| sources.get("igdb"))
            .filter(|igdb| !igdb.is_empty());
        let rom = igdb.map(|igdb| RomMatch {
            igdb,
            year: release_year(game),
        });
        let mut candidates = None;
        // A game without a key is always a card of its own.
        if let Some(key) = copy_key(game, options) {
            let same_title = by_key.entry(key).or_default();
            let home = same_title.iter().copied().find(|index| {
                let cluster = &clusters[*index];
                !cluster.sources.contains(&origin)
                    && !cluster
                        .members
                        .iter()
                        .any(|(_, member)| recomp_of_other_version(member, game))
                    && year.is_none_or(|year| {
                        cluster.years.iter().all(|known| (known - year).abs() <= 1)
                    })
                    && rom
                        .as_ref()
                        .is_none_or(|rom| !cluster.roms.iter().any(|other| other_game(other, rom)))
            });
            if let Some(home) = home {
                let home = &mut clusters[home];
                home.members.push((place, game));
                home.sources.insert(origin);
                home.years.extend(year);
                home.roms.extend(rom);
                continue;
            }
            candidates = Some(same_title);
        }
        if let Some(candidates) = candidates {
            candidates.push(clusters.len());
        }
        clusters.push(Cluster {
            members: vec![(place, game)],
            sources: HashSet::from([origin]),
            years: year.into_iter().collect(),
            roms: rom.into_iter().collect(),
        });
    }
    for cluster in &mut clusters {
        cluster.members.sort_by_key(|(place, _)| *place);
    }
    clusters.sort_by_key(|cluster| cluster.members.first().map(|(place, _)| *place));
    clusters
        .into_iter()
        .map(|cluster| cluster.members.into_iter().map(|(_, game)| game).collect())
        .map(|members| order_copies(members, options))
        .collect()
}

/// The library with every game's copies collapsed into one group. Games group by copy_key, greedily in input
/// order, except that two copies from one store or one system never group (two products sharing a title, two dumps of
/// one system) and a copy whose release year is more than one year off a member's known year does not join (DOOM 1993
/// vs DOOM 2016). Two ROMs of one title group as before (by title, whatever their years), unless IGDB has them as
/// two games (`other_game`: "SSX" on the PlayStation 2, 2000, is not "SSX" on the PlayStation 3 and Xbox 360, 2012:
/// two cards). An installed recompilation's card takes no ROM of another console: it is not that version's.
/// Groups come out in the order of their first member, so callers sort afterwards.
pub fn collapse_copies<G: Borrow<Game>>(games: &[G], options: CopyOptions) -> Vec<CopyGroup> {
    group_copies(games, options)
        .into_iter()
        .map(|copies| CopyGroup {
            game: merge_copies(&copies),
            copies: copies.into_iter().cloned().collect(),
        })
        .collect()
}

/// Every copy in the group holding `game_id` (just that game when ungrouped); empty when unknown.
pub fn copies_of<G: Borrow<Game>>(games: &[G], game_id: &str, options: CopyOptions) -> Vec<Game> {
    let holds = |game: &Game| game.id == game_id;
    if !games.iter().any(|game| holds(game.borrow())) {
        return Vec::new();
    }
    group_copies(games, options)
        .into_iter()
        .find(|copies| copies.iter().any(|copy| holds(copy)))
        .map(|copies| copies.into_iter().cloned().collect())
        .unwrap_or_default()
}

/// What [`collapsed_games`] answers.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CollapsedGames {
    pub games: Vec<Game>,
    /// Shown game id -> how many copies it stands for (only those that stand for more than one).
    pub copies: HashMap<String, usize>,
}

/// collapse_copies flattened for a list of cards: the shown games, and the copy count of those that stand for more.
pub fn collapsed_games<G: Borrow<Game>>(games: &[G], options: CopyOptions) -> CollapsedGames {
    let mut out = CollapsedGames::default();
    for copies in group_copies(games, options) {
        let game = merge_copies(&copies);
        if copies.len() > 1 {
            out.copies.insert(game.id.clone(), copies.len());
        }
        out.games.push(game);
    }
    out
}
