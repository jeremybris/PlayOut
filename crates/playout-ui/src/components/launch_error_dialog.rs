use dioxus::prelude::*;
use playout_shared::translate_vars;
use playout_shared::types::{EmulatorStatus, LaunchError, LaunchErrorKind};

use crate::api::client::api;
use crate::i18n::{use_t, T};
use crate::icons::{Download, RefreshCw, Settings as SettingsIcon};
use crate::lib::library::display_title;
use crate::react::{cleanup, no_cleanup, use_effect_with};
use crate::rt;
use crate::state::library::use_game;
use crate::state::ui::{Modal as UiModal, ToastKind, UI_STORE};

use super::button::{Button, ButtonVariant};
use super::modal::{Modal, ModalSize};

#[derive(Props, Clone, PartialEq)]
pub struct LaunchErrorDialogProps {
    pub game_id: String,
    pub error: LaunchError,
    pub on_close: EventHandler<()>,
}

/// The dialog's title for each kind of launch error (a function of t, so it follows the language).
fn kind_title(kind: LaunchErrorKind, t: &T) -> String {
    match kind {
        LaunchErrorKind::EmulatorMissing => t.t("components.launchError.title.emulatorMissing"),
        LaunchErrorKind::CoreMissing => t.t("components.launchError.title.coreMissing"),
        LaunchErrorKind::ClientMissing => t.t("components.launchError.title.clientMissing"),
        LaunchErrorKind::FileMissing => t.t("components.launchError.title.fileMissing"),
        LaunchErrorKind::Failed => t.t("components.launchError.title.failed"),
        LaunchErrorKind::SaveConflict => t.t("components.launchError.title.saveConflict"),
    }
}

/// Shown on 'launch:error'. Besides Close it offers the fix that matches the error: Settings → Emulators
/// (plus the emulator's download link when the main process knows one), Settings → Library for a missing
/// store client, or a rescan of the game's source for missing files.
#[component]
pub fn LaunchErrorDialog(props: LaunchErrorDialogProps) -> Element {
    let LaunchErrorDialogProps {
        game_id,
        error,
        on_close,
    } = props;
    let t = use_t();
    let game = use_game(Some(&game_id));
    let mut emulator = use_signal(|| None::<EmulatorStatus>);

    let wants_emulator = matches!(
        error.kind,
        LaunchErrorKind::EmulatorMissing | LaunchErrorKind::CoreMissing
    );
    // An empty id or file name counted as none.
    let emulator_id = error.emulator_id.clone().filter(|id| !id.is_empty());
    let core_file = error.core_file.clone().filter(|file| !file.is_empty());
    use_effect_with(
        (wants_emulator, emulator_id.clone()),
        move |(wants_emulator, emulator_id)| {
            let Some(emulator_id) = emulator_id.clone().filter(|_| *wants_emulator) else {
                return no_cleanup();
            };
            // PORT-NOTE: a queued effect runs outside any scope, where Dioxus' `spawn` panics: a detached task,
            // cancelled by the cleanup (the `cancelled` flag of the original), so it never outlives the component.
            let task = rt::spawn_detached(async move {
                match api().get_emulators().await {
                    Ok(list) => emulator.set(
                        list.into_iter()
                            .find(|e| e.id.to_lowercase() == emulator_id.to_lowercase()),
                    ),
                    Err(err) => tracing::warn!("[playout:launch-error] getEmulators failed: {err}"),
                }
            });
            cleanup(move || task.cancel())
        },
    );

    let open_settings = move |section: &str| {
        on_close.call(());
        UI_STORE.open_modal(UiModal::Settings {
            section: Some(section.to_string()),
        });
    };
    let download = {
        let t = t.clone();
        move || {
            let url = emulator
                .peek()
                .as_ref()
                .and_then(|e| e.download_url.clone())
                .filter(|url| !url.is_empty());
            let Some(url) = url else { return };
            let t = t.clone();
            rt::spawn_detached(async move {
                if let Err(err) = api().open_external(&url).await {
                    tracing::error!("[playout:launch-error] openExternal failed: {err}");
                    UI_STORE.toast(
                        &t.t("components.launchError.downloadPageFailed"),
                        Some(ToastKind::Error),
                        None,
                    );
                }
            });
        }
    };
    let rescan = {
        let t = t.clone();
        let source = game.as_ref().map(|game| game.source);
        move || {
            let Some(source) = source else { return };
            on_close.call(());
            UI_STORE.toast(
                &t.tv(
                    "components.launchError.rescanning",
                    translate_vars! { "source" => source.as_str() },
                ),
                None,
                None,
            );
            let t = t.clone();
            rt::spawn_detached(async move {
                if let Err(err) = api().scan_sources(Some(&[source])).await {
                    tracing::error!("[playout:launch-error] scanSources failed: {err}");
                    UI_STORE.toast(
                        &t.t("components.launchError.rescanFailed"),
                        Some(ToastKind::Error),
                        None,
                    );
                }
            });
        }
    };

    let emulator = emulator();
    let mut details: Vec<String> = Vec::new();
    if let Some(emulator_id) = &emulator_id {
        let name = emulator.as_ref().map_or(emulator_id, |e| &e.name);
        details.push(t.tv(
            "components.launchError.emulator",
            translate_vars! { "name" => name },
        ));
    }
    if let Some(file) = &core_file {
        details.push(t.tv(
            "components.launchError.core",
            translate_vars! { "file" => file },
        ));
    }
    if let Some(emulator) = emulator.as_ref().filter(|e| !e.searched_paths.is_empty()) {
        details.push(t.tv(
            "components.launchError.searched",
            translate_vars! { "paths" => emulator.searched_paths.join(", ") },
        ));
    }
    let details = details.join("\n");

    let subtitle = match &game {
        Some(game) => t.tv(
            "components.launchError.subtitle",
            translate_vars! { "title" => display_title(game) },
        ),
        None => t.t("components.launchError.subtitleUnknown"),
    };
    // The name of an emulator whose download page is known.
    let downloadable = emulator
        .filter(|e| wants_emulator && e.download_url.as_deref().is_some_and(|url| !url.is_empty()))
        .map(|e| e.name);
    let client_missing = error.kind == LaunchErrorKind::ClientMissing;
    let can_rescan = error.kind == LaunchErrorKind::FileMissing && game.is_some();

    rsx! {
        Modal {
            size: ModalSize::Dialog,
            narrow: true,
            hide_close: true,
            focus_key: "launch-error",
            preferred_child_focus_key: "launch-error:close",
            title: kind_title(error.kind, &t),
            subtitle,
            on_close,
            footer: rsx! {
                Button { focus_key: "launch-error:close", on_press: on_close,
                    {t.t("components.launchError.close")}
                }
                if let Some(name) = downloadable {
                    Button {
                        focus_key: "launch-error:download",
                        icon: rsx! { Download {} },
                        on_press: move |_: ()| download(),
                        {t.tv("components.launchError.download", translate_vars! { "name" => name })}
                    }
                }
                if wants_emulator {
                    Button {
                        focus_key: "launch-error:settings",
                        variant: ButtonVariant::Primary,
                        icon: rsx! { SettingsIcon {} },
                        on_press: move |_: ()| open_settings("emulators"),
                        {t.t("components.launchError.emulatorSettings")}
                    }
                }
                if client_missing {
                    Button {
                        focus_key: "launch-error:settings",
                        variant: ButtonVariant::Primary,
                        icon: rsx! { SettingsIcon {} },
                        on_press: move |_: ()| open_settings("library"),
                        {t.t("components.launchError.librarySettings")}
                    }
                }
                if can_rescan {
                    Button {
                        focus_key: "launch-error:rescan",
                        variant: ButtonVariant::Primary,
                        icon: rsx! { RefreshCw {} },
                        on_press: move |_: ()| rescan(),
                        {t.t("components.launchError.rescan")}
                    }
                }
            },
            p { class: "dialog__message", "{error.message}" }
            if !details.is_empty() {
                div { class: "dialog__detail", "{details}" }
            }
        }
    }
}
