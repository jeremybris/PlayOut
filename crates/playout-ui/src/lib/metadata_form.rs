//! The Edit sheet's form (screens/game_detail/game_edit_sheet.rs): every editable metadata field as the text its
//! controls hold, and the edit a Save sends. Pure, so the round trip is tested without the UI.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use anyhow::{anyhow, bail};
use playout_shared::metadata_edit::{
    controls_from_picks, controls_picks, sort_controls_picks, ControllerSupport, ControlsEdit,
    ControlsOption, DifficultyEdit, MetadataEdit, MetadataEditField, MetadataEditHltb,
    MetadataEditReviewScore, MetadataLayers, MetadataOrigin, ReviewSource, VrSupport,
    CONTROLS_ROWS, METADATA_EDIT_FIELDS,
};
use regex::Regex;

use super::format::intl::{js_round, js_trim};
use crate::i18n::t;

/// What the Edit sheet's controls hold.
#[derive(Debug, Clone, PartialEq)]
pub struct MetadataForm {
    pub title: String,
    pub description: String,
    pub short_description: String,
    pub release_date: String,
    /// Comma-separated.
    pub developers: String,
    pub publishers: String,
    pub genres: String,
    pub tags: String,
    /// '' = not known, '0' = none, '1'..: the count.
    pub local_players: String,
    /// The Controls rows (CONTROLS_ROWS of them, more only when the controls have more picks): each a CONTROLS_OPTIONS
    /// value. Compared as the set of non-None picks (sort_controls_picks), so repeats and the rows' order change
    /// nothing and controls are only rewritten when the set changes. Three None rows = back to the cloud's / scraped
    /// value (form_save).
    pub controls: Vec<ControlsOption>,
    pub hltb_main: String,
    pub hltb_extra: String,
    pub hltb_completionist: String,
    pub hltb_solo: String,
    /// '' = no score.
    pub score: String,
    pub score_source: ReviewSource,
    /// Default ('') = no pick (Medium), else a level.
    pub difficulty: DifficultyEdit,
}

/// A key of [`MetadataForm`] (the TS `keyof MetadataForm`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MetadataFormKey {
    Title,
    Description,
    ShortDescription,
    ReleaseDate,
    Developers,
    Publishers,
    Genres,
    Tags,
    LocalPlayers,
    Controls,
    HltbMain,
    HltbExtra,
    HltbCompletionist,
    HltbSolo,
    Score,
    ScoreSource,
    Difficulty,
}

/// Access by key (the TS code reads and writes `form[key]`).
impl MetadataForm {
    /// `String(form[key])`.
    pub fn text(&self, key: MetadataFormKey) -> String {
        match key {
            MetadataFormKey::Controls => self
                .controls
                .iter()
                .map(ControlsOption::as_str)
                .collect::<Vec<_>>()
                .join(","),
            MetadataFormKey::ScoreSource => self.score_source.as_str().to_string(),
            MetadataFormKey::Difficulty => self.difficulty.as_str().to_string(),
            _ => self.text_ref(key).cloned().unwrap_or_default(),
        }
    }

    /// `form[key] = value` for a key that holds text; the other three (controls, scoreSource, difficulty) have types of
    /// their own and are left alone.
    pub fn set_text(&mut self, key: MetadataFormKey, value: String) {
        if let Some(text) = self.text_mut(key) {
            *text = value;
        }
    }

    /// `form[key] = from[key]`.
    pub fn copy_key_from(&mut self, from: &MetadataForm, key: MetadataFormKey) {
        match key {
            MetadataFormKey::Controls => self.controls = from.controls.clone(),
            MetadataFormKey::ScoreSource => self.score_source = from.score_source,
            MetadataFormKey::Difficulty => self.difficulty = from.difficulty,
            _ => self.set_text(key, from.text(key)),
        }
    }

    fn text_ref(&self, key: MetadataFormKey) -> Option<&String> {
        Some(match key {
            MetadataFormKey::Title => &self.title,
            MetadataFormKey::Description => &self.description,
            MetadataFormKey::ShortDescription => &self.short_description,
            MetadataFormKey::ReleaseDate => &self.release_date,
            MetadataFormKey::Developers => &self.developers,
            MetadataFormKey::Publishers => &self.publishers,
            MetadataFormKey::Genres => &self.genres,
            MetadataFormKey::Tags => &self.tags,
            MetadataFormKey::LocalPlayers => &self.local_players,
            MetadataFormKey::HltbMain => &self.hltb_main,
            MetadataFormKey::HltbExtra => &self.hltb_extra,
            MetadataFormKey::HltbCompletionist => &self.hltb_completionist,
            MetadataFormKey::HltbSolo => &self.hltb_solo,
            MetadataFormKey::Score => &self.score,
            MetadataFormKey::Controls
            | MetadataFormKey::ScoreSource
            | MetadataFormKey::Difficulty => return None,
        })
    }

    fn text_mut(&mut self, key: MetadataFormKey) -> Option<&mut String> {
        Some(match key {
            MetadataFormKey::Title => &mut self.title,
            MetadataFormKey::Description => &mut self.description,
            MetadataFormKey::ShortDescription => &mut self.short_description,
            MetadataFormKey::ReleaseDate => &mut self.release_date,
            MetadataFormKey::Developers => &mut self.developers,
            MetadataFormKey::Publishers => &mut self.publishers,
            MetadataFormKey::Genres => &mut self.genres,
            MetadataFormKey::Tags => &mut self.tags,
            MetadataFormKey::LocalPlayers => &mut self.local_players,
            MetadataFormKey::HltbMain => &mut self.hltb_main,
            MetadataFormKey::HltbExtra => &mut self.hltb_extra,
            MetadataFormKey::HltbCompletionist => &mut self.hltb_completionist,
            MetadataFormKey::HltbSolo => &mut self.hltb_solo,
            MetadataFormKey::Score => &mut self.score,
            MetadataFormKey::Controls
            | MetadataFormKey::ScoreSource
            | MetadataFormKey::Difficulty => return None,
        })
    }
}

/// The form keys each field is made of.
pub static FIELD_FORM_KEYS: LazyLock<HashMap<MetadataEditField, &'static [MetadataFormKey]>> =
    LazyLock::new(|| {
        use MetadataFormKey as Key;
        METADATA_EDIT_FIELDS
            .iter()
            .map(|field| {
                let keys: &'static [MetadataFormKey] = match field {
                    MetadataEditField::Title => &[Key::Title],
                    MetadataEditField::Description => &[Key::Description],
                    MetadataEditField::ShortDescription => &[Key::ShortDescription],
                    MetadataEditField::ReleaseDate => &[Key::ReleaseDate],
                    MetadataEditField::Developers => &[Key::Developers],
                    MetadataEditField::Publishers => &[Key::Publishers],
                    MetadataEditField::Genres => &[Key::Genres],
                    MetadataEditField::Tags => &[Key::Tags],
                    MetadataEditField::LocalPlayers => &[Key::LocalPlayers],
                    MetadataEditField::Controls => &[Key::Controls],
                    MetadataEditField::Hltb => &[
                        Key::HltbMain,
                        Key::HltbExtra,
                        Key::HltbCompletionist,
                        Key::HltbSolo,
                    ],
                    MetadataEditField::ReviewScore => &[Key::Score, Key::ScoreSource],
                    MetadataEditField::Difficulty => &[Key::Difficulty],
                };
                (*field, keys)
            })
            .collect()
    });

/// The Controls rows that show a set of picks: one per pick, then None up to CONTROLS_ROWS rows.
pub fn controls_rows<S: AsRef<str>>(picks: &[S]) -> Vec<ControlsOption> {
    let mut set: Vec<ControlsOption> = sort_controls_picks(picks)
        .into_iter()
        .map(ControlsOption::from)
        .collect();
    while set.len() < CONTROLS_ROWS {
        set.push(ControlsOption::None);
    }
    set
}

/// Whether every Controls row is None.
pub fn no_controls_picked(rows: &[ControlsOption]) -> bool {
    rows.iter().all(|r| *r == ControlsOption::None)
}

/// Three None Controls rows with no controls edit of this PC's own: Save has nothing to remove and sends nothing, so
/// the game keeps the controls it shows (the sheet says so and does not mark the field changed).
pub fn controls_all_none_keeps(form: &MetadataForm, layers: &MetadataLayers) -> bool {
    no_controls_picked(&form.controls) && layers.local.controls.is_none()
}

/// A console game's layers for the Edit sheet: with no controls scraped, its rows start on Full Controller Support (how
/// its Pad badge reads it, lib/controls.rs) rather than the PC default (Mouse & Keyboard), so adding Lightgun / Touch /
/// VR keeps the controller and an untouched field is still not saved.
pub fn with_console_controls(layers: &MetadataLayers) -> MetadataLayers {
    let mut layers = layers.clone();
    if layers.scraped.controls.is_none() {
        layers.scraped.controls = Some(ControlsEdit::new(ControllerSupport::Full, VrSupport::None));
    }
    layers
}

/// A form with nothing known in it.
pub static EMPTY_FORM: LazyLock<MetadataForm> = LazyLock::new(|| MetadataForm {
    title: String::new(),
    description: String::new(),
    short_description: String::new(),
    release_date: String::new(),
    developers: String::new(),
    publishers: String::new(),
    genres: String::new(),
    tags: String::new(),
    local_players: String::new(),
    // No controls known: the badge shows Mouse & Keyboard.
    controls: controls_rows(&[ControlsOption::Keyboard]),
    hltb_main: String::new(),
    hltb_extra: String::new(),
    hltb_completionist: String::new(),
    hltb_solo: String::new(),
    score: String::new(),
    score_source: ReviewSource::Steam,
    difficulty: DifficultyEdit::Default,
});

impl Default for MetadataForm {
    fn default() -> Self {
        EMPTY_FORM.clone()
    }
}

/// A list as a list field's text ("Action, RPG").
pub fn join_list(list: Option<&[String]>) -> String {
    list.unwrap_or_default().join(", ")
}

fn num(n: Option<f64>) -> String {
    match n {
        Some(n) if n.is_finite() && n > 0.0 => (js_round(n * 10.0) / 10.0).to_string(),
        _ => String::new(),
    }
}

/// The form values of one field from an edit (fields the edit lacks keep `base`'s values; default: EMPTY_FORM).
pub fn form_from_edit(edit: &MetadataEdit, base: Option<&MetadataForm>) -> MetadataForm {
    let mut f = base.unwrap_or(&EMPTY_FORM).clone();
    if let Some(title) = &edit.title {
        f.title = title.clone();
    }
    if let Some(description) = &edit.description {
        f.description = description.clone();
    }
    if let Some(short_description) = &edit.short_description {
        f.short_description = short_description.clone();
    }
    if let Some(release_date) = &edit.release_date {
        f.release_date = release_date.clone();
    }
    if let Some(developers) = &edit.developers {
        f.developers = join_list(Some(developers));
    }
    if let Some(publishers) = &edit.publishers {
        f.publishers = join_list(Some(publishers));
    }
    if let Some(genres) = &edit.genres {
        f.genres = join_list(Some(genres));
    }
    if let Some(tags) = &edit.tags {
        f.tags = join_list(Some(tags));
    }
    if let Some(local_players) = edit.local_players {
        f.local_players = local_players.to_string();
    }
    if let Some(controls) = &edit.controls {
        f.controls = controls_rows(&controls_picks(controls));
    }
    if let Some(hltb) = &edit.hltb {
        f.hltb_main = num(hltb.main);
        f.hltb_extra = num(hltb.extra);
        f.hltb_completionist = num(hltb.completionist);
        f.hltb_solo = num(hltb.solo);
    }
    if let Some(review_score) = &edit.review_score {
        f.score = review_score
            .score
            .map(|score| score.to_string())
            .unwrap_or_default();
        if let Some(source) = review_score.source {
            f.score_source = source;
        }
    }
    if let Some(difficulty) = edit.difficulty {
        f.difficulty = difficulty;
    }
    f
}

/// Layer by layer: what the game shows now (scraped, then the cloud's, then the user's own edit).
pub fn shown_form(layers: &MetadataLayers) -> MetadataForm {
    form_from_edit(&layers.local, Some(&fallback_form(layers)))
}

/// What a field falls back to without the user's own edit: the cloud's value, else the scraped one.
pub fn fallback_form(layers: &MetadataLayers) -> MetadataForm {
    let scraped = form_from_edit(&layers.scraped, None);
    match &layers.cloud {
        Some(cloud) => form_from_edit(cloud, Some(&scraped)),
        None => scraped,
    }
}

/// Where each field's shown value comes from.
pub fn field_origin(layers: &MetadataLayers, field: MetadataEditField) -> MetadataOrigin {
    if layers.local.has(field) {
        return MetadataOrigin::Local;
    }
    if layers.cloud.as_ref().is_some_and(|cloud| cloud.has(field)) {
        return MetadataOrigin::Cloud;
    }
    MetadataOrigin::Scraped
}

/// A list field's text as its items: trimmed, empty ones and repeats (any case) left out.
pub fn split_list(text: &str) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for part in text.split([',', ';', '\n']) {
        let item = js_trim(part);
        if item.is_empty() || !seen.insert(item.to_lowercase()) {
            continue;
        }
        out.push(item.to_string());
    }
    out
}

/// JS `Number(text)` of a trimmed text that is not empty: a decimal number, or 0x / 0o / 0b digits. `None`: NaN.
fn js_number(text: &str) -> Option<f64> {
    let radix = match text.get(..2) {
        Some("0x" | "0X") => 16,
        Some("0o" | "0O") => 8,
        Some("0b" | "0B") => 2,
        _ => return text.parse().ok(),
    };
    let digits = &text[2..];
    if digits.is_empty() {
        return None;
    }
    digits.chars().try_fold(0.0, |n, c| {
        c.to_digit(radix)
            .map(|digit| n * f64::from(radix) + f64::from(digit))
    })
}

/// A number typed in a field: `None` when empty, NaN when it is not a number.
pub fn parse_number(text: &str) -> Option<f64> {
    let t = js_trim(text).replacen(',', ".", 1);
    if t.is_empty() {
        return None;
    }
    let n = js_number(&t).filter(|n| n.is_finite() && *n >= 0.0);
    Some(n.unwrap_or(f64::NAN))
}

/// Same rule as the core's RELEASE_DATE_RE (metadata_edits schema; month 01-12, day 01-31).
static RELEASE_DATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[0-9]{4}(-(0[1-9]|1[0-2])(-(0[1-9]|[12][0-9]|3[01]))?)?$").expect("static regex")
});

/// One field's value as an edit; an error with a message for the user when it is not valid.
pub fn field_edit(form: &MetadataForm, field: MetadataEditField) -> anyhow::Result<MetadataEdit> {
    let mut edit = MetadataEdit::default();
    match field {
        MetadataEditField::Title => {
            // An empty title is never an edit: form_save turns it into "remove my title edit".
            let title = js_trim(&form.title);
            if title.is_empty() {
                return Err(anyhow!(t("lib.metadataForm.enterTitle")));
            }
            edit.title = Some(title.to_string());
        }
        MetadataEditField::Description => {
            edit.description = Some(js_trim(&form.description).to_string());
        }
        MetadataEditField::ShortDescription => {
            edit.short_description = Some(js_trim(&form.short_description).to_string());
        }
        MetadataEditField::ReleaseDate => {
            let date = js_trim(&form.release_date);
            if !date.is_empty() && !RELEASE_DATE.is_match(date) {
                return Err(anyhow!(t("lib.metadataForm.releaseDate")));
            }
            edit.release_date = Some(date.to_string());
        }
        MetadataEditField::Developers => edit.developers = Some(split_list(&form.developers)),
        MetadataEditField::Publishers => edit.publishers = Some(split_list(&form.publishers)),
        MetadataEditField::Genres => edit.genres = Some(split_list(&form.genres)),
        MetadataEditField::Tags => edit.tags = Some(split_list(&form.tags)),
        MetadataEditField::LocalPlayers => {
            let n = parse_number(&form.local_players).filter(|n| !n.is_nan());
            edit.local_players = Some(n.map_or(0, |n| js_round(n) as i64));
        }
        MetadataEditField::Controls => {
            // Three None rows are never an edit: form_save turns them into Reset.
            if no_controls_picked(&form.controls) {
                return Err(anyhow!(t("lib.metadataForm.pickControls")));
            }
            edit.controls = Some(controls_from_picks(&form.controls));
        }
        MetadataEditField::Hltb => {
            let hours = |text: &str| -> anyhow::Result<Option<f64>> {
                let n = parse_number(text);
                if n.is_some_and(f64::is_nan) {
                    bail!("Enter How Long to Beat times in hours, like 12 or 7.5");
                }
                Ok(n.filter(|n| *n > 0.0))
            };
            edit.hltb = Some(MetadataEditHltb {
                main: hours(&form.hltb_main)?,
                extra: hours(&form.hltb_extra)?,
                completionist: hours(&form.hltb_completionist)?,
                solo: hours(&form.hltb_solo)?,
            });
        }
        MetadataEditField::ReviewScore => {
            let n = parse_number(&form.score);
            if n.is_some_and(|n| n.is_nan() || n > 100.0) {
                bail!("Enter the rating as a number from 0 to 100");
            }
            edit.review_score = Some(MetadataEditReviewScore {
                score: n.map(js_round),
                source: Some(form.score_source),
            });
        }
        MetadataEditField::Difficulty => {
            // PORT-NOTE: the original refused a text that is no level here ('Pick a difficulty'); a DifficultyEdit can
            // only be Default or a level, so that is refused where the text is read (its FromStr).
            edit.difficulty = Some(form.difficulty);
        }
    }
    Ok(edit)
}

/// Whether two forms hold the same value for a field.
pub fn field_matches(a: &MetadataForm, b: &MetadataForm, field: MetadataEditField) -> bool {
    FIELD_FORM_KEYS[&field].iter().all(|key| match key {
        MetadataFormKey::Controls => {
            sort_controls_picks(&a.controls) == sort_controls_picks(&b.controls)
        }
        MetadataFormKey::Developers
        | MetadataFormKey::Publishers
        | MetadataFormKey::Genres
        | MetadataFormKey::Tags => split_list(&a.text(*key)) == split_list(&b.text(*key)),
        _ => js_trim(&a.text(*key)) == js_trim(&b.text(*key)),
    })
}

/// Whether the field's form value differs from what the game shows.
pub fn field_changed(
    form: &MetadataForm,
    layers: &MetadataLayers,
    field: MetadataEditField,
) -> bool {
    !field_matches(form, &shown_form(layers), field)
}

/// What a Save sends ([`form_save`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FormSave {
    /// The fields changed from what the game shows.
    pub edit: MetadataEdit,
    /// The fields whose own edit goes.
    pub clear: Vec<MetadataEditField>,
}

/// What a Save sends: `edit` = the fields changed from what the game shows; `clear` = the fields reset to their
/// fallback (the cloud's, else the scraped value), whose own edit goes. A reset field the user then changed again is
/// saved as an edit. An error for a field that is not valid.
pub fn form_save(
    form: &MetadataForm,
    layers: &MetadataLayers,
    resets: &HashSet<MetadataEditField>,
) -> anyhow::Result<FormSave> {
    let shown = shown_form(layers);
    let fallback = fallback_form(layers);
    let mut plan = FormSave::default();
    for field in METADATA_EDIT_FIELDS.iter().copied() {
        // Emptying the title removes the user's own title (the cloud's / scraped one shows again); with no own title
        // there is nothing to remove, and an empty title is never saved or sent to the cloud.
        // Three None Controls rows are Reset: the user's own controls go (the cloud's / scraped ones show again), and
        // without them there is nothing to save.
        let emptied = match field {
            MetadataEditField::Title => js_trim(&form.title).is_empty(),
            MetadataEditField::Controls => no_controls_picked(&form.controls),
            _ => false,
        };
        let own = layers.local.has(field);
        if emptied {
            if own {
                plan.clear.push(field);
            }
            continue;
        }
        if resets.contains(&field) && own && field_matches(form, &fallback, field) {
            plan.clear.push(field);
            continue;
        }
        if field_matches(form, &shown, field) {
            continue;
        }
        plan.edit.copy_field_from(&field_edit(form, field)?, field);
    }
    Ok(plan)
}

/// The layers after a Save of `plan` went through (the local edit without the cleared fields, with the edited ones), so
/// a later Save of the same form (a retry after a later step failed) sends nothing again.
pub fn layers_after_save(layers: &MetadataLayers, plan: &FormSave) -> MetadataLayers {
    let mut after = layers.clone();
    for field in &plan.clear {
        after.local.clear(*field);
    }
    for field in plan.edit.fields() {
        after.local.copy_field_from(&plan.edit, field);
    }
    after
}
