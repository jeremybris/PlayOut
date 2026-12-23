//! The game page's Edit sheet: the port of GameEditSheet.tsx.

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::api::{ChooseFileOptions, CustomMediaKind, FileFilter};
use playout_shared::difficulty::{
    difficulty_label, is_tools_difficulty, tag_difficulty, DEFAULT_DIFFICULTY, DIFFICULTIES,
};
use playout_shared::emulators::{
    effective_emulator_command, find_emulator_command, EffectiveEmulatorCommandOptions,
};
use playout_shared::launch_options::is_empty_launch_state;
use playout_shared::metadata_edit::{
    ControlsOption, DifficultyEdit, MetadataEditField, MetadataLayers, MetadataOrigin, ReviewSource,
};
use playout_shared::ra_consoles::RA_NONE;
use playout_shared::translate_vars;
use playout_shared::types::{
    Game, GameLaunchUserData, GameUserDataPatch, GameUserPatch, LaunchSpec, MediaKind, SourceId,
    SystemInfo,
};

use crate::api::client::api;
use crate::assets::media_url;
use crate::components::button::{Button, ButtonVariant};
use crate::components::modal::{Modal, ModalSize};
use crate::components::select_field::{SelectField, SelectOption};
use crate::components::spinner::{Spinner, SpinnerSize};
use crate::components::text_field::TextField;
use crate::components::toggle::Toggle;
use crate::cx;
use crate::hooks::use_park_hold::use_park_hold;
use crate::i18n::{use_t, T};
use crate::icons::{Image as ImageIcon, ImagePlus, RotateCcw};
use crate::input::focus::set_focus;
use crate::lib::format::format_bytes;
use crate::lib::format::intl::js_trim;
use crate::lib::genre_tag_picker::{toggle_genre_tag, GenreTagLists, GenreTagRow};
use crate::lib::host::host;
use crate::lib::install_size::{install_size_text, parse_size_input};
use crate::lib::launch_options::{shows_launch_options, tidy_launch_draft};
use crate::lib::library::display_title;
use crate::lib::log::{create_log, Log};
use crate::lib::metadata_form::{
    controls_all_none_keeps, fallback_form, field_changed, field_matches, field_origin, form_save,
    layers_after_save, no_controls_picked, shown_form, with_console_controls, MetadataForm,
    MetadataFormKey, FIELD_FORM_KEYS,
};
use crate::portal::Portal;
use crate::react::*;
use crate::rt;
use crate::state::library::LIBRARY_STORE;
use crate::state::settings::use_settings_store;
use crate::state::streaming::STREAMING_STORE;
use crate::state::ui::{ToastKind, UI_STORE};

use super::genres_tags_field::{GenresTagsField, GenresTagsSearch};
use super::launch_options_section::LaunchOptionsSection;
use super::pc_save_folder_row::PcSaveFolderRow;

const LOG: Log = create_log("game-edit");

const SHEET_FOCUS_KEY: &str = "gedit";
fn fk(name: &str) -> String {
    format!("{SHEET_FOCUS_KEY}:{name}")
}

/// Whether the calling component is still mounted, for the promises that outlive it (a save, a picked image): React
/// ignored a `setState` after the unmount, writing a Dioxus signal then panics.
pub(super) fn use_alive() -> Rc<Cell<bool>> {
    let alive = use_hook(|| Rc::new(Cell::new(true)));
    use_unmount({
        let alive = alive.clone();
        move || alive.set(false)
    });
    alive
}

/// An artwork row's text: whole sentences per kind, as each language says "the cover" its own way.
#[derive(Debug, Clone, PartialEq)]
struct MediaRowText {
    /// Cover, hero or logo: the sheet has no icon row.
    kind: CustomMediaKind,
    label: String,
    hint: String,
    choose_title: String,
    choose_aria: String,
    reset_aria: String,
    updated: String,
    reset_done: String,
    set_failed: String,
    reset_failed: String,
}

fn media_rows(t: &T) -> Vec<MediaRowText> {
    [
        CustomMediaKind::Cover,
        CustomMediaKind::Hero,
        CustomMediaKind::Logo,
    ]
    .into_iter()
    .map(|kind| {
        let text = |name: &str| t.t(&format!("gameDetail.edit.artwork.{}.{name}", kind.as_str()));
        MediaRowText {
            kind,
            label: text("label"),
            hint: text("hint"),
            choose_title: text("chooseTitle"),
            choose_aria: text("chooseAria"),
            reset_aria: text("resetAria"),
            updated: text("updated"),
            reset_done: text("resetDone"),
            set_failed: text("setFailed"),
            reset_failed: text("resetFailed"),
        }
    })
    .collect()
}

/// `game.media[kind]`, an empty URL counting as none.
fn media_of(game: &Game, kind: CustomMediaKind) -> Option<&str> {
    match kind {
        CustomMediaKind::Cover => game.media.cover.as_deref(),
        CustomMediaKind::Hero => game.media.hero.as_deref(),
        CustomMediaKind::Logo => game.media.logo.as_deref(),
        CustomMediaKind::Icon => game.media.icon.as_deref(),
    }
    .filter(|url| !url.is_empty())
}

/// `!!game.user.customMedia?.[kind]`.
fn has_custom_media(game: &Game, kind: CustomMediaKind) -> bool {
    let kind = match kind {
        CustomMediaKind::Cover => MediaKind::Cover,
        CustomMediaKind::Hero => MediaKind::Hero,
        CustomMediaKind::Logo => MediaKind::Logo,
        CustomMediaKind::Icon => MediaKind::Icon,
    };
    game.user
        .custom_media
        .as_ref()
        .and_then(|media| media.get(&kind))
        .is_some_and(|file| !file.is_empty())
}

const IMAGE_EXTENSIONS: [&str; 4] = ["png", "jpg", "jpeg", "webp"];

/// A scraper's name; an id without one is shown as it is.
fn source_name(id: &str) -> &str {
    match id {
        "steamgriddb" => "SteamGridDB",
        "igdb" => "IGDB",
        "screenscraper" => "ScreenScraper",
        "thegamesdb" => "TheGamesDB",
        "steam" => "Steam",
        "hltb" => "HowLongToBeat",
        "gog" => "GOG",
        "esde" => "ES-DE",
        other => other,
    }
}

/// The local players the dropdown offers (the values; their text comes at render time, in the current language).
const PLAYER_COUNTS: [i64; 8] = [1, 2, 3, 4, 5, 6, 7, 8];

fn player_options_of(t: &T) -> Vec<SelectOption> {
    let none = SelectOption::new(
        "0".to_string(),
        t.t("gameDetail.edit.fields.localPlayers.none"),
    );
    std::iter::once(none)
        .chain(PLAYER_COUNTS.iter().map(|n| {
            SelectOption::new(
                n.to_string(),
                t.tv("gameDetail.players.upTo", translate_vars! { "count" => n }),
            )
        }))
        .collect()
}

/// The options of each Controls row (CONTROLS_OPTIONS, in its order): the rows' non-None picks are the game's controls
/// (shared metadata_edit's controls_from_picks).
fn controls_options(t: &T) -> Vec<SelectOption<ControlsOption>> {
    ControlsOption::ALL
        .iter()
        .map(|option| {
            let label = t.t(&format!(
                "gameDetail.edit.fields.controls.{}",
                option.as_str()
            ));
            SelectOption::new(*option, label)
        })
        .collect()
}

fn score_source_options(t: &T) -> Vec<SelectOption<ReviewSource>> {
    [ReviewSource::Steam, ReviewSource::Igdb, ReviewSource::Gmr]
        .into_iter()
        .map(|source| {
            let label = t.t(&format!(
                "gameDetail.edit.fields.rating.{}",
                source.as_str()
            ));
            SelectOption::new(source, label)
        })
        .collect()
}

/// The first control of each field: where focus goes when its Reset button goes away.
const fn field_focus(field: MetadataEditField) -> &'static str {
    match field {
        MetadataEditField::Title => "title",
        MetadataEditField::Description => "description",
        MetadataEditField::ShortDescription => "shortDescription",
        MetadataEditField::ReleaseDate => "releaseDate",
        MetadataEditField::Developers => "developers",
        MetadataEditField::Publishers => "publishers",
        // One field for both (GenresTagsField).
        MetadataEditField::Genres | MetadataEditField::Tags => "genresTags",
        MetadataEditField::LocalPlayers => "localPlayers",
        MetadataEditField::Controls => "controls",
        MetadataEditField::Hltb => "hltb:main",
        MetadataEditField::ReviewScore => "score",
        MetadataEditField::Difficulty => "difficulty",
    }
}

/// The focus key of the Controls row `row` (the first is the field's own).
fn controls_focus(row: usize) -> String {
    if row == 0 {
        fk(field_focus(MetadataEditField::Controls))
    } else {
        fk(&format!("controls:{row}"))
    }
}

/// The Genres & Tags field: the game's genres and its tags (Steam's, strongest first) in one dropdown of the Filters ›
/// Genre choices. Still two edit fields, so the cloud keeps them apart.
const GENRES_TAGS: &[MetadataEditField] = &[MetadataEditField::Genres, MetadataEditField::Tags];

/// Where a field's value comes from. A paired host's game: its "scraped" values are what its host has for it.
fn origin_text(t: &T, remote: bool, origin: MetadataOrigin) -> String {
    match origin {
        MetadataOrigin::Local => t.t("gameDetail.edit.origin.local"),
        MetadataOrigin::Cloud => t.t("gameDetail.edit.origin.cloud"),
        MetadataOrigin::Scraped if remote => t.t("gameDetail.edit.origin.host"),
        MetadataOrigin::Scraped => t.t("gameDetail.edit.origin.scraped"),
    }
}

#[derive(Props, Clone, PartialEq)]
pub struct GameEditSheetProps {
    pub game: Game,
    pub on_close: EventHandler<()>,
}

/// The game page's Edit sheet (the pen button): every metadata field the page shows (title, description, release
/// date, developers, publishers, genres and tags (one Genres & Tags dropdown: GenresTagsField), local players,
/// controls, How Long to Beat, rating), each saying where its value comes from (scraped, the PlayOut cloud, your edit)
/// with a Reset back to the cloud's / scraped value; the game's own settings (emulator, launch arguments, install size,
/// a game the user added's save folder, hidden); and the custom artwork pickers (local only, applied at once). Save
/// sends the changes (api.set_metadata_edit / update_game); Cancel or B drops them.
/// A paired host's game (game.remote) shows the metadata fields only: its values come from the host, the edit stays on
/// this PC (the core's metadata_edits::remote_edits) and goes with the game if it is downloaded; the settings and
/// artwork are this PC's record's, which a host's game does not have yet.
/// Portaled out of the tree so the panel's transform cannot contain it.
#[component]
pub fn GameEditSheet(props: GameEditSheetProps) -> Element {
    let GameEditSheetProps { game, on_close } = props;
    let t = use_t();
    // The user's edits live only on this page: it is kept while the sheet is open.
    use_park_hold(None);
    let mut layers = use_signal(|| None::<MetadataLayers>);
    let mut failed = use_signal(|| false);

    use_effect_with((game.id.clone(), t.clone()), move |(id, t)| {
        let live = Rc::new(Cell::new(true));
        let id = id.clone();
        let t = t.clone();
        // Detached: a read that fails is told even when the sheet closed meanwhile.
        rt::spawn_detached({
            let live = live.clone();
            async move {
                match api().get_metadata_layers(&id).await {
                    Ok(result) => {
                        if live.get() {
                            layers.set(Some(result));
                        }
                    }
                    Err(err) => {
                        LOG.error(format_args!("getMetadataLayers failed: {err}"));
                        if live.get() {
                            failed.set(true);
                        }
                        UI_STORE.toast(
                            &t.t("gameDetail.edit.readFailed"),
                            Some(ToastKind::Error),
                            None,
                        );
                    }
                }
            }
        });
        move || live.set(false)
    });

    // The layers come back from the core at once: the sheet opens with them (one Modal, so its focus starts on Title).
    if failed() {
        let title = display_title(&game);
        return rsx! {
            Portal {
                Modal {
                    size: ModalSize::Sheet,
                    focus_key: SHEET_FOCUS_KEY.to_string(),
                    title: title.clone(),
                    subtitle: t.t("gameDetail.edit.subtitle"),
                    on_close,
                    aria_label: t.tv("gameDetail.edit.label", translate_vars! { "title" => title }),
                    class: "gsheet gedit".to_string(),
                    div { class: "gedit__loading", {t.t("gameDetail.edit.readFailedMessage")} }
                }
            }
        };
    }
    let Some(layers) = layers() else {
        return rsx! {};
    };
    rsx! {
        EditForm { game, layers, on_close }
    }
}

/// What the line above a field shows (`head` of [`EditForm`]).
struct FieldHead {
    /// `gedit__origin--<state>`.
    state: &'static str,
    text: String,
    can_reset: bool,
}

/// The origin line and Reset of a field. A field made of several (Genres & Tags: genres and tags) shows the strongest
/// origin among them (your edit, else the cloud's, else scraped) and resets them all.
fn field_head(
    fields: &[MetadataEditField],
    form: &MetadataForm,
    layers: &MetadataLayers,
    resets: &HashSet<MetadataEditField>,
    remote: bool,
    t: &T,
) -> FieldHead {
    let fallback = fallback_form(layers);
    let all_none_keeps = |field: MetadataEditField| {
        field == MetadataEditField::Controls && controls_all_none_keeps(form, layers)
    };
    // Three None Controls rows with no own edit save nothing: not a change (the note under the rows says so).
    let changed = fields
        .iter()
        .any(|&field| field_changed(form, layers, field) && !all_none_keeps(field));
    let origins: Vec<MetadataOrigin> = fields
        .iter()
        .map(|&field| field_origin(layers, field))
        .collect();
    let origin = [MetadataOrigin::Local, MetadataOrigin::Cloud]
        .into_iter()
        .find(|origin| origins.contains(origin))
        .unwrap_or(MetadataOrigin::Scraped);
    // Reset pressed on the user's own edit: Save removes it (the field shows the cloud's / scraped value again).
    let reset_pending = fields.iter().any(|&field| {
        resets.contains(&field) && field_origin(layers, field) == MetadataOrigin::Local
    }) && fields
        .iter()
        .all(|&field| field_matches(form, &fallback, field));
    let text = if reset_pending {
        if layers
            .cloud
            .as_ref()
            .is_some_and(|cloud| fields.iter().any(|&field| cloud.has(field)))
        {
            t.t("gameDetail.edit.origin.backToCloud")
        } else if remote {
            t.t("gameDetail.edit.origin.backToHost")
        } else {
            t.t("gameDetail.edit.origin.backToScraped")
        }
    } else if changed {
        t.t("gameDetail.edit.origin.changed")
    } else if origin == MetadataOrigin::Scraped
        && fields.iter().all(|&field| !layers.scraped.has(field))
    {
        t.t("gameDetail.edit.origin.notSet")
    } else {
        origin_text(t, remote, origin)
    };
    FieldHead {
        state: if reset_pending || changed {
            "changed"
        } else {
            origin.as_str()
        },
        text,
        can_reset: !reset_pending
            && (changed
                || origin == MetadataOrigin::Local
                || fields.iter().any(|&field| all_none_keeps(field))),
    }
}

/// `JSON.stringify(a) !== JSON.stringify(b)`.
fn launch_changed(a: &GameLaunchUserData, b: &GameLaunchUserData) -> bool {
    serde_json::to_string(a).ok() != serde_json::to_string(b).ok()
}

#[component]
fn EditForm(game: Game, layers: MetadataLayers, on_close: EventHandler<()>) -> Element {
    let opened_layers = layers;
    // The layers the form compares with: updated once a Save's metadata part went through, so a retry after a later
    // step failed does not send the same edit (and cloud suggestion) again.
    // A console game's controls rows start on Full Controller Support (its Pad badge) when nothing was scraped.
    let console_game =
        game.source == SourceId::Rom || matches!(game.launch, LaunchSpec::Emulator { .. });
    let mut layers = use_signal(|| {
        if console_game {
            with_console_controls(&opened_layers)
        } else {
            opened_layers
        }
    });
    let remote = game.remote.is_some();
    // A host's game lives in the remote library, never in this PC's library store.
    let apply_game = move |updated: Game| {
        if remote {
            STREAMING_STORE.apply_remote_game(updated);
        } else {
            LIBRARY_STORE.apply_game(updated);
        }
    };
    let t = use_t();
    let alive = use_alive();
    let preferred_emulators = use_settings_store(|s| {
        s.settings
            .as_deref()
            .map(|settings| settings.emulators.preferred.clone())
    });

    let mut form = use_signal(|| shown_form(&layers.peek()));
    let mut resets = use_signal(HashSet::<MetadataEditField>::new);
    let mut emulator_id = use_signal(|| game.user.emulator_id.clone().unwrap_or_default());
    let mut args = use_signal(|| game.user.extra_args.clone().unwrap_or_default());
    let mut launch_draft = use_signal(|| game.user.launch.clone().unwrap_or_default());
    let mut launch_game = use_signal(|| game.clone());
    // The field shows the saved size rounded ("46 GB"); left as shown, it keeps the exact bytes the user entered.
    let seeded_size: String = use_hook(|| {
        game.user
            .install_size
            .filter(|bytes| *bytes != 0)
            .map(format_bytes)
            .unwrap_or_default()
    });
    let mut size = use_signal(|| seeded_size.clone());
    let mut hidden = use_signal(|| game.hidden);
    let mut system = use_signal(|| None::<SystemInfo>);
    let mut busy_media = use_signal(|| None::<CustomMediaKind>);
    let mut saving = use_signal(|| false);

    let system_id = match &game.launch {
        LaunchSpec::Emulator { system_id, .. } => Some(system_id.clone()),
        _ => None,
    };
    use_effect_with((system_id, t.clone()), move |(system_id, t)| {
        let Some(system_id) = system_id.clone().filter(|id| !id.is_empty()) else {
            return no_cleanup();
        };
        let t = t.clone();
        // The request runs to its end; once the effect is over its answer is dropped and its error only logged.
        let live = Rc::new(Cell::new(true));
        rt::spawn_detached({
            let live = live.clone();
            async move {
                match api().get_systems().await {
                    Ok(systems) => {
                        if live.get() {
                            system.set(systems.into_iter().find(|s| s.id == system_id));
                        }
                    }
                    Err(err) => {
                        LOG.error(format_args!("getSystems failed: {err}"));
                        if live.get() {
                            UI_STORE.toast(
                                &t.t("gameDetail.toasts.emulatorListFailed"),
                                Some(ToastKind::Error),
                                None,
                            );
                        }
                    }
                }
            }
        });
        cleanup(move || live.set(false))
    });

    // `set(key)` for a key that holds text.
    let set_text = move |key: MetadataFormKey| {
        let mut form = form;
        move |value: String| form.with_mut(|f| f.set_text(key, value))
    };

    // Reset: the fields go back to the cloud's / scraped values (Genres & Tags resets both of its fields).
    let mut reset = move |fields: &'static [MetadataEditField]| {
        let layers = layers.peek().clone();
        let fallback = fallback_form(&layers);
        form.with_mut(|f| {
            for field in fields {
                for key in FIELD_FORM_KEYS[field] {
                    f.copy_key_from(&fallback, *key);
                }
            }
        });
        let own: Vec<MetadataEditField> = fields
            .iter()
            .copied()
            .filter(|field| layers.local.has(*field))
            .collect();
        if !own.is_empty() {
            resets.with_mut(|r| r.extend(own));
        }
        // The Reset button goes away with the change: keep focus in the field's row, not the top of the sheet.
        set_focus(&fk(field_focus(fields[0])));
    };

    let form_now = form();
    let layers_now = layers();
    let resets_now = resets();

    // The line above a field: its name, where its value comes from, and Reset.
    let head = |fields: &'static [MetadataEditField], label: &str, reset_label: String| {
        let FieldHead {
            state,
            text,
            can_reset,
        } = field_head(fields, &form_now, &layers_now, &resets_now, remote, &t);
        let name = if fields.len() == 1 {
            fields[0].as_str()
        } else {
            field_focus(fields[0])
        };
        rsx! {
            div { class: "gedit__head",
                span { class: "gedit__label", "{label}" }
                span { class: cx!("gedit__origin", format!("gedit__origin--{state}")), "{text}" }
                if can_reset {
                    Button {
                        focus_key: fk(&format!("{name}:reset")),
                        variant: ButtonVariant::Ghost,
                        icon: rsx! { RotateCcw {} },
                        class: "gedit__reset",
                        on_press: move |_| reset(fields),
                        aria_label: reset_label,
                        {t.t("gameDetail.edit.reset")}
                    }
                }
            }
        }
    };

    // `rows`: a field of several lines, that many shown.
    let text_field = |fields: &'static [MetadataEditField],
                      key: MetadataFormKey,
                      name: &str,
                      placeholder: String,
                      rows: Option<u32>| {
        let label = t.t(&format!("gameDetail.edit.fields.{name}.label"));
        let reset_label = t.t(&format!("gameDetail.edit.fields.{name}.reset"));
        rsx! {
            div { class: "gedit__field",
                {head(fields, &label, reset_label)}
                TextField {
                    focus_key: fk(fields[0].as_str()),
                    aria_label: label.clone(),
                    osk_title: label,
                    value: form_now.text(key),
                    on_change: set_text(key),
                    placeholder,
                    clearable: rows.is_none(),
                    multiline: rows.is_some(),
                    rows: rows.unwrap_or(4),
                }
            }
        }
    };

    let choose_media = {
        let id = game.id.clone();
        let alive = alive.clone();
        let t = t.clone();
        move |row: MediaRowText| {
            let kind = row.kind;
            busy_media.set(Some(kind));
            let id = id.clone();
            let alive = alive.clone();
            let filter_name = t.t("gameDetail.edit.imagesFilter");
            // Detached: the picker may still be open when the sheet is gone, and the image is then set all the same.
            rt::spawn_detached(async move {
                let options = ChooseFileOptions {
                    title: Some(row.choose_title),
                    filters: Some(vec![FileFilter {
                        name: filter_name,
                        extensions: IMAGE_EXTENSIONS.map(str::to_string).to_vec(),
                    }]),
                    ..Default::default()
                };
                let result = match api().choose_file(Some(options)).await {
                    Ok(Some(file)) if !file.is_empty() => api()
                        .set_custom_media(&id, kind, Some(&file))
                        .await
                        .map(Some),
                    Ok(_) => Ok(None),
                    Err(err) => Err(err),
                };
                match result {
                    Ok(Some(updated)) => {
                        apply_game(updated);
                        UI_STORE.toast(&row.updated, Some(ToastKind::Success), None);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        LOG.error(format_args!("setCustomMedia {kind} failed: {err}"));
                        UI_STORE.toast(&row.set_failed, Some(ToastKind::Error), None);
                    }
                }
                if alive.get() {
                    busy_media.set(None);
                }
            });
        }
    };
    let reset_media = {
        let id = game.id.clone();
        let alive = alive.clone();
        move |row: MediaRowText| {
            let kind = row.kind;
            busy_media.set(Some(kind));
            let id = id.clone();
            let alive = alive.clone();
            rt::spawn_detached(async move {
                match api().set_custom_media(&id, kind, None).await {
                    Ok(updated) => {
                        apply_game(updated);
                        UI_STORE.toast(&row.reset_done, None, None);
                    }
                    Err(err) => {
                        LOG.error(format_args!("setCustomMedia {kind} reset failed: {err}"));
                        UI_STORE.toast(&row.reset_failed, Some(ToastKind::Error), None);
                    }
                }
                if alive.get() {
                    busy_media.set(None);
                }
            });
        }
    };

    // PC games of this PC get the Launch options section, which holds the default entry's arguments too.
    let show_launch = shows_launch_options(&game);
    let show_args = !show_launch
        && matches!(
            game.launch,
            LaunchSpec::Exec { .. } | LaunchSpec::Emulator { .. }
        );

    let save = {
        let game = game.clone();
        let seeded_size = seeded_size.clone();
        let t = t.clone();
        move |_: ()| {
            if saving() {
                return;
            }
            let form_now = form.peek().clone();
            let layers_now = layers.peek().clone();
            let resets_now = resets.peek().clone();
            // PORT-NOTE: 'gameDetail.edit.checkFields' stood for a thrown value that was no Error; every error here has
            // its own message.
            let plan = match form_save(&form_now, &layers_now, &resets_now) {
                Ok(plan) => plan,
                Err(err) => {
                    UI_STORE.toast(&err.to_string(), Some(ToastKind::Error), None);
                    return;
                }
            };
            let mut user = GameUserDataPatch::default();
            let emulator_id = emulator_id();
            if game.user.emulator_id.as_deref().unwrap_or_default() != emulator_id {
                user.emulator_id = Some((!emulator_id.is_empty()).then_some(emulator_id));
            }
            let next_args = js_trim(&args.peek()).to_string();
            if game.user.extra_args.as_deref().unwrap_or_default() != next_args {
                user.extra_args = Some((!next_args.is_empty()).then_some(next_args));
            }
            if show_launch {
                let next_launch = tidy_launch_draft(&launch_draft.peek());
                let saved = game.user.launch.clone().unwrap_or_default();
                if launch_changed(&next_launch, &tidy_launch_draft(&saved)) {
                    user.launch =
                        Some((!is_empty_launch_state(&next_launch)).then_some(next_launch));
                }
            }
            let size = size();
            if js_trim(&size) != seeded_size {
                let next_size = parse_size_input(&size);
                if next_size.is_some_and(f64::is_nan) {
                    UI_STORE.toast(
                        &t.t("gameDetail.edit.sizeFormat"),
                        Some(ToastKind::Error),
                        None,
                    );
                    return;
                }
                let next_size = next_size.map(|bytes| bytes as i64);
                if game.user.install_size != next_size {
                    user.install_size = Some(next_size);
                }
            }
            let mut patch = GameUserPatch::default();
            // A host's game has no settings here (the sheet does not show them).
            if !remote && user != GameUserDataPatch::default() {
                patch.user = Some(user);
            }
            if !remote && hidden() != game.hidden {
                patch.hidden = Some(hidden());
            }
            let metadata_changed = !plan.edit.is_empty() || !plan.clear.is_empty();
            let patched = patch != GameUserPatch::default();
            if !metadata_changed && !patched {
                on_close.call(());
                return;
            }
            saving.set(true);
            let id = game.id.clone();
            let t = t.clone();
            let alive = alive.clone();
            // Detached: B may close the sheet while it saves; the rest of the save still goes through.
            rt::spawn_detached(async move {
                let result = async {
                    if metadata_changed {
                        let updated = api()
                            .set_metadata_edit(&id, plan.edit.clone(), Some(&plan.clear))
                            .await?;
                        // Saved: from now on the form compares with the new layers, so a retry sends only what is left.
                        apply_game(updated);
                        if alive.get() {
                            let next = layers_after_save(&layers_now, &plan);
                            form.set(shown_form(&next));
                            layers.set(next);
                            resets.set(HashSet::new());
                        }
                    }
                    if patched {
                        apply_game(api().update_game(&id, patch).await?);
                    }
                    playout_shared::api::ApiResult::Ok(())
                }
                .await;
                match result {
                    Ok(()) => {
                        UI_STORE.toast(
                            &t.t("gameDetail.edit.saved"),
                            Some(ToastKind::Success),
                            None,
                        );
                        // PORT-NOTE: only while the sheet is there. The original also called it after the user had
                        // closed the sheet, which closed one opened again meanwhile.
                        if alive.get() {
                            on_close.call(());
                        }
                    }
                    Err(err) => {
                        LOG.error(format_args!("saving the game edit failed: {err}"));
                        UI_STORE.toast(
                            &t.t("gameDetail.edit.saveFailed"),
                            Some(ToastKind::Error),
                            None,
                        );
                        if alive.get() {
                            saving.set(false);
                        }
                    }
                }
            });
        }
    };

    let system_now = system();
    // "Default": what a launch runs without the game's own choice (the scan's choice, the preferred one, the first).
    let emulator_options: Vec<SelectOption> = system_now.as_ref().map_or_else(Vec::new, |system| {
        let mut without_choice = game.clone();
        without_choice.user.emulator_id = None;
        let default_emulator = effective_emulator_command(
            &system.definition(),
            &without_choice,
            preferred_emulators.as_ref(),
            EffectiveEmulatorCommandOptions::default(),
        );
        let default_label = match &default_emulator {
            Some(emulator) => t.tv(
                "gameDetail.edit.settings.defaultEmulator",
                translate_vars! { "emulator" => &emulator.label },
            ),
            None => t.t("gameDetail.edit.settings.default"),
        };
        std::iter::once(SelectOption::new(String::new(), default_label))
            .chain(
                system
                    .emulators
                    .iter()
                    .map(|e| SelectOption::new(e.id.clone(), e.label.clone())),
            )
            .collect()
    });
    let emulator_shown = system_now.as_ref().map(|system| {
        let id = emulator_id();
        find_emulator_command(&system.definition(), Some(&id)).map_or(id, |command| command.id)
    });
    // Default ('') is no pick, so the game takes its Steam tag's level (Visual Novel, Casual, Free to Play, Relaxing,
    // Souls-like, Difficult), else Medium. Saved as the user's edit it also hides a cloud pick (an empty value hides
    // the cloud's, as for any field), which is how a game the cloud calls Hard goes back to its default here. A
    // Utilities game's default is the N/A (Tools) label, which is not a level to pick: picking a level puts the game on
    // it.
    let default_difficulty = match tag_difficulty(&game) {
        Some(by_tag) => {
            let level = if is_tools_difficulty(by_tag.level.as_str()) {
                t.t("gameDetail.edit.fields.difficulty.tools")
            } else {
                difficulty_label(by_tag.level.as_str())
            };
            t.tv(
                "gameDetail.edit.fields.difficulty.defaultFromTag",
                translate_vars! { "level" => level, "tag" => by_tag.tag },
            )
        }
        None => t.tv(
            "gameDetail.edit.fields.difficulty.default",
            translate_vars! { "level" => difficulty_label(DEFAULT_DIFFICULTY.as_str()) },
        ),
    };
    let difficulty_options: Vec<SelectOption<DifficultyEdit>> = std::iter::once(SelectOption::new(
        DifficultyEdit::Default,
        default_difficulty,
    ))
    .chain(
        DIFFICULTIES
            .iter()
            .map(|d| SelectOption::new(DifficultyEdit::Level(d.id), d.label)),
    )
    .collect();
    // Every game's controls are editable. A console game's badge always shows Pad (lib/controls.rs), but its picks
    // still file it under Filters > Controls: Lightgun (a light-gun game such as Duck Hunt or Time Crisis), Touch, VR.
    let mut player_options = player_options_of(&t);
    if form_now.local_players.is_empty() {
        player_options.insert(
            0,
            SelectOption::new(
                String::new(),
                t.t("gameDetail.edit.fields.localPlayers.notKnown"),
            ),
        );
    } else if !player_options
        .iter()
        .any(|o| o.value == form_now.local_players)
    {
        let count: f64 = form_now.local_players.parse().unwrap_or(f64::NAN);
        player_options.push(SelectOption::new(
            form_now.local_players.clone(),
            t.tv(
                "gameDetail.players.upTo",
                translate_vars! { "count" => count },
            ),
        ));
    }
    // A source that found nothing (RetroAchievements: the game has none) is no source of this game's details.
    let sources: Vec<&str> = game
        .metadata
        .sources
        .iter()
        .flatten()
        .filter(|(_, value)| *value != RA_NONE)
        .map(|(id, _)| source_name(id))
        .collect();
    // What the game shows and what Reset goes back to: the Genres & Tags dropdown keeps their genres and tags listed
    // once unticked, and ticking one again puts back the very strings (lib/genre_tag_picker.rs).
    let tag_bases = vec![
        GenreTagLists::from(&shown_form(&layers_now)),
        GenreTagLists::from(&fallback_form(&layers_now)),
    ];
    // A row ticked or unticked in the dropdown, or a name picked in the search box under it (it adds that row).
    let toggle_tag = {
        let tag_bases = tag_bases.clone();
        use_callback(move |row: GenreTagRow| {
            form.with_mut(|f| {
                toggle_genre_tag(&GenreTagLists::from(&*f), &row, &tag_bases).apply_to(f);
            });
        })
    };

    let size_placeholder = {
        let mut without_size = game.clone();
        without_size.user.install_size = None;
        install_size_text(&without_size)
            .map(|text| text.value)
            .filter(|value| !value.is_empty() && value != "—")
            .unwrap_or_else(|| t.t("gameDetail.edit.settings.sizePlaceholder"))
    };
    let controls_note = if no_controls_picked(&form_now.controls) {
        Some(if controls_all_none_keeps(&form_now, &layers_now) {
            t.t("gameDetail.edit.fields.controls.allNoneKeep")
        } else {
            t.t("gameDetail.edit.fields.controls.allNone")
        })
    } else {
        console_game.then(|| t.t("gameDetail.edit.fields.controls.console"))
    };
    let save_note = match &game.remote {
        Some(remote) => t.tv(
            "gameDetail.edit.notes.remote",
            translate_vars! { "host" => &remote.host_name },
        ),
        None => t.t("gameDetail.edit.notes.local"),
    };
    let sources_note = if sources.is_empty() {
        t.t("gameDetail.edit.artwork.noSources")
    } else {
        t.tv(
            "gameDetail.edit.artwork.sources",
            translate_vars! { "sources" => sources.join(", ") },
        )
    };
    let busy = busy_media();
    let title = display_title(&game);
    let label = t.tv(
        "gameDetail.edit.label",
        translate_vars! { "title" => &title },
    );
    let time_field = |focus: &str, name: &str, key: MetadataFormKey| {
        rsx! {
            TextField {
                focus_key: fk(focus),
                label: t.t(&format!("gameDetail.edit.fields.hltb.{name}")),
                value: form_now.text(key),
                on_change: set_text(key),
                placeholder: "—",
            }
        }
    };

    rsx! {
        Portal {
            Modal {
                size: ModalSize::Sheet,
                focus_key: SHEET_FOCUS_KEY.to_string(),
                preferred_child_focus_key: fk("title"),
                title,
                subtitle: t.t("gameDetail.edit.subtitle"),
                on_close,
                aria_label: label,
                class: "gsheet gedit".to_string(),
                footer: rsx! {
                    Button { focus_key: fk("cancel"), on_press: on_close, disabled: saving(),
                        {t.t("gameDetail.edit.cancel")}
                    }
                    Button {
                        focus_key: fk("save"),
                        variant: ButtonVariant::Primary,
                        icon: saving().then(|| rsx! { Spinner { size: SpinnerSize::Sm } }),
                        on_press: save,
                        disabled: saving(),
                        {t.t("gameDetail.edit.save")}
                    }
                },
                div { class: "gsheet__section",
                    div { class: "gsheet__title", {t.t("gameDetail.edit.sections.info")} }
                    {text_field(
                        &[MetadataEditField::Title],
                        MetadataFormKey::Title,
                        "title",
                        layers_now.scraped.title.clone().unwrap_or_else(|| game.title.clone()),
                        None,
                    )}
                    {text_field(
                        &[MetadataEditField::Description],
                        MetadataFormKey::Description,
                        "description",
                        t.t("gameDetail.edit.fields.description.placeholder"),
                        Some(6),
                    )}
                    {text_field(
                        &[MetadataEditField::ShortDescription],
                        MetadataFormKey::ShortDescription,
                        "shortDescription",
                        t.t("gameDetail.edit.fields.shortDescription.placeholder"),
                        Some(2),
                    )}
                    {text_field(
                        &[MetadataEditField::ReleaseDate],
                        MetadataFormKey::ReleaseDate,
                        "releaseDate",
                        t.t("gameDetail.edit.fields.releaseDate.placeholder"),
                        None,
                    )}
                    {text_field(
                        &[MetadataEditField::Developers],
                        MetadataFormKey::Developers,
                        "developers",
                        t.t("gameDetail.edit.fields.developers.placeholder"),
                        None,
                    )}
                    {text_field(
                        &[MetadataEditField::Publishers],
                        MetadataFormKey::Publishers,
                        "publishers",
                        t.t("gameDetail.edit.fields.publishers.placeholder"),
                        None,
                    )}
                    div { class: "gedit__field",
                        {head(
                            GENRES_TAGS,
                            &t.t("gameDetail.edit.fields.genresTags.label"),
                            t.t("gameDetail.edit.fields.genresTags.reset"),
                        )}
                        GenresTagsField {
                            focus_key: fk("genresTags"),
                            form: GenreTagLists::from(&form_now),
                            bases: tag_bases.clone(),
                            on_toggle: toggle_tag,
                        }
                        GenresTagsSearch {
                            focus_key: fk("genresTags:search"),
                            form: GenreTagLists::from(&form_now),
                            bases: tag_bases,
                            on_add: toggle_tag,
                        }
                    }
                }

                div { class: "gsheet__section",
                    div { class: "gsheet__title", {t.t("gameDetail.edit.sections.players")} }
                    div { class: "gedit__field",
                        {head(
                            &[MetadataEditField::LocalPlayers],
                            &t.t("gameDetail.edit.fields.localPlayers.label"),
                            t.t("gameDetail.edit.fields.localPlayers.reset"),
                        )}
                        SelectField::<String> {
                            focus_key: fk("localPlayers"),
                            label: t.t("gameDetail.edit.fields.localPlayers.select"),
                            value: form_now.local_players.clone(),
                            options: player_options,
                            on_change: set_text(MetadataFormKey::LocalPlayers),
                        }
                    }
                    div { class: "gedit__field",
                        {head(
                            &[MetadataEditField::Controls],
                            &t.t("gameDetail.edit.fields.controls.label"),
                            t.t("gameDetail.edit.fields.controls.reset"),
                        )}
                        for (row, pick) in form_now.controls.iter().copied().enumerate() {
                            SelectField::<ControlsOption> {
                                key: "{row}",
                                class: "gedit__controls-row".to_string(),
                                focus_key: controls_focus(row),
                                label: t.tv("gameDetail.edit.fields.controls.row", translate_vars! { "n" => row + 1 }),
                                value: pick,
                                options: controls_options(&t),
                                on_change: move |value: ControlsOption| {
                                    form.with_mut(|f| {
                                        if let Some(pick) = f.controls.get_mut(row) {
                                            *pick = value;
                                        }
                                    });
                                },
                            }
                        }
                        if let Some(note) = controls_note {
                            p { class: "gsheet__note", "{note}" }
                        }
                    }
                }

                div { class: "gsheet__section",
                    div { class: "gsheet__title", {t.t("gameDetail.edit.sections.time")} }
                    div { class: "gedit__field",
                        {head(
                            &[MetadataEditField::Hltb],
                            &t.t("gameDetail.edit.fields.hltb.label"),
                            t.t("gameDetail.edit.fields.hltb.reset"),
                        )}
                        div { class: "gedit__grid",
                            {time_field("hltb:main", "main", MetadataFormKey::HltbMain)}
                            {time_field("hltb:extra", "extra", MetadataFormKey::HltbExtra)}
                            {time_field("hltb:completionist", "completionist", MetadataFormKey::HltbCompletionist)}
                            {time_field("hltb:solo", "solo", MetadataFormKey::HltbSolo)}
                        }
                    }
                    div { class: "gedit__field",
                        {head(
                            &[MetadataEditField::ReviewScore],
                            &t.t("gameDetail.edit.fields.rating.label"),
                            t.t("gameDetail.edit.fields.rating.reset"),
                        )}
                        TextField {
                            focus_key: fk("score"),
                            aria_label: t.t("gameDetail.edit.fields.rating.aria"),
                            value: form_now.score.clone(),
                            on_change: set_text(MetadataFormKey::Score),
                            placeholder: "0-100",
                            clearable: true,
                        }
                        SelectField::<ReviewSource> {
                            focus_key: fk("scoreSource"),
                            label: t.t("gameDetail.edit.fields.rating.shownAs"),
                            value: form_now.score_source,
                            options: score_source_options(&t),
                            on_change: move |value: ReviewSource| form.with_mut(|f| f.score_source = value),
                        }
                    }
                    div { class: "gedit__field",
                        {head(
                            &[MetadataEditField::Difficulty],
                            &t.t("gameDetail.edit.fields.difficulty.label"),
                            t.t("gameDetail.edit.fields.difficulty.reset"),
                        )}
                        SelectField::<DifficultyEdit> {
                            focus_key: fk("difficulty"),
                            label: t.t("gameDetail.edit.fields.difficulty.select"),
                            value: form_now.difficulty,
                            options: difficulty_options,
                            on_change: move |value: DifficultyEdit| form.with_mut(|f| f.difficulty = value),
                        }
                    }
                    p { class: "gsheet__note", "{save_note}" }
                }

                if !remote {
                    div { class: "gsheet__section",
                        div { class: "gsheet__title", {t.t("gameDetail.edit.sections.settings")} }
                        if let (Some(system), Some(value)) = (system_now, emulator_shown) {
                            SelectField::<String> {
                                focus_key: fk("emulator"),
                                label: t.t("gameDetail.edit.settings.emulator"),
                                description: system.name,
                                value,
                                options: emulator_options,
                                on_change: move |id: String| emulator_id.set(id),
                            }
                        }
                        if show_args {
                            TextField {
                                focus_key: fk("args"),
                                label: t.t("gameDetail.edit.settings.args"),
                                value: args(),
                                on_change: move |value: String| args.set(value),
                                placeholder: t.t("gameDetail.edit.settings.argsPlaceholder"),
                                clearable: true,
                                class: "gsheet__field",
                            }
                        }
                        TextField {
                            focus_key: fk("size"),
                            label: t.t("gameDetail.edit.settings.size"),
                            value: size(),
                            on_change: move |value: String| size.set(value),
                            placeholder: size_placeholder,
                            clearable: true,
                            class: "gsheet__field",
                        }
                        // A game the user added: its save folder, copied to PC Saves in the Emulation folder (applied
                        // at once).
                        if host().pc_saves && game.source == SourceId::Manual {
                            PcSaveFolderRow { game: game.clone(), focus_key: move |name: String| fk(&name) }
                        }
                        Toggle {
                            focus_key: fk("hidden"),
                            label: t.t("gameDetail.edit.settings.hide"),
                            description: t.t("gameDetail.edit.settings.hideDescription"),
                            checked: hidden(),
                            on_change: move |on: bool| hidden.set(on),
                        }
                    }

                    if show_launch {
                        LaunchOptionsSection {
                            game: launch_game(),
                            draft: launch_draft(),
                            on_draft: move |next: GameLaunchUserData| launch_draft.set(next),
                            args: args(),
                            on_args: move |value: String| args.set(value),
                            focus_key: move |name: String| fk(&name),
                            on_game: move |updated: Game| {
                                apply_game(updated.clone());
                                launch_game.set(updated);
                            },
                        }
                    }

                    div { class: "gsheet__section",
                        div { class: "gsheet__title", {t.t("gameDetail.edit.sections.artwork")} }
                        for row in media_rows(&t) {
                            MediaRow {
                                key: "{row.kind}",
                                url: media_of(&game, row.kind).map(str::to_string),
                                custom: has_custom_media(&game, row.kind),
                                busy,
                                on_choose: choose_media.clone(),
                                on_reset: reset_media.clone(),
                                row,
                            }
                        }
                        p { class: "gsheet__note", {t.t("gameDetail.edit.artwork.note")} " {sources_note}" }
                    }
                }
            }
        }
    }
}

/// One artwork row: the image, where it comes from, Choose and Reset (the body of the original's `mediaRows.map`; no
/// DOM of its own beyond it).
#[component]
fn MediaRow(
    row: MediaRowText,
    /// The image the game shows.
    url: Option<String>,
    /// It is one the user chose.
    custom: bool,
    /// The row whose image is being changed now.
    busy: Option<CustomMediaKind>,
    on_choose: EventHandler<MediaRowText>,
    on_reset: EventHandler<MediaRowText>,
) -> Element {
    let t = use_t();
    let kind = row.kind;
    let from = if custom {
        t.t("gameDetail.edit.artwork.custom")
    } else if url.is_some() {
        t.t("gameDetail.edit.artwork.fromScrapers")
    } else {
        t.t("gameDetail.edit.artwork.none")
    };
    let choose_icon = if busy == Some(kind) {
        rsx! { Spinner { size: SpinnerSize::Sm } }
    } else {
        rsx! { ImagePlus {} }
    };
    let choose_row = row.clone();
    let reset_row = row.clone();
    rsx! {
        div { class: cx!("gsheet__media", format!("gsheet__media--{kind}")),
            span { class: "gsheet__media-thumb", aria_hidden: "true",
                if let Some(url) = url {
                    img { src: media_url(&url), alt: "", draggable: "false" }
                } else {
                    ImageIcon {}
                }
            }
            div { class: "gsheet__media-text",
                span { class: "gsheet__media-label", "{row.label}" }
                span { class: "gsheet__media-desc", "{from} · {row.hint}" }
            }
            div { class: "gsheet__media-actions",
                Button {
                    focus_key: fk(&format!("{kind}:choose")),
                    icon: choose_icon,
                    disabled: busy.is_some(),
                    on_press: move |_| on_choose.call(choose_row.clone()),
                    aria_label: row.choose_aria,
                    {t.t("gameDetail.edit.artwork.choose")}
                }
                Button {
                    focus_key: fk(&format!("{kind}:reset")),
                    variant: ButtonVariant::Ghost,
                    icon: rsx! { RotateCcw {} },
                    disabled: !custom || busy.is_some(),
                    on_press: move |_| on_reset.call(reset_row.clone()),
                    aria_label: row.reset_aria,
                    {t.t("gameDetail.edit.reset")}
                }
            }
        }
    }
}
