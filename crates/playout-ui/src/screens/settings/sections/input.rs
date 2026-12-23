//! Settings › Controls: the Home button and its combo, the in-game overlay, the on-screen keyboard's combo, the
//! controller (dead zone, rumble, A/B swap), the repeat timing and the live gamepad tester. The port of
//! sections/Input.tsx.

use std::collections::HashSet;
use std::sync::LazyLock;

use dioxus::prelude::*;
use playout_shared::overlay::{
    HomeButtonStatus, HomeButtonStatusReaderState, OverrideStatus, OverrideStatusState, PadButton,
};
use playout_shared::translate_vars;
use playout_shared::types::{InputSettingsPatch, PlayOutEvent, PlayOutEventName, SettingsPatch};
use regex::Regex;

use super::alive::use_alive;
use crate::api::client::api;
use crate::api_ctx;
use crate::components::button::Button;
use crate::components::chip::Chip;
use crate::components::modal::{Modal, ModalSize};
use crate::components::slider::Slider;
use crate::components::toggle::Toggle;
use crate::cx;
use crate::dom::{self, GamepadSnapshot};
use crate::hooks::modal_closing::{ModalClosing, ModalClosingContext};
use crate::hooks::use_park_hold::use_park_hold;
use crate::i18n::{t as translate, use_t, T};
use crate::icons::{
    ArrowLeftRight, Gamepad2, Hand, Home, Keyboard, Layers, LayoutGrid, Pause, Pencil, Pointer,
    Timer, Vibrate, X,
};
use crate::input::{active_gamepad, set_focus, STANDARD_BUTTONS};
use crate::lib::format::intl::{js_round, js_trim};
use crate::lib::host::host;
use crate::lib::library::display_title;
use crate::overlay::text::{
    capture_notice, combo_problem, combo_text, override_text, reader_text, OverrideKind,
};
use crate::portal::Portal;
use crate::react::*;
use crate::rt;
use crate::rt::spawn;
use crate::screens::settings::common::{fk, SectionProps, LOG};
use crate::state::library::use_library_store;
use crate::state::ui::{InputMethod, SettingsSection, ToastKind, UI_STORE};

const SECTION: SettingsSection = SettingsSection::Input;

/// `patch({ input })`.
fn input_patch(input: InputSettingsPatch) -> SettingsPatch {
    SettingsPatch {
        input: Some(input),
        ..Default::default()
    }
}

/// '400 ms'.
fn ms_text(t: &T, value: f64) -> String {
    t.tv("settingsInput.ms", translate_vars! { "value" => value })
}

/// Standard-mapping button indices in display order with their Xbox names (the d-pad's directions in the current
/// language; built per render, never kept).
fn tester_buttons(t: &T) -> Vec<(usize, String)> {
    let named = |index: usize, label: &str| (index, label.to_string());
    vec![
        named(STANDARD_BUTTONS.a, "A"),
        named(STANDARD_BUTTONS.b, "B"),
        named(STANDARD_BUTTONS.x, "X"),
        named(STANDARD_BUTTONS.y, "Y"),
        named(STANDARD_BUTTONS.lb, "LB"),
        named(STANDARD_BUTTONS.rb, "RB"),
        named(STANDARD_BUTTONS.lt, "LT"),
        named(STANDARD_BUTTONS.rt, "RT"),
        named(STANDARD_BUTTONS.select, "View"),
        named(STANDARD_BUTTONS.start, "Menu"),
        named(STANDARD_BUTTONS.ls, "LS"),
        named(STANDARD_BUTTONS.rs, "RS"),
        (STANDARD_BUTTONS.up, t.t("settingsInput.tester.buttons.up")),
        (
            STANDARD_BUTTONS.down,
            t.t("settingsInput.tester.buttons.down"),
        ),
        (
            STANDARD_BUTTONS.left,
            t.t("settingsInput.tester.buttons.left"),
        ),
        (
            STANDARD_BUTTONS.right,
            t.t("settingsInput.tester.buttons.right"),
        ),
        named(STANDARD_BUTTONS.guide, "Guide"),
    ]
}

/// What the tester shows of a pad; two that are equal (`sameSnapshot`) draw the same.
#[derive(Debug, Clone, PartialEq)]
struct PadSnapshot {
    id: String,
    mapping: String,
    pressed: Vec<usize>,
    /// Left and right stick positions, -1..1.
    sticks: [f64; 4],
}

/// The active pad, else the first connected one of `pads` (`navigator.getGamepads()` as of this frame).
fn read_pad(pads: &[Option<GamepadSnapshot>]) -> Option<PadSnapshot> {
    let pad =
        active_gamepad().or_else(|| pads.iter().flatten().find(|pad| pad.connected).cloned())?;
    let pressed = pad
        .buttons
        .iter()
        .enumerate()
        .filter(|(_, button)| button.pressed || button.value > 0.5)
        .map(|(index, _)| index)
        .collect();
    // `+ 0.0`: a stick a hair left of its centre rounds to -0, which JS writes as "0" and Rust as "-0".
    let axis = |i: usize| js_round(pad.axes.get(i).copied().unwrap_or(0.0) * 100.0) / 100.0 + 0.0;
    Some(PadSnapshot {
        pressed,
        sticks: [axis(0), axis(1), axis(2), axis(3)],
        id: pad.id,
        mapping: pad.mapping,
    })
}

/// A pad's name without what follows in parentheses ('Xbox Wireless Controller (STANDARD GAMEPAD ...)').
fn pad_name(id: &str) -> String {
    static SUFFIX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\s*\(.*$").expect("static regex"));
    let name = SUFFIX.replace(id, "");
    let name = js_trim(&name);
    if name.is_empty() { id } else { name }.to_string()
}

/// Live view of the active gamepad: polled each frame while the section is open.
#[component]
fn GamepadTester(deadzone: f64) -> Element {
    let t = use_t();
    let mut pad = use_signal(|| None::<PadSnapshot>);
    use_mount(move || {
        let mut last = None::<PadSnapshot>;
        dom::gamepad_frames(move |frame| {
            let next = read_pad(&frame.pads);
            if last != next {
                last = next.clone();
                pad.set(next);
            }
        })
    });

    let pad = pad();
    let pressed: HashSet<usize> = pad
        .as_ref()
        .map(|pad| pad.pressed.iter().copied().collect())
        .unwrap_or_default();
    let sticks = pad.as_ref().map(|pad| pad.sticks).unwrap_or_default();
    let (label, desc) = match &pad {
        Some(pad) => (
            pad_name(&pad.id),
            if pad.mapping == "standard" {
                t.t("settingsInput.tester.standard")
            } else {
                let mapping = if pad.mapping.is_empty() {
                    t.t("settingsInput.tester.unknownMapping")
                } else {
                    pad.mapping.clone()
                };
                t.tv(
                    "settingsInput.tester.nonStandard",
                    translate_vars! { "mapping" => mapping },
                )
            },
        ),
        None => (
            t.t("settingsInput.tester.noController"),
            t.t("settingsInput.tester.connect"),
        ),
    };

    rsx! {
        div { class: "tester", aria_live: "polite",
            div { class: "tester__status",
                Gamepad2 { class: cx!("tester__icon", pad.is_some().then_some("tester__icon--on")) }
                div { class: "settings-row__text",
                    span { class: "settings-row__label", "{label}" }
                    span { class: "settings-row__desc", "{desc}" }
                }
            }
            div { class: "tester__buttons",
                for (index, label) in tester_buttons(&t) {
                    span {
                        key: "{index}",
                        class: cx!(
                            "tester__button",
                            pressed.contains(&index).then_some("tester__button--on")
                        ),
                        "{label}"
                    }
                }
            }
            div { class: "tester__sticks",
                Stick {
                    label: t.t("settingsInput.tester.leftStick"),
                    x: sticks[0],
                    y: sticks[1],
                    deadzone,
                }
                Stick {
                    label: t.t("settingsInput.tester.rightStick"),
                    x: sticks[2],
                    y: sticks[3],
                    deadzone,
                }
            }
        }
    }
}

#[component]
fn Stick(label: String, x: f64, y: f64, deadzone: f64) -> Element {
    let magnitude = x.hypot(y);
    let active = magnitude > deadzone;
    let zone = deadzone * 100.0;
    let left = 50.0 + x * 50.0;
    let top = 50.0 + y * 50.0;
    rsx! {
        div { class: "tester__stick",
            div { class: "tester__pad", aria_label: "{label} {x}, {y}",
                span { class: "tester__deadzone", width: "{zone}%", height: "{zone}%" }
                span {
                    class: cx!("tester__dot", active.then_some("tester__dot--on")),
                    left: "{left}%",
                    top: "{top}%",
                }
            }
            span { class: "tester__stick-label",
                "{label}"
                span { class: "tester__stick-value", "{x:.2}, {y:.2}" }
            }
        }
    }
}

/// The buttons of a combo as chips ('View' 'Menu'); `live` marks buttons being held during a capture.
#[component]
fn ComboChips(buttons: Vec<PadButton>, #[props(default)] live: bool, empty: String) -> Element {
    if buttons.is_empty() {
        return rsx! {
            span { class: "home-combo__empty", "{empty}" }
        };
    }
    rsx! {
        span { class: "home-combo", aria_label: combo_text(&buttons),
            for (i, button) in buttons.iter().enumerate() {
                span { key: "{button}", class: "home-combo__item",
                    if i > 0 {
                        span { class: "home-combo__plus", "+" }
                    }
                    Chip { class: cx!("home-combo__chip", live.then_some("home-combo__chip--live")),
                        {button.label()}
                    }
                }
            }
        }
    }
}

/// The callbacks of a capture's latest render.
#[derive(Clone, Copy)]
struct CaptureCallbacks {
    on_done: EventHandler<Vec<PadButton>>,
    on_cancel: EventHandler<Option<String>>,
}

/// "Press the new buttons": the main process records the pads (any controller, Guide included) and reports the held
/// buttons live on 'home:capture'; the combo is the buttons held together once all are let go. Gamepad presses are
/// what is being recorded, so only the keyboard (Escape), the mouse or touch can cancel.
#[component]
fn ComboCaptureDialog(
    on_done: EventHandler<Vec<PadButton>>,
    /// Closed without a combo; the notice says why when the buttons pressed could not be used.
    on_cancel: EventHandler<Option<String>>,
) -> Element {
    let t = use_t();
    // The capture dialog sits above the Settings modal and must not take on its closing state (`NOT_CLOSING`).
    let on_closed = use_callback(|_: ()| {});
    use_context_provider(|| {
        Signal::new(ModalClosingContext(ModalClosing {
            closing: false,
            on_closed,
        }))
    });
    // The capture reports to this page: it is kept while the capture runs.
    use_park_hold(None);
    let mut held = use_signal(Vec::<PadButton>::new);
    // The most buttons held at once during this capture (0: nothing was pressed).
    let mut most_held = use_ref(|| 0usize);
    // The capture starts once; it calls the callbacks of the latest render.
    let latest = use_latest(CaptureCallbacks { on_done, on_cancel });
    let alive = use_alive();
    use_mount(move || {
        let off = api_ctx::on(PlayOutEventName::HomeCapture, move |event| {
            let PlayOutEvent::HomeCapture(event) = event else {
                return;
            };
            let (mut held, mut most_held) = (held, most_held);
            set_if_changed(&mut held, event.held.clone());
            let most = most_held().max(event.held.len());
            most_held.set(most);
            let Some(done) = &event.done else {
                return;
            };
            let CaptureCallbacks { on_done, on_cancel } = latest();
            // done: [] is a capture the main process rejected (a single button other than Home, too many) or cancelled.
            if !done.is_empty() && combo_problem(done).is_none() {
                on_done.call(done.clone());
            } else {
                on_cancel.call(capture_notice(done, most));
            }
        });
        rt::spawn_detached(async move {
            if let Err(err) = api().start_combo_capture().await {
                LOG.error(format_args!("startComboCapture failed: {err}"));
                UI_STORE.toast(
                    &translate("settingsInput.capture.readFailed"),
                    Some(ToastKind::Error),
                    None,
                );
                // PORT-NOTE: only while the dialog is open; the original's late answer closed the next one too.
                if alive.get() {
                    latest().on_cancel.call(None);
                }
            }
        });
        move || {
            off();
            // Harmless after a finished capture; ends one that the dialog's closing cut short.
            rt::spawn_detached(async {
                if let Err(err) = api().stop_combo_capture().await {
                    LOG.error(format_args!("stopComboCapture failed: {err}"));
                }
            });
        }
    });

    let cancel = move |_: ()| {
        if UI_STORE.with(|s| s.input_method == InputMethod::Gamepad) {
            return;
        }
        on_cancel.call(None);
    };

    rsx! {
        Portal {
            Modal {
                size: ModalSize::Dialog,
                narrow: true,
                hide_close: true,
                focus_key: "settings:homeCapture",
                title: t.t("settingsInput.capture.title"),
                on_close: cancel,
                footer: rsx! {
                    Button { focus_key: "settings:homeCapture:cancel", on_press: cancel,
                        {t.t("settingsInput.capture.cancel")}
                    }
                },
                p { class: "dialog__message", {t.t("settingsInput.capture.message")} }
                div { class: "home-capture", aria_live: "polite",
                    ComboChips {
                        buttons: held(),
                        live: true,
                        empty: t.t("settingsInput.capture.waiting"),
                    }
                }
            }
        }
    }
}

/// The home button's status, loaded once and kept current by 'home:status'.
fn use_home_button_status() -> Option<HomeButtonStatus> {
    let mut status = use_signal(|| None::<HomeButtonStatus>);
    use_mount(move || {
        let task = spawn(async move {
            match api().get_home_button_status().await {
                Ok(next) => status.set(Some(next)),
                Err(err) => LOG.error(format_args!("getHomeButtonStatus failed: {err}")),
            }
        });
        let off = api_ctx::on(PlayOutEventName::HomeStatus, move |event| {
            if let PlayOutEvent::HomeStatus(next) = event {
                let mut status = status;
                set_if_changed(&mut status, Some(next.clone()));
            }
        });
        move || {
            task.cancel();
            off();
        }
    });
    status()
}

/// What PlayOut did about Steam's or Game Bar's own use of the button, in one line.
fn override_note(
    kind: OverrideKind,
    status: Option<&OverrideStatus>,
    // The override is on in Settings.
    wanted: bool,
) -> Element {
    let failed = status.is_some_and(|status| status.state == OverrideStatusState::Error);
    rsx! {
        p {
            class: cx!("settings-note", failed.then_some("settings-note--missing")),
            role: "status",
            {override_text(kind, status, Some(wanted))}
        }
    }
}

/// Settings › Controls › Home button: on/off, the combo and its capture, hold time, overrides, the reader, clashes.
#[component]
fn HomeButtonGroup(props: SectionProps) -> Element {
    let patch = props.patch;
    let input = &props.settings.input;
    let t = use_t();
    let status = use_home_button_status();
    let mut capturing = use_signal(|| false);
    let off = !input.home_button_enabled;
    let uses_guide = input.home_combo.contains(&PadButton::Guide);
    let set = move |input: InputSettingsPatch| patch.call(input_patch(input));
    let keyboard_combo = input.keyboard_combo.clone();
    let hold_t = t.clone();
    let reader_missing = status
        .as_ref()
        .is_some_and(|status| status.reader.state == HomeButtonStatusReaderState::Unavailable);
    let clash = status
        .as_ref()
        .and_then(|status| status.clash.clone())
        .filter(|clash| !clash.is_empty());

    rsx! {
        div { class: "section",
            div { class: "section__title", {t.t("settingsInput.home.title")} }
            Toggle {
                focus_key: fk(SECTION, "homeEnabled"),
                icon: rsx! { Home {} },
                label: t.t("settingsInput.home.enabled.label"),
                description: t.t("settingsInput.home.enabled.description"),
                checked: input.home_button_enabled,
                on_change: move |v: bool| set(InputSettingsPatch {
                    home_button_enabled: Some(v),
                    ..Default::default()
                }),
            }
            div { class: cx!("settings-row", off.then_some("control--disabled")),
                span { class: "control__icon", LayoutGrid {} }
                div { class: "settings-row__text",
                    span { class: "settings-row__label", {t.t("settingsInput.combo.buttons")} }
                    ComboChips {
                        buttons: input.home_combo.clone(),
                        empty: t.t("settingsInput.combo.notSet"),
                    }
                }
                div { class: "settings-row__actions",
                    Button {
                        focus_key: fk(SECTION, "homeCombo"),
                        icon: rsx! { Pencil {} },
                        disabled: off,
                        on_press: move |_: ()| capturing.set(true),
                        {t.t("settingsInput.combo.change")}
                    }
                }
            }
            Slider {
                focus_key: fk(SECTION, "homeHold"),
                icon: rsx! { Hand {} },
                label: t.t("settingsInput.home.hold.label"),
                description: t.t("settingsInput.home.hold.description"),
                value: input.home_hold_ms as f64,
                min: 0.0,
                max: 1000.0,
                step: 100.0,
                disabled: off,
                format_value: move |v: f64| {
                    if v == 0.0 {
                        hold_t.t("settingsInput.home.hold.atOnce")
                    } else {
                        ms_text(&hold_t, v)
                    }
                },
                on_change: move |v: f64| set(InputSettingsPatch {
                    home_hold_ms: Some(v as i64),
                    ..Default::default()
                }),
            }
            Toggle {
                focus_key: fk(SECTION, "homeSteam"),
                icon: rsx! { Gamepad2 {} },
                label: t.t("settingsInput.home.steam.label"),
                description: t.t("settingsInput.home.steam.description"),
                checked: input.home_override_steam,
                disabled: off || !uses_guide,
                on_change: move |v: bool| set(InputSettingsPatch {
                    home_override_steam: Some(v),
                    ..Default::default()
                }),
            }
            {override_note(OverrideKind::Steam, status.as_ref().map(|s| &s.steam), false)}
            if !uses_guide {
                p { class: "settings-note", {t.t("settingsInput.home.steam.onlyWithHome")} }
            }
            Toggle {
                focus_key: fk(SECTION, "homeGameBar"),
                icon: rsx! { Gamepad2 {} },
                label: t.t("settingsInput.home.gameBar.label"),
                description: t.t("settingsInput.home.gameBar.description"),
                checked: input.home_override_game_bar,
                disabled: off,
                on_change: move |v: bool| set(InputSettingsPatch {
                    home_override_game_bar: Some(v),
                    ..Default::default()
                }),
            }
            {override_note(
                OverrideKind::GameBar,
                status.as_ref().map(|s| &s.game_bar),
                !off && input.home_override_game_bar,
            )}
            Toggle {
                focus_key: fk(SECTION, "homePause"),
                icon: rsx! { Pause {} },
                label: t.t("settingsInput.home.pause.label"),
                description: t.t("settingsInput.home.pause.description"),
                checked: input.home_pause_game,
                disabled: off,
                on_change: move |v: bool| set(InputSettingsPatch {
                    home_pause_game: Some(v),
                    ..Default::default()
                }),
            }
            Toggle {
                focus_key: fk(SECTION, "touchSwipe"),
                icon: rsx! { Pointer {} },
                label: t.t("settingsInput.home.touchSwipe.label"),
                description: t.t("settingsInput.home.touchSwipe.description"),
                checked: input.touch_swipe_overlay,
                on_change: move |v: bool| set(InputSettingsPatch {
                    touch_swipe_overlay: Some(v),
                    ..Default::default()
                }),
            }
            p {
                class: cx!("settings-note", reader_missing.then_some("settings-note--missing")),
                role: "status",
                {reader_text(status.as_ref())}
            }
            if let Some(clash) = clash {
                p { class: "settings-note settings-note--missing", role: "alert", "{clash}" }
            }
            if capturing() {
                ComboCaptureDialog {
                    on_done: move |combo: Vec<PadButton>| {
                        capturing.set(false);
                        // Never an empty, oversized or single non-Home combo: the old one stays.
                        let problem = combo_problem(&combo).or_else(|| {
                            combos_overlap(&combo, &keyboard_combo)
                                .then(|| t.t("settingsInput.combo.overlapsKeyboard"))
                        });
                        match problem {
                            Some(problem) => {
                                UI_STORE.toast(&problem, None, None);
                            }
                            None => set(InputSettingsPatch {
                                home_combo: Some(combo),
                                ..Default::default()
                            }),
                        }
                    },
                    on_cancel: move |notice: Option<String>| {
                        capturing.set(false);
                        show_notice(notice);
                    },
                }
            }
        }
    }
}

/// The toast of a capture that ended without a usable combo, when there is something to say.
fn show_notice(notice: Option<String>) {
    if let Some(notice) = notice.filter(|notice| !notice.is_empty()) {
        UI_STORE.toast(&notice, None, None);
    }
}

/// The games left once `id` is allowed again, and the one whose row takes the focus (`None`: no row is left).
fn without_game(never: &[String], id: &str) -> (Vec<String>, Option<String>) {
    let next: Vec<String> = never.iter().filter(|g| *g != id).cloned().collect();
    // The row (and its button) goes away: focus moves to the next row, or back to the toggle after the last one.
    let at = never.iter().position(|g| g == id);
    let after = at.and_then(|at| next.get(at).or_else(|| next.last()).cloned());
    (next, after)
}

/// Settings › Controls › In-game overlay (docs/home-overlay.md, "In-game overlay"): on / off, and the games it is never
/// used for (a game PlayOut took off after it crashed with the overlay inside), each with a button to allow it again.
#[component]
fn IngameOverlayGroup(props: SectionProps) -> Element {
    let patch = props.patch;
    let input = &props.settings.input;
    let never = input.ingame_never.clone();
    let t = use_t();
    let by_id = use_library_store(|s| s.by_id.clone());
    let off = !input.ingame_overlay;

    let rows: Vec<(String, String)> = never
        .iter()
        .map(|id| {
            let title = by_id
                .get(id)
                .map_or_else(|| id.clone(), |game| display_title(game));
            (id.clone(), title)
        })
        .collect();
    let allow = use_callback(move |id: String| {
        let (next, after) = without_game(&never, &id);
        patch.call(input_patch(InputSettingsPatch {
            ingame_never: Some(next),
            ..Default::default()
        }));
        let row = after.map(|after| fk(SECTION, &format!("ingameNever:{after}")));
        set_focus(&row.unwrap_or_else(|| fk(SECTION, "ingameOverlay")));
    });

    rsx! {
        div { class: "section",
            div { class: "section__title", {t.t("settingsInput.ingame.title")} }
            Toggle {
                focus_key: fk(SECTION, "ingameOverlay"),
                icon: rsx! { Layers {} },
                label: t.t("settingsInput.ingame.label"),
                description: t.t("settingsInput.ingame.description"),
                checked: input.ingame_overlay,
                on_change: move |v: bool| patch.call(input_patch(InputSettingsPatch {
                    ingame_overlay: Some(v),
                    ..Default::default()
                })),
            }
            if !rows.is_empty() {
                p { class: "settings-note", {t.t("settingsInput.ingame.never")} }
                div { role: "list",
                    for (id, title) in rows {
                        div {
                            key: "{id}",
                            class: cx!("settings-row", off.then_some("control--disabled")),
                            role: "listitem",
                            span { class: "control__icon", Layers {} }
                            div { class: "settings-row__text",
                                span { class: "settings-row__label", "{title}" }
                                span { class: "settings-row__desc",
                                    {t.t("settingsInput.ingame.neverDescription")}
                                }
                            }
                            div { class: "settings-row__actions",
                                Button {
                                    focus_key: fk(SECTION, &format!("ingameNever:{id}")),
                                    icon: rsx! { X {} },
                                    aria_label: t.tv(
                                        "settingsInput.ingame.allowLabel",
                                        translate_vars! { "title" => &title },
                                    ),
                                    on_press: move |_: ()| allow.call(id.clone()),
                                    {t.t("settingsInput.ingame.remove")}
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Two combos clash when pressing one also completes the other (one's buttons include all of the other's): both would
/// fire.
fn combos_overlap(a: &[PadButton], b: &[PadButton]) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    a.iter().all(|x| b.contains(x)) || b.iter().all(|x| a.contains(x))
}

/// Settings › Controls › On-screen keyboard: the buttons that open Windows' on-screen keyboard over any game, recorded
/// like the home button's (not set by default), and Clear.
#[component]
fn KeyboardButtonGroup(props: SectionProps) -> Element {
    let patch = props.patch;
    let input = &props.settings.input;
    let mut capturing = use_signal(|| false);
    let combo = input.keyboard_combo.clone();
    let is_set = !combo.is_empty();
    let t = use_t();
    let set_combo = move |combo: Vec<PadButton>| {
        patch.call(input_patch(InputSettingsPatch {
            keyboard_combo: Some(combo),
            ..Default::default()
        }));
    };
    let home_enabled = input.home_button_enabled;
    let home_combo = input.home_combo.clone();

    rsx! {
        div { class: "section",
            div { class: "section__title", {t.t("settingsInput.keyboard.title")} }
            div { class: "settings-row",
                span { class: "control__icon", Keyboard {} }
                div { class: "settings-row__text",
                    span { class: "settings-row__label", {t.t("settingsInput.combo.buttons")} }
                    ComboChips { buttons: combo, empty: t.t("settingsInput.combo.notSet") }
                }
                div { class: "settings-row__actions",
                    Button {
                        focus_key: fk(SECTION, "keyboardCombo"),
                        icon: rsx! { Pencil {} },
                        on_press: move |_: ()| capturing.set(true),
                        {t.t(if is_set { "settingsInput.combo.change" } else { "settingsInput.combo.set" })}
                    }
                    if is_set {
                        Button {
                            focus_key: fk(SECTION, "keyboardClear"),
                            icon: rsx! { X {} },
                            on_press: move |_: ()| set_combo(Vec::new()),
                            {t.t("settingsInput.combo.clear")}
                        }
                    }
                }
            }
            p { class: "settings-note", {t.t("settingsInput.keyboard.note")} }
            if capturing() {
                ComboCaptureDialog {
                    on_done: move |next: Vec<PadButton>| {
                        capturing.set(false);
                        let problem = combo_problem(&next).or_else(|| {
                            (home_enabled && combos_overlap(&next, &home_combo))
                                .then(|| t.t("settingsInput.combo.overlapsHome"))
                        });
                        match problem {
                            Some(problem) => {
                                UI_STORE.toast(&problem, None, None);
                            }
                            None => set_combo(next),
                        }
                    },
                    on_cancel: move |notice: Option<String>| {
                        capturing.set(false);
                        show_notice(notice);
                    },
                }
            }
        }
    }
}

/// Home button, controller dead zone, rumble, A/B swap, repeat timing and the live gamepad tester.
#[component]
pub fn InputSection(props: SectionProps) -> Element {
    let patch = props.patch;
    let settings = &props.settings;
    let input = &settings.input;
    let t = use_t();
    let set = move |input: InputSettingsPatch| patch.call(input_patch(input));
    let (delay_t, rate_t) = (t.clone(), t.clone());
    rsx! {
        div { class: "settings-section__header",
            div {
                h2 { class: "settings-section__title", {t.t("settingsInput.title")} }
                p { class: "settings-section__lead", {t.t("settingsInput.lead")} }
            }
        }

        // The Home button, the in-game overlay and its keyboard button belong to the Windows overlay.
        if host().overlay {
            HomeButtonGroup { settings: settings.clone(), patch }
            IngameOverlayGroup { settings: settings.clone(), patch }
            KeyboardButtonGroup { settings: settings.clone(), patch }
        }

        div { class: "section",
            div { class: "section__title", {t.t("settingsInput.controller.title")} }
            Slider {
                focus_key: fk(SECTION, "deadzone"),
                icon: rsx! { Gamepad2 {} },
                label: t.t("settingsInput.controller.deadzone.label"),
                description: t.t("settingsInput.controller.deadzone.description"),
                value: js_round(input.deadzone * 100.0),
                min: 5.0,
                max: 60.0,
                step: 5.0,
                on_change: move |v: f64| set(InputSettingsPatch {
                    deadzone: Some(v / 100.0),
                    ..Default::default()
                }),
            }
            Toggle {
                focus_key: fk(SECTION, "vibration"),
                icon: rsx! { Vibrate {} },
                label: t.t("settingsInput.controller.vibration.label"),
                description: t.t("settingsInput.controller.vibration.description"),
                checked: input.vibration,
                on_change: move |v: bool| set(InputSettingsPatch {
                    vibration: Some(v),
                    ..Default::default()
                }),
            }
            Toggle {
                focus_key: fk(SECTION, "swapAB"),
                icon: rsx! { ArrowLeftRight {} },
                label: t.t("settingsInput.controller.swapAB.label"),
                description: t.t("settingsInput.controller.swapAB.description"),
                checked: input.swap_ab,
                on_change: move |v: bool| set(InputSettingsPatch {
                    swap_ab: Some(v),
                    ..Default::default()
                }),
            }
        }

        div { class: "section",
            div { class: "section__title", {t.t("settingsInput.repeat.title")} }
            Slider {
                focus_key: fk(SECTION, "repeatDelay"),
                icon: rsx! { Timer {} },
                label: t.t("settingsInput.repeat.delay.label"),
                description: t.t("settingsInput.repeat.delay.description"),
                value: input.repeat_delay_ms as f64,
                min: 150.0,
                max: 1000.0,
                step: 50.0,
                format_value: move |v: f64| ms_text(&delay_t, v),
                on_change: move |v: f64| set(InputSettingsPatch {
                    repeat_delay_ms: Some(v as i64),
                    ..Default::default()
                }),
            }
            Slider {
                focus_key: fk(SECTION, "repeatRate"),
                icon: rsx! { Timer {} },
                label: t.t("settingsInput.repeat.rate.label"),
                description: t.t("settingsInput.repeat.rate.description"),
                value: input.repeat_rate_ms as f64,
                min: 40.0,
                max: 300.0,
                step: 10.0,
                format_value: move |v: f64| ms_text(&rate_t, v),
                on_change: move |v: f64| set(InputSettingsPatch {
                    repeat_rate_ms: Some(v as i64),
                    ..Default::default()
                }),
            }
        }

        div { class: "section",
            div { class: "section__title", {t.t("settingsInput.tester.title")} }
            GamepadTester { deadzone: input.deadzone }
        }
    }
}
