//! The Recompilation page: the port of RecompPage.tsx. This file has the page itself and its list of versions;
//! `details` has the shown version and its actions, `sections` the sections below them.

use dioxus::prelude::*;
use icu_decimal::input::Decimal;
use icu_decimal::DecimalFormatter;
use icu_locale_core::Locale;
use indexmap::IndexMap;
use playout_shared::api::ApiError;
use playout_shared::recomp::{GameFileState, GameRecomps, RecompEntry, RecompProgress};
use playout_shared::recomp_play::recomp_only_key;
use playout_shared::translate_vars;
use playout_shared::types::Game;

use crate::api::client::api;
use crate::assets::media_url;
use crate::components::button::Button;
use crate::components::button_hints::{ButtonHints, Hint, HintButton};
use crate::components::chip::Chip;
use crate::components::icon_button::{IconButton, IconButtonVariant};
use crate::components::modal::{Modal, ModalSize};
use crate::components::spinner::Spinner;
use crate::cx;
use crate::dom::{use_node_ref, NodeRef, ScrollBehavior};
use crate::hooks::use_action_handlers::use_action_handlers;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::i18n::use_t;
use crate::icons::{ArrowBigUp, Check, RefreshCw, Star, X};
use crate::input::actions::{ActionHandler, ButtonAction};
use crate::input::focus::{does_focusable_exist, is_focus_within, set_focus};
use crate::lib::format::format_bytes;
use crate::lib::format::intl::system_locale;
use crate::lib::ipc_error::ipc_error_message;
use crate::lib::library::display_title;
use crate::lib::log::{create_log, Log};
use crate::lib::media::{cover_url, hero_url};
use crate::react::{use_effect_with, use_memo_with, use_ref};
use crate::rt;
use crate::state::library::{use_current_game_id, use_game};
use crate::state::recomp::{recomp_busy, use_recomp_store};
use crate::state::recomp_image::use_recomp_image_store;
use crate::state::ui::{RecompFocus, ToastKind, UI_STORE};
use crate::store::Shared;

use super::recomp_versions::{use_alive, Alive};
use super::recomp_view::{needs_as_states, ordered_entries, shown_needs, version_badges};

mod details;
mod sections;

use details::EntryDetails;

const LOG: Log = create_log("recomp");

/// `FOCUS`: the focus keys of the page (children of the 'recomp' boundary).
mod focus {
    pub const ROOT: &str = "recomp";
    pub const CLOSE: &str = "recomp:close";
    pub const PRIMARY: &str = "recomp:primary";
    pub const USE: &str = "recomp:use";
    pub const UPDATE: &str = "recomp:update";
    pub const REPO: &str = "recomp:repo";
    pub const FOLDER: &str = "recomp:folder";
    pub const UNINSTALL: &str = "recomp:uninstall";
    pub const RETRY: &str = "recomp:retry";
    pub const CONFLICT_LOCAL: &str = "recomp:conflict:local";
    pub const CONFLICT_CLOUD: &str = "recomp:conflict:cloud";
    pub const SAVES_OPEN: &str = "recomp:saves:open";
    pub const SAVES_SETTINGS: &str = "recomp:saves:settings";
    pub const SAVES_COPIES: &str = "recomp:saves:copies";
    pub const EXE_CHANGE: &str = "recomp:exe:change";
    pub const EXE_BROWSE: &str = "recomp:exe:browse";
    pub const EXE_AUTO: &str = "recomp:exe:auto";
    pub const ORIGINAL_IMAGE: &str = "recomp:original-image";
    pub const ORIGINAL_IMAGE_WHAT: &str = "recomp:original-image:what";
    pub const README: &str = "recomp:readme";

    pub fn version(id: &str) -> String {
        format!("recomp:version:{id}")
    }

    pub fn file_pick(id: &str) -> String {
        format!("recomp:file:{id}:pick")
    }

    pub fn file_clear(id: &str) -> String {
        format!("recomp:file:{id}:clear")
    }

    pub fn exe_option(path: &str) -> String {
        format!("recomp:exe:option:{path}")
    }

    /// Change version and the release list (VersionManager / ReleaseList): 'versions', 'version:<tag>:use', …
    pub fn vm(name: &str) -> String {
        format!("recomp:vm:{name}")
    }
}

/// How far one right-stick flick scrolls the page, as a share of its height.
const STICK_SCROLL: f64 = 0.6;

#[derive(Props, Clone, PartialEq)]
pub struct RecompPageProps {
    #[props(into)]
    pub game_id: String,
    /// `Files`: open on the game files the recompilation still needs (the UP button's start asked for them).
    #[props(default)]
    pub focus: Option<RecompFocus>,
    /// The version shown first (the one the UP button started), else the game's chosen one.
    #[props(default)]
    pub recomp_id: Option<String>,
    pub on_close: EventHandler<()>,
}

#[derive(Debug, Clone, PartialEq)]
enum Load {
    Loading,
    Error { message: String },
    Ready { data: Option<Shared<GameRecomps>> },
}

/// Game-file states main returned for a pick / clear, by recompilation id.
type FileOverrides = IndexMap<String, Vec<GameFileState>>;

/// `onFileStates` of the shown version: what main returned goes into the page's overrides. A value rather than a
/// handler: a pick answered after another version was selected still counts, as it did in the original, and a handler
/// would be gone with the version's component by then.
#[derive(Clone, PartialEq)]
struct FileStatesSetter {
    recomp_id: String,
    overrides: Signal<FileOverrides>,
    page: Alive,
}

impl FileStatesSetter {
    fn set(&self, states: Vec<GameFileState>) {
        self.page.update(self.overrides, |overrides| {
            overrides.insert(self.recomp_id.clone(), states);
        });
    }
}

/// `!!recompOnlyKey(game)`: a recompilation's own card.
fn is_own_card(game: &Game) -> bool {
    recomp_only_key(game).is_some_and(|key| !key.is_empty())
}

/// The game-file lines of a version: what a pick / clear returned, what main sent, or its needs with nothing picked.
fn file_states_of(
    overrides: &FileOverrides,
    data: &GameRecomps,
    entry: &RecompEntry,
) -> Vec<GameFileState> {
    overrides
        .get(&entry.id)
        .or_else(|| data.game_files.get(&entry.id))
        .cloned()
        .unwrap_or_else(|| needs_as_states(entry))
}

/// The Recompilation page (the UP button left of Play, or the play menu): a game's native PC ports, modelled on
/// RecompLauncher's game page in PlayOut's look. The hero names the game; with several recompilations of it a list of
/// versions comes first (focusing one shows it; "Use this one" makes it the game's choice, which UP starts). Below,
/// the shown version: its actions (Install · size / Play / Update to … / the install's progress / Uninstall), the
/// project page, tags, features, facts, description, setup notes, the game files it needs (pick, clear, verified),
/// where it saves (its folders, read-only: they are chosen in Settings › Recompilations; the copy in the Emulation
/// folder and a save conflict to resolve), its Version (the one in use; Change version installs another release of it,
/// an older one pinned there until Back to latest; before installing, its Releases to install one) and the README.
/// Re-read on 'recomp:changed' (the recomp store's version); progress from 'recomp:progress'. Gamepad: D-pad moves,
/// the right stick scrolls the text, B closes.
#[component]
pub fn RecompPage(props: RecompPageProps) -> Element {
    let RecompPageProps {
        game_id,
        focus: open_on,
        recomp_id,
        on_close,
    } = props;
    let t = use_t();
    let alive = use_alive();
    // Its card merged into the original game (added to the library): the page follows it there.
    let current_id = use_current_game_id(Some(&game_id));
    let game = use_game(current_id.as_deref());
    // A recompilation's own card leaves the library with its last recompilation (Delete): the page closes.
    let mut own_card = use_ref(|| false);
    if let Some(game) = game.as_ref() {
        own_card.set(is_own_card(game));
    }
    let own_card_gone = game.is_none() && own_card();
    let mut closed_for_own_card = use_ref(|| false);
    use_effect_with(own_card_gone, move |gone| {
        if !*gone || closed_for_own_card() {
            return;
        }
        closed_for_own_card.set(true);
        on_close.call(());
    });
    let version = use_recomp_store(|s| s.version);
    let progress = use_recomp_store(|s| s.progress.clone());
    // A delete question answered (Keep it) changes what the Original disc image section says: read again.
    let image_offers = use_recomp_image_store(|s| s.offers.clone());

    let mut load = use_signal(|| Load::Loading);
    let mut retry_tick = use_signal(|| 0_u32);
    // Game-file states main returned for a pick / clear, until a re-read brings them (main sends the chosen version's).
    let mut file_overrides = use_signal(FileOverrides::new);
    use_effect_with(
        (game_id.clone(), version, retry_tick(), image_offers),
        move |(game_id, _version, _retry_tick, _image_offers)| {
            let game_id = game_id.clone();
            let task = rt::spawn_detached(async move {
                match api().get_game_recomps(&game_id).await {
                    Ok(data) => {
                        let data = data.map(Shared::new);
                        load.set(Load::Ready { data: data.clone() });
                        if let Some(data) = data {
                            let brought = file_overrides
                                .peek()
                                .keys()
                                .any(|id| data.game_files.contains_key(id));
                            if brought {
                                file_overrides.with_mut(|overrides| {
                                    overrides.retain(|id, _| !data.game_files.contains_key(id));
                                });
                            }
                        }
                    }
                    Err(err) => {
                        LOG.error(format_args!("getGameRecomps failed: {err}"));
                        // A re-read that fails keeps what is shown; only the first read shows the error.
                        let shown = matches!(*load.peek(), Load::Ready { .. });
                        if !shown {
                            load.set(Load::Error {
                                message: error_text(&err),
                            });
                        }
                    }
                }
            });
            move || task.cancel()
        },
    );

    let data = match &*load.read() {
        Load::Ready { data } => data.clone(),
        _ => None,
    };
    let entries = use_memo_with(data.clone(), |data| -> Vec<Shared<RecompEntry>> {
        data.as_ref()
            .map(|data| ordered_entries(data))
            .unwrap_or_default()
            .into_iter()
            .map(Shared::new)
            .collect()
    });
    let mut selected_id = use_signal(|| recomp_id);
    let selected = {
        let by_id = |id: &str| entries.iter().find(|entry| entry.id == id);
        selected_id
            .read()
            .as_deref()
            .and_then(by_id)
            .or_else(|| data.as_ref().and_then(|data| by_id(&data.preferred)))
            .or_else(|| entries.first())
            .cloned()
    };

    // Open on the primary action (or the game files) once the data is there; later re-reads leave focus alone.
    // PORT-NOTE: the modal's own focus request may still be under way (the engine answers later than the original's,
    // and the data sooner), and until it is made the focus is not within the page; so this waits for it instead of a
    // zero timeout, and a second read of the data meanwhile does not stop it.
    let mut focused_once = use_ref(|| false);
    let on_files = open_on == Some(RecompFocus::Files);
    let page = alive.clone();
    use_effect_with(
        (data.clone(), selected.clone(), on_files, file_overrides()),
        move |(data, selected, on_files, overrides)| {
            let (Some(data), Some(selected)) = (data, selected) else {
                return;
            };
            if focused_once() {
                return;
            }
            focused_once.set(true);
            let states = shown_needs(&file_states_of(overrides, data, selected));
            let first_file = states.iter().find(|s| !s.ready).or_else(|| states.first());
            let file_key = first_file
                .map(|file| focus::file_pick(&file.need.id))
                .filter(|_| *on_files);
            // A save conflict holds every start back: its buttons come first.
            let conflict = data
                .installed
                .get(&selected.id)
                .is_some_and(|installed| installed.cloud.conflict.is_some());
            rt::spawn_detached(async move {
                rt::zero_timeout().await;
                crate::spatial::idle().await;
                if !page.get() || !is_focus_within(focus::ROOT) {
                    return;
                }
                if conflict && does_focusable_exist(focus::CONFLICT_LOCAL) {
                    set_focus(focus::CONFLICT_LOCAL);
                } else if let Some(key) = file_key.filter(|key| does_focusable_exist(key)) {
                    set_focus(&key);
                } else {
                    set_focus(focus::PRIMARY);
                }
            });
        },
    );

    let scroll_node = use_node_ref();
    let title = match (game.as_ref(), &data) {
        (Some(game), _) => display_title(game),
        (None, Some(data)) => data.title.game.clone(),
        (None, None) => t.t("recomp.recompilations"),
    };
    let hero = game
        .as_ref()
        .and_then(|game| hero_url(game))
        .or_else(|| selected.as_ref().and_then(|entry| entry.hero_url.clone()))
        .filter(|url| !url.is_empty());
    let cover = game
        .as_ref()
        .and_then(|game| cover_url(game))
        .or_else(|| selected.as_ref().and_then(|entry| entry.cover_url.clone()))
        .filter(|url| !url.is_empty());
    let subtitle = data.as_ref().map(|data| {
        let count = (entries.len() > 1).then(|| {
            t.tv(
                "recomp.recompilationCount",
                translate_vars! { "count" => entries.len() as i64 },
            )
        });
        joined([Some(data.title.console.clone()), count])
    });
    let progress_of = |id: &str| -> Option<RecompProgress> { progress.get(id).cloned() };
    let busy_ids: Vec<String> = entries
        .iter()
        .filter(|entry| recomp_busy(progress_of(&entry.id).as_ref()))
        .map(|entry| entry.id.clone())
        .collect();
    let multiple = entries.len() > 1;

    let body = match &*load.read() {
        Load::Loading => rsx! {
            div { class: "recomp__state",
                Spinner { label: t.t("recomp.page.reading") }
            }
        },
        Load::Error { message } => rsx! {
            div { class: "recomp__state",
                p {
                    {t.tv("recomp.page.readFailed", translate_vars! { "error" => message })}
                }
                Button {
                    focus_key: focus::RETRY,
                    icon: rsx! {
                        RefreshCw {}
                    },
                    on_press: move |_: ()| {
                        load.set(Load::Loading);
                        retry_tick += 1;
                    },
                    {t.t("recomp.tryAgain")}
                }
            }
        },
        Load::Ready { .. } => match (&data, &selected) {
            (Some(data), Some(selected)) => rsx! {
                if multiple {
                    VersionList {
                        data: data.clone(),
                        entries: entries.clone(),
                        selected_id: selected.id.clone(),
                        busy_ids,
                        on_select: move |id: String| selected_id.set(Some(id)),
                    }
                }
                // Its own list, so that the key remounts the details when another version is shown.
                for entry in [selected.clone()] {
                    EntryDetails {
                        key: "{entry.id}",
                        game_id: game_id.clone(),
                        game_title: title.clone(),
                        data: data.clone(),
                        entry: entry.clone(),
                        multiple,
                        progress: progress_of(&entry.id),
                        file_states: file_states_of(&file_overrides.read(), data, &entry),
                        on_file_states: FileStatesSetter {
                            recomp_id: entry.id.clone(),
                            overrides: file_overrides,
                            page: alive.clone(),
                        },
                    }
                }
            },
            _ => rsx! {
                div { class: "recomp__state",
                    p { {t.t("recomp.page.unknown")} }
                }
            },
        },
    };

    rsx! {
        Modal {
            size: ModalSize::Panel,
            bare: true,
            scrim: true,
            focus_key: focus::ROOT,
            preferred_child_focus_key: focus::PRIMARY.to_string(),
            on_close,
            aria_label: t.tv("recomp.page.ariaLabel", translate_vars! { "title" => &title }),
            class: "recomp",
            div { class: "recomp__close",
                IconButton {
                    icon: rsx! {
                        X {}
                    },
                    aria_label: t.t("recomp.close"),
                    variant: IconButtonVariant::Glass,
                    focus_key: focus::CLOSE.to_string(),
                    on_press: on_close,
                }
            }

            div { "data-ref": "{scroll_node}", class: "recomp__scroll",
                // Inside the scroller: the art scrolls away with the header rather than staying behind the text.
                if let Some(hero) = hero {
                    img {
                        key: "{hero}",
                        class: "recomp__art",
                        src: media_url(&hero),
                        alt: "",
                        draggable: "false",
                    }
                }
                div { class: "recomp__art-fade", aria_hidden: "true" }
                header { class: "recomp__head",
                    if let Some(cover) = cover {
                        img {
                            class: "recomp__cover",
                            src: media_url(&cover),
                            alt: "",
                            draggable: "false",
                        }
                    }
                    div { class: "recomp__head-text",
                        span { class: "recomp__eyebrow",
                            ArrowBigUp { aria_hidden: "true" }
                            {t.t("recomp.page.eyebrow")}
                        }
                        h1 { class: "recomp__title", "{title}" }
                        if let Some(subtitle) = subtitle {
                            span { class: "recomp__subtitle", "{subtitle}" }
                        }
                    }
                }

                {body}
            }

            ScrollKeys { scroll_node }
            ButtonHints {
                hints: vec![
                    Hint {
                        button: HintButton::A,
                        label: t.t("recomp.page.hints.select"),
                    },
                    Hint {
                        button: HintButton::B,
                        label: t.t("recomp.page.hints.back"),
                    },
                    Hint {
                        button: HintButton::Rs,
                        label: t.t("recomp.page.hints.scroll"),
                    },
                ],
            }
        }
    }
}

fn error_text(err: &ApiError) -> String {
    ipc_error_message(err)
}

/// `[a, b].filter(Boolean).join(' · ')`.
fn joined<const N: usize>(parts: [Option<String>; N]) -> String {
    let parts: Vec<String> = parts
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect();
    parts.join(" · ")
}

/// `setTimeout(() => void setFocus(key), 0)`: once the render that brings the control is done.
fn focus_soon(key: impl Into<String>) {
    let key = key.into();
    rt::set_timeout(0, move || set_focus(&key));
}

/// [`focus_soon`], when the control is there by then.
fn focus_soon_if_there(key: impl Into<String>, ms: u64) {
    let key = key.into();
    rt::set_timeout(ms, move || {
        if does_focusable_exist(&key) {
            set_focus(&key);
        }
    });
}

fn toast(text: &str) {
    UI_STORE.toast(text, None, None);
}

fn toast_success(text: &str) {
    UI_STORE.toast(text, Some(ToastKind::Success), None);
}

fn toast_error(text: &str) {
    UI_STORE.toast(text, Some(ToastKind::Error), None);
}

/// `count.toLocaleString()`: the number grouped as the system's language writes it.
fn to_locale_string(count: u64) -> String {
    system_locale()
        .parse::<Locale>()
        .ok()
        .and_then(|locale| DecimalFormatter::try_new(locale.into(), Default::default()).ok())
        .map_or_else(
            || count.to_string(),
            |formatter| formatter.format(&Decimal::from(count)).to_string(),
        )
}

/// The right stick scrolls the page (the README and notes are text the D-pad cannot reach).
#[component]
fn ScrollKeys(scroll_node: NodeRef) -> Element {
    let scroll = move |direction: f64| -> ActionHandler {
        std::rc::Rc::new(move |_action, _source| {
            rt::spawn_detached(async move {
                if let Some(metrics) = scroll_node.metrics().await {
                    let top = direction * metrics.client_height * STICK_SCROLL;
                    scroll_node.scroll_by(0.0, top, ScrollBehavior::Smooth);
                }
            });
            true
        })
    };
    use_action_handlers(
        [
            (ButtonAction::RsUp, scroll(-1.0)),
            (ButtonAction::RsDown, scroll(1.0)),
        ]
        .into_iter()
        .collect(),
        None,
    );
    rsx! {}
}

// ---- versions -------------------------------------------------------------------------------------------------

/// PORT-NOTE: `busy_ids` instead of the original's `progressById`: the only thing the rows read from it.
#[component]
fn VersionList(
    data: Shared<GameRecomps>,
    entries: Vec<Shared<RecompEntry>>,
    selected_id: String,
    busy_ids: Vec<String>,
    on_select: EventHandler<String>,
) -> Element {
    let t = use_t();
    rsx! {
        section { class: "recomp__section", aria_label: t.t("recomp.page.versions"),
            h2 { class: "recomp__section-title", {t.t("recomp.page.versions")} }
            p { class: "recomp__lead", {t.t("recomp.page.versionsLead")} }
            div {
                class: "recomp__versions",
                role: "listbox",
                aria_label: t.t("recomp.page.versionsList"),
                for entry in entries {
                    VersionRow {
                        key: "{entry.id}",
                        data: data.clone(),
                        selected: entry.id == selected_id,
                        busy: busy_ids.contains(&entry.id),
                        on_select: {
                            let id = entry.id.clone();
                            move |_: ()| on_select.call(id.clone())
                        },
                        entry,
                    }
                }
            }
        }
    }
}

/// One version: pressing it (a click, A) shows it below and moves on to its actions. Hovering or moving the focus over
/// it does not: the version shown changes only when one is picked.
#[component]
fn VersionRow(
    entry: Shared<RecompEntry>,
    data: Shared<GameRecomps>,
    selected: bool,
    busy: bool,
    on_select: EventHandler<()>,
) -> Element {
    let t = use_t();
    let on_press = use_callback(move |_: ()| {
        on_select.call(());
        focus_soon(focus::PRIMARY);
    });
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(focus::version(&entry.id)),
        on_press: Some(on_press),
        ..Default::default()
    });
    let badges = version_badges(&entry, &data);
    let by = if entry.author.is_empty() {
        entry.repo.clone()
    } else {
        t.tv("recomp.by", translate_vars! { "author" => &entry.author })
    };
    let download_bytes = entry.download_bytes.filter(|bytes| *bytes > 0);
    rsx! {
        div {
            "data-ref": "{control.node}",
            class: cx!("recomp-version", selected.then_some("recomp-version--selected")),
            role: "option",
            aria_selected: "{selected}",
            ..control.props,
            EntryIcon { entry: entry.clone() }
            div { class: "recomp-version__text",
                span { class: "recomp-version__name", "{entry.name}" }
                span { class: "recomp-version__author", "{by}" }
                span { class: "recomp-version__badges",
                    if busy {
                        Chip { accent: true, {t.t("recomp.button.installing")} }
                    }
                    for badge in badges {
                        Chip {
                            key: "{badge.label}",
                            accent: badge.kind.as_str() == "accent",
                            class: cx!((badge.kind.as_str() == "update").then_some("recomp-chip--update")),
                            "{badge.label}"
                        }
                    }
                }
            }
            div { class: "recomp-version__meta",
                if let Some(stars) = entry.stars {
                    span { class: "recomp-version__stars",
                        Star { aria_hidden: "true" }
                        {to_locale_string(stars)}
                    }
                }
                if let Some(bytes) = download_bytes {
                    span { {format_bytes(bytes as i64)} }
                }
                if data.preferred == entry.id {
                    Check {
                        class: "recomp-version__chosen",
                        aria_label: t.t("recomp.badge.yourChoice"),
                    }
                }
            }
        }
    }
}

#[component]
fn EntryIcon(entry: Shared<RecompEntry>, #[props(default)] large: bool) -> Element {
    let mut failed = use_signal(|| false);
    let src = entry
        .icon_url
        .clone()
        .or_else(|| entry.cover_url.clone())
        .filter(|src| !src.is_empty() && !failed());
    rsx! {
        span {
            class: cx!("recomp-icon", large.then_some("recomp-icon--lg")),
            aria_hidden: "true",
            if let Some(src) = src {
                img {
                    src: media_url(&src),
                    alt: "",
                    draggable: "false",
                    onerror: move |_| failed.set(true),
                }
            } else {
                ArrowBigUp {}
            }
        }
    }
}
