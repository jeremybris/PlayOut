//! The port of emulatorOrder.test.ts.

use std::cmp::Ordering;
use std::collections::HashSet;

use playout_shared::types::{EmulatorCommand, EmulatorStatus, SystemInfo};

use super::emulator_order::{compare_names, order_choices, order_emulators, order_systems};

fn emulator(name: &str, path: Option<&str>) -> EmulatorStatus {
    EmulatorStatus {
        name: name.to_string(),
        path: path.map(str::to_string),
        ..Default::default()
    }
}

#[test]
fn puts_the_emulators_this_pc_has_first_each_group_alphabetical() {
    let list = [
        emulator("xemu", None),
        emulator("RPCS3", Some("C:/rpcs3.exe")),
        emulator("Dolphin", None),
        emulator("PCSX2", Some("C:/pcsx2.exe")),
        emulator("cemu", None),
        emulator("DuckStation", Some("C:/duck.exe")),
    ];
    let names: Vec<String> = order_emulators(&list).into_iter().map(|e| e.name).collect();
    assert_eq!(
        names,
        ["DuckStation", "PCSX2", "RPCS3", "cemu", "Dolphin", "xemu"]
    );
}

#[test]
fn sorts_the_systems_alphabetically_ignoring_case() {
    let list = ["Sony PlayStation 2", "atari 2600", "Nintendo 64"].map(|name| SystemInfo {
        name: name.to_string(),
        ..Default::default()
    });
    let names: Vec<String> = order_systems(&list).into_iter().map(|s| s.name).collect();
    assert_eq!(names, ["atari 2600", "Nintendo 64", "Sony PlayStation 2"]);
}

#[test]
fn lists_a_systems_available_choices_first() {
    let list = [
        ("mame", "MAME"),
        ("ra", "RetroArch"),
        ("fb", "FinalBurn Neo"),
    ]
    .map(|(id, label)| EmulatorCommand {
        id: id.to_string(),
        label: label.to_string(),
        ..Default::default()
    });
    let available = HashSet::from(["ra".to_string()]);
    let ids: Vec<String> = order_choices(&list, &available)
        .into_iter()
        .map(|c| c.id)
        .collect();
    assert_eq!(ids, ["ra", "fb", "mame"]);
}

/// Not in the original (Intl.Collator did it there): the answers ICU gives for the same pairs.
#[test]
fn compares_names_as_intl_collator_did() {
    for (a, b, expected) in [
        ("PCSX", "PCSX2", Ordering::Less),
        ("Atari 800", "Atari 2600", Ordering::Less),
        ("cemu", "CEMU", Ordering::Equal),
        ("Pokémon", "pokemon", Ordering::Equal),
        ("Straße", "STRASSE", Ordering::Equal),
        ("™", "tm", Ordering::Equal),
        ("01", "1", Ordering::Equal),
        ("が", "カ", Ordering::Equal),
        ("a b", "ab", Ordering::Less),
        ("a-b", "ab", Ordering::Less),
        ("1.5", "1,5", Ordering::Greater),
        ("Wait…", "wait...", Ordering::Equal),
        ("9", "a", Ordering::Less),
        ("z", "Ω", Ordering::Less),
        ("한", "あ", Ordering::Less),
        ("a\u{200B}b", "ab", Ordering::Equal),
    ] {
        assert_eq!(compare_names(a, b), expected, "{a} / {b}");
    }
}
