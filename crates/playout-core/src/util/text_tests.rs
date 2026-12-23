use super::text::{
    clean_rom_title, display_icon_path, format_hours, remove_trademarks, sort_title, CleanedTitle,
};

fn cleaned(title: &str, tags: &[&str]) -> CleanedTitle {
    CleanedTitle {
        title: title.to_string(),
        tags: tags.iter().map(|t| t.to_string()).collect(),
    }
}

// sortTitle

#[test]
fn drops_a_leading_article_and_punctuation() {
    assert_eq!(
        sort_title("The Legend of Zelda: A Link to the Past"),
        "legend of zelda a link to the past"
    );
    assert_eq!(sort_title("A Hat in Time"), "hat in time");
    assert_eq!(sort_title("Half-Life 2"), "half life 2");
}

// cleanRomTitle

#[test]
fn removes_the_extension_and_moves_tags_out_of_the_title() {
    assert_eq!(
        clean_rom_title("Super Mario World (USA) [!].sfc", None),
        cleaned("Super Mario World", &["USA", "!"])
    );
}

#[test]
fn fixes_trailing_articles_and_underscores() {
    assert_eq!(
        clean_rom_title("Legend_of_Zelda,_The_(Europe).zip", None).title,
        "The Legend of Zelda"
    );
}

#[test]
fn keeps_directory_names_when_told_not_to_strip_extensions() {
    assert_eq!(
        clean_rom_title("Shadow of the Colossus.ps3", false).title,
        "Shadow of the Colossus.ps3"
    );
}

#[test]
fn drops_the_dash_left_in_front_of_removed_tags() {
    assert_eq!(
        clean_rom_title("DRIVECLUB - [EU] [EN] [1.28]", false),
        cleaned("DRIVECLUB", &["EU", "EN", "1.28"])
    );
    assert_eq!(clean_rom_title("Game - (USA).sfc", None).title, "Game");
    assert_eq!(clean_rom_title("Spider-Man.sfc", None).title, "Spider-Man");
}

#[test]
fn leaves_a_trimmed_xbox_images_xiso_out_of_the_title() {
    assert_eq!(
        clean_rom_title("007 - From Russia with Love (USA).xiso.iso", None),
        cleaned("007 - From Russia with Love", &["USA"])
    );
    assert_eq!(
        clean_rom_title("Halo (USA) (trimmed).xiso.iso", None),
        cleaned("Halo", &["USA", "trimmed"])
    );
    assert_eq!(clean_rom_title("Halo.XISO.ISO", None).title, "Halo");
    assert_eq!(clean_rom_title("Halo (USA).iso", None).title, "Halo");
    assert_eq!(clean_rom_title("Halo.xiso", None).title, "Halo");
    // Only a trailing .xiso part, and never the whole name.
    assert_eq!(clean_rom_title("Xiso Racer.iso", None).title, "Xiso Racer");
    assert_eq!(clean_rom_title(".xiso.iso", None).title, ".xiso");
}

// formatHours

#[test]
fn formats_minutes() {
    assert_eq!(format_hours(0.0), "0 hours");
    assert_eq!(format_hours(30.0), "30 min");
    assert_eq!(format_hours(1176.0), "19.6 hours");
    assert_eq!(format_hours(120.0), "2 hours");
}

// Not in the TypeScript tests: the JS number formatting the port has to reproduce, and the two untested helpers.

#[test]
fn rounds_like_javascript() {
    // (75 / 60).toFixed(1) is '1.3' (an exact tie goes up), Math.round(30.5) is 31.
    assert_eq!(format_hours(75.0), "1.3 hours");
    assert_eq!(format_hours(30.5), "31 min");
    assert_eq!(format_hours(f64::NAN), "0 hours");
    assert_eq!(format_hours(0.5), "0 hours");
}

#[test]
fn white_space_is_javascripts() {
    // The BOM is white space in JS, U+0085 is not (Rust has it the other way round).
    assert_eq!(remove_trademarks("a\u{FEFF}\u{A0} b"), "a b");
    assert_eq!(remove_trademarks("a\u{85}b"), "a\u{85}b");
    assert_eq!(sort_title("the\u{FEFF}a\u{85}\u{85}b"), "a b");
}

#[test]
fn trademarks_and_display_icons() {
    assert_eq!(remove_trademarks("Halo™:  Reach®"), "Halo: Reach");
    assert_eq!(
        display_icon_path(" \"C:\\x\\game.ico\",0 "),
        "C:\\x\\game.ico"
    );
    assert_eq!(display_icon_path("C:\\x\\game.exe,-101"), "C:\\x\\game.exe");
}
