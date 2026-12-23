//! The games of a library most like one game (the Similar button on a game's page), by seven things the two share:
//! their Genres & Tags (the Library's merged Genre filter choices, by genres and Steam tags), their developer, their
//! publisher, their title (the words that name the game; a series and its sequels match: "SSX (2012)" and "SSX 3"),
//! their platform (PLATFORM_GROUPS: the same generation or kind of machine), their review score and their How Long To
//! Beat time. Each gives 0-1; the similarity is their weighted mean as a
//! percentage (100%: alike in everything compared, compared on at least half the criteria). A thing only one of the two
//! games knows is left out of the mean (its weight is not counted), except Genres & Tags, which always counts when
//! either game has some. A game is a candidate only when it shares a Genre & Tag choice, the developer or the
//! publisher, or is of the same series (the same first naming word of the title, or the shorter title all in the
//! longer one): two unrelated games with close review scores are not similar. The port of lib/similarGames.ts.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use indexmap::IndexSet;
use playout_shared::genres::game_genres;
use playout_shared::types::{Game, RemoteLibrary, Settings, SourceId};
use regex::Regex;
use unicode_normalization::UnicodeNormalization;

use crate::lib::copies::CopyOptions;
use crate::lib::format::intl::{js_round, js_trim};
use crate::lib::library::{display_title, visible_games};
use crate::lib::platforms::locale_compare;
use crate::lib::steam_tags::{
    genre_filter_for, genre_filter_ids_of, steam_tags_of, tag_filter_for,
};
use crate::lib::streaming::{collapsed_with_remote, host_games_shown, with_remote_games};

pub const SIMILAR_LIMIT: usize = 10;

/// `WEIGHTS`: how much each thing two games share counts.
mod weights {
    pub const TITLE: f64 = 0.25;
    pub const GENRES: f64 = 0.25;
    pub const DEVELOPER: f64 = 0.2;
    pub const PLATFORM: f64 = 0.1;
    pub const HLTB: f64 = 0.1;
    pub const REVIEW: f64 = 0.05;
    pub const PUBLISHER: f64 = 0.05;
}
/// Review scores this many points apart (or more) count as not alike at all.
const REVIEW_SPAN: f64 = 50.0;

#[derive(Debug, Clone, PartialEq)]
pub struct SimilarGame {
    pub game: Game,
    /// 1-100.
    pub percent: u32,
}

/// A developer's name for comparing: lowercase, without punctuation and company suffixes ("Valve Corporation").
pub fn developer_key(name: &str) -> String {
    static OTHER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[^a-z0-9]+").expect("static regex"));
    static SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(?:inc|llc|ltd|limited|co|corp|corporation|gmbh|s ?a|ab|oy|k ?k|plc)\b")
            .expect("static regex")
    });
    let name = name.to_lowercase();
    let name = OTHER.replace_all(&name, " ");
    let name = SUFFIX.replace_all(&name, " ");
    name.split_ascii_whitespace().collect::<Vec<_>>().join(" ")
}

/// Words that say nothing about which game it is: articles and joining words, and the edition words a store adds
/// ("Game of the Year Edition", "Remastered"). Numbers and Roman numerals are left out too (a sequel is the series).
static TITLE_FILLER: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "the a an of and or in on at to for with from by vs versus my your our its game games edition editions",
        "remastered remaster remake hd definitive deluxe ultimate complete collection anniversary enhanced goty year",
        "special gold platinum premium standard legendary director directors cut redux reloaded classic new super",
        // Pronouns, number words and other everyday words that name no game ("It Takes Two", "Two Point Hospital").
        "it is be me we us you he she they them his her this that one two three all no not up out into as so",
    ]
    .iter()
    .flat_map(|words| words.split(' '))
    .collect()
});

static ROMAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^l?x{0,3}(?:ix|iv|v?i{0,3})$").expect("static regex"));

static NOT_A_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^\p{L}\p{M}\p{N}]+").expect("static regex"));

/// The words of a game's title that name it, for comparing titles: "Dark Souls III: Remastered" -> dark, souls.
pub fn title_words(title: &str) -> IndexSet<String> {
    // Latin accents off ("Pokémon" -> pokemon); other marks put back on their letters (kana voicing, Indic vowels).
    let title: String = title
        .to_lowercase()
        .nfd()
        .filter(|c| !matches!(c, '\u{0300}'..='\u{036F}'))
        .nfc()
        .collect();
    NOT_A_WORD
        .split(&title)
        .filter(|w| {
            // Two UTF-16 units or more, as a JavaScript string counts.
            w.encode_utf16().nth(1).is_some()
                && !TITLE_FILLER.contains(w)
                && !w.bytes().all(|b| b.is_ascii_digit())
                && !ROMAN.is_match(w)
        })
        .map(str::to_string)
        .collect()
}

/// A title for telling copies of one game apart from other games (another store's copy is not "similar").
fn title_key(game: &Game) -> String {
    let title = display_title(game).to_lowercase();
    NOT_A_WORD.replace_all(&title, "").into_owned()
}

/// The platforms that count as alike (ES-DE system ids, regional folders with their system): one generation or kind
/// of machine each. A game on a system none of them lists has no platform here (too rare to compare).
const PLATFORM_GROUPS: &[(&str, &[&str])] = &[
    ("sixth-gen", &["gc", "xbox", "wii", "psp", "ps2"]),
    ("nintendo-handheld", &["gb", "gbc", "gba", "nds", "n3ds"]),
    ("seventh-gen", &["ps3", "xbox360", "switch"]),
    ("current-gen", &["switch2", "ps4", "ps5"]),
    (
        "fifth-gen",
        &["psx", "saturn", "saturnjp", "n64", "dreamcast"],
    ),
    (
        "cartridge-16-bit",
        &[
            "snes",
            "snesna",
            "sfc",
            "nes",
            "famicom",
            "genesis",
            "megadrive",
            "megadrivejp",
        ],
    ),
    (
        "cd-consoles",
        &["neogeocd", "neogeocdjp", "3do", "amigacd32"],
    ),
    (
        "pc-engine-dos",
        &["pcengine", "pcenginecd", "tg16", "tg-cd", "dos"],
    ),
    // ROM folders of Windows games, and 'pc' (PlayOut's plain PC platform: a recompilation of a Windows game); a
    // store's or an added program's game is PC by its source (platform_group_of).
    ("pc", &["windows", "windows3x", "windows9x", "steam", "pc"]),
];

static GROUP_OF: LazyLock<HashMap<&'static str, &'static str>> = LazyLock::new(|| {
    PLATFORM_GROUPS
        .iter()
        .flat_map(|(group, ids)| ids.iter().map(|id| (*id, *group)))
        .collect()
});

/// The platform group a game is on (PLATFORM_GROUPS): every store's game and added program is a PC game; a ROM by its
/// system. `None`: a system no group lists.
pub fn platform_group_of(game: &Game) -> Option<&'static str> {
    if game.source != SourceId::Rom {
        return Some("pc");
    }
    GROUP_OF.get(game.platform_id.as_str()).copied()
}

/// What two games are compared by.
#[derive(Debug, Clone, PartialEq)]
pub struct Facts {
    platform: Option<&'static str>,
    genres: IndexSet<String>,
    developers: IndexSet<String>,
    publishers: IndexSet<String>,
    title: IndexSet<String>,
    review: Option<f64>,
    hltb: Option<f64>,
}

/// A game's Genres & Tags: the Library's Genre filter choices it counts as (genres and Steam tags merged as the
/// filter merges them), plus its genres and tags that are no filter choice ("Fighting", "Arcade"), by name.
fn genre_set_of(game: &Game) -> IndexSet<String> {
    let mut set = genre_filter_ids_of(game);
    let mut add = |name: &str| {
        let name = js_trim(name).to_lowercase();
        if !name.is_empty() {
            set.insert(format!("genre:{name}"));
        }
    };
    for g in game_genres(game) {
        if genre_filter_for(&g).is_none() {
            add(&g);
        }
    }
    for tag in steam_tags_of(&game.metadata) {
        if tag_filter_for(tag).is_none() && genre_filter_for(tag).is_none() {
            add(tag);
        }
    }
    set
}

pub(super) fn facts_of(game: &Game) -> Facts {
    let meta = &game.metadata;
    let companies = |names: &Option<Vec<String>>| -> IndexSet<String> {
        names
            .iter()
            .flatten()
            .map(|name| developer_key(name))
            .filter(|key| !key.is_empty())
            .collect()
    };
    let known = |value: Option<f64>| value.filter(|value| value.is_finite() && *value > 0.0);
    let hltb = meta.hltb.as_ref();
    Facts {
        genres: genre_set_of(game),
        developers: companies(&meta.developers),
        publishers: companies(&meta.publishers),
        title: title_words(display_title(game).as_ref()),
        platform: platform_group_of(game),
        review: known(meta.review_score.as_ref().and_then(|review| review.score)),
        hltb: known(hltb.and_then(|hltb| hltb.main.or(hltb.solo))),
    }
}

/// How alike two games are: 0-1, and the share of the criteria's weight both games know (what it rests on).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Similarity {
    pub score: f64,
    pub compared: f64,
}

fn yes(alike: bool) -> f64 {
    f64::from(u8::from(alike))
}

/// How alike two games are, or `None` when they share no Genre & Tag choice, developer or publisher, nor a series (the
/// same first naming word of the title, or the shorter title all in the longer one).
pub fn similarity(a: &Facts, b: &Facts) -> Option<Similarity> {
    let in_both =
        |x: &IndexSet<String>, y: &IndexSet<String>| x.iter().filter(|v| y.contains(*v)).count();
    let shared = in_both(&a.genres, &b.genres);
    let same_developer = in_both(&a.developers, &b.developers) > 0;
    let same_publisher = in_both(&a.publishers, &b.publishers) > 0;
    let shared_words = in_both(&a.title, &b.title);
    let shorter = a.title.len().min(b.title.len());
    // One series (numbers, years and filler left out of the titles), told two ways:
    // - a series name of two words or more, shared, at the start of both titles or as the whole shorter one ("Grand
    //   Theft Auto III" and "Grand Theft Auto: Vice City", "Dark Souls II: …" and "Dark Souls III: …");
    // - only the same first naming word ("SSX Tricky" and "SSX On Tour", "Halo: The Master Chief Collection" and "Halo
    //   Infinite"): weaker, as an everyday first word can be no series at all ("Dead Space" and "Dead Cells").
    let first = a.title.first();
    let same_first = first.is_some() && first == b.title.first();
    let series_name = shared_words >= 2 && (same_first || shared_words == shorter);
    let same_series = series_name || (shared_words > 0 && same_first);
    if shared == 0 && !same_developer && !same_publisher && !same_series {
        return None;
    }
    let mut total = 0.0;
    let mut weight = 0.0;
    let mut add = |w: f64, score: f64| {
        total += w * score;
        weight += w;
    };
    if !a.genres.is_empty() || !b.genres.is_empty() {
        let all = a.genres.len() + b.genres.len() - shared;
        add(weights::GENRES, shared as f64 / all as f64);
    }
    if !a.developers.is_empty() && !b.developers.is_empty() {
        add(weights::DEVELOPER, yes(same_developer));
    }
    if !a.publishers.is_empty() && !b.publishers.is_empty() {
        add(weights::PUBLISHER, yes(same_publisher));
    }
    // The same platform group (alone it makes no candidate: every PS2 game would be like every other).
    if let (Some(a), Some(b)) = (a.platform, b.platform) {
        add(weights::PLATFORM, yes(a == b));
    }
    // The same words count fully ("SSX (2012)" and "SSX 3", "Portal" and "Portal 2"). Otherwise the words shared, as a
    // share of the shorter title and of both titles' words together, raised for one series: from a half for a shared
    // series name, from a quarter for only the same first word. Other titles: the share of all their words in common
    // ("Control" and "Mind Control": a half).
    if !a.title.is_empty() && !b.title.is_empty() {
        let union = a.title.len() + b.title.len() - shared_words;
        let of_all = shared_words as f64 / union as f64;
        let words = (shared_words as f64 / shorter as f64 + of_all) / 2.0;
        add(
            weights::TITLE,
            if shared_words == union {
                1.0
            } else if series_name {
                0.5 + words / 2.0
            } else if same_series {
                0.25 + words / 2.0
            } else {
                of_all
            },
        );
    }
    if let (Some(a), Some(b)) = (a.review, b.review) {
        add(
            weights::REVIEW,
            (1.0 - (a - b).abs() / REVIEW_SPAN).max(0.0),
        );
    }
    if let (Some(a), Some(b)) = (a.hltb, b.hltb) {
        add(weights::HLTB, a.min(b) / a.max(b));
    }
    (weight > 0.0).then(|| Similarity {
        score: total / weight,
        compared: weight,
    })
}

/// The criteria's weight both games must know for a 100% ("identical"): at least half of it.
const IDENTICAL_COMPARED: f64 = 0.5;

/// The (up to `limit`, SIMILAR_LIMIT when `None`) games of `pool` most like `target`, most similar first (ties by
/// title). Copies of the target itself (the same title, another store) are left out. Run only when asked (the Similar
/// button): it reads every game.
pub fn similar_games(target: &Game, pool: &[Game], limit: Option<usize>) -> Vec<SimilarGame> {
    struct Found<'a> {
        game: &'a Game,
        key: String,
        percent: u32,
        exact: f64,
    }
    let facts = facts_of(target);
    let own = title_key(target);
    let mut out: Vec<Found> = Vec::new();
    for game in pool {
        if game.id == target.id {
            continue;
        }
        let key = title_key(game);
        if !own.is_empty() && key == own {
            continue;
        }
        let Some(sim) = similarity(&facts, &facts_of(game)) else {
            continue;
        };
        let s = sim.score;
        // 100% only for games alike in everything compared, and compared on at least half the criteria (two games
        // known only by a title or a publisher are not "identical"); anything less shows 99% at most.
        let percent = if s >= 1.0 - 1e-9 && sim.compared >= IDENTICAL_COMPARED - 1e-9 {
            100
        } else {
            js_round(s * 100.0).min(99.0) as u32
        };
        if percent >= 1 {
            out.push(Found {
                game,
                key,
                percent,
                exact: s,
            });
        }
    }
    out.sort_by(|x, y| {
        y.exact.total_cmp(&x.exact).then_with(|| {
            locale_compare(
                display_title(x.game).as_ref(),
                display_title(y.game).as_ref(),
            )
        })
    });
    // Each title once, its best-scoring copy: a paired host's copies of one game on several systems (SSX 3 on PS2, Xbox
    // and GBA) are separate cards, and would otherwise fill the ten rows with one game.
    let mut titles = HashSet::new();
    out.into_iter()
        .filter(|found| found.key.is_empty() || titles.insert(found.key.clone()))
        .take(limit.unwrap_or(SIMILAR_LIMIT))
        .map(|found| SimilarGame {
            game: found.game.clone(),
            percent: found.percent,
        })
        .collect()
}

/// The games the Similar list picks from: the Library's own pool (as Search builds it), so a game is found from every
/// other game's page alike. This PC's games it shows, plus the games of a paired host it shows (Settings > Streaming),
/// a game's copies in several stores as one (its card).
pub fn similar_pool(
    games: &[Game],
    settings: Option<&Settings>,
    remote: Option<&RemoteLibrary>,
) -> Vec<Game> {
    let show_host_games = settings.is_none_or(|s| s.streaming.show_host_games);
    collapsed_with_remote(
        &with_remote_games(
            &visible_games(games, settings),
            &host_games_shown(games, remote, show_host_games),
        ),
        CopyOptions {
            show_duplicates: Some(settings.is_some_and(|s| s.library.show_duplicates)),
        },
    )
    .games
}
