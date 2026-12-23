//! Which recompilation title (several recompilations of one game) fits a library game (port of
//! `src/main/recomp/match.ts`). ROM games match on their system and name; PC games (store and manual) match
//! recompilations of PC originals (DevilutionX for Diablo, ...). Strict on purpose: an exact normalized name, an
//! edition word on a PC game ("GOTY Edition", "Gold"), or one name being the other plus a subtitle when only one
//! title on that system fits. Never fuzzy: the UP button on a game page must not offer the wrong game's port.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use indexmap::{IndexMap, IndexSet};
use playout_shared::convert::without_xiso_suffix;
use playout_shared::recomp::RecompTitle;
use playout_shared::types::{Game, GameRecompInfo, GameUserData, SourceId};
use regex::Regex;
use serde_json::Value;

use super::catalog::RecompCatalog;
use super::titles::{normalize_game_title, without_brackets, without_version_word};
use crate::util::text::js_trim;

/// One title filed under a sequel form: its key and the sequel number its name carries (None: no number).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequelRef {
    pub key: String,
    pub number: Option<u32>,
}

/// Lookups over the catalog's titles, built once per catalog load ([`build_title_index`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TitleIndex {
    /// Canonical system group ([`system_group`]) -> normalized game name -> title key. PC originals are under `pc`.
    pub by_system: HashMap<String, HashMap<String, String>>,
    /// PC (and MS-DOS) originals: normalized name -> title key, plus, prefixed POSSESSIVE, every name without a
    /// publisher's or designer's possessive in front ("Sid Meier's Civilization II" -> "'s:civilizationii").
    pub pc: HashMap<String, String>,
    /// Titles by the normalized part before a subtitle ("Fallout 2: A Post Nuclear..." -> "fallout2"), per system
    /// group ('pc' for PC originals), for the one-candidate subtitle rule.
    pub mains: HashMap<String, HashMap<String, Vec<String>>>,
    /// Console titles by their [`sequel_form`] ("<base>\n<subtitle>"), per system group, with the sequel number each
    /// name carries (None: none): "Jak II - Renegade" finds "Jak 2: Renegade", and the subtitle rule sees which
    /// subtitles a numbered title has (`subtitle_of_numbered`).
    pub sequels: HashMap<String, HashMap<String, Vec<SequelRef>>>,
}

/// Key prefix of the possessive-dropped names in `TitleIndex.pc` (kept apart from plain names).
const POSSESSIVE: &str = "'s:";

/// The PC group: catalog 'pc' (Windows) and 'dos' originals, and library games run on the PC.
const PC: &str = "pc";

/// System ids that are the same hardware for matching (ES-DE folder names and the codes catalogs use). Each id maps
/// to its group's first id.
const SYSTEM_GROUPS: &[&[&str]] = &[
    &["psx", "ps1"],
    &["xbox360", "x360"],
    &["gc", "ngc", "gamecube"],
    &["nds", "ds"],
    &["n3ds", "3ds"],
    &["genesis", "megadrive", "megadrivejp", "md"],
    &["snes", "sfc", "snesna"],
    &["nes", "famicom"],
    &["saturn", "saturnjp"],
    &["sega32x", "sega32xjp", "sega32xna", "s32x"],
    &["segacd", "megacd", "megacdjp"],
    &["dreamcast", "dc"],
    &["tg16", "pcengine"],
    &["tg-cd", "pcenginecd"],
    &["gamegear", "gg"],
    // Arcade boards: ES-DE keeps some in their own folders, the catalogs say "arcade" or the board.
    &[
        "arcade",
        "mame",
        "fbneo",
        "fba",
        "neogeo",
        "cps1",
        "cps2",
        "cps3",
        "model2",
        "model3",
        "naomi",
        "naomi2",
        "naomigd",
        "atomiswave",
        "stv",
        "triforce",
    ],
];

/// Library systems whose games are PC games (DOS and Windows folders of a ROM library).
const PC_SYSTEMS: &[&str] = &["pc", "dos", "windows", "windows3x", "windows9x"];

static GROUP_OF: LazyLock<HashMap<&'static str, &'static str>> = LazyLock::new(|| {
    let mut map = HashMap::new();
    for group in SYSTEM_GROUPS {
        for id in group.iter() {
            map.insert(*id, group[0]);
        }
    }
    map
});

/// The group a system id is matched under: 'pc' for PC originals and PC library systems, else the hardware group.
pub fn system_group(system_id: &str) -> String {
    let id = system_id.to_lowercase();
    if PC_SYSTEMS.contains(&id.as_str()) {
        return PC.to_string();
    }
    match GROUP_OF.get(id.as_str()) {
        Some(group) => (*group).to_string(),
        None => id,
    }
}

/// The JS `\s` class, for the `regex` crate (whose `\s` leaves the BOM out).
macro_rules! js_s {
    () => {
        r"[\s\x{FEFF}]"
    };
}

/// JS `.` (no `s` flag): anything but a line terminator.
macro_rules! js_dot {
    () => {
        r"[^\n\r\x{2028}\x{2029}]"
    };
}

/// Separators in front of an edition word: `[\s:–—-]+`.
macro_rules! edition_lead {
    () => {
        r"[\s\x{FEFF}:–—-]+"
    };
}

fn re(pattern: &str) -> Regex {
    // Only ever called with the constant patterns of this file.
    Regex::new(pattern).expect("constant pattern")
}

/// A bracketed part at the end of a name: `\s*[([{][^)\]}]*[)\]}]\s*$`.
static TRAILING_BRACKET: LazyLock<Regex> =
    LazyLock::new(|| re(concat!(js_s!(), r"*[(\[{][^)\]}]*[)\]}]", js_s!(), "*$")));

/// Store editions of the same game, at the end of the name: "Plants vs. Zombies GOTY Edition", "Diablo Gold",
/// "Fallout 3 Game of the Year Edition", "Doom Classic". Nothing looser (decomp-buddy's store matching uses the
/// same words).
// (JS `/i` without `/u` folds ASCII letters only: `(?i-u:...)`.)
static EDITION: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        edition_lead!(),
        r"(?i-u:goty|game of the year|gold|complete|deluxe|definitive|anniversary|steam|classic)",
        "(?:",
        js_s!(),
        r"+(?i-u:edition))?",
        js_s!(),
        "*$"
    ))
});

/// The name without a trailing edition word, or None when it has none (or would be left empty).
pub fn strip_edition(title: &str) -> Option<String> {
    let without_bracket = TRAILING_BRACKET.replace(title, "");
    let stripped = EDITION.replace(&without_bracket, "").into_owned();
    let name = norm(&stripped);
    (!name.is_empty() && name != norm(title)).then_some(stripped)
}

/// Edition words dropped from a CATALOG name too: only the ones that never name another game. "Classic", "Gold",
/// "Deluxe" and "Anniversary" do ("Minecraft Classic", "RuneScape Classic", "Tomb Raider: Anniversary").
static STORE_EDITION: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        edition_lead!(),
        r"(?i-u:goty|game of the year)(?:",
        js_s!(),
        r"+(?i-u:edition))?",
        js_s!(),
        "*$|",
        edition_lead!(),
        r"(?i-u:complete|definitive|steam)",
        js_s!(),
        r"+(?i-u:edition)",
        js_s!(),
        "*$"
    ))
});

/// A catalog name without a store edition ("Fallout 3 Game of the Year Edition" -> "Fallout 3"), else None.
fn strip_store_edition(title: &str) -> Option<String> {
    let base = TRAILING_BRACKET.replace(title, "").into_owned();
    let stripped = STORE_EDITION.replace(&base, "").into_owned();
    (stripped != base && !norm(&stripped).is_empty()).then_some(stripped)
}

/// Publishers and designers whose name stores put in front of a game's ("Sid Meier's Civilization II"). Only these:
/// any other "X's" is part of the name ("Rodent's Revenge" is not "Montezuma's Revenge").
const POSSESSIVE_NAMES: &[&str] = &[
    "sidmeier",
    "tomclancy",
    "americanmcgee",
    "clivebarker",
    "peterjackson",
    "jamescameron",
    "disney",
    "marvel",
    "bramstoker",
    "frankherbert",
    "robertludlum",
    "stephenking",
    "deankoontz",
    "johncarpenter",
    "stevenspielberg",
    "georgelucas",
    "jrrtolkien",
    "tolkien",
    "agathachristie",
    "kenfollett",
    "jerrybruckheimer",
    "johnromero",
    "richardgarriott",
    "hideokojima",
    "shigerumiyamoto",
];

/// `^([\w.]+(?:\s+[\w.]+)?)['’]s\s+(.+)$` (JS `\w` is ASCII).
static POSSESSIVE_FRONT: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r"^([A-Za-z0-9_.]+(?:",
        js_s!(),
        r"+[A-Za-z0-9_.]+)?)['’]s",
        js_s!(),
        "+(",
        js_dot!(),
        "+)$"
    ))
});

/// A publisher's or designer's possessive in front of a PC game's name ("Sid Meier's Civilization II"), else None.
fn strip_possessive(title: &str) -> Option<String> {
    let m = POSSESSIVE_FRONT.captures(title)?;
    let owner = m.get(1).map_or("", |g| g.as_str());
    let rest = m.get(2).map_or("", |g| g.as_str());
    if !POSSESSIVE_NAMES.contains(&norm(owner).as_str()) {
        return None;
    }
    (!norm(rest).is_empty()).then(|| rest.to_string())
}

/// Subtitle separators: a colon, or a dash with spaces around it ("Spider-Man" is not split).
static SUBTITLE: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        js_s!(),
        "*:",
        js_s!(),
        "*|",
        js_s!(),
        "+[-–—]",
        js_s!(),
        "+"
    ))
});

/// The normalized name before a subtitle ("Legend of Zelda, The - Majora's Mask" -> "legendofzelda"), or None when
/// the name has no subtitle. Too-short bases (under 3 letters) are not used: "X: ..." would match far too much.
pub fn main_title(title: &str) -> Option<String> {
    // `title.split(SUBTITLE)`: fewer than two parts = no separator; the first part = what is before the first one.
    let at = SUBTITLE.find(title)?;
    let main = norm(&title[..at.start()]);
    let full = norm(title);
    if main.len() < 3 || main == full {
        return None;
    }
    Some(main)
}

/// A sequel number: 2 to 20, or Roman II to XX ("X" alone is a series letter: "Mega Man X" is not Mega Man 10).
static SEQUEL_NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"^(?i-u:[2-9]|1[0-9]|20|ii|iii|iv|v|vi|vii|viii|ix|xi|xii|xiii|xiv|xv|xvi|xvii|xviii|xix|xx)$",
    )
});

/// Roman sequel numbers as digits, so "II" and "2" are one number.
fn roman(c: char) -> i64 {
    match c {
        'i' => 1,
        'v' => 5,
        'x' => 10,
        _ => 0,
    }
}

fn sequel_number(text: &str) -> u32 {
    if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) {
        // Only ever called with what SEQUEL_NUMBER accepted: one or two digits.
        return text.parse::<u32>().unwrap_or(0);
    }
    let digits: Vec<i64> = text.to_lowercase().chars().map(roman).collect();
    let sum: i64 = digits
        .iter()
        .enumerate()
        .map(|(i, d)| {
            if *d < digits.get(i + 1).copied().unwrap_or(0) {
                -*d
            } else {
                *d
            }
        })
        .sum();
    u32::try_from(sum).unwrap_or(0)
}

/// `^(.*\S)\s+(\S+)$`: a name's last word and what is before it.
static LAST_WORD: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        "^(",
        js_dot!(),
        r"*[^\s\x{FEFF}])",
        js_s!(),
        r"+([^\s\x{FEFF}]+)$"
    ))
});

/// What [`sequel_form`] reads of a name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequelForm {
    pub base: String,
    pub subtitle: String,
    pub number: Option<u32>,
}

/// A console game's name read as "Base N: Subtitle" (`number` set) or "Base: Subtitle" (`number` None): "Ratchet &
/// Clank 2: Going Commando" and "Ratchet & Clank - Going Commando" are one game. None when the name has no subtitle,
/// the base is under 3 letters, the subtitle under 6 (too little to tell games apart), or a bracket says something
/// ("(2006)", "(Demo)"); other brackets (region tags, a project's name) are dropped first.
pub fn sequel_form(title: &str) -> Option<SequelForm> {
    let bare = no_brackets(title).unwrap_or_else(|| js_trim(title).to_string());
    if norm(&bare) != norm(title) {
        return None;
    }
    let at = SUBTITLE.find(&bare)?;
    if at.start() == 0 {
        return None;
    }
    let head = js_trim(&bare[..at.start()]);
    let subtitle = norm(&bare[at.end()..]);
    if subtitle.len() < 6 {
        return None;
    }
    let numbered = LAST_WORD.captures(head).and_then(|m| {
        let before = m.get(1)?.as_str();
        let word = m.get(2)?.as_str();
        SEQUEL_NUMBER.is_match(word).then_some((before, word))
    });
    let base = norm(numbered.map_or(head, |(before, _)| before));
    if base.len() < 3 {
        return None;
    }
    Some(SequelForm {
        base,
        subtitle,
        number: numbered.map(|(_, word)| sequel_number(word)),
    })
}

/// `normalize_game_title`, as an owned string.
fn norm(title: &str) -> String {
    normalize_game_title(title).to_string()
}

/// `without_brackets`, as an owned string.
fn no_brackets(title: &str) -> Option<String> {
    without_brackets(title).map(|t| t.to_string())
}

/// `without_version_word`, as an owned string.
fn no_version(title: &str) -> Option<String> {
    without_version_word(title).map(|t| t.to_string())
}

fn sequel_slot(form: &SequelForm) -> String {
    format!("{}\n{}", form.base, form.subtitle)
}

fn add_sequel(index: &mut TitleIndex, group: &str, name: &str, key: &str) {
    let Some(form) = sequel_form(name) else {
        return;
    };
    let list = index
        .sequels
        .entry(group.to_string())
        .or_default()
        .entry(sequel_slot(&form))
        .or_default();
    if !list.iter().any(|s| s.key == key && s.number == form.number) {
        list.push(SequelRef {
            key: key.to_string(),
            number: form.number,
        });
    }
}

fn add_main(index: &mut TitleIndex, group: &str, main: &str, key: &str) {
    let list = index
        .mains
        .entry(group.to_string())
        .or_default()
        .entry(main.to_string())
        .or_default();
    if !list.iter().any(|k| k == key) {
        list.push(key.to_string());
    }
}

/// Put `name -> key` in `map` unless the name is taken (a title of the system itself wins over an alias's).
fn put(map: &mut HashMap<String, String>, name: String, key: &str) {
    if !name.is_empty() {
        map.entry(name).or_insert_with(|| key.to_string());
    }
}

/// What the matching reads of a catalog: its titles by key (the TS parameter `{ titles: Map<string, RecompTitle> }`).
pub trait TitleCatalog {
    fn titles(&self) -> &IndexMap<String, RecompTitle>;
}

impl TitleCatalog for IndexMap<String, RecompTitle> {
    fn titles(&self) -> &IndexMap<String, RecompTitle> {
        self
    }
}

impl TitleCatalog for RecompCatalog {
    fn titles(&self) -> &IndexMap<String, RecompTitle> {
        &self.titles
    }
}

pub fn build_title_index<C: TitleCatalog + ?Sized>(catalog: &C) -> TitleIndex {
    let mut index = TitleIndex::default();
    // Titles of a group's own id first, so "psx:x" beats an aliased "ps1:x" when both exist.
    let mut titles: Vec<&RecompTitle> = catalog
        .titles()
        .values()
        .filter(|t| !t.system_id.is_empty() && t.system_id != "other")
        .collect();
    // (Stable, as Array.prototype.sort.)
    titles.sort_by_key(|t| system_group(&t.system_id) != t.system_id);
    for title in &titles {
        let group = system_group(&title.system_id);
        let name = norm(&title.game);
        if name.is_empty() {
            continue;
        }
        put(
            index.by_system.entry(group.clone()).or_default(),
            name.clone(),
            &title.key,
        );
        if let Some(main) = main_title(&title.game) {
            add_main(&mut index, &group, &main, &title.key);
        }
        if group == PC {
            put(&mut index.pc, name, &title.key);
        } else {
            add_sequel(&mut index, &group, &title.game, &title.key);
        }
    }
    // Variants only after every plain name, so a plain name always wins. Of the edition words only the store
    // editions are dropped from catalog names (see STORE_EDITION).
    for title in &titles {
        let group = system_group(&title.system_id);
        let edition = if group == PC {
            strip_store_edition(&title.game)
        } else {
            None
        };
        if let Some(edition) = edition {
            put(&mut index.pc, norm(&edition), &title.key);
        }
        // "Pokémon Platinum Version" is also "Pokémon Platinum".
        if let Some(version_less) = no_version(&title.game).filter(|n| !n.is_empty()) {
            if let Some(by_system) = index.by_system.get_mut(&group) {
                put(by_system, norm(&version_less), &title.key);
                if group == PC {
                    put(&mut index.pc, norm(&version_less), &title.key);
                }
            }
        }
        if group != PC {
            continue;
        }
        // Every PC name under its possessive-dropped form, so "Civilization II" finds "Sid Meier's Civilization II"
        // and the other way round.
        let dropped = strip_possessive(&title.game).unwrap_or_else(|| title.game.clone());
        put(
            &mut index.pc,
            format!("{POSSESSIVE}{}", norm(&dropped)),
            &title.key,
        );
    }
    // Last, another name of the game on its console (RecompTitle.aliases: another region's title), so every title's
    // own names and variants win over another title's alias. Console titles only.
    for title in &titles {
        let group = system_group(&title.system_id);
        if group == PC || !index.by_system.contains_key(&group) {
            continue;
        }
        for alias in title.aliases.as_deref().unwrap_or(&[]) {
            if let Some(by_system) = index.by_system.get_mut(&group) {
                put(by_system, norm(alias), &title.key);
            }
            add_sequel(&mut index, &group, alias, &title.key);
            if let Some(alias_no_version) = no_version(alias).filter(|n| !n.is_empty()) {
                if let Some(by_system) = index.by_system.get_mut(&group) {
                    put(by_system, norm(&alias_no_version), &title.key);
                }
            }
        }
    }
    index
}

/// What the matching reads of a library game (the TS `MatchableGame`: `Pick<Game, 'source' | 'platformId' | 'title' |
/// 'metadata'> & Partial<Pick<Game, 'user' | 'romPath' | 'extra'>>`). A `&Game` converts into it.
// PORT-NOTE: `metadata` is left out: the TS type carried it, nothing in the matching reads it.
#[derive(Debug, Clone, Copy)]
pub struct MatchableGame<'a> {
    pub source: SourceId,
    pub platform_id: &'a str,
    pub title: &'a str,
    pub user: Option<&'a GameUserData>,
    pub rom_path: Option<&'a str>,
    pub extra: Option<&'a IndexMap<String, Value>>,
}

impl<'a> From<&'a Game> for MatchableGame<'a> {
    fn from(game: &'a Game) -> Self {
        MatchableGame {
            source: game.source,
            platform_id: &game.platform_id,
            title: &game.title,
            user: Some(&game.user),
            rom_path: game.rom_path.as_deref(),
            extra: game.extra.as_ref(),
        }
    }
}

impl<'a> From<&MatchableGame<'a>> for MatchableGame<'a> {
    fn from(game: &MatchableGame<'a>) -> Self {
        *game
    }
}

/// Node's `path.basename` on Windows: the last segment, either separator, trailing separators and a drive ignored.
// PORT-NOTE: always the Windows rules (the TS used the platform's `path`): library paths are Windows paths, and a
// build for another system must still read "D:\ROMs\n64\Star Fox 64.z64" as a file in a folder.
fn win_basename(path: &str) -> &str {
    let bytes = path.as_bytes();
    let rest = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        &path[2..]
    } else {
        path
    };
    let trimmed = rest.trim_end_matches(['/', '\\']);
    match trimmed.rfind(['/', '\\']) {
        Some(i) => &trimmed[i + 1..],
        None => trimmed,
    }
}

/// `name.replace(/\.[^.]+$/, '')`: the name without its extension.
fn without_extension(name: &str) -> &str {
    match name.rfind('.') {
        Some(dot) if dot + 1 < name.len() => &name[..dot],
        _ => name,
    }
}

/// The names a game may be known by, best first: the user's override, the library title, the ROM's file name; each
/// also without a trailing "Version" ("Pokemon - Emerald Version"); last, each without its bracketed parts (TOSEC's
/// "Doom (1993)(id Software)", where the year is only a tag).
fn names_of(game: &MatchableGame<'_>) -> Vec<String> {
    let mut raw: Vec<Option<String>> = vec![
        game.user.and_then(|u| u.title_override.clone()),
        Some(game.title.to_string()),
    ];
    if game.source == SourceId::Rom {
        let folder = game
            .extra
            .and_then(|extra| extra.get("gameFolder"))
            .and_then(Value::as_str);
        if let Some(folder) = folder.filter(|f| !f.is_empty()) {
            raw.push(Some(win_basename(folder).to_string()));
        }
        if let Some(rom_path) = game.rom_path.filter(|p| !p.is_empty()) {
            let stem = without_extension(win_basename(rom_path));
            raw.push(Some(without_xiso_suffix(stem).to_string()));
        }
    }
    let given: Vec<String> = raw
        .into_iter()
        .flatten()
        .filter(|n| !n.is_empty() && !js_trim(n).is_empty())
        .collect();
    let mut names: Vec<Option<String>> = Vec::new();
    for n in &given {
        names.push(Some(n.clone()));
        names.push(no_version(n));
    }
    for n in &given {
        if let Some(bare) = no_brackets(n).filter(|b| !b.is_empty()) {
            let version_less = no_version(&bare);
            names.push(Some(bare));
            names.push(version_less);
        }
    }
    let mut seen: HashSet<String> = HashSet::new();
    names
        .into_iter()
        .flatten()
        .filter(|n| {
            if n.is_empty() || js_trim(n).is_empty() {
                return false;
            }
            let key = norm(n);
            !key.is_empty() && seen.insert(key)
        })
        .collect()
}

/// Taglines PC stores add to a game's own name (the same game, not a sequel or spin-off). On PC a "Series: Subtitle"
/// name is otherwise a different game: "Call of Duty: Black Ops" is not Call of Duty, "Tomb Raider: Legend" not Tomb
/// Raider, "DOOM: The Dark Ages" not DOOM.
const PC_TAGLINES: &[&str] = &[
    "apostnuclearroleplayinggame",
    "hellonearth",
    "shadowoftheserpentriders",
    "beyondheretic",
    "thedarkproject",
    "quaddamage",
    "thecomputergame",
    "theoriginal",
];

/// The normalized part after the first subtitle separator ('' when there is none).
fn subtitle_of(name: &str) -> String {
    match SUBTITLE.find(name) {
        Some(at) => norm(&name[at.end()..]),
        None => String::new(),
    }
}

/// The one of `candidates`, or None (none, or more than one).
fn only(candidates: IndexSet<String>) -> Option<String> {
    if candidates.len() == 1 {
        candidates.into_iter().next()
    } else {
        None
    }
}

/// The one title key the subtitle rule allows for these names, or None (none, or more than one candidate).
fn subtitle_match(
    names: &[String],
    group: &str,
    exact: Option<&HashMap<String, String>>,
    index: &TitleIndex,
) -> Option<String> {
    let mut candidates: IndexSet<String> = IndexSet::new();
    let by_main = index.mains.get(group);
    for name in names {
        // The game has a subtitle the catalog lacks: "Fallout 2: A Post Nuclear Role Playing Game" -> "Fallout 2".
        // On PC only for a known tagline (PC_TAGLINES).
        if let Some(main) = main_title(name) {
            let allowed = if group == PC {
                PC_TAGLINES.contains(&subtitle_of(name).as_str())
            } else {
                !subtitle_of_numbered(name, group, index)
            };
            if allowed {
                if let Some(base) = exact
                    .and_then(|exact| exact.get(&main))
                    .filter(|b| !b.is_empty())
                {
                    candidates.insert(base.clone());
                }
            }
        }
        // The catalog has a subtitle the game lacks: "Sonic Adventure" -> "Sonic Adventure: Director's Cut".
        if let Some(keys) = by_main.and_then(|by_main| by_main.get(&norm(name))) {
            for key in keys {
                candidates.insert(key.clone());
            }
        }
    }
    only(candidates)
}

/// The one console title whose name is the game's with its sequel number spelled the other way: "Jak II - Renegade"
/// and "Jak 2: Renegade" ([`sequel_form`]: same base, subtitle and number), or None (none, or more than one). A name
/// with a number never matches one without (a series can share a subtitle: "SOCOM: U.S. Navy SEALs" and "SOCOM II:
/// U.S. Navy SEALs" are two games); the catalog lists both spellings of one game as the title's aliases when a
/// recompilation is itself named both ways (catalog.rs `join_sequel_spellings`), and those match by name.
fn sequel_match(names: &[String], group: &str, index: &TitleIndex) -> Option<String> {
    let by_form = index.sequels.get(group)?;
    let mut candidates: IndexSet<String> = IndexSet::new();
    for name in names {
        let Some(form) = sequel_form(name) else {
            continue;
        };
        if form.number.is_none() {
            continue;
        }
        if let Some(list) = by_form.get(&sequel_slot(&form)) {
            for s in list {
                if s.number == form.number {
                    candidates.insert(s.key.clone());
                }
            }
        }
    }
    only(candidates)
}

/// Whether a numberless "Base: Subtitle" name has catalog titles "Base N: Subtitle" with that subtitle: then the
/// plain "Base" title is not proven to be the game ("Ratchet & Clank - Going Commando" is Ratchet & Clank 2, not the
/// first game; "Kingdom Hearts - Final Mix" is the first game), so the subtitle rule leaves it to the names.
fn subtitle_of_numbered(name: &str, group: &str, index: &TitleIndex) -> bool {
    let Some(form) = sequel_form(name) else {
        return false;
    };
    if form.number.is_some() {
        return false;
    }
    index
        .sequels
        .get(group)
        .and_then(|by_form| by_form.get(&sequel_slot(&form)))
        .is_some_and(|list| list.iter().any(|s| s.number.is_some()))
}

fn match_key(game: &MatchableGame<'_>, index: &TitleIndex) -> Option<String> {
    let names = names_of(game);
    if names.is_empty() {
        return None;
    }
    let is_pc = game.source != SourceId::Rom
        || PC_SYSTEMS.contains(&game.platform_id.to_lowercase().as_str());
    if !is_pc {
        let group = system_group(game.platform_id);
        let exact = index.by_system.get(&group)?;
        for name in &names {
            if let Some(key) = exact.get(&norm(name)).filter(|k| !k.is_empty()) {
                return Some(key.clone());
            }
        }
        // The same number spelled the other way ("II" / "2") before the subtitle rule, which never takes a plain
        // "Base" for a "Base: Subtitle" whose subtitle a numbered title has (subtitle_of_numbered).
        return sequel_match(&names, &group, index)
            .or_else(|| subtitle_match(&names, &group, Some(exact), index));
    }
    let pc_key = |name: &str| index.pc.get(name).filter(|k| !k.is_empty()).cloned();
    for name in &names {
        if let Some(key) = pc_key(&norm(name)) {
            return Some(key);
        }
    }
    for name in &names {
        if let Some(key) = strip_edition(name)
            .filter(|edition| !edition.is_empty())
            .and_then(|edition| pc_key(&norm(&edition)))
        {
            return Some(key);
        }
    }
    for name in &names {
        let base = strip_edition(name).unwrap_or_else(|| name.clone());
        let dropped = strip_possessive(&base).unwrap_or(base);
        if let Some(key) = pc_key(&format!("{POSSESSIVE}{}", norm(&dropped))) {
            return Some(key);
        }
    }
    // Subtitles against plain PC names only (index.pc also holds the variants above).
    subtitle_match(&names, PC, index.by_system.get(PC), index)
}

/// The recompilation title for a library game, or None. Games streamed from a host are the caller's to skip.
pub fn match_game_to_title<'a, 'c, C: TitleCatalog + ?Sized>(
    game: impl Into<MatchableGame<'a>>,
    catalog: &'c C,
    index: &TitleIndex,
) -> Option<&'c RecompTitle> {
    let game = game.into();
    let key = match_key(&game, index)?;
    catalog.titles().get(&key)
}

/// The version a game uses: the user's choice while it is still one of the title's recompilations, else the first
/// installed one (title order: recommended first), else the title's first.
pub fn default_preferred(
    title: &RecompTitle,
    installed_ids: &[String],
    chosen: Option<&str>,
) -> String {
    if let Some(chosen) = chosen.filter(|c| !c.is_empty()) {
        if title.entries.iter().any(|id| id == chosen) {
            return chosen.to_string();
        }
    }
    title
        .entries
        .iter()
        .find(|id| installed_ids.contains(id))
        .or_else(|| title.entries.first())
        .cloned()
        .unwrap_or_default()
}

/// `metadata.recomp` for a game matched to `title`. `installed`: every installed entry id (any title).
pub fn recomp_info(
    title: &RecompTitle,
    installed: &[String],
    preferred: Option<&str>,
    now: &str,
) -> GameRecompInfo {
    GameRecompInfo {
        title_key: title.key.clone(),
        count: title.entries.len() as i64,
        installed: title
            .entries
            .iter()
            .filter(|id| installed.contains(id))
            .cloned()
            .collect(),
        preferred: default_preferred(title, installed, preferred),
        achievements: None,
        updated_at: now.to_string(),
    }
}

/// Whether a game's stored info already says the same (so the library is not rewritten); `updated_at` is ignored.
pub fn same_recomp_info(a: Option<&GameRecompInfo>, b: &GameRecompInfo) -> bool {
    let Some(a) = a else {
        return false;
    };
    let achievements =
        |info: &GameRecompInfo| info.achievements.as_deref().unwrap_or(&[]).join("\n");
    a.title_key == b.title_key
        && a.count == b.count
        && a.preferred == b.preferred
        && a.installed == b.installed
        && achievements(a) == achievements(b)
}
