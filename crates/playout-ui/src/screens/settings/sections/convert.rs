//! Settings › Convert: the port of Convert.tsx.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::convert::{
    convert_note_text, convert_platform, direction_formats, ConvertDirectionRequest, ConvertItem,
    ConvertItemState, ConvertMissing, CONVERT_PLATFORMS,
};
use playout_shared::platform_icons::system_icon_slug;
use playout_shared::translate_vars;
use playout_shared::types::{LibrarySettingsPatch, SettingsPatch, SystemInfo};

use super::super::common::{fk, short_path, SectionProps, LOG};
use super::alive::use_alive;
use crate::api::client::api;
use crate::components::button::{Button, ButtonVariant};
use crate::components::platform_badge::{PlatformBadge, PlatformBadgeSize};
use crate::components::select_field::{SelectField, SelectOption};
use crate::components::spinner::{Spinner, SpinnerSize};
use crate::components::toggle::Toggle;
use crate::cx;
use crate::dom::{self, ListenOptions, NodeRef};
use crate::i18n::{use_t, T};
use crate::icons::{
    Archive, ArrowLeft, ArrowRight, CircleAlert, CircleCheck, CircleSlash, FileStack, FolderOpen,
    Gamepad2, Repeat, Scissors, Square, Wand2,
};
use crate::input::focus::{use_focusable, FocusContext, UseFocusableConfig};
use crate::lib::format::intl::js_round;
use crate::lib::ipc_error::ipc_error_message;
use crate::react::*;
use crate::rt;
use crate::state::convert::{refresh_convert_status, use_convert_store, CONVERT_STORE};
use crate::state::ui::{SettingsSection, ToastKind, UI_STORE};

const SECTION: SettingsSection = SettingsSection::Convert;

/// `PLATFORM_OPTIONS`.
fn platform_options() -> Vec<SelectOption> {
    CONVERT_PLATFORMS
        .iter()
        .map(|p| SelectOption::new(p.id.clone(), p.label.clone()))
        .collect()
}

fn state_icon(state: ConvertItemState) -> Element {
    match state {
        ConvertItemState::Running => rsx! { Spinner { size: SpinnerSize::Sm } },
        ConvertItemState::Done => {
            rsx! { CircleCheck { class: "convert-item__icon convert-item__icon--done" } }
        }
        ConvertItemState::Failed => {
            rsx! { CircleAlert { class: "convert-item__icon convert-item__icon--failed" } }
        }
        ConvertItemState::Skipped | ConvertItemState::Stopped => {
            rsx! { CircleSlash { class: "convert-item__icon" } }
        }
        ConvertItemState::Queued => rsx! { FileStack { class: "convert-item__icon" } },
    }
}

/// A file's state in words, in the current language.
fn state_word(t: &T, state: ConvertItemState) -> String {
    match state {
        ConvertItemState::Queued => t.t("settingsConvert.state.queued"),
        ConvertItemState::Running => t.t("settingsConvert.state.running"),
        ConvertItemState::Done => t.t("settingsConvert.state.done"),
        ConvertItemState::Failed => t.t("settingsConvert.state.failed"),
        ConvertItemState::Skipped => t.t("settingsConvert.state.skipped"),
        ConvertItemState::Stopped => t.t("settingsConvert.state.stopped"),
    }
}

/// `{ library: { ... } }`.
fn library_patch(library: LibrarySettingsPatch) -> SettingsPatch {
    SettingsPatch {
        library: Some(library),
        ..Default::default()
    }
}

/// The run's line: "2 of 5 done · Game.iso · 40%".
fn run_text(t: &T, finished: usize, total: usize, current: Option<&ConvertItem>) -> String {
    let mut text = t.tv(
        "settingsConvert.run.done",
        translate_vars! { "finished" => finished, "total" => total },
    );
    if let Some(current) = current {
        text.push_str(&format!(" · {}", short_path(&current.path, None)));
        if let Some(progress) = current.progress {
            text.push_str(&format!(" · {}%", (progress * 100.0).floor()));
        }
    }
    text
}

/// Settings › Convert: ROM and emulated games converted from one format to another by Game Format Converter
/// (downloaded on first use). A platform, one of its format pairs, the arrow for the direction, the files (several of
/// one format), Convert. Results land next to the originals, which go to the Recycle Bin once verified. Above it, what
/// happens to new games by itself: Trim Games (new ROM games through these runs) and Compress games automatically (a
/// PC game that just finished installing, through the Upgrade menu's Compress game).
#[component]
pub fn ConvertSection(props: SectionProps) -> Element {
    let patch = props.patch;
    let library = &props.settings.library;
    let t = use_t();
    let alive = use_alive();
    let status = use_convert_store(|s| s.status.clone());
    let mut platform_id = use_signal(|| CONVERT_PLATFORMS[0].id.clone());
    let platform = convert_platform(&platform_id.read()).unwrap_or(&CONVERT_PLATFORMS[0]);
    let mut pair_id = use_signal(|| platform.pairs[0].id.clone());
    let pair = platform
        .pairs
        .iter()
        .find(|p| p.id == *pair_id.read())
        .unwrap_or(&platform.pairs[0]);
    let mut reversed = use_signal(|| false);
    let mut paths = use_signal(Vec::<String>::new);
    let mut missing = use_signal(Vec::<ConvertMissing>::new);
    let mut starting = use_signal(|| false);

    // PORT-NOTE: the card with the two formats is a focus group, as wide as the rows around it. The original had its small
    // arrow button loose in the middle, where the arrow keys passed over it (the engine wants a fifth of the row above
    // overlapped), so a controller could not turn the conversion around.
    let direction_card = use_focusable(UseFocusableConfig {
        focus_key: Some(fk(SECTION, "direction-card")),
        track_children: Some(true),
        ..Default::default()
    });

    use_mount(|| {
        rt::spawn_detached(async {
            if let Err(err) = refresh_convert_status().await {
                LOG.error(format_args!("getConvertStatus failed: {err}"));
            }
        });
    });

    // Each system's name and maker, for the same badge its games' cards carry.
    let mut systems = use_signal(HashMap::<String, SystemInfo>::new);
    use_mount(move || {
        let task = rt::spawn_detached(async move {
            match api().get_systems().await {
                Ok(list) => {
                    systems.set(list.into_iter().map(|sys| (sys.id.clone(), sys)).collect());
                }
                Err(err) => LOG.error(format_args!("getSystems failed: {err}")),
            }
        });
        move || task.cancel()
    });
    let platform_badge = {
        let systems = systems.read();
        let system = systems.get(&platform.id);
        let manufacturer = system
            .and_then(|system| system.manufacturer.as_deref())
            .or(platform.manufacturer.as_deref());
        let name = system.map_or(&platform.label, |system| &system.name);
        rsx! {
            PlatformBadge {
                icon: system_icon_slug(&platform.id, manufacturer),
                system_id: platform.id.clone(),
                name: name.clone(),
                size: PlatformBadgeSize::Sm,
            }
        }
    };

    let flipped = reversed() && pair.backward.is_some();
    // `flipped` only with a way back, so the direction always has its formats.
    let formats = direction_formats(pair, flipped)
        .or_else(|| direction_formats(pair, false))
        .expect("a pair always goes left to right");
    let request = ConvertDirectionRequest {
        platform_id: platform.id.clone(),
        pair_id: pair.id.clone(),
        reversed: flipped,
    };

    // What the direction needs that is missing (keys, emulators): asked whenever the direction changes, and again when
    // PlayOut's window comes back (the user may have just put a key in place or installed an emulator).
    use_effect_with(request.clone(), move |request| {
        let live = Rc::new(Cell::new(true));
        let ask = {
            let live = live.clone();
            let request = request.clone();
            move || {
                let live = live.clone();
                let request = request.clone();
                rt::spawn_detached(async move {
                    let next = match api().check_convert(request).await {
                        Ok(next) => next,
                        Err(err) => {
                            LOG.error(format_args!("checkConvert failed: {err}"));
                            Vec::new()
                        }
                    };
                    if live.get() {
                        set_if_changed(&mut missing, next);
                    }
                });
            }
        };
        ask();
        let off = dom::listen(
            NodeRef::window(),
            "focus",
            ListenOptions::DEFAULT,
            move |_| ask(),
        );
        move || {
            live.set(false);
            off();
        }
    });

    let pick_platform = move |id: String| {
        let Some(next) = convert_platform(&id) else {
            return;
        };
        platform_id.set(id);
        pair_id.set(next.pairs[0].id.clone());
        reversed.set(false);
        paths.set(Vec::new());
    };

    let pick_pair = move |id: String| {
        pair_id.set(id);
        reversed.set(false);
        paths.set(Vec::new());
    };

    let running = status.as_ref().is_some_and(|status| status.running);
    let reversible = pair.backward.is_some();

    // The arrow flips the direction; the picked files were the other format, so they are let go.
    let flip = move |_: ()| {
        if !reversible || running {
            return;
        }
        reversed.toggle();
        paths.set(Vec::new());
    };

    let choose = {
        let alive = alive.clone();
        let request = request.clone();
        let t = t.clone();
        move |_: ()| {
            if running {
                return;
            }
            let alive = alive.clone();
            let request = request.clone();
            let t = t.clone();
            rt::spawn_detached(async move {
                match api().choose_convert_paths(request).await {
                    Ok(picked) => {
                        if !picked.is_empty() {
                            alive.set(paths, picked);
                        }
                    }
                    Err(err) => {
                        LOG.error(format_args!("chooseConvertPaths failed: {err}"));
                        UI_STORE.toast(
                            &t.t("settingsConvert.toasts.pickerFailed"),
                            Some(ToastKind::Error),
                            None,
                        );
                    }
                }
            });
        }
    };

    let missing = missing();
    let blocked = missing.iter().any(|m| m.blocking);

    // Main checks the keys again when a run starts, and its refusal names where the missing one goes.
    let mut start = {
        let t = t.clone();
        move || {
            let picked = paths.peek().clone();
            if picked.is_empty() || *starting.peek() {
                return;
            }
            starting.set(true);
            let alive = alive.clone();
            let request = request.with_paths(picked);
            let t = t.clone();
            rt::spawn_detached(async move {
                match api().start_convert(request).await {
                    Ok(next) => {
                        CONVERT_STORE.set_state(|s| s.status = Some(next));
                        alive.set(paths, Vec::new());
                    }
                    Err(err) => {
                        LOG.error(format_args!("startConvert failed: {err}"));
                        let message = ipc_error_message(&err);
                        let message = if message.is_empty() {
                            t.t("settingsConvert.toasts.startFailed")
                        } else {
                            message
                        };
                        UI_STORE.toast(&message, Some(ToastKind::Error), None);
                    }
                }
                alive.set(starting, false);
            });
        }
    };

    let stop = || {
        rt::spawn_detached(async {
            if let Err(err) = api().stop_convert().await {
                LOG.error(format_args!("stopConvert failed: {err}"));
            }
        });
    };
    let run_or_stop = move |_: ()| if running { stop() } else { start() };

    let open_place = use_callback({
        let t = t.clone();
        move |missing_one: ConvertMissing| {
            let t = t.clone();
            rt::spawn_detached(async move {
                if api().open_convert_place(missing_one.need).await.is_err() {
                    UI_STORE.toast(
                        &t.tv(
                            "settingsConvert.missing.putIn",
                            translate_vars! { "place" => missing_one.place },
                        ),
                        Some(ToastKind::Info),
                        None,
                    );
                }
            });
        }
    });

    let items: Vec<ConvertItem> = status
        .as_ref()
        .map(|status| status.items.clone())
        .unwrap_or_default();
    let finished = items
        .iter()
        .filter(|i| {
            !matches!(
                i.state,
                ConvertItemState::Queued | ConvertItemState::Running
            )
        })
        .count();
    let current = items.iter().find(|i| i.state == ConvertItemState::Running);
    let downloading = status
        .as_ref()
        .and_then(|status| status.downloading.clone());
    let run_error = status
        .as_ref()
        .and_then(|status| status.error.clone())
        .filter(|error| !error.is_empty());
    let pair_options: Vec<SelectOption> = platform
        .pairs
        .iter()
        .map(|p| {
            let arrow = if p.backward.is_some() { '↔' } else { '→' };
            SelectOption::new(
                p.id.clone(),
                format!("{} {arrow} {}", p.left.label, p.right.label),
            )
        })
        .collect();

    let mut note = t.t("settingsConvert.note");
    if let Some(tool) = status.as_ref().and_then(|status| status.tool.as_ref()) {
        note.push(' ');
        note.push_str(&t.tv(
            "settingsConvert.toolReady",
            translate_vars! { "version" => &tool.version },
        ));
    }

    let arrow_icon = if flipped {
        rsx! { ArrowLeft {} }
    } else {
        rsx! { ArrowRight {} }
    };
    let arrow_label = t.tv(
        if reversible {
            "settingsConvert.direction.reversible"
        } else {
            "settingsConvert.direction.oneWay"
        },
        translate_vars! { "from" => &formats.from.label, "to" => &formats.to.label },
    );
    let arrow_title = t.t(if reversible {
        "settingsConvert.direction.reverseTitle"
    } else {
        "settingsConvert.direction.oneWayTitle"
    });
    // The formats keep their sides; the arrow points from the files picked to what they become.
    let mut hint = if flipped {
        t.tv(
            "settingsConvert.direction.hintRightToLeft",
            translate_vars! { "from" => &pair.right.label, "to" => &pair.left.label },
        )
    } else {
        t.tv(
            "settingsConvert.direction.hintLeftToRight",
            translate_vars! { "from" => &pair.left.label, "to" => &pair.right.label },
        )
    };
    if let Some(direction_note) = formats.direction.note {
        hint.push(' ');
        hint.push_str(&convert_note_text(direction_note, &t));
    }

    let picked = paths();
    let folders = formats.from.is_folder();
    let files_label = match (picked.is_empty(), folders) {
        (false, true) => t.tv(
            "settingsConvert.files.foldersChosen",
            translate_vars! { "count" => picked.len() },
        ),
        (false, false) => t.tv(
            "settingsConvert.files.filesChosen",
            translate_vars! { "count" => picked.len() },
        ),
        (true, true) => t.t("settingsConvert.files.chooseFolders"),
        (true, false) => t.t("settingsConvert.files.chooseFiles"),
    };
    let files_desc = if !picked.is_empty() {
        // The original was `paths.slice(0, 3).map(shortPath)`: map's second argument, the index, is short_path's
        // longest length, so every path here is cut to its drive and last two parts, however short it is.
        let mut text = picked
            .iter()
            .take(3)
            .enumerate()
            .map(|(index, path)| short_path(path, Some(index)))
            .collect::<Vec<_>>()
            .join(" · ");
        if picked.len() > 3 {
            text.push_str(" · ");
            text.push_str(&t.tv(
                "settingsConvert.files.more",
                translate_vars! { "count" => picked.len() - 3 },
            ));
        }
        text
    } else if folders {
        t.tv(
            "settingsConvert.files.hintFolders",
            translate_vars! { "platform" => &platform.label, "to" => &formats.to.label },
        )
    } else {
        t.tv(
            "settingsConvert.files.hintFiles",
            translate_vars! {
                "format" => &formats.from.label,
                "platform" => &platform.label,
                "to" => &formats.to.label,
            },
        )
    };
    let run_icon = if running {
        rsx! { Square {} }
    } else if starting() {
        rsx! { Spinner { size: SpinnerSize::Sm } }
    } else {
        rsx! { Wand2 {} }
    };
    let cannot_start = !running && (picked.is_empty() || starting() || blocked);

    let shows_run = downloading.is_some() || !items.is_empty() || run_error.is_some();
    let run_title = if running {
        t.t("settingsConvert.run.converting")
    } else {
        t.t("settingsConvert.run.lastRun")
    };
    // While it runs: its line, and how far it is in percent.
    let run_line = (running && !items.is_empty()).then(|| {
        let done = finished as f64 + current.and_then(|item| item.progress).unwrap_or(0.0);
        (
            run_text(&t, finished, items.len(), current),
            js_round(done / items.len() as f64 * 100.0),
        )
    });

    rsx! {
        div { class: "section",
            div { class: "section__title", {t.t("settingsConvert.newGames.title")} }
            Toggle {
                focus_key: fk(SECTION, "trimGames"),
                icon: rsx! { Scissors {} },
                label: t.t("settingsConvert.newGames.trimGames.label"),
                description: t.t("settingsConvert.newGames.trimGames.description"),
                checked: library.trim_games,
                on_change: move |v: bool| {
                    patch.call(library_patch(LibrarySettingsPatch {
                        trim_games: Some(v),
                        ..Default::default()
                    }))
                },
            }
            Toggle {
                focus_key: fk(SECTION, "autoCompressGames"),
                icon: rsx! { Archive {} },
                label: t.t("settingsConvert.newGames.autoCompress.label"),
                description: t.t("settingsConvert.newGames.autoCompress.description"),
                checked: library.auto_compress_games,
                on_change: move |v: bool| {
                    patch.call(library_patch(LibrarySettingsPatch {
                        auto_compress_games: Some(v),
                        ..Default::default()
                    }))
                },
            }
        }

        div { class: "section",
            div { class: "section__title", {t.t("settingsConvert.title")} }
            p { class: "settings-note", "{note}" }
            SelectField {
                focus_key: fk(SECTION, "platform"),
                icon: rsx! { Gamepad2 {} },
                label: t.t("settingsConvert.platform"),
                value_icon: platform_badge,
                value: platform.id.clone(),
                options: platform_options(),
                on_change: pick_platform,
                disabled: running,
            }
            SelectField {
                focus_key: fk(SECTION, "pair"),
                icon: rsx! { Repeat {} },
                label: t.t("settingsConvert.conversion"),
                value: pair.id.clone(),
                options: pair_options,
                on_change: pick_pair,
                disabled: running,
            }
            div {
                "data-ref": "{direction_card.node}",
                class: "convert-direction",
                aria_label: t.t("settingsConvert.direction.label"),
                span {
                    class: cx!(
                        "convert-direction__format",
                        (!flipped).then_some("convert-direction__format--from")
                    ),
                    "{pair.left.label}"
                }
                FocusContext { value: direction_card.focus_key.clone(),
                    Button {
                        focus_key: fk(SECTION, "direction"),
                        class: "convert-direction__arrow",
                        icon: arrow_icon,
                        on_press: flip,
                        aria_disabled: !reversible || running,
                        aria_label: arrow_label,
                        title: arrow_title,
                    }
                }
                span {
                    class: cx!(
                        "convert-direction__format",
                        flipped.then_some("convert-direction__format--from")
                    ),
                    "{pair.right.label}"
                }
            }
            p { class: "settings-note convert-direction__hint", "{hint}" }
            for m in missing {
                div {
                    key: "{m.need.as_str()}",
                    class: cx!("convert-missing", m.blocking.then_some("convert-missing--blocking")),
                    role: "alert",
                    CircleAlert { class: "convert-missing__icon" }
                    div { class: "convert-missing__text",
                        span { "{m.message}" }
                        span { class: "convert-missing__place",
                            {t.tv("settingsConvert.missing.place", translate_vars! { "place" => &m.place })}
                        }
                    }
                    Button {
                        focus_key: fk(SECTION, &format!("missing:{}", m.need.as_str())),
                        variant: ButtonVariant::Ghost,
                        icon: rsx! { FolderOpen {} },
                        on_press: {
                            let m = m.clone();
                            move |_: ()| open_place.call(m.clone())
                        },
                        {t.t("settingsConvert.missing.openFolder")}
                    }
                }
            }
            div { class: "settings-row",
                span { class: "control__icon", FileStack {} }
                div { class: "settings-row__text",
                    span { class: "settings-row__label", "{files_label}" }
                    span { class: "settings-row__desc", "{files_desc}" }
                }
                div { class: "settings-row__actions",
                    Button {
                        focus_key: fk(SECTION, "choose"),
                        icon: rsx! { FolderOpen {} },
                        on_press: choose,
                        aria_disabled: running,
                        {t.t("settingsConvert.files.choose")}
                    }
                    // One button that turns into Stop while converting: focus stays on it either way (gamepad).
                    Button {
                        focus_key: fk(SECTION, "run"),
                        variant: if running { ButtonVariant::Danger } else { ButtonVariant::Primary },
                        icon: run_icon,
                        on_press: run_or_stop,
                        aria_disabled: cannot_start,
                        if running {
                            {t.t("settingsConvert.files.stop")}
                        } else {
                            {t.t("settingsConvert.files.convert")}
                        }
                    }
                }
            }
        }

        if shows_run {
            div { class: "section",
                div { class: "section__title", "{run_title}" }
                if let Some(downloading) = downloading {
                    div { class: "settings-row",
                        div { class: "settings-row__text",
                            span { class: "settings-row__label", {t.t("settingsConvert.run.downloading")} }
                            span {
                                class: cx!(
                                    "update-progress",
                                    downloading.fraction.is_none().then_some("update-progress--indeterminate")
                                ),
                                style: format!("--p: {};", js_round(downloading.fraction.unwrap_or(0.0) * 100.0)),
                            }
                        }
                    }
                }
                if let Some(error) = run_error {
                    p { class: "settings-note settings-note--missing", "{error}" }
                }
                if let Some((text, percent)) = run_line {
                    div { class: "settings-row",
                        div { class: "settings-row__text",
                            span { class: "settings-row__label", aria_live: "polite", "{text}" }
                            span { class: "update-progress", style: "--p: {percent};" }
                        }
                    }
                }
                ul { class: "convert-items",
                    for item in items.iter() {
                        li {
                            key: "{item.path}",
                            class: cx!("convert-item", format!("convert-item--{}", item.state.as_str())),
                            {state_icon(item.state)}
                            div { class: "convert-item__text",
                                span { class: "convert-item__name", {short_path(&item.path, None)} }
                                span { class: "convert-item__detail",
                                    {state_word(&t, item.state)}
                                    if let Some(detail) = item.detail.as_deref().filter(|detail| !detail.is_empty()) {
                                        " · {detail}"
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
