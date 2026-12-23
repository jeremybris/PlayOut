//! Pictures for the Filters > Genre choices no line icon fits (the user's Desktop "Icons" set, scaled to 96 px;
//! scripts/build-genre-icons.ps1 makes them), by TAG_FILTERS id. A "mask" picture is a black drawing whose ink
//! GenreIcon paints in the text colour, like the line icons; a "color" one is shown as it is.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;

use crate::assets;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GenrePictureKind {
    Mask,
    Color,
}

impl GenrePictureKind {
    pub const fn as_str(&self) -> &'static str {
        match self {
            GenrePictureKind::Mask => "mask",
            GenrePictureKind::Color => "color",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GenrePicture {
    pub url: String,
    pub kind: GenrePictureKind,
}

/// File slug (the genre id with every run of other characters as "-") -> picture.
static BY_SLUG: LazyLock<HashMap<String, GenrePicture>> = LazyLock::new(|| {
    assets::glob("genre-icons", "png")
        .into_iter()
        .map(|file| match file.stem.strip_suffix(".mask") {
            Some(slug) => (
                slug.to_string(),
                GenrePicture {
                    url: file.url,
                    kind: GenrePictureKind::Mask,
                },
            ),
            None => (
                file.stem,
                GenrePicture {
                    url: file.url,
                    kind: GenrePictureKind::Color,
                },
            ),
        })
        .collect()
});

/// The picture of a Filters > Genre id, or None when it has none.
pub fn genre_picture(genre_id: &str) -> Option<GenrePicture> {
    static OTHERS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("[^a-z0-9]+").expect("static regex"));
    BY_SLUG
        .get(OTHERS.replace_all(genre_id, "-").as_ref())
        .cloned()
}
