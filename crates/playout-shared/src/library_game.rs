// PlayOut — the game as the screens get it. The main window keeps the whole library in its store (the overlay pages
// fetch only the running game), so the fields only the game page shows (the description, the short description, the
// Steam store screenshots) stay in the core: those came to tens of MB per window for a large library. The game page
// asks for them with api.get_game_details. Applied at the API boundary only (the core's ipc handlers, the remote
// library's event, the mock API): the core's own users of the library (the in-game overlay suite, PeerParty, the
// scrapers) keep the full game.

use crate::types::{
    Game, GameBookkeepingKey, GameDetailKey, GameDetails, GameMetadata, LibraryGame,
    LibrarySnapshot, RemoteLibrary, ScreenLibrarySnapshot, ScreenRemoteLibrary,
};

/// The game page's long fields (api.get_game_details).
pub const GAME_DETAIL_KEYS: &[GameDetailKey] = &[
    GameDetailKey::Description,
    GameDetailKey::ShortDescription,
    GameDetailKey::SteamScreenshots,
];

/// The scrapers' bookkeeping no screen reads.
const BOOKKEEPING_KEYS: &[GameBookkeepingKey] = &[
    GameBookkeepingKey::NameMatchRules,
    GameBookkeepingKey::NameMatchChecked,
    GameBookkeepingKey::Rematch,
    GameBookkeepingKey::RematchTried,
    GameBookkeepingKey::ScrapeMissed,
    GameBookkeepingKey::CoverMissing,
];

/// The names (as in the stored JSON) of the metadata fields the screens' games go without: GAME_DETAIL_KEYS, then the
/// scrapers' bookkeeping.
pub fn left_out_keys() -> Vec<&'static str> {
    GAME_DETAIL_KEYS
        .iter()
        .map(|k| k.as_str())
        .chain(BOOKKEEPING_KEYS.iter().map(|k| k.as_str()))
        .collect()
}

/// Whether the metadata holds one of the left-out fields.
fn has_left_out(metadata: &GameMetadata) -> bool {
    metadata.description.is_some()
        || metadata.short_description.is_some()
        || metadata.steam_screenshots.is_some()
        || metadata.name_match_rules.is_some()
        || metadata.name_match_checked.is_some()
        || metadata.rematch.is_some()
        || metadata.rematch_tried.is_some()
        || metadata.scrape_missed.is_some()
        || metadata.cover_missing.is_some()
}

/// Takes the left-out fields (left_out_keys) out of the metadata.
fn slim(metadata: &mut GameMetadata) {
    metadata.description = None;
    metadata.short_description = None;
    metadata.steam_screenshots = None;
    metadata.name_match_rules = None;
    metadata.name_match_checked = None;
    metadata.rematch = None;
    metadata.rematch_tried = None;
    metadata.scrape_missed = None;
    metadata.cover_missing = None;
}

/// `game` without the game page's long fields and the scrapers' bookkeeping: a copy, the stored game untouched.
pub fn library_game(game: &Game) -> LibraryGame {
    if !has_left_out(&game.metadata) {
        return game.clone();
    }
    // The long fields are moved out of the way for the copy, so they are not copied only to be dropped.
    let metadata = GameMetadata {
        description: None,
        short_description: None,
        steam_screenshots: None,
        name_match_rules: None,
        name_match_checked: None,
        rematch: None,
        rematch_tried: None,
        scrape_missed: None,
        cover_missing: None,
        release_date: game.metadata.release_date.clone(),
        developers: game.metadata.developers.clone(),
        publishers: game.metadata.publishers.clone(),
        genres: game.metadata.genres.clone(),
        tags: game.metadata.tags.clone(),
        rating: game.metadata.rating,
        players: game.metadata.players.clone(),
        hltb: game.metadata.hltb.clone(),
        local_players: game.metadata.local_players.clone(),
        launchbox_genres: game.metadata.launchbox_genres.clone(),
        recomp: game.metadata.recomp.clone(),
        review_score: game.metadata.review_score.clone(),
        steam_tags: game.metadata.steam_tags.clone(),
        difficulty: game.metadata.difficulty,
        achievements: game.metadata.achievements.clone(),
        current_players: game.metadata.current_players.clone(),
        peak_players: game.metadata.peak_players.clone(),
        storage: game.metadata.storage.clone(),
        links: game.metadata.links.clone(),
        sources: game.metadata.sources.clone(),
        updated_at: game.metadata.updated_at.clone(),
        unknown: game.metadata.unknown.clone(),
    };
    Game {
        id: game.id.clone(),
        source: game.source,
        external_id: game.external_id.clone(),
        platform_id: game.platform_id.clone(),
        title: game.title.clone(),
        sort_title: game.sort_title.clone(),
        installed: game.installed,
        owned: game.owned,
        install_dir: game.install_dir.clone(),
        exe_path: game.exe_path.clone(),
        rom_path: game.rom_path.clone(),
        rom_removed: game.rom_removed.clone(),
        launch: game.launch.clone(),
        tracking: game.tracking.clone(),
        launch_options: game.launch_options.clone(),
        launch_name: game.launch_name.clone(),
        hidden: game.hidden,
        hidden_by_store: game.hidden_by_store,
        favorite: game.favorite,
        favorite_at: game.favorite_at.clone(),
        completed: game.completed,
        playtime_minutes: game.playtime_minutes,
        store_playtime_minutes: game.store_playtime_minutes,
        last_played: game.last_played.clone(),
        play_count: game.play_count,
        added_at: game.added_at.clone(),
        metadata,
        media: game.media.clone(),
        metadata_status: game.metadata_status,
        user: game.user.clone(),
        extra: game.extra.clone(),
        remote: game.remote.clone(),
        install_size: game.install_size.clone(),
        unknown: game.unknown.clone(),
    }
}

// PORT-NOTE: added for the Rust port. TS gives a game with none of the left-out fields back as it is (no copy); a
// caller that owns its games gets the same here, with no copy at all.
/// library_game for a game the caller owns: the same game, the left-out fields dropped.
pub fn into_library_game(mut game: Game) -> LibraryGame {
    slim(&mut game.metadata);
    game
}

pub fn library_games(games: &[Game]) -> Vec<LibraryGame> {
    games.iter().map(library_game).collect()
}

/// The library snapshot as the screens get it (api.get_library).
pub fn screen_snapshot(snapshot: &LibrarySnapshot) -> ScreenLibrarySnapshot {
    ScreenLibrarySnapshot {
        games: library_games(&snapshot.games),
        platforms: snapshot.platforms.clone(),
        generated_at: snapshot.generated_at.clone(),
    }
}

/// The paired hosts' games as the screens get them (api.get_remote_library, 'streaming:library').
pub fn screen_remote_library(remote: &RemoteLibrary) -> ScreenRemoteLibrary {
    ScreenRemoteLibrary {
        games: library_games(&remote.games),
        also_on_host: remote.also_on_host.clone(),
        recomp_sources: remote.recomp_sources.clone(),
        updated_at: remote.updated_at.clone(),
    }
}

/// The long fields of a game as shown (the fields it does not have are absent).
pub fn game_details(game: &Game) -> GameDetails {
    let meta = &game.metadata;
    GameDetails {
        description: meta.description.clone(),
        short_description: meta.short_description.clone(),
        steam_screenshots: meta.steam_screenshots.clone(),
    }
}
