use std::cmp::Ordering;

use crate::convert::{convert_note_text, locale_compare_numeric, ConvertNoteId, CONVERT_PLATFORMS};
use crate::i18n::create_translator;
use crate::platform_icons::system_icon_slug;

// --- Convert platforms ---------------------------------------------------------------------------------------

#[test]
fn are_listed_in_alphabetical_order() {
    let labels: Vec<&str> = CONVERT_PLATFORMS.iter().map(|p| p.label.as_str()).collect();
    let mut sorted = labels.clone();
    sorted.sort_by(|a, b| locale_compare_numeric(a, b));
    assert_eq!(labels, sorted);
    assert_eq!(labels[0], "3DO");
    // The order `localeCompare(b, 'en', { numeric: true })` gives in the original, spelled out: the test above alone
    // would only compare the comparison with itself.
    assert_eq!(
        labels,
        vec![
            "3DO",
            "Amiga CD32",
            "Dreamcast",
            "GameCube",
            "Mega Drive / Genesis",
            "Neo Geo CD",
            "Nintendo 3DS",
            "Nintendo 64",
            "Nintendo DS",
            "Nintendo Switch",
            "Nintendo Switch 2",
            "PC Engine / TurboGrafx-16",
            "PC Engine CD",
            "PC-FX",
            "Philips CD-i",
            "PlayStation",
            "PlayStation 2",
            "PlayStation 3",
            "PlayStation 4",
            "PlayStation 5",
            "PlayStation Portable",
            "Saturn",
            "Sega CD / Mega-CD",
            "Super Nintendo",
            "Wii",
            "Wii U",
            "Xbox",
            "Xbox 360",
        ]
    );
    assert_eq!(locale_compare_numeric("Disc 2", "Disc 10"), Ordering::Less);
    assert_eq!(locale_compare_numeric("a", "A"), Ordering::Less);
    assert_eq!(locale_compare_numeric("Wii", "Wii"), Ordering::Equal);
}

#[test]
fn give_each_platform_its_cards_badge_icon() {
    assert_eq!(system_icon_slug("ps2", Some("Sony")), "playstation2");
    assert_eq!(system_icon_slug("saturn", Some("Sega")), "sega");
    assert_eq!(system_icon_slug("switch2", Some("Nintendo")), "gamepad-2");
}

// --- Convert notes -------------------------------------------------------------------------------------------

// convert_note_text builds its key from the note id, which the i18n key scan cannot see: every id used is checked
// here.
#[test]
fn have_a_text_in_english_and_spanish_for_every_note_a_direction_names() {
    let notes: Vec<ConvertNoteId> = CONVERT_PLATFORMS
        .iter()
        .flat_map(|p| {
            p.pairs.iter().flat_map(|pair| {
                [
                    pair.forward.note,
                    pair.backward.as_ref().and_then(|backward| backward.note),
                ]
            })
        })
        .flatten()
        .collect();
    assert!(notes.len() > 30);
    for lang in ["en", "es"] {
        let t = create_translator(lang);
        for note in &notes {
            assert_ne!(
                convert_note_text(*note, &t),
                format!("settingsConvert.notes.{}", note.as_str()),
                "{lang}"
            );
        }
    }
    assert_eq!(
        convert_note_text(ConvertNoteId::SingleTrack, &create_translator("en")),
        "Single-track games only."
    );
}
