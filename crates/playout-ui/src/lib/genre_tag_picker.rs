//! The Edit sheet's Genres & Tags dropdown (screens/game_detail/genres_tags_field.rs): the Filters › Genre choices
//! (lib/steam_tags.rs TAG_FILTERS) and the game's other genres and tags as one checklist over the form's `genres` and
//! `tags` text. Pure, so what a toggle does to the two lists is tested without the UI.
//!
//! A genre or tag counts as a choice by any of its spellings (genre_filter_for: the label, Steam's spelling, the
//! scrapers' other names: "Role-playing (RPG)" and the Steam tag "RPG" are both RPG), so a choice is ticked whichever
//! list holds it, and unticking it takes every spelling out of both lists. Ticking adds the choice's label to the
//! genres, except that a choice unticked while the sheet is open gets back the very strings it had, in their places:
//! ticking it again then leaves the lists as they were, and nothing is saved.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::LazyLock;

use icu_collator::CollatorBorrowed;
use indexmap::IndexMap;
use regex::Regex;
use unicode_normalization::UnicodeNormalization;

use super::format::intl::{js_trim, system_locale};
use super::metadata_form::{join_list, split_list, MetadataForm};
use super::platforms::base_collator;
use super::steam_tags::{genre_filter_for, TagFilter, TAG_FILTERS};
use crate::i18n::t;

/// The two texts of the form the dropdown works on (`Pick<MetadataForm, 'genres' | 'tags'>`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GenreTagLists {
    pub genres: String,
    pub tags: String,
}

impl From<&MetadataForm> for GenreTagLists {
    fn from(form: &MetadataForm) -> Self {
        GenreTagLists {
            genres: form.genres.clone(),
            tags: form.tags.clone(),
        }
    }
}

impl GenreTagLists {
    /// `{ ...form, ...lists }`: puts the two texts into `form`.
    pub fn apply_to(self, form: &mut MetadataForm) {
        form.genres = self.genres;
        form.tags = self.tags;
    }
}

/// One row of the dropdown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GenreTagRow {
    /// A TAG_FILTERS id, or `other:` and the lower-cased text for a genre / tag that is no choice.
    pub id: String,
    pub label: String,
    pub checked: bool,
    /// The Filters › Genre choice; None for a genre / tag of the game that is none ("Indie").
    pub filter: Option<&'static TagFilter>,
}

const OTHER: &str = "other:";

/// The row a genre or tag string belongs to.
pub fn genre_tag_row_id(text: &str) -> String {
    match genre_filter_for(text) {
        Some(filter) => filter.id.clone(),
        None => format!("{OTHER}{}", js_trim(text).to_lowercase()),
    }
}

fn by_label(a: &GenreTagRow, b: &GenreTagRow) -> Ordering {
    static COLLATOR: LazyLock<CollatorBorrowed<'static>> =
        LazyLock::new(|| base_collator(Some(system_locale())));
    COLLATOR.compare(&a.label, &b.label)
}

/// Every genre and tag of a form, genres first (the game's own order).
fn items_of(form: &GenreTagLists) -> Vec<String> {
    let mut items = split_list(&form.genres);
    items.extend(split_list(&form.tags));
    items
}

/// What [`genre_tag_rows`] answers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GenreTagRows {
    pub choices: Vec<GenreTagRow>,
    pub others: Vec<GenreTagRow>,
}

/// The dropdown's rows: every TAG_FILTERS choice, then (`others`) the genres and tags that are no choice, each list
/// alphabetical. Alphabetical rather than ticked-first: a row must not move under the controller when it is toggled,
/// and it is the order Filters › Genre lists them in. `bases`: the values the sheet opened with (what the game shows,
/// the cloud's / scraped values Reset goes back to); their other genres and tags stay listed once unticked, so the row
/// under focus does not vanish and can be ticked again.
pub fn genre_tag_rows(form: &GenreTagLists, bases: &[GenreTagLists]) -> GenreTagRows {
    let on: HashSet<String> = items_of(form)
        .iter()
        .map(|text| genre_tag_row_id(text))
        .collect();
    let mut choices: Vec<GenreTagRow> = TAG_FILTERS
        .iter()
        .map(|filter| GenreTagRow {
            id: filter.id.clone(),
            label: filter.label(),
            checked: on.contains(&filter.id),
            filter: Some(filter),
        })
        .collect();
    choices.sort_by(by_label);
    // The form's own spelling first, then the bases'.
    let mut others: IndexMap<String, GenreTagRow> = IndexMap::new();
    for text in std::iter::once(form).chain(bases).flat_map(items_of) {
        let id = genre_tag_row_id(&text);
        if !id.starts_with(OTHER) || others.contains_key(&id) {
            continue;
        }
        let row = GenreTagRow {
            checked: on.contains(&id),
            id: id.clone(),
            label: text,
            filter: None,
        };
        others.insert(id, row);
    }
    let mut others: Vec<GenreTagRow> = others.into_values().collect();
    others.sort_by(by_label);
    GenreTagRows { choices, others }
}

/// The field's summary: the ticked rows in the game's order (its first genre first), "Action, RPG +3"; "None".
/// `shown`: how many are named, 2 when left out.
pub fn genre_tag_summary(form: &GenreTagLists, shown: Option<usize>) -> String {
    let shown = shown.unwrap_or(2);
    let mut labels: IndexMap<String, String> = IndexMap::new();
    for text in items_of(form) {
        labels.entry(genre_tag_row_id(&text)).or_insert_with(|| {
            genre_filter_for(&text).map_or_else(|| text.clone(), TagFilter::label)
        });
    }
    let all: Vec<String> = labels.into_values().collect();
    if all.is_empty() {
        return t("lib.genreTagPicker.none");
    }
    if all.len() > shown {
        format!("{} +{}", all[..shown].join(", "), all.len() - shown)
    } else {
        all.join(", ")
    }
}

fn same_text(a: &str, b: &str) -> bool {
    js_trim(a).to_lowercase() == js_trim(b).to_lowercase()
}

/// `base`'s strings of row `id` that `list` lacks, put back where they stand in `base` (before the first item that
/// comes after them there; items `base` does not have count as last), so the tags keep Steam's strongest-first order.
fn restore(list: &[String], base: &[String], id: &str) -> Vec<String> {
    let index_in = |text: &str| -> usize {
        base.iter()
            .position(|b| same_text(b, text))
            .unwrap_or(usize::MAX)
    };
    let mut out = list.to_vec();
    for text in base {
        if genre_tag_row_id(text) != id || out.iter().any(|item| same_text(item, text)) {
            continue;
        }
        let at = out
            .iter()
            .position(|item| index_in(item) > index_in(text))
            .unwrap_or(out.len());
        out.insert(at, text.clone());
    }
    out
}

/// The form's genres and tags after `row` was toggled. Ticked: every genre and tag of that row goes (all spellings).
/// Not ticked: the strings `bases` had for it come back to their places, else its label is added to the genres. A list
/// the toggle did not change keeps its text as it was.
pub fn toggle_genre_tag(
    form: &GenreTagLists,
    row: &GenreTagRow,
    bases: &[GenreTagLists],
) -> GenreTagLists {
    let genres = split_list(&form.genres);
    let tags = split_list(&form.tags);
    let of_row = |text: &String| genre_tag_row_id(text) == row.id;
    let mut next_genres: Vec<String>;
    let next_tags: Vec<String>;
    if genres.iter().chain(&tags).any(of_row) {
        next_genres = genres
            .iter()
            .filter(|text| !of_row(text))
            .cloned()
            .collect();
        next_tags = tags.iter().filter(|text| !of_row(text)).cloned().collect();
    } else {
        let merged = |list_of: fn(&GenreTagLists) -> &str| -> Vec<String> {
            let mut out: Vec<String> = Vec::new();
            for text in bases.iter().flat_map(|base| split_list(list_of(base))) {
                if !out.iter().any(|item| same_text(item, &text)) {
                    out.push(text);
                }
            }
            out
        };
        next_genres = restore(&genres, &merged(|base| &base.genres), &row.id);
        next_tags = restore(&tags, &merged(|base| &base.tags), &row.id);
        // A choice goes in by its English name (the label may be translated): genres are the game's data.
        if next_genres == genres && next_tags == tags {
            let name = TAG_FILTERS
                .iter()
                .find(|f| f.id == row.id)
                .map_or(row.label.as_str(), |f| f.name);
            next_genres.push(name.to_string());
        }
    }
    let text_of = |next: Vec<String>, list: Vec<String>, text: &String| -> String {
        if next == list {
            text.clone()
        } else {
            join_list(Some(&next))
        }
    };
    GenreTagLists {
        genres: text_of(next_genres, genres, &form.genres),
        tags: text_of(next_tags, tags, &form.tags),
    }
}

/// At most this many suggestions under the Edit sheet's Genres & Tags search box.
pub const GENRE_TAG_SUGGESTIONS_MAX: usize = 8;

/// Lower case without accents ("Acción" → "accion"), for the search box's matching.
fn fold(text: &str) -> String {
    let plain: String = text
        .nfd()
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .collect();
    js_trim(&plain.to_lowercase()).to_string()
}

/// The Genres & Tags search box's suggestions for `query` (GenresTagsSearch): the dropdown's rows (genre_tag_rows, by
/// their shown names) that the game does not have yet and whose name holds the text, ignoring case and accents. Names
/// that start with it first, then names with a word that starts with it ("Point & Click" for "cl"), then the other
/// matches; alphabetical within each group; at most `max` (GENRE_TAG_SUGGESTIONS_MAX when left out). Nothing for an
/// empty query.
pub fn genre_tag_suggestions(
    query: &str,
    form: &GenreTagLists,
    bases: &[GenreTagLists],
    max: Option<usize>,
) -> Vec<GenreTagRow> {
    static BETWEEN_WORDS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[^\p{L}\p{N}]+").expect("static regex"));
    let q = fold(query);
    if q.is_empty() {
        return Vec::new();
    }
    let rank_of = |name: &str| -> Option<usize> {
        let at = name.find(&q)?;
        Some(if at == 0 {
            0
        } else if BETWEEN_WORDS.split(name).any(|word| word.starts_with(&q)) {
            1
        } else {
            2
        })
    };
    let GenreTagRows { choices, others } = genre_tag_rows(form, bases);
    let mut groups: [Vec<GenreTagRow>; 3] = Default::default();
    for row in choices.into_iter().chain(others) {
        if row.checked {
            continue;
        }
        // The name shown, and the choice's own short name too ("FPS" finds "1st-Person Shooter", "JRPG" its long name).
        let best = [Some(row.label.as_str()), row.filter.map(|f| f.name)]
            .into_iter()
            .flatten()
            .filter_map(|name| rank_of(&fold(name)))
            .min();
        if let Some(best) = best {
            groups[best].push(row);
        }
    }
    groups
        .into_iter()
        .flat_map(|mut group| {
            group.sort_by(by_label);
            group
        })
        .take(max.unwrap_or(GENRE_TAG_SUGGESTIONS_MAX))
        .collect()
}
