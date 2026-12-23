//! The Recompilations browser's Add dialog: the port of RecompAddDialog.tsx.

use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::recomp::{RecompAddInput, RecompRepoCheck};
use playout_shared::translate_vars;

use super::browse_view::{can_add_checked, create_check_gate, to_locale_string};
use super::recomp_versions::use_alive;
use crate::api::client::api;
use crate::components::button::{Button, ButtonVariant};
use crate::components::chip::Chip;
use crate::components::modal::{Modal, ModalSize};
use crate::components::select_field::{SelectField, SelectOption};
use crate::components::spinner::{Spinner, SpinnerSize};
use crate::components::text_field::{TextField, TextFieldType};
use crate::i18n::{self, use_t};
use crate::icons::{AlertTriangle, ClipboardPaste, Plus, Search, Star};
use crate::lib::format::format_bytes;
use crate::lib::format::intl::js_trim;
use crate::lib::ipc_error::ipc_error_message;
use crate::lib::log::{create_log, Log};
use crate::portal::Portal;
use crate::react::*;
use crate::rt;
use crate::state::ui::{ToastKind, UI_STORE};

const LOG: Log = create_log("recomp-add");
const KEY: &str = "recompadd";

fn key(part: &str) -> String {
    format!("{KEY}:{part}")
}

/// `onAdded`: the browser reads its list again and shows this recompilation.
///
/// PORT-NOTE: an `Rc` rather than a Dioxus `Callback`: an add goes on when the dialog is closed meanwhile, and the
/// browser still shows what it added, but a handler prop is gone with the dialog. It may be called when the browser is
/// gone too, so it checks that itself. Compared by identity: make it once, with `use_hook`.
#[derive(Clone)]
pub struct AddedHandler(Rc<dyn Fn(String)>);

impl AddedHandler {
    pub fn new(added: impl Fn(String) + 'static) -> Self {
        Self(Rc::new(added))
    }

    pub fn call(&self, id: String) {
        (self.0)(id);
    }
}

impl PartialEq for AddedHandler {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Props, Clone, PartialEq)]
pub struct RecompAddDialogProps {
    pub on_close: EventHandler<()>,
    /// Added: the browser reads its list again and shows this recompilation.
    pub on_added: AddedHandler,
    /// The repository is in the browser already: show that recompilation.
    pub on_show: EventHandler<String>,
}

/// An error toast whose text ends in why (`{error}`).
fn toast_failure(text_key: &str, err: &playout_shared::api::ApiError) {
    let message = ipc_error_message(err);
    let error = if message.is_empty() {
        i18n::t("recomp.browser.unknownError")
    } else {
        message
    };
    UI_STORE.toast(
        &i18n::tv(text_key, translate_vars! { "error" => error }),
        Some(ToastKind::Error),
        None,
    );
}

/// The Recompilations browser's Add: a GitHub repository (pasted, typed with the on-screen keyboard, or from the
/// clipboard with Paste) is checked once per press of Check (the core's check_recomp_repo: public, not listed yet, a
/// release with a Windows download; nothing is downloaded), then the user names its game and console and presses Add.
/// It shows at once as "Added by you"; the core sends it for approval (or publishes it, for the owner).
#[component]
pub fn RecompAddDialog(props: RecompAddDialogProps) -> Element {
    let RecompAddDialogProps {
        on_close,
        on_added,
        on_show,
    } = props;
    let t = use_t();
    let mut url = use_signal(String::new);
    let mut checking = use_signal(|| false);
    let mut check = use_signal(|| None::<RecompRepoCheck>);
    let mut game = use_signal(String::new);
    let mut system_id = use_signal(|| "other".to_string());
    let mut adding = use_signal(|| false);
    let alive = use_alive();
    let latest_close = use_latest(on_close);

    // The answer of a Check is shown only while the link is the one it checked (create_check_gate).
    let gate = use_hook(create_check_gate);

    let change_url = use_callback({
        let gate = gate.clone();
        move |next: String| {
            url.set(next);
            // Another repository: it is checked again before it can be added, and a Check still running is dropped.
            gate.cancel();
            checking.set(false);
            check.set(None);
        }
    });
    let run_check = use_callback({
        let alive = alive.clone();
        move |value: String| {
            let value = js_trim(&value).to_string();
            if gate.pending() || value.is_empty() {
                return;
            }
            let n = gate.begin();
            checking.set(true);
            check.set(None);
            let (alive, gate) = (alive.clone(), gate.clone());
            rt::spawn_detached(async move {
                match api().check_recomp_repo(&value).await {
                    Ok(result) => {
                        if gate.is_current(n) && alive.get() {
                            if let RecompRepoCheck::Ok(ok) = &result {
                                game.set(ok.game.clone());
                                system_id.set("other".to_string());
                            }
                            check.set(Some(result));
                        }
                    }
                    Err(err) => {
                        LOG.error(format_args!("checkRecompRepo failed: {err}"));
                        if gate.is_current(n) {
                            toast_failure("recomp.addDialog.checkFailed", &err);
                        }
                    }
                }
                if gate.finish(n) {
                    alive.set(checking, false);
                }
            });
        }
    });
    let paste = {
        let alive = alive.clone();
        move |_: ()| {
            let alive = alive.clone();
            rt::spawn_detached(async move {
                match api().read_recomp_clipboard().await {
                    Ok(text) => {
                        if !text.is_empty() && alive.get() {
                            change_url.call(text.clone());
                            run_check.call(text);
                        }
                    }
                    Err(err) => {
                        LOG.error(format_args!("readRecompClipboard failed: {err}"));
                        UI_STORE.toast(
                            &i18n::t("recomp.addDialog.pasteFailed"),
                            Some(ToastKind::Error),
                            None,
                        );
                    }
                }
            });
        }
    };
    let add = move |_: ()| {
        let Some(RecompRepoCheck::Ok(ok)) = check.peek().clone() else {
            return;
        };
        let name = game.peek().clone();
        if *adding.peek() || !can_add_checked(&ok, &name) {
            return;
        }
        adding.set(true);
        let input = RecompAddInput {
            id: ok.id.clone(),
            game: js_trim(&name).to_string(),
            system_id: system_id.peek().clone(),
        };
        let (alive, on_added) = (alive.clone(), on_added.clone());
        rt::spawn_detached(async move {
            match api().add_recomp(input).await {
                Ok(result) => {
                    UI_STORE.toast(
                        &i18n::tv(
                            "recomp.addDialog.added",
                            translate_vars! { "name" => &ok.repo },
                        ),
                        Some(ToastKind::Success),
                        None,
                    );
                    on_added.call(result.id);
                    if alive.get() {
                        let on_close = latest_close.cloned();
                        on_close.call(());
                    }
                }
                Err(err) => {
                    LOG.error(format_args!("addRecomp failed: {err}"));
                    alive.set(adding, false);
                    toast_failure("recomp.addDialog.addFailed", &err);
                }
            }
        });
    };

    let (ok, refused) = match check() {
        Some(RecompRepoCheck::Ok(ok)) => (Some(ok), None),
        Some(RecompRepoCheck::Refused(refused)) => (None, Some(refused)),
        None => (None, None),
    };
    let can_add = ok
        .as_ref()
        .is_some_and(|ok| !adding() && can_add_checked(ok, &game.read()));

    let check_icon = if checking() {
        rsx! { Spinner { size: SpinnerSize::Sm } }
    } else {
        rsx! { Search {} }
    };
    let add_icon = if adding() {
        rsx! { Spinner { size: SpinnerSize::Sm } }
    } else {
        rsx! { Plus {} }
    };

    rsx! {
        Portal {
            Modal {
                size: ModalSize::Dialog,
                focus_key: KEY,
                preferred_child_focus_key: key("url"),
                title: t.t("recomp.addDialog.title"),
                subtitle: t.t("recomp.addDialog.subtitle"),
                on_close,
                aria_label: t.t("recomp.addDialog.title"),
                footer: rsx! {
                    Button { focus_key: key("cancel"), variant: ButtonVariant::Ghost, on_press: on_close,
                        {t.t("recomp.addDialog.cancel")}
                    }
                    Button {
                        focus_key: key("add"),
                        variant: ButtonVariant::Primary,
                        icon: add_icon,
                        disabled: !can_add,
                        on_press: add,
                        {t.t(if adding() { "recomp.addDialog.adding" } else { "recomp.addDialog.add" })}
                    }
                },
                div { class: "recomp-add",
                    div { class: "recomp-add__row",
                        TextField {
                            focus_key: key("url"),
                            class: "recomp-add__url",
                            label: t.t("recomp.addDialog.repo"),
                            r#type: TextFieldType::Url,
                            placeholder: t.t("recomp.addDialog.repoPlaceholder"),
                            osk_title: t.t("recomp.addDialog.repoOsk"),
                            value: url(),
                            on_change: move |next: String| change_url.call(next),
                            on_submit: move |value: String| run_check.call(value),
                        }
                        Button {
                            focus_key: key("paste"),
                            icon: rsx! { ClipboardPaste {} },
                            on_press: paste,
                            {t.t("recomp.addDialog.paste")}
                        }
                        Button {
                            focus_key: key("check"),
                            icon: check_icon,
                            disabled: checking() || js_trim(&url.read()).is_empty(),
                            on_press: move |_: ()| {
                                let value = url.peek().clone();
                                run_check.call(value);
                            },
                            {t.t(if checking() { "recomp.addDialog.checking" } else { "recomp.addDialog.check" })}
                        }
                    }
                    p { class: "recomp-add__note", {t.t("recomp.addDialog.safety")} }
                    if let Some(refused) = refused {
                        div { class: "recomp-add__problem", role: "alert",
                            AlertTriangle { aria_hidden: "true" }
                            span { class: "u-grow", "{refused.message}" }
                            if let Some(existing_id) = refused.existing_id.filter(|id| !id.is_empty()) {
                                Button {
                                    focus_key: key("show"),
                                    on_press: move |_: ()| {
                                        on_show.call(existing_id.clone());
                                        on_close.call(());
                                    },
                                    {t.t("recomp.addDialog.showIt")}
                                }
                            }
                        }
                    }
                    if let Some(ok) = ok {
                        section { class: "recomp-add__repo", aria_label: "{ok.repo}",
                            div { class: "recomp-add__repo-head",
                                span { class: "recomp-add__repo-name u-grow", "{ok.repo}" }
                                span { class: "recomp-add__stars",
                                    Star { aria_hidden: "true" }
                                    {
                                        match ok.stars {
                                            Some(stars) => t.tv(
                                                "recomp.addDialog.stars",
                                                translate_vars! { "stars" => to_locale_string(stars) },
                                            ),
                                            None => "—".to_string(),
                                        }
                                    }
                                }
                            }
                            if !ok.description.is_empty() {
                                p { class: "recomp-add__desc", "{ok.description}" }
                            }
                            p { class: "recomp-add__release",
                                {
                                    t.tv(
                                        "recomp.addDialog.release",
                                        translate_vars! {
                                            "tag" => &ok.tag,
                                            "asset" => &ok.asset.name,
                                            "size" => format_bytes(ok.asset.size as i64),
                                        },
                                    )
                                }
                            }
                            if ok.archived || ok.fork {
                                div { class: "recomp-add__warnings",
                                    if ok.archived {
                                        Chip { class: "recomp-browser-entry__warn", icon: rsx! { AlertTriangle {} },
                                            {t.t("recomp.addDialog.archived")}
                                        }
                                    }
                                    if ok.fork {
                                        Chip { class: "recomp-browser-entry__warn", icon: rsx! { AlertTriangle {} },
                                            {t.t("recomp.addDialog.fork")}
                                        }
                                    }
                                }
                            }
                        }
                        TextField {
                            focus_key: key("game"),
                            label: t.t("recomp.addDialog.game"),
                            osk_title: t.t("recomp.addDialog.gameOsk"),
                            value: game(),
                            on_change: move |next: String| game.set(next),
                        }
                        SelectField {
                            focus_key: key("console"),
                            label: t.t("recomp.addDialog.console"),
                            description: t.t("recomp.addDialog.consoleHint"),
                            value: system_id(),
                            options: ok
                                .consoles
                                .into_iter()
                                .map(|console| SelectOption::new(console.id, console.name))
                                .collect::<Vec<_>>(),
                            on_change: move |next: String| system_id.set(next),
                        }
                    }
                }
            }
        }
    }
}
