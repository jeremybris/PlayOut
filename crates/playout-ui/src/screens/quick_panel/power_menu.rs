//! The power menu of the quick panel and the overlay: the port of screens/QuickPanel/PowerMenu.tsx.

use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::types::PowerAction;

use crate::api::client::api;
use crate::components::menu_item::{Menu, MenuItem};
use crate::i18n::{use_t, T};
use crate::icons::{LogOut, Minimize2, Moon, Power, RotateCcw};
use crate::lib::host::host;
use crate::lib::log::{create_log, Log};
use crate::rt;
use crate::state::library_tabs::flush_library_tabs;
use crate::state::ui::{Modal, ToastKind, UI_STORE};

const LOG: Log = create_log("powermenu");

#[derive(Clone, PartialEq)]
struct PowerEntry {
    action: PowerAction,
    label: String,
    icon: Element,
    /// Confirmation copy: only the PC-wide actions (Sleep, Restart, Shut down) ask first.
    message: Option<String>,
    /// The toast when the core could not do it (a whole sentence per action: word order differs between languages).
    failed: String,
    /// Always confirmed: the action affects the whole PC.
    critical: bool,
    danger: bool,
}

/// The menu's entries in the language shown (built per language, never kept in a module constant).
fn power_entries(t: &T) -> Vec<PowerEntry> {
    vec![
        PowerEntry {
            action: PowerAction::Exit,
            label: t.t("quickPanel.powerMenu.exit.label"),
            icon: rsx! { LogOut {} },
            message: None,
            failed: t.t("quickPanel.powerMenu.exit.failed"),
            critical: false,
            danger: false,
        },
        PowerEntry {
            action: PowerAction::Minimize,
            label: t.t("quickPanel.powerMenu.minimize.label"),
            icon: rsx! { Minimize2 {} },
            message: None,
            failed: t.t("quickPanel.powerMenu.minimize.failed"),
            critical: false,
            danger: false,
        },
        PowerEntry {
            action: PowerAction::Sleep,
            label: t.t("quickPanel.powerMenu.sleep.label"),
            icon: rsx! { Moon {} },
            message: Some(t.t("quickPanel.powerMenu.sleep.message")),
            failed: t.t("quickPanel.powerMenu.sleep.failed"),
            critical: true,
            danger: false,
        },
        PowerEntry {
            action: PowerAction::Restart,
            label: t.t("quickPanel.powerMenu.restart.label"),
            icon: rsx! { RotateCcw {} },
            message: Some(t.t("quickPanel.powerMenu.restart.message")),
            failed: t.t("quickPanel.powerMenu.restart.failed"),
            critical: true,
            danger: true,
        },
        PowerEntry {
            action: PowerAction::Shutdown,
            label: t.t("quickPanel.powerMenu.shutdown.label"),
            icon: rsx! { Power {} },
            message: Some(t.t("quickPanel.powerMenu.shutdown.message")),
            failed: t.t("quickPanel.powerMenu.shutdown.failed"),
            critical: true,
            danger: true,
        },
    ]
}

#[derive(Props, Clone, PartialEq)]
pub struct PowerMenuProps {
    /// Prefix for the entries' focus keys: '<focus_key>:<action>'.
    #[props(into)]
    pub focus_key: String,
    /// Called after an action was sent (the quick panel closes itself for Minimize).
    #[props(default)]
    pub on_action: Option<EventHandler<PowerAction>>,
}

fn run(entry: &PowerEntry, on_action: Option<EventHandler<PowerAction>>) {
    let action = entry.action;
    let failed = entry.failed.clone();
    // The last filter pick or card of the Library is written before PlayOut exits or the PC sleeps.
    flush_library_tabs();
    rt::spawn_detached(async move {
        if let Err(err) = api().power_action(action).await {
            LOG.error(format_args!("powerAction({action}) failed: {err}"));
            UI_STORE.toast(&failed, Some(ToastKind::Error), None);
        }
    });
    if let Some(on_action) = on_action {
        on_action.call(action);
    }
}

fn press(entry: &PowerEntry, on_action: Option<EventHandler<PowerAction>>) {
    if let Some(message) = entry.message.clone().filter(|_| entry.critical) {
        let confirmed = entry.clone();
        UI_STORE.open_modal(Modal::Confirm {
            title: entry.label.clone(),
            message,
            confirm_label: Some(entry.label.clone()),
            cancel_label: None,
            danger: Some(entry.danger),
            option: None,
            on_confirm: Rc::new(move |_checked| run(&confirmed, on_action)),
        });
        return;
    }
    run(entry, on_action);
}

/// Exit / Minimize / Sleep / Restart / Shut down. Sleep, Restart and Shut down ask first; Exit and Minimize act at once.
#[component]
pub fn PowerMenu(props: PowerMenuProps) -> Element {
    let PowerMenuProps {
        focus_key,
        on_action,
    } = props;
    let t = use_t();
    // Exit and Minimize belong to a desktop window; sleep, restart and shut down to a PC PlayOut may turn off.
    let entries = power_entries(&t).into_iter().filter(|e| match e.action {
        PowerAction::Exit | PowerAction::Minimize => host().exit,
        _ => host().power_actions,
    });
    rsx! {
        Menu { aria_label: t.t("quickPanel.powerMenu.label"),
            for entry in entries {
                MenuItem {
                    key: "{entry.action.as_str()}",
                    focus_key: "{focus_key}:{entry.action.as_str()}",
                    icon: entry.icon.clone(),
                    label: entry.label.clone(),
                    danger: entry.danger,
                    on_press: move |_: ()| press(&entry, on_action),
                }
            }
        }
    }
}
