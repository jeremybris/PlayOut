//! Port of `src/main/recomp/match.test.ts`.

use std::sync::LazyLock;

use indexmap::IndexMap;
use playout_shared::recomp::RecompTitle;
use playout_shared::types::{GameRecompInfo, GameUserData, SourceId};

use super::match_::{
    build_title_index, default_preferred, main_title, match_game_to_title, recomp_info,
    same_recomp_info, sequel_form, strip_edition, system_group, MatchableGame, SequelForm,
    TitleIndex,
};
use super::titles::title_key_of;

type Catalog = IndexMap<String, RecompTitle>;

fn title_with(system_id: &str, game: &str, entries: &[&str]) -> RecompTitle {
    RecompTitle {
        key: title_key_of(system_id, game).to_string(),
        game: game.to_string(),
        system_id: system_id.to_string(),
        console: system_id.to_string(),
        aliases: None,
        entries: entries.iter().map(|e| e.to_string()).collect(),
    }
}

fn title(system_id: &str, game: &str) -> RecompTitle {
    title_with(system_id, game, &[&format!("id:{game}")])
}

fn aliased(mut title: RecompTitle, aliases: &[&str]) -> RecompTitle {
    title.aliases = Some(aliases.iter().map(|a| a.to_string()).collect());
    title
}

fn catalog_of(titles: Vec<RecompTitle>) -> Catalog {
    titles.into_iter().map(|t| (t.key.clone(), t)).collect()
}

/// The game a test matches (the TS `Parameters<typeof matchGameToTitle>[0]`), owned.
#[derive(Debug, Clone)]
struct G {
    source: SourceId,
    platform_id: String,
    title: String,
    user: Option<GameUserData>,
    rom_path: Option<String>,
}

impl G {
    fn matchable(&self) -> MatchableGame<'_> {
        MatchableGame {
            source: self.source,
            platform_id: &self.platform_id,
            title: &self.title,
            user: self.user.as_ref(),
            rom_path: self.rom_path.as_deref(),
            extra: None,
        }
    }

    fn rom_path(mut self, rom_path: &str) -> G {
        self.rom_path = Some(rom_path.to_string());
        self
    }

    fn title_override(mut self, title: &str) -> G {
        self.user = Some(GameUserData {
            title_override: Some(title.to_string()),
            ..Default::default()
        });
        self
    }
}

fn rom(platform_id: &str, title: &str) -> G {
    G {
        source: SourceId::Rom,
        platform_id: platform_id.to_string(),
        title: title.to_string(),
        user: None,
        rom_path: None,
    }
}

fn pc_from(title: &str, source: SourceId) -> G {
    G {
        source,
        platform_id: if source == SourceId::Manual {
            "pc".to_string()
        } else {
            source.as_str().to_string()
        },
        title: title.to_string(),
        user: None,
        rom_path: None,
    }
}

fn pc(title: &str) -> G {
    pc_from(title, SourceId::Steam)
}

/// The matched title's game name.
fn game_of(g: G, catalog: &Catalog, index: &TitleIndex) -> Option<String> {
    match_game_to_title(g.matchable(), catalog, index).map(|t| t.game.clone())
}

/// The matched title's key.
fn key_of(g: G, catalog: &Catalog, index: &TitleIndex) -> Option<String> {
    match_game_to_title(g.matchable(), catalog, index).map(|t| t.key.clone())
}

fn some(text: &str) -> Option<String> {
    Some(text.to_string())
}

static CATALOG: LazyLock<(Catalog, TitleIndex)> = LazyLock::new(|| {
    let catalog = catalog_of(vec![
        title_with(
            "n64",
            "The Legend of Zelda: Majora's Mask",
            &["github:zelda64recomp/zelda64recomp", "github:other/mm"],
        ),
        title("n64", "The Legend of Zelda: Ocarina of Time"),
        title("n64", "Super Mario 64"),
        title("n64", "Star Fox 64"),
        title("n64", "Mystical Ninja Starring Goemon (Nintendo 64)"),
        title("n64", "Pokémon Snap"),
        title("xbox360", "Sonic Unleashed"),
        title("psx", "Castlevania: Symphony of the Night"),
        title("xbox360", "Symphony of the Night"),
        title("xbox", "007: Agent Under Fire"),
        title("gc", "Sonic Adventure DX: Director’s Cut"),
        title_with("pc", "Diablo", &["github:diasurgical/devilutionx"]),
        title("pc", "Fallout 2"),
        title("pc", "Sid Meier's Civilization II"),
        title("pc", "Plants vs. Zombies"),
        title("dos", "Commander Keen"),
        title("other", "Mercenaries: Playground of Destruction"),
    ]);
    let index = build_title_index(&catalog);
    (catalog, index)
});

fn match_(g: G) -> Option<String> {
    game_of(g, &CATALOG.0, &CATALOG.1)
}

// --- systemGroup ---

#[test]
fn system_group_treats_the_same_hardware_under_different_ids_as_one() {
    assert_eq!(system_group("ps1"), "psx");
    assert_eq!(system_group("x360"), "xbox360");
    assert_eq!(system_group("ngc"), "gc");
    assert_eq!(system_group("ds"), "nds");
    assert_eq!(system_group("megadrive"), "genesis");
    assert_eq!(system_group("n64"), "n64");
    assert_eq!(system_group("dos"), "pc");
    assert_eq!(system_group("windows9x"), "pc");
}

// --- ROM games ---

#[test]
fn rom_games_matches_a_trimmed_xbox_image_trim_games_convert_like_its_full_dump() {
    let catalog = catalog_of(vec![title("xbox", "007: From Russia with Love")]);
    let index = build_title_index(&catalog);
    let xbox = |t: &str, rom_path: Option<&str>| -> Option<String> {
        let g = rom("xbox", t);
        let g = match rom_path {
            Some(p) => g.rom_path(p),
            None => g,
        };
        game_of(g, &catalog, &index)
    };
    let file = "C:/ROMs/xbox/007 - From Russia with Love (USA).xiso.iso";
    assert_eq!(
        xbox("007 - From Russia with Love", Some(file)),
        some("007: From Russia with Love")
    );
    // A record still titled by the old scan: its file's name matches.
    assert_eq!(
        xbox("007 - From Russia with Love.xiso", Some(file)),
        some("007: From Russia with Love")
    );
    assert_eq!(
        xbox(
            "Bond",
            Some("C:/ROMs/xbox/007 - From Russia with Love (trimmed).XISO.iso")
        ),
        some("007: From Russia with Love")
    );
}

#[test]
fn rom_games_matches_a_trimmed_xbox_360_image_the_same_way() {
    let catalog = catalog_of(vec![title("xbox360", "Halo 3")]);
    let index = build_title_index(&catalog);
    let x360 = |t: &str, rom_path: &str| -> Option<String> {
        game_of(rom("xbox360", t).rom_path(rom_path), &catalog, &index)
    };
    let file = "C:/ROMs/xbox360/Halo 3 (USA).xiso.iso";
    assert_eq!(x360("Halo 3", file), some("Halo 3"));
    assert_eq!(x360("Halo 3.xiso", file), some("Halo 3"));
}

#[test]
fn rom_games_matches_no_intro_names_with_region_and_revision_tags() {
    assert_eq!(
        match_(rom("n64", "Super Mario 64 (USA)")),
        some("Super Mario 64")
    );
    assert_eq!(
        match_(rom("n64", "Star Fox 64 (USA) (Rev 1)")),
        some("Star Fox 64")
    );
    assert_eq!(
        match_(rom("n64", "Pokemon Snap (USA) [!]")),
        some("Pokémon Snap")
    );
    assert_eq!(
        match_(rom("n64", "Mystical Ninja Starring Goemon (USA)")),
        some("Mystical Ninja Starring Goemon (Nintendo 64)")
    );
}

#[test]
fn rom_games_handles_the_moved_to_the_end() {
    assert_eq!(
        match_(rom("n64", "Legend of Zelda, The - Majora's Mask (USA)")),
        some("The Legend of Zelda: Majora's Mask")
    );
    assert_eq!(
        match_(rom("n64", "The Legend of Zelda - Majora's Mask")),
        some("The Legend of Zelda: Majora's Mask")
    );
}

#[test]
fn rom_games_matches_on_the_system_only() {
    assert_eq!(match_(rom("psx", "Super Mario 64 (USA)")), None);
    assert_eq!(
        match_(rom(
            "xbox360",
            "Sonic Unleashed (USA, Europe) (En,Ja,Fr,De,Es,It)"
        )),
        some("Sonic Unleashed")
    );
    assert_eq!(match_(rom("n64", "Sonic Unleashed")), None);
    // The same name on two systems is two games.
    assert_eq!(
        match_(rom("psx", "Castlevania - Symphony of the Night (USA)")),
        some("Castlevania: Symphony of the Night")
    );
    assert_eq!(
        match_(rom("xbox360", "Castlevania - Symphony of the Night")),
        None
    );
    assert_eq!(
        match_(rom("xbox360", "Symphony of the Night")),
        some("Symphony of the Night")
    );
}

#[test]
fn rom_games_accepts_aliased_system_ids() {
    assert_eq!(
        match_(rom("ps1", "Castlevania - Symphony of the Night (USA)")),
        some("Castlevania: Symphony of the Night")
    );
    assert_eq!(
        match_(rom("x360", "Sonic Unleashed")),
        some("Sonic Unleashed")
    );
    let aliased = catalog_of(vec![
        title("ps1", "Silent Hill"),
        title("megadrive", "Sonic the Hedgehog"),
    ]);
    let index = build_title_index(&aliased);
    assert_eq!(
        game_of(rom("psx", "Silent Hill (USA)"), &aliased, &index),
        some("Silent Hill")
    );
    assert_eq!(
        game_of(
            rom("genesis", "Sonic The Hedgehog (USA, Europe)"),
            &aliased,
            &index
        ),
        some("Sonic the Hedgehog")
    );
}

#[test]
fn rom_games_matches_007_agent_under_fire_to_007_agent_under_fire() {
    assert_eq!(
        match_(rom("xbox", "007 - Agent Under Fire (USA)")),
        some("007: Agent Under Fire")
    );
}

#[test]
fn rom_games_uses_the_subtitle_rule_only_when_one_title_fits() {
    // The catalog's name adds a subtitle; only one GameCube title starts with "Sonic Adventure DX".
    assert_eq!(
        match_(rom("gc", "Sonic Adventure DX (USA)")),
        some("Sonic Adventure DX: Director’s Cut")
    );
    // "Legend of Zelda, The" is the base of two N64 titles: no guess.
    assert_eq!(match_(rom("n64", "Legend of Zelda, The (USA)")), None);
    // The ROM's name adds a subtitle the catalog lacks.
    assert_eq!(
        match_(rom("n64", "Super Mario 64 - Shindou Edition")),
        some("Super Mario 64")
    );
    // Both sides with different subtitles never match.
    assert_eq!(match_(rom("xbox", "007 - Nightfire (USA)")), None);
}

#[test]
fn rom_games_is_never_fuzzy() {
    assert_eq!(match_(rom("n64", "Super Mario 64 DS")), None);
    assert_eq!(match_(rom("n64", "Star Fox")), None);
    assert_eq!(match_(rom("n64", "Mario 64")), None);
}

#[test]
fn rom_games_falls_back_to_the_user_override_and_the_rom_file_name() {
    assert_eq!(
        match_(rom("n64", "Zelda MM").title_override("Legend of Zelda: Majora's Mask")),
        some("The Legend of Zelda: Majora's Mask")
    );
    assert_eq!(
        match_(
            rom("n64", "Some scraped name")
                .rom_path("D:\\ROMs\\n64\\Star Fox 64 (USA) (Rev 1).z64")
        ),
        some("Star Fox 64")
    );
}

#[test]
fn rom_games_never_matches_catalog_titles_of_unknown_systems() {
    assert_eq!(
        match_(rom("other", "Mercenaries - Playground of Destruction")),
        None
    );
    assert_eq!(
        match_(rom("ps2", "Mercenaries - Playground of Destruction (USA)")),
        None
    );
}

#[test]
fn rom_games_ignores_systems_without_any_recompilation() {
    assert_eq!(match_(rom("snes", "Super Mario World (USA)")), None);
}

// --- PC games ---

#[test]
fn pc_games_matches_source_ports_of_pc_originals_by_name() {
    assert_eq!(match_(pc_from("Diablo", SourceId::Gog)), some("Diablo"));
    assert_eq!(match_(pc_from("Diablo", SourceId::Manual)), some("Diablo"));
    assert_eq!(match_(pc("DIABLO™")), some("Diablo"));
}

#[test]
fn pc_games_matches_ms_dos_originals_too() {
    assert_eq!(
        match_(pc_from("Commander Keen", SourceId::Gog)),
        some("Commander Keen")
    );
    assert_eq!(match_(rom("dos", "Commander Keen")), some("Commander Keen"));
}

#[test]
fn pc_games_drops_store_edition_words_on_either_side() {
    assert_eq!(match_(pc("Diablo + Hellfire")), None);
    assert_eq!(
        match_(pc("Plants vs. Zombies GOTY Edition")),
        some("Plants vs. Zombies")
    );
    assert_eq!(
        match_(pc("Plants vs. Zombies: Game of the Year Edition")),
        some("Plants vs. Zombies")
    );
    assert_eq!(match_(pc("Diablo Gold")), some("Diablo"));
    let goty = catalog_of(vec![title("pc", "Fallout 3 Game of the Year Edition")]);
    assert_eq!(
        game_of(pc("Fallout 3"), &goty, &build_title_index(&goty)),
        some("Fallout 3 Game of the Year Edition")
    );
}

#[test]
fn pc_games_accepts_a_subtitle_the_catalog_lacks_and_a_possessive_in_front() {
    assert_eq!(
        match_(pc("Fallout 2: A Post Nuclear Role Playing Game")),
        some("Fallout 2")
    );
    assert_eq!(
        match_(pc("Civilization II")),
        some("Sid Meier's Civilization II")
    );
    assert_eq!(match_(pc("Fallout")), None);
}

#[test]
fn pc_games_does_not_match_console_titles_to_pc_games() {
    assert_eq!(match_(pc("Super Mario 64")), None);
    assert_eq!(match_(pc("Sonic Unleashed")), None);
}

// --- helpers ---

#[test]
fn helpers_strip_edition() {
    assert_eq!(strip_edition("Diablo Gold"), some("Diablo"));
    assert_eq!(strip_edition("Doom Classic"), some("Doom"));
    assert_eq!(strip_edition("Some Game Steam Edition"), some("Some Game"));
    assert_eq!(strip_edition("Gold"), None);
    assert_eq!(strip_edition("Golden Sun"), None);
    assert_eq!(strip_edition("Diablo"), None);
}

#[test]
fn helpers_main_title() {
    assert_eq!(
        main_title("Legend of Zelda, The - Majora's Mask"),
        some("legendofzelda")
    );
    assert_eq!(main_title("Spider-Man"), None);
    assert_eq!(main_title("X: The Game"), None);
    assert_eq!(main_title("Super Mario 64"), None);
}

// --- preferred version and recomp info ---

fn mm() -> RecompTitle {
    title_with(
        "n64",
        "The Legend of Zelda: Majora's Mask",
        &["a", "b", "c"],
    )
}

fn ids(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

#[test]
fn default_preferred_the_choice_else_an_installed_one_in_title_order_else_the_first() {
    let mm = mm();
    assert_eq!(default_preferred(&mm, &[], Some("b")), "b");
    assert_eq!(default_preferred(&mm, &ids(&["c"]), Some("gone")), "c");
    assert_eq!(default_preferred(&mm, &ids(&["c", "b"]), None), "b");
    assert_eq!(default_preferred(&mm, &[], None), "a");
    let empty = RecompTitle {
        entries: vec![],
        ..mm.clone()
    };
    assert_eq!(default_preferred(&empty, &[], None), "");
}

#[test]
fn recomp_info_lists_only_this_titles_installed_entries() {
    let mm = mm();
    let info = recomp_info(
        &mm,
        &ids(&["other-game", "c", "a"]),
        None,
        "2026-11-14T00:00:00.000Z",
    );
    assert_eq!(
        info,
        GameRecompInfo {
            title_key: mm.key.clone(),
            count: 3,
            installed: ids(&["a", "c"]),
            preferred: "a".to_string(),
            achievements: None,
            updated_at: "2026-11-14T00:00:00.000Z".to_string(),
        }
    );
}

#[test]
fn same_recomp_info_ignores_updated_at_only() {
    let mm = mm();
    let a = recomp_info(&mm, &ids(&["a"]), Some("b"), "2026-01-01T00:00:00.000Z");
    assert!(same_recomp_info(
        Some(&a),
        &recomp_info(&mm, &ids(&["a"]), Some("b"), "2026-11-14T00:00:00.000Z")
    ));
    assert!(!same_recomp_info(None, &a));
    assert!(!same_recomp_info(
        Some(&a),
        &recomp_info(&mm, &ids(&["a", "b"]), Some("b"), "x")
    ));
    assert!(!same_recomp_info(
        Some(&a),
        &recomp_info(&mm, &ids(&["a"]), Some("c"), "x")
    ));
    let two = RecompTitle {
        entries: ids(&["a", "b"]),
        ..mm.clone()
    };
    assert!(!same_recomp_info(
        Some(&a),
        &recomp_info(&two, &ids(&["a"]), Some("b"), "x")
    ));
    let other = GameRecompInfo {
        title_key: "n64:other".to_string(),
        ..a.clone()
    };
    assert!(!same_recomp_info(Some(&a), &other));
}

// --- false friends ---

static FRIENDS: LazyLock<(Catalog, TitleIndex)> = LazyLock::new(|| {
    let catalog = catalog_of(vec![
        title("pc", "Call of Duty"),
        title("dos", "Grand Theft Auto"),
        title("pc", "Tomb Raider"),
        title("pc", "DOOM"),
        title("dos", "Fallout"),
        title("pc", "Fallout 2"),
        title("dos", "Heretic"),
        title("pc", "Minecraft Classic (CrossCraft Classic Client)"),
        title("pc", "RuneScape Classic"),
        title("pc", "Spelunky Classic"),
        title("pc", "Diablo"),
        title("pc", "Rodent's Revenge (Open Rodent's Revenge)"),
        title("pc", "Chip's Challenge"),
        title("pc", "Sid Meier's Civilization II"),
        title("pc", "Fallout 3 Game of the Year Edition"),
        title("pc", "Prey (2006)"),
        title("gba", "Pokemon Emerald"),
        title("gba", "Pokémon FireRed"),
        title("nds", "Pokémon Platinum Version"),
        title("arcade", "SpikeOut: Final Edition"),
        title("neogeo", "The King of Fighters '98"),
        title("dos", "Commander Keen"),
    ]);
    let index = build_title_index(&catalog);
    (catalog, index)
});

fn m(g: G) -> Option<String> {
    game_of(g, &FRIENDS.0, &FRIENDS.1)
}

#[test]
fn false_friends_never_takes_a_pc_sequel_or_spin_off_for_the_series_first_game() {
    assert_eq!(m(pc("Call of Duty: Black Ops")), None);
    assert_eq!(m(pc("Call of Duty: World at War")), None);
    assert_eq!(m(pc("Grand Theft Auto: Vice City")), None);
    assert_eq!(m(pc("Tomb Raider: Legend")), None);
    assert_eq!(m(pc("DOOM: The Dark Ages")), None);
    assert_eq!(m(pc("Fallout: London")), None);
    // A store tagline on the same game still matches.
    assert_eq!(
        m(pc_from(
            "Fallout 2: A Post Nuclear Role Playing Game",
            SourceId::Gog
        )),
        some("Fallout 2")
    );
    assert_eq!(
        m(pc("Heretic: Shadow of the Serpent Riders")),
        some("Heretic")
    );
    assert_eq!(m(pc("DOOM")), some("DOOM"));
}

#[test]
fn false_friends_drops_edition_words_only_from_the_librarys_name_but_store_editions_from_both() {
    assert_eq!(m(pc("Minecraft")), None);
    assert_eq!(m(pc("RuneScape")), None);
    assert_eq!(m(pc("Spelunky")), None);
    assert_eq!(m(pc("Diablo Gold")), some("Diablo"));
    assert_eq!(
        m(pc("Fallout 3")),
        some("Fallout 3 Game of the Year Edition")
    );
}

#[test]
fn false_friends_drops_only_a_publishers_or_designers_possessive() {
    assert_eq!(m(pc_from("Montezuma's Revenge", SourceId::Gog)), None);
    assert_eq!(m(pc("Hunter's Challenge")), None);
    assert_eq!(
        m(pc("Civilization II")),
        some("Sid Meier's Civilization II")
    );
}

#[test]
fn false_friends_keeps_a_year_in_the_name_but_not_a_tosec_year_tag() {
    assert_eq!(m(pc("Prey")), None);
    assert_eq!(
        m(pc_from("Prey (2006)", SourceId::Gog)),
        some("Prey (2006)")
    );
    assert_eq!(
        m(rom("dos", "Commander Keen (1990)(Apogee)")),
        some("Commander Keen")
    );
}

#[test]
fn false_friends_matches_no_intro_version_names() {
    assert_eq!(
        m(rom("gba", "Pokemon - Emerald Version (USA, Europe)")),
        some("Pokemon Emerald")
    );
    assert_eq!(
        m(rom(
            "gba",
            "Pokemon - FireRed Version (USA, Europe) (Rev 1)"
        )),
        some("Pokémon FireRed")
    );
    assert_eq!(
        m(rom("nds", "Pokemon - Platinum Version (USA)")),
        some("Pokémon Platinum Version")
    );
    assert_eq!(
        m(rom("nds", "Pokemon Platinum")),
        some("Pokémon Platinum Version")
    );
}

#[test]
fn false_friends_treats_every_arcade_board_as_arcade() {
    assert_eq!(system_group("model3"), "arcade");
    assert_eq!(system_group("neogeo"), "arcade");
    assert_eq!(
        m(rom("model3", "SpikeOut: Final Edition")),
        some("SpikeOut: Final Edition")
    );
    assert_eq!(
        m(rom("mame", "King of Fighters '98, The")),
        some("The King of Fighters '98")
    );
    assert_eq!(
        m(rom("neogeo", "The King of Fighters '98 (NGM-2420)")),
        some("The King of Fighters '98")
    );
}

// --- a title's other names (RecompTitle.aliases) ---

fn philosopher() -> RecompTitle {
    aliased(
        title("xbox", "Harry Potter and the Philosopher's Stone"),
        &["Harry Potter and the Sorcerer's Stone"],
    )
}

#[test]
fn aliases_finds_a_console_game_under_another_regions_name_on_that_console_only() {
    let catalog = catalog_of(vec![philosopher()]);
    let index = build_title_index(&catalog);
    let m = |g: G| game_of(g, &catalog, &index);
    let file = "C:/ROMs/xbox/Harry Potter and the Sorcerer's Stone (USA) (En,Es).xiso.iso";
    assert_eq!(
        m(rom("xbox", "Harry Potter and the Sorcerer's Stone").rom_path(file)),
        some("Harry Potter and the Philosopher's Stone")
    );
    assert_eq!(
        m(rom("xbox", "Harry Potter and the Philosopher's Stone")),
        some("Harry Potter and the Philosopher's Stone")
    );
    // The PlayStation 2 and PC games of that name are other games.
    assert_eq!(m(rom("ps2", "Harry Potter and the Sorcerer's Stone")), None);
    assert_eq!(m(pc("Harry Potter and the Sorcerer's Stone")), None);
}

#[test]
fn aliases_lets_a_titles_own_name_win_over_another_titles_alias() {
    let sorcerer = title("xbox", "Harry Potter and the Sorcerer's Stone");
    for titles in [
        vec![philosopher(), sorcerer.clone()],
        vec![sorcerer.clone(), philosopher()],
    ] {
        let catalog = catalog_of(titles);
        let index = build_title_index(&catalog);
        assert_eq!(
            key_of(
                rom("xbox", "Harry Potter and the Sorcerer's Stone"),
                &catalog,
                &index
            ),
            Some(sorcerer.key.clone())
        );
    }
}

#[test]
fn aliases_lets_a_titles_version_less_name_win_over_an_earlier_titles_alias() {
    let both = aliased(
        title("nds", "Pokemon Black / Pokemon White"),
        &["Pokémon Black Version"],
    );
    let black = title("nds", "Pokémon Black Version");
    let catalog = catalog_of(vec![both, black.clone()]);
    let index = build_title_index(&catalog);
    assert_eq!(
        key_of(rom("nds", "Pokemon Black"), &catalog, &index),
        Some(black.key)
    );
}

#[test]
fn aliases_ignores_the_aliases_of_a_pc_title() {
    let catalog = catalog_of(vec![aliased(title("pc", "Prey (2006)"), &["Prey"])]);
    let index = build_title_index(&catalog);
    assert_eq!(key_of(pc("Prey"), &catalog, &index), None);
    assert_eq!(key_of(rom("windows", "Prey"), &catalog, &index), None);
}

// --- sequel numbers ---

// The user's disc: "Ratchet & Clank - Going Commando (USA) (v2.00).chd"; the catalogs call the game "Ratchet & Clank
// 2: Going Commando" (RAC-RS 2), decomp-buddy also "Ratchet & Clank: Going Commando (RAC-RS 2)", so the catalog lists
// the numberless spelling as the title's alias; the first game "Ratchet & Clank" (rac-rs) is there too.
const DISC_FILE: &str =
    "C:/Emulation/roms/ps2/Part 1/Ratchet & Clank - Going Commando (USA) (v2.00).chd";

fn disc() -> G {
    rom("ps2", "Ratchet & Clank - Going Commando").rom_path(DISC_FILE)
}

fn rac1() -> RecompTitle {
    title_with("ps2", "Ratchet & Clank", &["github:asobicodes/rac-rs"])
}

fn rac2() -> RecompTitle {
    title_with(
        "ps2",
        "Ratchet & Clank 2: Going Commando",
        &["github:asobicodes/rac-rs2"],
    )
}

fn joined() -> RecompTitle {
    aliased(rac2(), &["Ratchet & Clank: Going Commando"])
}

/// A matcher over a catalog of `titles`, answering the matched title's key.
fn on(titles: Vec<RecompTitle>) -> impl Fn(G) -> Option<String> {
    let catalog = catalog_of(titles);
    let index = build_title_index(&catalog);
    move |g: G| key_of(g, &catalog, &index)
}

#[test]
fn sequel_numbers_matches_the_users_disc_to_the_title_through_its_numberless_alias_never_to_the_first_game(
) {
    let (rac1, rac2) = (rac1(), rac2());
    for m in [
        on(vec![rac1.clone(), joined()]),
        on(vec![joined(), rac1.clone()]),
    ] {
        assert_eq!(m(disc()), Some(rac2.key.clone()));
        assert_eq!(
            m(rom("ps2", "Some scraped name").rom_path(DISC_FILE)),
            Some(rac2.key.clone())
        );
        assert_eq!(
            m(rom("ps2", "Ratchet & Clank: Going Commando")),
            Some(rac2.key.clone())
        );
        assert_eq!(
            m(rom("ps2", "Ratchet & Clank 2 - Going Commando (Europe)")),
            Some(rac2.key.clone())
        );
        // The first game is still the first game.
        assert_eq!(
            m(rom("ps2", "Ratchet & Clank (USA)")),
            Some(rac1.key.clone())
        );
    }
}

#[test]
fn sequel_numbers_never_takes_the_first_game_for_base_subtitle_when_a_numbered_title_has_that_subtitle(
) {
    let (rac1, rac2) = (rac1(), rac2());
    // No proof the disc is game 2 (no alias): no match rather than the first game.
    for m in [
        on(vec![rac1.clone(), rac2.clone()]),
        on(vec![rac2.clone(), rac1.clone()]),
    ] {
        assert_eq!(m(disc()), None);
        assert_eq!(
            m(rom("ps2", "Ratchet & Clank (USA)")),
            Some(rac1.key.clone())
        );
    }
    // A subtitle no numbered title has still finds the plain title (as before).
    assert_eq!(
        on(vec![rac1.clone(), rac2])(rom("ps2", "Ratchet & Clank - Collector Edition (USA)")),
        Some(rac1.key)
    );
}

#[test]
fn sequel_numbers_never_matches_a_name_with_a_number_to_one_without_a_series_can_share_a_subtitle()
{
    // SOCOM: U.S. Navy SEALs (2002) and SOCOM II: U.S. Navy SEALs (2003) are two games.
    let socom2 = title("ps2", "SOCOM II: U.S. Navy SEALs");
    assert_eq!(
        on(vec![socom2])(rom("ps2", "SOCOM - U.S. Navy SEALs (USA)")),
        None
    );
    let socom1 = title("ps2", "SOCOM: U.S. Navy SEALs");
    assert_eq!(
        on(vec![socom1.clone()])(rom("ps2", "SOCOM II - U.S. Navy SEALs (USA)")),
        None
    );
    assert_eq!(
        on(vec![socom1, title("ps2", "SOCOM 3: U.S. Navy SEALs")])(rom(
            "ps2",
            "SOCOM II - U.S. Navy SEALs"
        )),
        None
    );
    let sw2 = title("ps2", "Samurai Warriors 2: Xtreme Legends");
    assert_eq!(
        on(vec![sw2])(rom("ps2", "Samurai Warriors - Xtreme Legends (USA)")),
        None
    );
    // Kingdom Hearts - Final Mix is the first game: never the KH II title; the plain title is not proven either.
    let kh = on(vec![
        title("ps2", "Kingdom Hearts"),
        title("ps2", "Kingdom Hearts II: Final Mix"),
    ]);
    assert_eq!(kh(rom("ps2", "Kingdom Hearts - Final Mix (Japan)")), None);
    assert_ne!(
        kh(rom("ps2", "Kingdom Hearts (USA)")),
        Some(title("ps2", "Kingdom Hearts II: Final Mix").key)
    );
}

#[test]
fn sequel_numbers_matches_one_number_spelled_the_other_way_ii_and_2() {
    let jak = title("ps2", "Jak 2: Renegade");
    assert_eq!(
        on(vec![jak.clone()])(rom("ps2", "Jak II - Renegade (USA)")),
        Some(jak.key.clone())
    );
    let socom = title("ps2", "SOCOM II: U.S. Navy SEALs");
    assert_eq!(
        on(vec![socom.clone()])(rom("ps2", "SOCOM 2 - U.S. Navy SEALs")),
        Some(socom.key)
    );
    // Another number is another game, and so is no number.
    assert_eq!(on(vec![jak.clone()])(rom("ps2", "Jak 3 - Renegade")), None);
    assert_eq!(on(vec![jak])(rom("ps2", "Jak - Renegade")), None);
}

#[test]
fn sequel_numbers_never_takes_base_for_base_2_or_another_subtitle() {
    let rac2 = rac2();
    let m = on(vec![joined()]);
    assert_eq!(m(rom("ps2", "Ratchet & Clank (USA)")), None);
    assert_eq!(m(rom("ps2", "Ratchet & Clank 3 - Going Commando")), None);
    assert_eq!(
        m(rom("ps2", "Ratchet & Clank - Up Your Arsenal (USA)")),
        None
    );
    // The catalog's subtitle added (as before).
    assert_eq!(m(rom("ps2", "Ratchet & Clank 2")), Some(rac2.key));
    let no_subtitle = on(vec![title("ps2", "Ratchet & Clank 2")]);
    assert_eq!(no_subtitle(rom("ps2", "Ratchet & Clank (USA)")), None);
    // Another system is another game.
    assert_eq!(
        on(vec![joined()])(rom("ps3", "Ratchet & Clank - Going Commando")),
        None
    );
}

#[test]
fn sequel_numbers_is_for_console_games_only() {
    let m = on(vec![title(
        "pc",
        "Fallout 2: A Post Nuclear Role Playing Game",
    )]);
    assert_eq!(m(pc("Fallout: A Post Nuclear Role Playing Game")), None);
}

#[test]
fn sequel_numbers_sequel_form() {
    assert_eq!(
        sequel_form("Ratchet & Clank 2: Going Commando"),
        Some(SequelForm {
            base: "ratchetandclank".to_string(),
            subtitle: "goingcommando".to_string(),
            number: Some(2),
        })
    );
    assert_eq!(
        sequel_form("Ratchet & Clank - Going Commando (USA) (v2.00)"),
        Some(SequelForm {
            base: "ratchetandclank".to_string(),
            subtitle: "goingcommando".to_string(),
            number: None,
        })
    );
    assert_eq!(
        sequel_form("Final Fantasy XII: Revenant Wings").and_then(|f| f.number),
        Some(12)
    );
    assert_eq!(
        sequel_form("Mega Man X: Command Mission").map(|f| f.number),
        Some(None)
    );
    assert_eq!(sequel_form("Ratchet & Clank 2"), None);
    assert_eq!(sequel_form("Ratchet & Clank: Short"), None);
    assert_eq!(sequel_form("XY 2: Going Commando"), None);
    assert_eq!(
        sequel_form("Spider-Man 2: Enter Electro").map(|f| f.base),
        some("spiderman")
    );
    assert_eq!(
        sequel_form("Prince of Persia: The Sands of Time (Demo)"),
        None
    );
}
