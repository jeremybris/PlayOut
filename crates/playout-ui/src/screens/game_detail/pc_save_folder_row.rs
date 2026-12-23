//! The Edit sheet's "Save folder" row for a PC game the user added (PC Saves, the core's pc_saves): the folder (or Not
//! set), Choose… / Clear / Copy now, the last copy and any problem, and the two answers when a question is open (keep
//! which saves, or use another PC's copy). Changes apply at once through the API, like the artwork pickers. The port of
//! PcSaveFolderRow.tsx.

use std::cell::Cell;
use std::future::Future;
use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::api::{ApiError, ApiResult, SaveConflictKeep};
use playout_shared::pc_saves::PcSaveView;
use playout_shared::translate_vars;
use playout_shared::types::{Game, PlayOutEvent, PlayOutEventName};

use crate::api::client::api;
use crate::api_ctx;
use crate::components::button::{Button, ButtonVariant};
use crate::components::spinner::{Spinner, SpinnerSize};
use crate::cx;
use crate::i18n::{use_t, T};
use crate::icons::{Copy, FolderOpen, X};
use crate::lib::format::format_bytes;
use crate::lib::ipc_error::ipc_error_message;
use crate::lib::library::display_title;
use crate::lib::log::{create_log, Log};
use crate::lib::pc_saves::{pc_save_conflict_text, pc_save_status, PcSaveTone};
use crate::react::{cleanup, use_effect_with};
use crate::rt;
use crate::state::ui::{Modal, ToastKind, UI_STORE};

use super::game_edit_sheet::use_alive;

const LOG: Log = create_log("pc-saves");

fn error_text(err: &ApiError, fallback: String) -> String {
    let message = ipc_error_message(err);
    let message = message.trim();
    if message.is_empty() {
        fallback
    } else {
        message.to_string()
    }
}

/// What the row's actions work with. A clone is taken into the confirm dialog, which may answer once the sheet is gone:
/// the work still goes through then, and only the row's own state is left alone.
#[derive(Clone)]
struct Row {
    game_id: String,
    t: T,
    alive: Rc<Cell<bool>>,
    view: Signal<Option<PcSaveView>>,
    busy: Signal<bool>,
}

impl Row {
    fn set_view(&self, next: Option<PcSaveView>) {
        let mut view = self.view;
        if self.alive.get() {
            view.set(next);
        }
    }

    fn set_busy(&self, on: bool) {
        let mut busy = self.busy;
        if self.alive.get() {
            busy.set(on);
        }
    }

    /// `useCallback(reload)`.
    fn reload(&self) {
        let row = self.clone();
        rt::spawn_detached(async move {
            match api().get_pc_saves(&row.game_id).await {
                Ok(next) => row.set_view(next),
                Err(err) => {
                    LOG.error(format_args!("getPcSaves failed: {err}"));
                    UI_STORE.toast(
                        &row.t.t("pcSaves.toasts.readFailed"),
                        Some(ToastKind::Error),
                        None,
                    );
                }
            }
        });
    }

    /// Do `work`, show its answer, and tell `done` when nothing is left to answer.
    fn run(
        &self,
        work: impl Future<Output = ApiResult<PcSaveView>> + 'static,
        done: Option<String>,
    ) {
        self.set_busy(true);
        let row = self.clone();
        rt::spawn_detached(async move {
            match work.await {
                Ok(next) => {
                    let settled = next.error.as_deref().unwrap_or_default().is_empty()
                        && next.conflict.is_none()
                        && next.confirm.is_none();
                    row.set_view(Some(next));
                    if let Some(done) = done.filter(|done| settled && !done.is_empty()) {
                        UI_STORE.toast(&done, Some(ToastKind::Success), None);
                    }
                }
                Err(err) => {
                    LOG.error(format_args!("pc saves action failed: {err}"));
                    row.action_failed(&err);
                }
            }
            row.set_busy(false);
        });
    }

    fn action_failed(&self, err: &ApiError) {
        UI_STORE.toast(
            &error_text(err, self.t.t("pcSaves.toasts.failed")),
            Some(ToastKind::Error),
            None,
        );
    }

    fn resolve(&self, keep: SaveConflictKeep) {
        let id = self.game_id.clone();
        self.run(
            async move { api().resolve_pc_save_conflict(&id, keep).await },
            None,
        );
    }

    fn answer_copy(&self, use_it: bool) {
        let id = self.game_id.clone();
        self.run(
            async move { api().answer_pc_save_copy(&id, use_it).await },
            None,
        );
    }

    fn copy_now(&self) {
        let id = self.game_id.clone();
        self.run(
            async move { api().sync_pc_saves(&id).await },
            Some(self.t.t("pcSaves.toasts.copied")),
        );
    }

    fn clear(&self) {
        let id = self.game_id.clone();
        self.run(
            async move { api().set_pc_save_folder(&id, None).await },
            Some(self.t.t("pcSaves.toasts.cleared")),
        );
    }

    /// Pick a folder; main checks it first, and a large one is asked about.
    fn choose(&self, title: &str) {
        self.set_busy(true);
        let row = self.clone();
        let picker_title = self.t.tv(
            "pcSaves.row.chooseTitle",
            translate_vars! { "title" => title },
        );
        rt::spawn_detached(async move {
            if let Err(err) = row.pick_folder(&picker_title).await {
                LOG.error(format_args!("choosing the save folder failed: {err}"));
                row.action_failed(&err);
            }
            row.set_busy(false);
        });
    }

    async fn pick_folder(&self, picker_title: &str) -> ApiResult<()> {
        let Some(path) = api()
            .choose_folder(Some(picker_title))
            .await?
            .filter(|path| !path.is_empty())
        else {
            return Ok(());
        };
        let check = api().inspect_pc_save_folder(&self.game_id, &path).await?;
        let size = format_bytes(check.bytes);
        let apply = {
            let row = self.clone();
            let path = check.path.clone();
            let done = self.t.tv(
                "pcSaves.toasts.chosen",
                translate_vars! { "size" => &size, "files" => check.files },
            );
            move || {
                let id = row.game_id.clone();
                let path = path.clone();
                row.run(
                    async move { api().set_pc_save_folder(&id, Some(&path)).await },
                    Some(done.clone()),
                );
            }
        };
        if !check.large {
            apply();
            return Ok(());
        }
        UI_STORE.open_modal(Modal::Confirm {
            title: self
                .t
                .tv("pcSaves.large.title", translate_vars! { "size" => &size }),
            message: self.t.tv(
                "pcSaves.large.message",
                translate_vars! { "path" => &check.path, "files" => check.files, "size" => &size },
            ),
            confirm_label: Some(self.t.t("pcSaves.large.confirm")),
            cancel_label: None,
            danger: None,
            option: None,
            on_confirm: Rc::new(move |_checked| apply()),
        });
        Ok(())
    }
}

#[component]
pub fn PcSaveFolderRow(game: Game, focus_key: Callback<String, String>) -> Element {
    let t = use_t();
    let view = use_signal(|| None::<PcSaveView>);
    let busy = use_signal(|| false);
    let alive = use_alive();
    let title = display_title(&game);
    let row = Row {
        game_id: game.id.clone(),
        t: t.clone(),
        alive,
        view,
        busy,
    };

    use_effect_with((game.id.clone(), t.clone()), {
        let row = row.clone();
        move |(id, _)| {
            row.reload();
            let id = id.clone();
            let off = api_ctx::on(PlayOutEventName::PcSavesChanged, move |event| {
                if let PlayOutEvent::PcSavesChanged(payload) = event {
                    if payload.game_id == id {
                        row.reload();
                    }
                }
            });
            cleanup(move || off())
        }
    });

    let Some(view) = view() else {
        return rsx! {};
    };
    let busy = busy();
    let key = |name: &str| focus_key.call(name.to_string());

    // One of the buttons that answer an open question.
    let answer =
        |name: &str, label: &str, variant: ButtonVariant, disabled: bool, act: fn(&Row)| {
            let row = row.clone();
            let label = t.t(label);
            rsx! {
                Button {
                    focus_key: key(name),
                    variant,
                    disabled,
                    on_press: move |_| act(&row),
                    "{label}"
                }
            }
        };
    let secondary = ButtonVariant::default();
    let locked = busy || view.running;

    let status = pc_save_status(&view, &t, &title).map(|status| {
        let conflict = view
            .conflict
            .as_ref()
            .map(|conflict| format!(" {}", pc_save_conflict_text(conflict, &t)))
            .unwrap_or_default();
        let class = cx!(
            "gsheet__media-desc",
            (status.tone == Some(PcSaveTone::Warn)).then_some("gsheet__media-desc--warn")
        );
        let text = status.text;
        rsx! {
            span { class: "{class}", "{text}{conflict}" }
        }
    });
    let conflict = view.conflict.as_ref().map(|conflict| {
        let (first, second) = if conflict.gone == Some(true) {
            (
                answer(
                    "saves:restore",
                    "pcSaves.conflict.restore",
                    secondary,
                    locked,
                    |row| row.resolve(SaveConflictKeep::Cloud),
                ),
                answer(
                    "saves:startFresh",
                    "pcSaves.conflict.startFresh",
                    secondary,
                    locked,
                    |row| row.resolve(SaveConflictKeep::Fresh),
                ),
            )
        } else {
            (
                answer(
                    "saves:keepLocal",
                    "pcSaves.conflict.keepLocal",
                    secondary,
                    locked,
                    |row| row.resolve(SaveConflictKeep::Local),
                ),
                answer(
                    "saves:keepCloud",
                    "pcSaves.conflict.keepCloud",
                    secondary,
                    locked,
                    |row| row.resolve(SaveConflictKeep::Cloud),
                ),
            )
        };
        rsx! {
            div { class: "gsheet__media-actions", {first} {second} }
        }
    });
    let confirm = view.confirm.is_some().then(|| {
        let use_copy = answer(
            "saves:useCopy",
            "pcSaves.confirm.use",
            secondary,
            busy,
            |row| row.answer_copy(true),
        );
        let ignore = answer(
            "saves:ignoreCopy",
            "pcSaves.confirm.ignore",
            ButtonVariant::Ghost,
            busy,
            |row| row.answer_copy(false),
        );
        rsx! {
            div { class: "gsheet__media-actions", {use_copy} {ignore} }
        }
    });

    let set = view
        .folder
        .as_deref()
        .is_some_and(|folder| !folder.is_empty());
    let folder = view
        .folder
        .clone()
        .unwrap_or_else(|| t.t("pcSaves.row.notSet"));
    let choose = {
        let row = row.clone();
        move |_: ()| row.choose(&title)
    };
    let copy_now = {
        let row = row.clone();
        move |_: ()| row.copy_now()
    };
    let clear = move |_: ()| row.clear();
    let choose_icon = if busy {
        rsx! { Spinner { size: SpinnerSize::Sm } }
    } else {
        rsx! { FolderOpen {} }
    };
    rsx! {
        div { class: "gsheet__media gsheet__media--saves",
            span { class: "gsheet__media-thumb", aria_hidden: "true", FolderOpen {} }
            div { class: "gsheet__media-text",
                span { class: "gsheet__media-label", {t.t("pcSaves.row.label")} }
                span { class: "gsheet__media-desc gsheet__media-desc--path", "{folder}" }
                span { class: "gsheet__media-desc", {t.t("pcSaves.row.description")} }
                {status}
                {conflict}
                {confirm}
            }
            div { class: "gsheet__media-actions",
                Button {
                    focus_key: key("saves:choose"),
                    icon: choose_icon,
                    disabled: busy,
                    on_press: choose,
                    aria_label: t.t("pcSaves.row.chooseAria"),
                    {t.t("pcSaves.row.choose")}
                }
                Button {
                    focus_key: key("saves:copy"),
                    variant: ButtonVariant::Ghost,
                    icon: rsx! { Copy {} },
                    disabled: !set || locked || !view.feature_on,
                    on_press: copy_now,
                    aria_label: t.t("pcSaves.row.copyNowAria"),
                    {t.t("pcSaves.row.copyNow")}
                }
                Button {
                    focus_key: key("saves:clear"),
                    variant: ButtonVariant::Ghost,
                    icon: rsx! { X {} },
                    disabled: !set || busy,
                    on_press: clear,
                    aria_label: t.t("pcSaves.row.clearAria"),
                    {t.t("pcSaves.row.clear")}
                }
            }
        }
    }
}
