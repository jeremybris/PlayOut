//! Steam's user tags and Filters > Genre's choices, which count a game by its Steam tags and by its genres. The port
//! of lib/steamTags.ts.

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use indexmap::IndexSet;
use playout_shared::genres::game_genres;
use playout_shared::types::{Game, GameMetadata};

use crate::i18n::t;
use crate::lib::format::intl::js_trim;

/// Most Steam tags shown on a game's page (the strongest; narrow screens show fewer, detail.css).
// detail_chips: at most this many Steam tags, and one chip more in all.
pub const DETAIL_TAG_COUNT: usize = 4;

/// A game's Steam user tags, strongest first (empty until they have been read).
pub fn steam_tags_of(meta: &GameMetadata) -> &[String] {
    meta.steam_tags
        .as_ref()
        .map_or(&[], |steam| steam.tags.as_slice())
}

/// One choice of Filters > Genre: a label, the Steam tags and the genres (both case-insensitive) that count as it. A
/// genre of the same name always counts; `genres` adds the other spellings the scrapers give it ("Role-playing (RPG)").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagFilter {
    pub id: String,
    /// The choice's English name: what it is matched by and what the Edit sheet writes into a game's genres. Data,
    /// never translated.
    pub name: &'static str,
    pub steam_tags: Vec<&'static str>,
    pub genres: Vec<&'static str>,
}

impl TagFilter {
    /// The name shown, in the language shown (tag_filter_label).
    pub fn label(&self) -> String {
        label_of(self)
    }
}

/// A choice whose Steam tag is its own name.
fn tag(name: &'static str) -> TagFilter {
    tag_with(name, &[])
}

/// A choice that goes by other Steam tags than its name.
fn tag_with(name: &'static str, steam_tags: &[&'static str]) -> TagFilter {
    let aliases = GENRE_ALIASES
        .iter()
        .find(|(of, _)| *of == name)
        .map_or(&[] as &[&str], |(_, aliases)| *aliases);
    TagFilter {
        id: name.to_lowercase(),
        name,
        steam_tags: if steam_tags.is_empty() {
            vec![name]
        } else {
            steam_tags.to_vec()
        },
        genres: [&[name], steam_tags, aliases].concat(),
    }
}

/// Other genre spellings that count as a choice (the user's picks, 0.1.185).
const GENRE_ALIASES: &[(&str, &[&str])] = &[
    ("RPG", &["Role-Playing", "Role-playing (RPG)"]),
    ("RTS", &["Real Time Strategy (RTS)"]),
    ("Sports", &["Sport"]),
    ("Simulation", &["Simulator"]),
    ("Flight", &["Flight Simulator"]),
    ("Platformer", &["Platform"]),
    ("Driving", &["Vehicle Simulation"]),
];

/// The tags Filters > Tags offers (chosen by the user; Steam has hundreds), by Steam's spelling.
/// Science Fiction is Steam's "Sci-fi".
pub static TAG_FILTERS: LazyLock<Vec<TagFilter>> = LazyLock::new(|| {
    vec![
        tag("2D"),
        tag("Action"),
        tag("Action RPG"),
        tag("Adventure"),
        tag("Anime"),
        tag("Board Game"),
        tag("Building"),
        tag("Casual"),
        tag("Choices Matter"),
        tag("Choose Your Own Adventure"),
        tag("City Builder"),
        tag("Classic"),
        tag("Destruction"),
        tag("Detective"),
        tag("Difficult"),
        tag("Driving"),
        tag("Exploration"),
        tag("Family Friendly"),
        tag("Fantasy"),
        tag("Fast-Paced"),
        tag("Flight"),
        tag("FPS"),
        tag("Free to Play"),
        tag("Funny"),
        tag("Futuristic"),
        tag("Hidden Object"),
        tag("Historical"),
        tag("Horror"),
        tag("Immersive Sim"),
        tag("JRPG"),
        tag("Logic"),
        tag("Management"),
        tag("Massively Multiplayer"),
        tag("Metroidvania"),
        tag("Minimalist"),
        tag("Mystery"),
        tag("Open World"),
        tag("Parkour"),
        tag("Physics"),
        tag("Pixel Graphics"),
        tag("Platformer"),
        tag("Point & Click"),
        tag("Procedural Generation"),
        tag("Psychological Horror"),
        tag("Puzzle"),
        tag("Puzzle Platformer"),
        tag("Racing"),
        tag("Realistic"),
        tag("Relaxing"),
        tag("Remake"),
        tag("Replay Value"),
        tag("Resource Management"),
        tag("Retro"),
        tag("Roguelike"),
        tag("RPG"),
        tag("RTS"),
        tag("Sandbox"),
        tag_with("Science Fiction", &["Sci-fi"]),
        tag("Shooter"),
        tag("Simulation"),
        tag("Space"),
        tag("Sports"),
        tag("Stealth"),
        tag("Story Rich"),
        tag("Strategy"),
        tag("Survival"),
        tag("Tactical"),
        tag("Tower Defense"),
        tag("Turn-Based"),
        tag("Utilities"),
        tag("Visual Novel"),
    ]
});

/// The first choice each of `spellings` counts as, by its lower-cased text.
fn index_by(
    spellings: impl Fn(&'static TagFilter) -> &'static [&'static str],
) -> HashMap<String, &'static TagFilter> {
    let mut index = HashMap::new();
    for filter in TAG_FILTERS.iter() {
        for spelling in spellings(filter) {
            index.entry(spelling.to_lowercase()).or_insert(filter);
        }
    }
    index
}

// PORT-NOTE: the original compared every spelling of every choice for each tag of each game; these are the same
// answers from two tables.
static FILTER_BY_STEAM_TAG: LazyLock<HashMap<String, &'static TagFilter>> =
    LazyLock::new(|| index_by(|f| &f.steam_tags));
static FILTER_BY_GENRE: LazyLock<HashMap<String, &'static TagFilter>> =
    LazyLock::new(|| index_by(|f| &f.genres));

/// The Filters > Tags choice a Steam tag counts as (case-insensitive), or `None` when the list has none.
pub fn tag_filter_for(steam_tag: &str) -> Option<&'static TagFilter> {
    FILTER_BY_STEAM_TAG
        .get(&js_trim(steam_tag).to_lowercase())
        .copied()
}

/// The label of a Filters > Tags choice, in the language shown. The key is built from the English name
/// (tag_filter_key), which the locales check cannot see: steam_tags_tests.rs checks that English has one for every
/// choice.
pub fn tag_filter_label(id: &str) -> String {
    TAG_FILTERS
        .iter()
        .find(|f| f.id == id)
        .map_or_else(|| id.to_string(), label_of)
}

fn label_of(filter: &TagFilter) -> String {
    t(&format!("lib.tags.{}", tag_filter_key(filter.name)))
}

/// A choice's key under lib.tags: its name in camelCase ("Point & Click" -> "pointClick", "2D" -> "2d").
pub fn tag_filter_key(name: &str) -> String {
    let mut key = String::new();
    let mut after_gap = false;
    for c in name.to_lowercase().chars() {
        if !c.is_ascii_lowercase() && !c.is_ascii_digit() {
            after_gap = true;
        } else if std::mem::take(&mut after_gap) {
            key.push(c.to_ascii_uppercase());
        } else {
            key.push(c);
        }
    }
    key
}

/// The Filters > Genre choice a genre counts as (its name or another spelling of it), or `None`: not offered.
pub fn genre_filter_for(genre: &str) -> Option<&'static TagFilter> {
    FILTER_BY_GENRE.get(&js_trim(genre).to_lowercase()).copied()
}

/// The Filters > Genre choices a game counts as: by its Steam tags and by its genres (shared genres' game_genres).
pub fn genre_filter_ids_of(game: &Game) -> IndexSet<String> {
    let by_tag = steam_tags_of(&game.metadata)
        .iter()
        .filter_map(|tag| tag_filter_for(tag));
    let genres = game_genres(game);
    let by_genre = genres.iter().filter_map(|genre| genre_filter_for(genre));
    by_tag.chain(by_genre).map(|f| f.id.clone()).collect()
}

/// Whether a game has any of the Filters > Genre choices `ids` (by its Steam tags or its genres).
pub fn has_tag_filter(game: &Game, ids: &[String]) -> bool {
    let own = genre_filter_ids_of(game);
    ids.iter().any(|id| own.contains(id))
}

/// The Filters > Genre choices some of `games` have, in TAG_FILTERS order (choices no game has are not offered).
pub fn library_tag_filters<G: Borrow<Game>>(games: &[G]) -> Vec<TagFilter> {
    let present: HashSet<String> = games
        .iter()
        .flat_map(|game| genre_filter_ids_of(game.borrow()))
        .collect();
    TAG_FILTERS
        .iter()
        .filter(|f| present.contains(&f.id))
        .cloned()
        .collect()
}

/// The tags a game's page shows beside its genre: the strongest Steam tags (at most `max`, DETAIL_TAG_COUNT when
/// `None`), minus the genre already on the page (Steam tags often repeat it: "Action", "RPG"). `genre`: the genre the
/// page shows (shared genres' game_genres), the first of `meta.genres` when `None`.
pub fn detail_tags(meta: &GameMetadata, max: Option<usize>, genre: Option<&str>) -> Vec<String> {
    let first_genre = || meta.genres.as_ref()?.first().map(String::as_str);
    let shown = genre
        .or_else(first_genre)
        .map(|genre| js_trim(genre).to_lowercase());
    steam_tags_of(meta)
        .iter()
        .filter(|tag| {
            let tag = js_trim(tag);
            !tag.is_empty() && Some(tag.to_lowercase()) != shown
        })
        .take(max.unwrap_or(DETAIL_TAG_COUNT))
        .cloned()
        .collect()
}

/// `DetailChip.kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DetailChipKind {
    Genre,
    Tag,
}

impl DetailChipKind {
    pub const fn as_str(&self) -> &'static str {
        match self {
            DetailChipKind::Genre => "genre",
            DetailChipKind::Tag => "tag",
        }
    }
}

/// One chip of a game's page: a genre of the game (shared genres' game_genres) or one of its Steam tags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetailChip {
    pub label: String,
    pub kind: DetailChipKind,
}

/// The chips a game's page shows already: their labels, and the Filters > Genre choices they are.
#[derive(Default)]
struct ShownChips {
    labels: HashSet<String>,
    choices: HashSet<&'static str>,
}

impl ShownChips {
    /// Whether `label` is new to the page (then noted as shown).
    fn take(&mut self, label: &str, choice: Option<&'static str>) -> bool {
        let key = label.to_lowercase();
        if self.labels.contains(&key) || choice.is_some_and(|c| self.choices.contains(c)) {
            return false;
        }
        self.labels.insert(key);
        self.choices.extend(choice);
        true
    }
}

/// The genre and tag chips of a game's page, genres first, at most `tag_count` (DETAIL_TAG_COUNT when `None`) + 1 in
/// all (one line of the page). What Filters > Genre finds the game by comes first, so the page says why a filter shows
/// it:
/// 1. the game's first genre;
/// 2. its other genres that are Filters > Genre choices ("Puzzle" beside "Adventure"), leaving room for some of its
///    strongest Steam tags when it has any (half of `tag_count`);
/// 3. its strongest Steam tags (at most `tag_count`);
/// 4. in any room left, its genres that are no choice.
///
/// Genres keep the order the game lists them in. Nothing twice: not a tag that names a genre shown ("Action"), nor one
/// that is the same choice as it ("RPG" beside "Role-playing (RPG)"), nor two genres of one choice.
pub fn detail_chips(game: &Game, tag_count: Option<usize>) -> Vec<DetailChip> {
    let tag_count = tag_count.unwrap_or(DETAIL_TAG_COUNT);
    let total = tag_count + 1;
    let trimmed = |list: &[String]| -> Vec<String> {
        list.iter()
            .map(|text| js_trim(text).to_string())
            .filter(|text| !text.is_empty())
            .collect()
    };
    let genres = trimmed(&game_genres(game));
    let steam_tags = trimmed(steam_tags_of(&game.metadata));
    let choice_of = |genre: &str| genre_filter_for(genre).map(|f| f.id.as_str());
    let mut on_page = ShownChips::default();
    // Indexes into `genres` of those shown.
    let mut shown: HashSet<usize> = HashSet::new();
    if let Some(first) = genres.first() {
        if on_page.take(first, choice_of(first)) {
            shown.insert(0);
        }
    }
    // Room kept for Steam tags while the genres that are choices are placed.
    let for_tags = if tag_count > 0 {
        steam_tags.len().min((tag_count >> 1).max(1))
    } else {
        0
    };
    let genre_room = (total - for_tags).max(1);
    for (i, genre) in genres.iter().enumerate().skip(1) {
        if shown.len() >= genre_room {
            break;
        }
        let choice = choice_of(genre);
        if choice.is_some() && on_page.take(genre, choice) {
            shown.insert(i);
        }
    }
    let mut tags: Vec<String> = Vec::new();
    for tag in steam_tags {
        if tags.len() >= tag_count || shown.len() + tags.len() >= total {
            break;
        }
        if on_page.take(&tag, tag_filter_for(&tag).map(|f| f.id.as_str())) {
            tags.push(tag);
        }
    }
    // Room the tags left (few tags, or tags that name genres shown): first the genres that are choices, then the rest.
    for choices_only in [true, false] {
        for (i, genre) in genres.iter().enumerate() {
            if shown.contains(&i) || shown.len() + tags.len() >= total {
                continue;
            }
            let choice = choice_of(genre);
            if choices_only && choice.is_none() {
                continue;
            }
            if on_page.take(genre, choice) {
                shown.insert(i);
            }
        }
    }
    let genre_chips = genres
        .into_iter()
        .enumerate()
        .filter(|(i, _)| shown.contains(i))
        .map(|(_, label)| DetailChip {
            label,
            kind: DetailChipKind::Genre,
        });
    let tag_chips = tags.into_iter().map(|label| DetailChip {
        label,
        kind: DetailChipKind::Tag,
    });
    genre_chips.chain(tag_chips).collect()
}
