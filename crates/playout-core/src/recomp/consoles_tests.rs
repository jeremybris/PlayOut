// Port of src/main/recomp/consoles.test.ts.

use super::consoles::{origin_display_name, system_id_for_console, ConsoleSystem};

fn id(text: &str) -> Option<String> {
    system_id_for_console(text).map(|found| found.system_id)
}

#[test]
fn system_id_for_console_maps_every_spelling_to_its_system() {
    let cases: &[(&str, &str)] = &[
        // decomp-buddy's free text (real spellings from plans.json / finds.json)
        ("Nintendo 64", "n64"),
        ("N64", "n64"),
        ("Sony PlayStation", "psx"),
        ("PlayStation", "psx"),
        ("PlayStation 1", "psx"),
        ("PS1", "psx"),
        (
            "Sony PlayStation (Steam remaster: Chrono Cross: The Radical Dreamers Edition)",
            "psx",
        ),
        ("PlayStation 2", "ps2"),
        ("Sony PlayStation 3", "ps3"),
        ("Sony PlayStation 4", "ps4"),
        ("Sony PlayStation 5", "ps5"),
        ("Sony PlayStation Portable", "psp"),
        ("Sony PSP", "psp"),
        ("Xbox 360", "xbox360"),
        ("Microsoft Xbox 360 (Xbox Live Arcade)", "xbox360"),
        ("Xbox 360 (XBLA)", "xbox360"),
        ("Xbox 360 / Sony PlayStation 3", "xbox360"),
        ("PlayStation 3 / Xbox 360", "ps3"),
        ("Microsoft Xbox", "xbox"),
        ("Xbox", "xbox"),
        ("Xbox One", "xboxone"),
        ("Nintendo GameCube", "gc"),
        ("GameCube", "gc"),
        ("Nintendo Wii (WiiWare)", "wii"),
        ("Nintendo Wii U", "wiiu"),
        ("SNES", "snes"),
        ("Super Nintendo", "snes"),
        ("Super Nintendo Entertainment System", "snes"),
        ("Super Famicom", "snes"),
        ("Nintendo Entertainment System", "nes"),
        ("NES", "nes"),
        ("Famicom Disk System", "fds"),
        ("Game Boy Advance", "gba"),
        ("Nintendo Game Boy Color", "gbc"),
        ("Nintendo Game Boy / Game Boy Color", "gb"),
        ("Nintendo DS", "nds"),
        ("Nintendo 3DS", "n3ds"),
        ("Nintendo Switch", "switch"),
        ("Nintendo Switch 2", "switch2"),
        ("Nintendo Virtual Boy", "virtualboy"),
        ("Sega Dreamcast", "dreamcast"),
        ("Dreamcast", "dreamcast"),
        ("Sega Saturn", "saturn"),
        ("Saturn", "saturn"),
        ("Genesis", "genesis"),
        ("Mega Drive", "genesis"),
        ("Sega Mega Drive / Genesis", "genesis"),
        ("Sega 32X", "sega32x"),
        ("Sega Mega-CD / Sega CD", "segacd"),
        ("Sega Game Gear", "gamegear"),
        ("Sega Master System", "mastersystem"),
        ("Arcade", "arcade"),
        ("Sega OutRun arcade", "arcade"),
        ("Atari Star Wars arcade (1983)", "arcade"),
        ("Capcom CP System II (arcade)", "cps2"),
        ("Capcom CPS-2 arcade", "cps2"),
        ("SNK Neo Geo MVS (arcade)", "neogeo"),
        ("Sega Model 2C Arcade / Windows PC (1998)", "model2"),
        ("Namco Triforce arcade system board", "triforce"),
        ("Philips CD-i", "cdimono1"),
        ("Commodore Amiga / PC (MS-DOS)", "amiga"),
        ("Commodore Amiga CD32 / MS-DOS", "amigacd32"),
        ("NEC PC-9801", "pc98"),
        ("Apple Macintosh (classic Mac OS)", "macintosh"),
        // PCs: Windows originals are 'pc', DOS ones 'dos'
        ("PC (Windows)", "pc"),
        ("Microsoft Windows (16-bit)", "pc"),
        ("Windows PC (Steam release)", "pc"),
        ("PC (Windows) / Sony PlayStation", "pc"),
        ("Personal Computer", "pc"),
        ("PC (MS-DOS)", "dos"),
        ("IBM PC (MS-DOS)", "dos"),
        ("MS-DOS", "dos"),
        ("PC (MS-DOS / Windows)", "dos"),
        ("PC (DOS, Windows, Macintosh)", "dos"),
        ("IBM PC (CGA)", "dos"),
        ("Multiple (PC DOS, Atari ST, Amiga, FM Towns)", "dos"),
        // RecompLauncher origin codes
        ("n64", "n64"),
        ("x360", "xbox360"),
        ("xbox", "xbox"),
        ("ps1", "psx"),
        ("ps2", "ps2"),
        ("ps3", "ps3"),
        ("ps4", "ps4"),
        ("ps5", "ps5"),
        ("gc", "gc"),
        ("wii", "wii"),
        ("wiiu", "wiiu"),
        ("snes", "snes"),
        ("gba", "gba"),
        ("gb", "gb"),
        ("gbc", "gbc"),
        ("ds", "nds"),
        ("3ds", "n3ds"),
        ("dc", "dreamcast"),
        ("saturn", "saturn"),
        ("psp", "psp"),
        ("switch", "switch"),
        ("switch2", "switch2"),
        ("nes", "nes"),
        ("vb", "virtualboy"),
        ("genesis", "genesis"),
        ("s32x", "sega32x"),
        ("gg", "gamegear"),
        ("arcade", "arcade"),
        ("cdi", "cdimono1"),
        ("amiga", "amiga"),
        ("pc", "pc"),
    ];
    for (text, expected) in cases {
        assert_eq!(id(text).as_deref(), Some(*expected), "{text} → {expected}");
    }
}

#[test]
fn system_id_for_console_has_no_system_for_unknown_consoles_and_phones() {
    let cases = [
        "other",
        "Others",
        "Unknown",
        "",
        "   ",
        "Android",
        "iOS / Android",
        "Apple iPod Classic",
        "Java ME (J2ME) mobile phone",
        "Windows Mobile / Pocket PC",
        "Windows Phone 7",
        "Mobile and PC (Android, iOS, Windows)",
        "Sony PlayStation Vita",
        "Raspberry Pi",
    ];
    for text in cases {
        assert_eq!(system_id_for_console(text), None, "{text} has no system");
    }
}

#[test]
fn system_id_for_console_gives_the_display_name_with_the_id() {
    assert_eq!(
        system_id_for_console("Microsoft Xbox 360"),
        Some(ConsoleSystem {
            system_id: "xbox360".to_string(),
            console: "Xbox 360".to_string(),
        })
    );
    assert_eq!(
        system_id_for_console("PS1"),
        Some(ConsoleSystem {
            system_id: "psx".to_string(),
            console: "PlayStation".to_string(),
        })
    );
}

#[test]
fn system_id_for_console_ignores_case_and_surrounding_spaces() {
    assert_eq!(id("  NINTENDO 64  ").as_deref(), Some("n64"));
    assert_eq!(id("X360").as_deref(), Some("xbox360"));
}

// PORT-NOTE: the TS "does not throw on non-strings" passed `undefined` and `null`; a `&str` is always a string, so
// what is left of it is the text such a caller passes for none.
#[test]
fn system_id_for_console_does_not_throw_on_non_strings() {
    assert_eq!(system_id_for_console(""), None);
    assert_eq!(system_id_for_console("\u{feff}"), None);
}

#[test]
fn origin_display_name_names_known_systems() {
    assert_eq!(origin_display_name("n64"), "Nintendo 64");
    assert_eq!(origin_display_name("psx"), "PlayStation");
    assert_eq!(origin_display_name("dos"), "MS-DOS");
    assert_eq!(origin_display_name("pc"), "PC");
    assert_eq!(origin_display_name("other"), "Other");
}

#[test]
fn origin_display_name_falls_back_to_the_id_itself() {
    assert_eq!(origin_display_name("3do"), "3DO");
    assert_eq!(origin_display_name("vec"), "VEC");
    assert_eq!(origin_display_name("vectrex"), "Vectrex");
    assert_eq!(origin_display_name(""), "Other");
}
