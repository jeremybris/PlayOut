//! Filters > Platform's choices below the line: the stores, Other and All Stores. The port of lib/storeFilters.ts.

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;
use playout_shared::types::{Game, Platform, PlatformKind, SourceId};

use crate::i18n::t;

/// "Other" below Filters > Platform's line: PC games that are not from one of the stores, such as a game added by its
/// .exe. Kept in the tab's `stores` like a store id; the "*" keeps it apart from every real source id.
pub const OTHER_PC: &str = "*other";

/// "All Stores" below Filters > Platform's line: every PC game, that is every store's game and every Other one (a game
/// added by its .exe), and no emulation game. Kept in the tab's `stores` like a store id; the "*" keeps it apart from
/// every real source id.
pub const ALL_STORES: &str = "*stores";

/// The label of the ALL_STORES choice below Filters > Platform's line, in the language shown.
// PORT-NOTE: `ALL_STORES_LABEL`, an exported `let` that a language subscription reassigned, is this function: it reads
// the language when it is called, so its answer is never an old one (as platform_filters' all_rom_platforms_label).
pub fn all_stores_label() -> String {
    t("lib.stores.all")
}

/// What importing this module did in the renderer (it subscribed the label above to the language).
pub fn init() {
    // Nothing is left to start: all_stores_label reads the language itself. Kept for `app`'s list of modules.
}

/// One choice of Filters > Platform (below the line): a store, or Other, and the name the menu gives it
/// ([`StoreFilter::label`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreFilter {
    /// A store's source id, or OTHER_PC.
    pub id: &'static str,
    /// `None`: Other, whose name is translated.
    name: Option<&'static str>,
}

impl StoreFilter {
    /// The name the menu gives the choice, in the language shown.
    pub fn label(&self) -> String {
        self.name
            .map_or_else(|| t("lib.stores.other"), str::to_string)
    }
}

const fn store(id: SourceId, label: &'static str) -> StoreFilter {
    StoreFilter {
        id: id.as_str(),
        name: Some(label),
    }
}

/// The stores Filters > Platform (below the line) offers, in the menu's order (the user's names, not the stores' own).
pub const STORE_FILTERS: &[StoreFilter] = &[
    store(SourceId::Steam, "Steam"),
    store(SourceId::Epic, "Epic"),
    store(SourceId::Gog, "G.O.G"),
    store(SourceId::Xbox, "Xbox"),
    store(SourceId::Ubisoft, "Ubisoft Connect"),
    store(SourceId::Ea, "EA App"),
    store(SourceId::Battlenet, "Battle.Net"),
];

/// The last choice of Filters > Platform, after the stores (its label read in the language shown).
pub const OTHER_PC_FILTER: StoreFilter = StoreFilter {
    id: OTHER_PC,
    name: None,
};

/// The label of a Filters > Platform (below the line) choice.
pub fn store_filter_label(id: &str) -> String {
    if id == OTHER_PC {
        return OTHER_PC_FILTER.label();
    }
    if id == ALL_STORES {
        return all_stores_label();
    }
    STORE_FILTERS
        .iter()
        .find(|f| f.id == id)
        .map_or_else(|| id.to_string(), StoreFilter::label)
}

/// Whether a source is one of the stores below Filters > Platform's line (ROMs and games added by hand are not).
pub fn is_store_filter(source: SourceId) -> bool {
    STORE_FILTERS.iter().any(|f| f.id == source.as_str())
}

/// The kind of a platform id (store, pc or system); `None` for one the library does not know. Taken as
/// `&PlatformKindOf`, so any such function or closure can be passed by reference.
pub type PlatformKindOf = dyn Fn(&str) -> Option<PlatformKind>;

/// A kind lookup over the library's platforms.
pub fn platform_kind_of(
    platforms_by_id: &IndexMap<String, Platform>,
) -> impl Fn(&str) -> Option<PlatformKind> + Clone + 'static {
    let kinds: HashMap<String, PlatformKind> = platforms_by_id
        .iter()
        .map(|(id, platform)| (id.clone(), platform.kind))
        .collect();
    move |id: &str| kinds.get(id).copied()
}

/// The three families the Library's Platform filter splits games into: a store's game (below the line > a store),
/// an emulated system's game (above the line), and any other PC game, such as one added by its .exe
/// (below the line > Other).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GameFamily {
    Store,
    Emulation,
    OtherPc,
}

impl GameFamily {
    pub const fn as_str(&self) -> &'static str {
        match self {
            GameFamily::Store => "store",
            GameFamily::Emulation => "emulation",
            GameFamily::OtherPc => "other-pc",
        }
    }
}

pub fn game_family(game: &Game, kind_of: &PlatformKindOf) -> GameFamily {
    if is_store_filter(game.source) {
        return GameFamily::Store;
    }
    if game.source == SourceId::Rom || kind_of(&game.platform_id) == Some(PlatformKind::System) {
        return GameFamily::Emulation;
    }
    GameFamily::OtherPc
}

/// The Filters > Platform (below the line) choices that have games in `games` (every copy counts, so a GOG copy shown
/// under its Steam card still offers G.O.G); a store with none (not connected, nothing imported) is not offered, nor
/// Other without a PC game from outside the stores.
pub fn library_store_filters<G: Borrow<Game>>(
    games: &[G],
    kind_of: &PlatformKindOf,
) -> Vec<StoreFilter> {
    let present: HashSet<&str> = games.iter().map(|g| g.borrow().source.as_str()).collect();
    let mut out: Vec<StoreFilter> = STORE_FILTERS
        .iter()
        .filter(|f| present.contains(f.id))
        .copied()
        .collect();
    if games
        .iter()
        .any(|g| game_family(g.borrow(), kind_of) == GameFamily::OtherPc)
    {
        out.push(OTHER_PC_FILTER);
    }
    out
}

/// Whether a game passes Filters > Platform (below the line): any game when nothing is picked, any PC game (a store's
/// or Other) for All Stores, a picked store's game, or for Other a PC game from outside the stores.
pub fn matches_store_filter(
    game: &Game,
    picked: &HashSet<String>,
    kind_of: &PlatformKindOf,
) -> bool {
    if picked.is_empty() || picked.contains(game.source.as_str()) {
        return true;
    }
    let family = game_family(game, kind_of);
    if picked.contains(ALL_STORES) && family != GameFamily::Emulation {
        return true;
    }
    picked.contains(OTHER_PC) && family == GameFamily::OtherPc
}

/// Filters > Platform (below the line) after pressing `value`: "All Stores" is on alone (pressed again: off), and a
/// store or Other pressed while it is on replaces it; otherwise a choice toggles as every choice does.
pub fn pick_store(picked: &[String], value: &str) -> Vec<String> {
    let on = picked.iter().any(|id| id == value);
    if value == ALL_STORES {
        return if on {
            Vec::new()
        } else {
            vec![value.to_string()]
        };
    }
    let mut stores: Vec<String> = picked
        .iter()
        .filter(|id| *id != ALL_STORES && *id != value)
        .cloned()
        .collect();
    if !on {
        stores.push(value.to_string());
    }
    stores
}
