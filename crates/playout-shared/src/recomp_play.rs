use std::collections::HashSet;

use indexmap::IndexSet;

use crate::types::{Game, GameRecompInfo, SourceId};

/// The installed recompilation of `info` Play starts: the chosen version if installed, else the first installed.
fn installed_choice(info: Option<&GameRecompInfo>) -> Option<String> {
    let info = info?;
    let first = info.installed.first()?;
    Some(if info.installed.contains(&info.preferred) {
        info.preferred.clone()
    } else {
        first.clone()
    })
}

/// The recompilation that takes a ROM game's place, when Play must start it instead of an emulator: its disc image was
/// deleted once the recompilation was confirmed to work (`rom_removed`), or its game file is no longer where the
/// library had it (`installed` false: moved into the recompilation's folder by hand, say) while a recompilation of it
/// is installed. Then the game page shows Play alone (no UP button) and Play starts this recompilation. None for a game
/// that still has its file, has no installed recompilation, or is a paired host's game.
pub fn recomp_in_place_of(game: &Game) -> Option<String> {
    if game.remote.is_some() {
        return None;
    }
    if let Some(removed) = &game.rom_removed {
        return Some(removed.recomp_id.clone());
    }
    if game.source != SourceId::Rom || game.installed {
        return None;
    }
    installed_choice(game.metadata.recomp.as_ref())
}

/// The game can be played on this PC now: installed here, or its recompilation stands in for it (recomp_in_place_of).
/// The Library's cards, filters and playable-first order go by it, so such a game is not greyed as "Not installed".
pub fn playable_here(game: &Game) -> bool {
    game.installed || recomp_in_place_of(game).is_some()
}

/// The recompilation Play starts for a game: the one standing in for it (recomp_in_place_of), else, while one of its
/// recompilations is installed, that one (the chosen version if installed, else the first installed). Its page then
/// shows Play alone (no UP button) and the Recomp badge in place of the platform's; the Play menu can still start the
/// emulator. None for a game with no installed recompilation, or a paired host's game.
pub fn recomp_to_play(game: &Game) -> Option<String> {
    if game.remote.is_some() {
        return None;
    }
    // An empty id is no recompilation (the original tests it for truthiness).
    if let Some(in_place) = recomp_in_place_of(game).filter(|id| !id.is_empty()) {
        return Some(in_place);
    }
    installed_choice(game.metadata.recomp.as_ref())
}

/// The `metadata.sources` key of a game whose achievement counts came from its recompilation (the recompilation id).
pub const RECOMP_ACHIEVEMENTS_SOURCE: &str = "recomp-achievements";

/// The recompilation whose achievements the game page shows: the one Play starts (recomp_to_play), when PlayOut can
/// read its achievements (GameRecompInfo.achievements). Only a ROM card (a recompilation's own card is one too): a
/// store game (Steam, say) keeps its store's achievements even while a recompilation of it is installed. None
/// otherwise: the game keeps its other achievements, if any.
pub fn recomp_achievements_for(game: &Game) -> Option<String> {
    if game.source != SourceId::Rom {
        return None;
    }
    let id = recomp_to_play(game).filter(|id| !id.is_empty())?;
    let readable = game
        .metadata
        .recomp
        .as_ref()
        .and_then(|info| info.achievements.as_ref())
        .is_some_and(|ids| ids.contains(&id));
    readable.then_some(id)
}

/// "<platform id>\n<recompilation title key>" of a ROM game that has recompilations.
fn stand_in_key(game: &Game) -> Option<String> {
    if game.source != SourceId::Rom {
        return None;
    }
    let title_key = &game.metadata.recomp.as_ref()?.title_key;
    if title_key.is_empty() {
        return None;
    }
    Some(format!("{}\n{}", game.platform_id, title_key))
}

/// Library records that only stand in for a game through its recompilation (their game file gone, not deleted for the
/// recompilation: recomp_in_place_of with the file missing) while another copy of that game is on this PC: the same
/// system's game with the same recompilations (an old record left by a moved or converted file, beside the scan's new
/// one). Their cards are left out, so the game shows once; Play on the other starts the same recompilation.
///
/// The ids come in the games' own order.
// PORT-NOTE: the TypeScript kept each answer in a WeakMap keyed by the `games` array object (the renderer asks again
// with the same array on every render). Rust has no object identity to key a weak cache by, so every call works the
// answer out (one pass over the games); a caller that asks repeatedly memoizes it itself (`use_memo` in the UI).
pub fn stale_stand_ins(games: &[Game]) -> IndexSet<String> {
    // The games of each system and recompilation title that are on this PC (their file there, or deleted for it).
    let mut present: HashSet<String> = HashSet::new();
    for g in games {
        if let Some(key) = stand_in_key(g) {
            if g.remote.is_none() && (g.installed || g.rom_removed.is_some()) {
                present.insert(key);
            }
        }
    }
    let mut stale: IndexSet<String> = IndexSet::new();
    for g in games {
        let Some(key) = stand_in_key(g) else {
            continue;
        };
        if !g.installed
            && g.rom_removed.is_none()
            && recomp_in_place_of(g).is_some_and(|id| !id.is_empty())
            && present.contains(&key)
        {
            stale.insert(g.id.clone());
        }
    }
    stale
}

/// A non-empty string under `key` of the game's `extra`.
fn extra_string(game: &Game, key: &str) -> Option<String> {
    let value = game.extra.as_ref()?.get(key)?.as_str()?;
    (!value.is_empty()).then(|| value.to_string())
}

/// The recompilation a library card is for when the user added it from the recompilations browser (Add to library):
/// a card of that one recompilation, installed or not, kept until the user removes it (whether or not the original
/// game is in the library). None for any other game.
pub fn recomp_added_id(game: &Game) -> Option<String> {
    if game.remote.is_some() {
        return None;
    }
    extra_string(game, "recompAdded")
}

/// A card with no game file that plays a recompilation (streamed to paired PCs as such): a recompilation-only card, or
/// an added one whose recompilation is installed.
pub fn plays_only_recomp(game: &Game) -> bool {
    recomp_only_key(game).is_some()
        || (recomp_added_id(game).is_some()
            && game
                .metadata
                .recomp
                .as_ref()
                .is_some_and(|info| !info.installed.is_empty()))
}

/// A library card that is a recompilation alone: added when a recompilation was installed and its original game was not
/// in the library (`extra.recompOnly` holds the recompilation title's key). It has no game file (a ROM card, not
/// installed, so recomp_in_place_of makes Play start the recompilation); it leaves the library once no recompilation of
/// the game is installed, and merges into the original game when that is added. None for any other game.
pub fn recomp_only_key(game: &Game) -> Option<String> {
    if game.remote.is_some() {
        return None;
    }
    extra_string(game, "recompOnly")
}
