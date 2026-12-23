//! Filters > Release's era pictures (scripts/build-era-icons.ps1). The port of eraIcons.test.ts.

use super::era_icons::era_icon;
use super::release_eras::RELEASE_ERAS;

#[test]
fn has_a_picture_for_every_era() {
    assert!(!RELEASE_ERAS.is_empty());
    for era in RELEASE_ERAS.iter() {
        let id: &str = era.id.as_ref();
        assert!(
            era_icon(Some(id)).is_some_and(|url| !url.is_empty()),
            "{id}"
        );
    }
}

#[test]
fn has_none_for_an_unknown_era() {
    assert_eq!(era_icon(Some("y-1970-1980")), None);
    assert_eq!(era_icon(None), None);
}
