//! Tests of collation.rs (no TypeScript counterpart): the orders Node's `Intl.Collator` gives.

use std::cmp::Ordering;

use crate::collation::{
    base_collator, locale_compare_en, locale_compare_en_numeric, numeric_base_collator,
};

#[test]
fn orders_letters_as_each_language_does() {
    let sorted = |language: &str| {
        let collator = base_collator(Some(language));
        let mut words = vec!["Zelda", "Åland", "Öland", "Alan", "Ólafur"];
        words.sort_by(|a, b| collator.compare(a, b));
        words
    };
    assert_eq!(
        sorted("en-US"),
        ["Alan", "Åland", "Ólafur", "Öland", "Zelda"]
    );
    assert_eq!(
        sorted("sv-SE"),
        ["Alan", "Ólafur", "Zelda", "Åland", "Öland"]
    );
    // Not a language code: the root order.
    assert_eq!(sorted("???"), sorted("en"));
}

#[test]
fn ignores_case_and_accents_at_base_strength_only() {
    let base = base_collator(Some("en"));
    assert_eq!(base.compare("Pokémon", "pokemon"), Ordering::Equal);
    assert_eq!(locale_compare_en("pokemon", "Pokemon"), Ordering::Less);
    assert_eq!(locale_compare_en("pokemon", "pokémon"), Ordering::Less);
    assert_eq!(locale_compare_en("a-b", "a(b)"), Ordering::Less);
}

#[test]
fn reads_digits_as_numbers_when_asked() {
    assert_eq!(locale_compare_en("Disc 10", "Disc 2"), Ordering::Less);
    assert_eq!(
        locale_compare_en_numeric("Disc 2", "Disc 10"),
        Ordering::Less
    );
    let numeric = numeric_base_collator(Some("en"));
    assert_eq!(numeric.compare("disc 2", "DISC 10"), Ordering::Less);
    assert_eq!(numeric.compare("01", "1"), Ordering::Equal);
    assert_eq!(
        base_collator(Some("en")).compare("2", "10"),
        Ordering::Greater
    );
}
