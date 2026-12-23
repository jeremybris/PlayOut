use super::titles::{normalize_game_title, title_key_of, without_brackets, without_version_word};

// normalizeGameTitle

#[test]
fn gives_no_intro_and_catalog_spellings_of_one_game_the_same_form() {
    let want = "legendofzeldamajorasmask";
    assert_eq!(
        normalize_game_title("Legend of Zelda, The - Majora's Mask (USA)"),
        want
    );
    assert_eq!(
        normalize_game_title("The Legend of Zelda: Majora's Mask"),
        want
    );
    assert_eq!(
        normalize_game_title("The Legend of Zelda: Majora’s Mask"),
        want
    );
    assert_eq!(
        normalize_game_title("Legend of Zelda, The: Majora's Mask [!]"),
        want
    );
}

#[test]
fn drops_region_revision_and_dump_tags() {
    assert_eq!(normalize_game_title("Super Mario 64 (USA)"), "supermario64");
    assert_eq!(
        normalize_game_title("Star Fox 64 (USA) (Rev 1)"),
        "starfox64"
    );
    assert_eq!(
        normalize_game_title("Banjo-Kazooie (Europe) (En,Fr,De) [b]"),
        "banjokazooie"
    );
    assert_eq!(
        normalize_game_title("Final Fantasy VII (Disc 1) {SCUS-94163}"),
        "finalfantasyvii"
    );
}

#[test]
fn folds_accents_trademark_signs_and_ampersand() {
    assert_eq!(normalize_game_title("Pokémon Snap"), "pokemonsnap");
    assert_eq!(
        normalize_game_title("Viva Piñata: Trouble in Paradise"),
        "vivapinatatroubleinparadise"
    );
    assert_eq!(normalize_game_title("DOOM™"), "doom");
    assert_eq!(
        normalize_game_title("Halo®: Combat Evolved"),
        "halocombatevolved"
    );
    assert_eq!(
        normalize_game_title("Banjo-Kazooie: Nuts & Bolts"),
        "banjokazooienutsandbolts"
    );
    assert_eq!(normalize_game_title("Naruto Shippūden"), "narutoshippuden");
}

#[test]
fn keeps_every_word_so_different_games_stay_different() {
    assert_eq!(normalize_game_title("Sonic Unleashed"), "sonicunleashed");
    assert_eq!(
        normalize_game_title("007 - Agent Under Fire"),
        "007agentunderfire"
    );
    assert_eq!(
        normalize_game_title("007: Agent Under Fire"),
        "007agentunderfire"
    );
    assert_ne!(
        normalize_game_title("Mega Man X4"),
        normalize_game_title("Mega Man X")
    );
    assert_eq!(normalize_game_title("Theme Park"), "themepark");
    assert_eq!(
        normalize_game_title("Breath of the Wild"),
        "breathofthewild"
    );
    assert_eq!(normalize_game_title("Diablo"), "diablo");
}

#[test]
fn handles_empty_and_symbol_only_names() {
    assert_eq!(normalize_game_title(""), "");
    assert_eq!(normalize_game_title("(USA)"), "");
}

// titleKeyOf

#[test]
fn prefixes_the_system_id() {
    assert_eq!(title_key_of("n64", "Super Mario 64"), "n64:supermario64");
    assert_eq!(
        title_key_of("n64", "The Legend of Zelda: Majora's Mask"),
        title_key_of("n64", "Legend of Zelda, The - Majora's Mask (USA)")
    );
    assert_ne!(title_key_of("pc", "Diablo"), title_key_of("dos", "Diablo"));
}

// years, demos and "Version"

#[test]
fn keeps_a_bracketed_year_or_demo_note_so_different_games_stay_different() {
    assert_eq!(normalize_game_title("Prey (2006)"), "prey2006");
    assert_eq!(normalize_game_title("Prey (openPREY)"), "prey");
    assert_ne!(
        normalize_game_title("Sonic the Hedgehog (2013)"),
        normalize_game_title("Sonic the Hedgehog (USA, Europe)")
    );
    assert_eq!(
        normalize_game_title("Prince of Persia: The Sands of Time (E3 2003 Xbox demo)"),
        "princeofpersiathesandsoftimee32003xboxdemo"
    );
    assert_eq!(normalize_game_title("Game (1999-10-12) (Proto)"), "game");
}

#[test]
fn without_brackets_without_version_word() {
    assert_eq!(
        without_brackets("Doom (1993)(id Software)").as_deref(),
        Some("Doom")
    );
    assert_eq!(without_brackets("Doom"), None);
    assert_eq!(
        without_version_word("Pokemon - Emerald Version (USA, Europe)").as_deref(),
        Some("Pokemon - Emerald")
    );
    assert_eq!(
        without_version_word("Pokémon Platinum Version").as_deref(),
        Some("Pokémon Platinum")
    );
    assert_eq!(without_version_word("Version"), None);
    assert_eq!(without_version_word("Conversion"), None);
}

// Rust only: U+0085 is white space to Rust, not to JavaScript.
#[test]
fn white_space_is_what_javascript_takes_for_it() {
    assert_eq!(without_brackets("Doom\u{85}II"), None);
    assert_eq!(
        without_brackets("Doom\u{FEFF}II").as_deref(),
        Some("Doom II")
    );
    assert_eq!(without_version_word("Doom\u{85}Version"), None);
}
