//! The Upgrade menu (the sparkles button right of Play, PC games only): the five upgrades the core's upgrades offer for
//! an installed PC game. Turning one on for a game whose Steam tags or files say it has anti-cheat first warns about the
//! ban risk; compressing always warns that it can lengthen loading. The port of UpgradeMenu.tsx.

use std::cell::Cell;
use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::translate_vars;
use playout_shared::types::Game;
use playout_shared::upgrades::{
    CompressAlgorithm, CompressState, CompressStateState, GpuInfoVendor, UpgradeAction,
    UpgradeActionKind, UpgradeId, UpgradeProgress, UpgradeProgressState, UpgradeStatus,
    ENABLING_ACTIONS,
};

use super::similar_menu::{js_round, use_anchored_style, use_menu_close};
use crate::api::client::api;
use crate::components::menu_item::{Menu, MenuItem};
use crate::components::spinner::Spinner;
use crate::dom::{DomRect, NodeRef, WindowInfo};
use crate::hooks::use_action_handlers::LayerContext;
use crate::hooks::use_focus_layer::{use_focus_layer, FocusLayerOptions};
use crate::i18n::{use_t, T};
use crate::icons::{Archive, Cpu, FileCog, Layers, Sparkles, Undo2, Zap, X};
use crate::input::actions::top_layer;
use crate::input::focus::{get_current_focus_key, is_participating_focusable, FocusContext};
use crate::lib::format::{format_bytes, format_date, DateStyle};
use crate::lib::library::display_title;
use crate::lib::log::{create_log, Log};
use crate::lib::upgrade_menu::{blocked_only, dll_hint, shader_hint, stoppable_upgrade};
use crate::portal::Portal;
use crate::react::{cleanup, no_cleanup, use_effect_with, use_mount, use_unmount};
use crate::rt;
use crate::state::ui::{Modal, ToastKind, UI_STORE};
use crate::state::upgrades::{start_upgrade_progress, use_upgrade_progress};
use crate::store::Shared;

const LOG: Log = create_log("upgrademenu");

const MENU_FOCUS_KEY: &str = "upgrademenu";
/// Gap between the menu and the button (design units).
const MENU_GAP_U: f64 = 12.0;

#[derive(Props, Clone, PartialEq)]
pub struct UpgradeMenuProps {
    pub game: Game,
    pub anchor: NodeRef,
    pub on_close: EventHandler<()>,
}

/// The ban-risk warning's text for a game, or `None` when nothing points to anti-cheat: the sentence naming what points
/// to it (its tags, files in its folder, or both: one whole sentence each), then what that risks.
fn risk_warning(t: &T, status: &UpgradeStatus, title: &str) -> Option<String> {
    let tags = &status.risk.tags;
    let anti_cheat = &status.risk.anti_cheat;
    let key = match (tags.is_empty(), anti_cheat.is_empty()) {
        (true, true) => return None,
        (false, false) => "gameDetail.upgrades.risk.reasonBoth",
        (false, true) => "gameDetail.upgrades.risk.reasonTags",
        (true, false) => "gameDetail.upgrades.risk.reasonAntiCheat",
    };
    let reason = t.tv(
        key,
        translate_vars! {
            "title" => title,
            "tags" => tags.join(", "),
            "files" => anti_cheat.join(", "),
        },
    );
    Some(format!(
        "{reason} {}",
        t.t("gameDetail.upgrades.risk.consequence")
    ))
}

/// A text that is there and not empty (what `text ? .. : ..` let through).
fn filled(text: Option<&str>) -> Option<&str> {
    text.filter(|text| !text.is_empty())
}

/// The right-hand text of a row, when it has one.
fn hint(text: Option<&str>) -> Option<Element> {
    let text = filled(text)?;
    Some(rsx! { span { class: "playmenu__hint", "{text}" } })
}

/// The row's live line while its own upgrade runs.
fn running_hint(running: Option<&UpgradeProgress>, upgrade: UpgradeId) -> Option<Element> {
    let running = running.filter(|running| running.upgrade == upgrade)?;
    match running.progress {
        Some(progress) => hint(Some(&format!(
            "{}% · {}",
            js_round(progress * 100.0),
            running.message
        ))),
        None => hint(Some(&running.message)),
    }
}

/// The compression row's sizes: before and after once compressed, what it would save, or only the game's size.
fn compress_sizes(t: &T, compress: &CompressState) -> Option<String> {
    let size = compress.size?;
    if let Some(on_disk) = compress.on_disk {
        if compress.state != CompressStateState::None {
            return Some(format!(
                "{} → {}",
                format_bytes(size),
                format_bytes(on_disk)
            ));
        }
    }
    Some(match compress.estimated_saving {
        Some(saving) => t.tv(
            "gameDetail.upgrades.savesAbout",
            translate_vars! { "size" => format_bytes(js_round(size as f64 * saving) as i64) },
        ),
        None => format_bytes(size),
    })
}

/// `openModal({ type: 'confirm', ... })`.
fn confirm(
    title: String,
    message: String,
    confirm_label: String,
    danger: Option<bool>,
    on_confirm: impl Fn() + 'static,
) {
    UI_STORE.open_modal(Modal::Confirm {
        title,
        message,
        confirm_label: Some(confirm_label),
        cancel_label: None,
        danger,
        option: None,
        on_confirm: Rc::new(move |_checked| on_confirm()),
    });
}

/// Whether the focus is on a row of the menu that can be used.
fn row_has_focus() -> bool {
    get_current_focus_key().is_some_and(|key| {
        key.strip_prefix(MENU_FOCUS_KEY)
            .is_some_and(|row| row.starts_with(':'))
            && is_participating_focusable(&key)
    })
}

/// The Upgrade menu, anchored above the sparkles button.
#[component]
pub fn UpgradeMenu(props: UpgradeMenuProps) -> Element {
    let UpgradeMenuProps {
        game,
        anchor,
        on_close,
    } = props;
    let t = use_t();
    let progress = use_upgrade_progress(&game.id);
    // Shared: every answer counts as a new one, also when it says the same (the `scanning` recheck below).
    let mut status = use_signal(|| None::<Shared<UpgradeStatus>>);
    let mut failed = use_signal(|| None::<String>);
    let style = use_anchored_style(anchor, place);

    let layer = use_focus_layer(FocusLayerOptions {
        focus_key: MENU_FOCUS_KEY.to_string(),
        preferred_child_focus_key: Some(format!("{MENU_FOCUS_KEY}:dlls")),
        ..Default::default()
    });
    let backdrop = use_menu_close(&layer.layer_id, on_close);
    // <LayerContext.Provider value={layerId}>
    use_context_provider(|| Signal::new(LayerContext(layer.layer_id.clone())));

    use_mount(start_upgrade_progress);

    // An action's answer may come after the menu closed (the confirmations close it first): its signals are gone then.
    let mounted = use_hook(|| Rc::new(Cell::new(true)));
    use_unmount({
        let mounted = mounted.clone();
        move || mounted.set(false)
    });

    // The status, read again whenever an upgrade of this game ends, and every 2 s while a big game's folder is still
    // being read (`scanning`).
    let is_running = |progress: &UpgradeProgress| progress.state == UpgradeProgressState::Running;
    let ended = progress.clone().filter(|progress| !is_running(progress));
    let mut recheck = use_signal(|| 0u32);
    use_effect_with(status(), move |status| {
        if !status.as_ref().is_some_and(|status| status.scanning) {
            return no_cleanup();
        }
        let timer = rt::set_timeout(2000, move || {
            let next = *recheck.peek() + 1;
            recheck.set(next);
        });
        cleanup(move || rt::clear_timeout(timer))
    });
    use_effect_with(
        (game.id.clone(), ended, recheck(), t.clone()),
        move |(id, _, _, t)| {
            let live = Rc::new(Cell::new(true));
            rt::spawn_detached({
                let live = live.clone();
                let id = id.clone();
                let t = t.clone();
                async move {
                    match api().upgrade_status(&id).await {
                        Ok(read) => {
                            if live.get() {
                                status.set(Some(Shared::new(read)));
                            }
                        }
                        Err(err) => {
                            LOG.error(format_args!("upgradeStatus failed: {err}"));
                            if live.get() {
                                failed.set(Some(
                                    filled(Some(err.message()))
                                        .map(str::to_string)
                                        .unwrap_or_else(|| t.t("gameDetail.upgrades.readFailed")),
                                ));
                            }
                        }
                    }
                }
            });
            move || live.set(false)
        },
    );

    let title = display_title(&game);
    let running = progress.filter(is_running);
    let running = running.as_ref();
    let current = status();
    let busy = current.as_ref().is_some_and(|status| status.busy.is_some()) || running.is_some();

    let run: Rc<dyn Fn(UpgradeAction)> = {
        let game_id = game.id.clone();
        let t = t.clone();
        Rc::new(move |action: UpgradeAction| {
            let game_id = game_id.clone();
            let t = t.clone();
            let mounted = mounted.clone();
            // A copy of the handle: this closure is an `Fn`.
            let mut status = status;
            rt::spawn_detached(async move {
                match api().run_upgrade(&game_id, action).await {
                    Ok(next) => {
                        if mounted.get() {
                            status.set(Some(Shared::new(next)));
                        }
                    }
                    Err(err) => {
                        let text = filled(Some(err.message()))
                            .map(str::to_string)
                            .unwrap_or_else(|| t.t("gameDetail.upgrades.failed"));
                        UI_STORE.toast(&text, Some(ToastKind::Error), None);
                    }
                }
            });
        })
    };

    // Turning an upgrade on: the ban-risk warning first (a risky game), then compression's load-time warning.
    let start = use_callback({
        let t = t.clone();
        let run = run.clone();
        move |action: UpgradeAction| {
            let Some(status) = status.peek().clone() else {
                return;
            };
            let then_compress_warning = {
                let t = t.clone();
                let run = run.clone();
                let title = title.clone();
                move || {
                    if action.kind() != UpgradeActionKind::Compress {
                        run(action);
                        return;
                    }
                    let run = run.clone();
                    confirm(
                        t.t("gameDetail.upgrades.compressConfirm.title"),
                        t.tv(
                            "gameDetail.upgrades.compressConfirm.message",
                            translate_vars! { "title" => &title },
                        ),
                        t.t("gameDetail.upgrades.compressConfirm.confirm"),
                        None,
                        move || run(action),
                    );
                }
            };
            let warning = if ENABLING_ACTIONS.contains(&action.kind()) {
                risk_warning(&t, &status, &title)
            } else {
                None
            };
            if warning.is_none() && action.kind() != UpgradeActionKind::Compress {
                run(action);
                return;
            }
            // A warning comes first: the menu closes so the dialog is on top (the upgrade's progress comes as toasts).
            on_close.call(());
            let Some(warning) = warning else {
                then_compress_warning();
                return;
            };
            confirm(
                t.t("gameDetail.upgrades.risk.title"),
                warning,
                t.t("gameDetail.upgrades.risk.confirm"),
                Some(true),
                then_compress_warning,
            );
        }
    });
    // PORT-NOTE: new. The menu opens on a spinner and its rows come with the status, so the focus the layer took when it
    // opened stayed on the menu itself: no row was marked and the arrows had nothing to start from. The same happened
    // when the focused row was disabled by the upgrade it started. Whenever the rows change and none of them has the
    // focus, the first one that can be used takes it.
    let first_row = layer.focus_first;
    use_effect_with(
        (
            current.clone(),
            running.map(|progress| progress.upgrade),
            layer.layer_id.clone(),
        ),
        move |(status, _, layer_id)| {
            if status.is_none() {
                return no_cleanup();
            }
            let layer_id = layer_id.clone();
            // After this commit's effects: the rows tell the focus engine about themselves in theirs.
            let timer = rt::set_timeout(0, move || {
                if top_layer() == layer_id && !row_has_focus() {
                    first_row.call(());
                }
            });
            cleanup(move || rt::clear_timeout(timer))
        },
    );
    // A row's plain action, for as long as the menu is there.
    let run = use_callback(move |action: UpgradeAction| run(action));

    let body = if let Some(failed) = filled(failed().as_deref()) {
        rsx! { p { class: "playmenu__status playmenu__status--error", "{failed}" } }
    } else {
        match current.as_deref() {
            None => rsx! {
                Spinner {
                    label: t.t("gameDetail.upgrades.checkingGame"),
                    class: "playmenu__status",
                }
            },
            Some(status) => match blocked_only(status, running) {
                Some(blocked) => rsx! { p { class: "playmenu__status", "{blocked}" } },
                None => rows(&t, &game.id, status, running, busy, start, run),
            },
        }
    };

    rsx! {
        Portal {
            div { "data-ref": "{backdrop}", class: "playmenu-backdrop",
                FocusContext { value: MENU_FOCUS_KEY,
                    div {
                        "data-ref": "{layer.node}",
                        class: "playmenu upgrademenu",
                        style: "{style}",
                        role: "menu",
                        aria_label: t.t("gameDetail.upgrades.label"),
                        "data-focus-key": MENU_FOCUS_KEY,
                        {body}
                    }
                }
            }
        }
    }
}

/// The menu's rows for a status (the last branch of `body` in the original).
fn rows(
    t: &T,
    game_id: &str,
    status: &UpgradeStatus,
    running: Option<&UpgradeProgress>,
    busy: bool,
    start: Callback<UpgradeAction>,
    run: Callback<UpgradeAction>,
) -> Element {
    let live = |upgrade: UpgradeId| running_hint(running, upgrade);
    // The hint of the rows waiting for a big game's folder to be read.
    let checking = t.t("gameDetail.upgrades.checkingFiles");
    let UpgradeStatus {
        dlls,
        dlss5,
        shaders,
        optiscaler,
        compress,
        scanning,
        ..
    } = status;
    let scanning = *scanning;
    let nvidia = status
        .gpu
        .as_ref()
        .is_some_and(|gpu| gpu.vendor == GpuInfoVendor::Nvidia);
    let sizes = compress_sizes(t, compress);
    let stoppable = stoppable_upgrade(Some(status), running).is_some();

    let dlls_hint = live(UpgradeId::Dlls).or_else(|| {
        if scanning {
            hint(Some(&checking))
        } else {
            hint(Some(&dll_hint(dlls)))
        }
    });
    let dlss5_unavailable = filled(dlss5.unavailable.as_deref()).is_some();
    let dlss5_hint = live(UpgradeId::Dlss5).or_else(|| {
        let text = dlss5.unavailable.clone().unwrap_or_else(|| {
            if dlss5.app_ready {
                t.t("gameDetail.upgrades.dlss5Opens")
            } else {
                t.t("gameDetail.upgrades.dlss5Downloads")
            }
        });
        hint(Some(&text))
    });
    let shaders_unavailable = filled(shaders.unavailable.as_deref()).is_some();
    let shaders_hint = live(UpgradeId::Shaders).or_else(|| {
        hint(Some(&shader_hint(shaders, |iso| {
            format_date(Some(iso), Some(DateStyle::Short), None)
        })))
    });
    let optiscaler_row = match &optiscaler.installed {
        Some(installed) => rsx! {
            MenuItem {
                focus_key: "{MENU_FOCUS_KEY}:optiscaler",
                icon: rsx! { X {} },
                label: t.t("gameDetail.upgrades.removeOptiScaler"),
                trailing: live(UpgradeId::Optiscaler).or_else(|| hint(Some(&installed.version))),
                disabled: busy,
                on_press: move |_| run.call(UpgradeAction::OptiscalerRemove),
            }
        },
        None => {
            let note = if scanning {
                checking.clone()
            } else if !optiscaler.has_inputs {
                t.t("gameDetail.upgrades.optiScalerNeedsInputs")
            } else if nvidia {
                t.t("gameDetail.upgrades.optiScalerNvidia")
            } else {
                t.t("gameDetail.upgrades.optiScalerOther")
            };
            rsx! {
                MenuItem {
                    focus_key: "{MENU_FOCUS_KEY}:optiscaler",
                    icon: rsx! { Layers {} },
                    label: t.t("gameDetail.upgrades.installOptiScaler"),
                    trailing: live(UpgradeId::Optiscaler).or_else(|| hint(Some(&note))),
                    disabled: busy || scanning || !optiscaler.has_inputs,
                    on_press: move |_| start.call(UpgradeAction::OptiscalerInstall),
                }
            }
        }
    };
    let compress_unavailable = filled(compress.unavailable.as_deref()).is_some();
    let compress_now = move |_: ()| {
        start.call(UpgradeAction::Compress {
            algorithm: CompressAlgorithm::Xpress8k,
        })
    };
    let partial = compress.state == CompressStateState::Partial;
    let compress_rows = if compress.state == CompressStateState::None {
        let note = compress.unavailable.clone().or(sizes);
        rsx! {
            MenuItem {
                focus_key: "{MENU_FOCUS_KEY}:compress",
                icon: rsx! { Archive {} },
                label: t.t("gameDetail.upgrades.compress"),
                trailing: live(UpgradeId::Compress).or_else(|| hint(note.as_deref())),
                disabled: busy || compress_unavailable,
                on_press: compress_now,
            }
        }
    } else {
        rsx! {
            if partial {
                MenuItem {
                    focus_key: "{MENU_FOCUS_KEY}:compress",
                    icon: rsx! { Archive {} },
                    label: t.t("gameDetail.upgrades.compressAgain"),
                    trailing: live(UpgradeId::Compress)
                        .or_else(|| hint(Some(&t.t("gameDetail.upgrades.compressPartial")))),
                    disabled: busy || compress_unavailable,
                    on_press: compress_now,
                }
            }
            MenuItem {
                focus_key: "{MENU_FOCUS_KEY}:uncompress",
                icon: rsx! { Archive {} },
                label: t.t("gameDetail.upgrades.uncompress"),
                trailing: if partial {
                    None
                } else {
                    live(UpgradeId::Compress).or_else(|| hint(sizes.as_deref()))
                },
                disabled: busy,
                on_press: move |_| run.call(UpgradeAction::Uncompress),
            }
        }
    };
    let cancel = {
        let game_id = game_id.to_string();
        move |_: ()| {
            let game_id = game_id.clone();
            rt::spawn_detached(async move {
                if let Err(err) = api().cancel_upgrade(&game_id).await {
                    LOG.warn(format_args!("cancelUpgrade failed: {err}"));
                }
            });
        }
    };

    rsx! {
        // The game was started while an upgrade runs: the reason shows above the rows (disabled), Stop stays.
        if let Some(blocked) = filled(status.blocked.as_deref()) {
            p { class: "playmenu__status", "{blocked}" }
        }
        Menu { aria_label: t.t("gameDetail.upgrades.label"),
            MenuItem {
                focus_key: "{MENU_FOCUS_KEY}:dlls",
                icon: rsx! { FileCog {} },
                label: t.t("gameDetail.upgrades.dlls"),
                trailing: dlls_hint,
                disabled: busy || scanning || !dlls.updatable,
                on_press: move |_| start.call(UpgradeAction::DllsUpdate),
            }
            if dlls.restorable {
                MenuItem {
                    focus_key: "{MENU_FOCUS_KEY}:dlls-restore",
                    icon: rsx! { Undo2 {} },
                    label: t.t("gameDetail.upgrades.restore"),
                    disabled: busy,
                    on_press: move |_| run.call(UpgradeAction::DllsRestore),
                }
            }
            MenuItem {
                focus_key: "{MENU_FOCUS_KEY}:dlss5",
                icon: rsx! { Sparkles {} },
                label: "DLSS 5",
                trailing: dlss5_hint,
                disabled: busy || dlss5_unavailable,
                on_press: move |_| start.call(UpgradeAction::Dlss5Open),
            }
            MenuItem {
                focus_key: "{MENU_FOCUS_KEY}:shaders",
                icon: rsx! { Zap {} },
                label: t.t("gameDetail.upgrades.shaders"),
                trailing: shaders_hint,
                disabled: busy || shaders_unavailable,
                on_press: move |_| start.call(UpgradeAction::ShadersCompile),
            }
            {optiscaler_row}
            {compress_rows}
            if stoppable {
                MenuItem {
                    focus_key: "{MENU_FOCUS_KEY}:cancel",
                    icon: rsx! { X {} },
                    label: t.t("gameDetail.upgrades.stop"),
                    danger: true,
                    on_press: cancel,
                }
            }
            if let Some(gpu) = &status.gpu {
                MenuItem {
                    focus_key: "{MENU_FOCUS_KEY}:gpu",
                    icon: rsx! { Cpu {} },
                    label: gpu.name.clone(),
                    disabled: true,
                    class: "upgrademenu__gpu",
                }
            }
        }
    }
}

/// Menu position: left-aligned with the anchor, bottom edge MENU_GAP_U above it.
fn place(rect: DomRect, window: &WindowInfo) -> String {
    let unit = window.inner_height / 1080.0;
    format!(
        "left: {}px; bottom: {}px;",
        js_round(rect.left),
        js_round(window.inner_height - rect.top + MENU_GAP_U * unit)
    )
}

// PORT-NOTE: UpgradeMenu.tsx has no test file; this checks its pure steps.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sits_above_its_button_aligned_with_its_left_edge() {
        let rect = DomRect {
            left: 300.5,
            top: 900.0,
            ..Default::default()
        };
        let window = WindowInfo {
            inner_width: 1920.0,
            inner_height: 1080.0,
            ..Default::default()
        };
        assert_eq!(place(rect, &window), "left: 301px; bottom: 192px;");
    }
}
