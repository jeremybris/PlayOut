//! "Which program starts <title>?": the port of RecompExeChooser.tsx.

use std::fmt::Display;

use dioxus::prelude::*;
use playout_shared::recomp::{RecompExecutableSource, RecompExecutables};
use playout_shared::translate_vars;

use super::exe_list::ExeRow;
use super::recomp_versions::use_alive;
use super::recomp_view::{exe_choice_badges, exe_choice_list};
use crate::api::client::api;
use crate::components::button::{Button, ButtonVariant};
use crate::components::modal::{Modal, ModalSize};
use crate::i18n::{self, use_t};
use crate::icons::FolderOpen;
use crate::lib::log::{create_log, Log};
use crate::portal::Portal;
use crate::react::*;
use crate::rt;
use crate::state::ui::{ToastKind, UI_STORE};

const LOG: Log = create_log("recomp-exe-chooser");
const KEY: &str = "recompexe";

fn option_key(path: &str) -> String {
    format!("{KEY}:option:{path}")
}

#[derive(Props, Clone, PartialEq)]
pub struct RecompExeChooserProps {
    /// The game's title ("Which program starts <title>?").
    #[props(into)]
    pub title: String,
    /// The recompilation and its programs, as the core's launch returned them ('choose-exe').
    pub executables: RecompExecutables,
    /// The program was chosen (saved as the player's choice): start the game.
    pub on_chosen: EventHandler<()>,
    pub on_close: EventHandler<()>,
}

/// The choice could not be saved: said in a toast.
fn report_failure(what: &str, err: &impl Display) {
    LOG.error(format_args!("{what} failed: {err}"));
    UI_STORE.toast(
        &i18n::tv(
            "recomp.exeChooser.useFailed",
            translate_vars! { "error" => err.to_string() },
        ),
        Some(ToastKind::Error),
        None,
    );
}

/// Asked when UP starts a recompilation whose program is unclear (the core: exe_unclear): the programs that could be
/// the game first (PlayOut's best guess first and focused), the others dimmed below (still pickable), Browse… for one
/// elsewhere and Cancel. A pick is saved (set_recomp_executable) and the game starts; later starts do not ask (the
/// Recompilation page's Program section changes it).
///
/// PORT-NOTE: a chooser closed while its pick is being saved does not start the game any more: `on_chosen` is gone
/// with the component.
#[component]
pub fn RecompExeChooser(props: RecompExeChooserProps) -> Element {
    let RecompExeChooserProps {
        title,
        executables,
        on_chosen,
        on_close,
    } = props;
    let t = use_t();
    let busy = use_signal(|| false);
    let alive = use_alive();
    let latest_chosen = use_latest(on_chosen);
    let choices = exe_choice_list(&executables);
    let best_path = choices.best.as_ref().map(|best| best.path.clone());
    let id = executables.id.clone();

    let choose = use_callback({
        let alive = alive.clone();
        let id = id.clone();
        move |path: String| {
            if *busy.peek() {
                return;
            }
            alive.set(busy, true);
            let (alive, id) = (alive.clone(), id.clone());
            rt::spawn_detached(async move {
                match api().set_recomp_executable(&id, Some(&path)).await {
                    Ok(_) => {
                        if alive.get() {
                            let on_chosen = latest_chosen.cloned();
                            on_chosen.call(());
                        }
                    }
                    Err(err) => {
                        alive.set(busy, false);
                        report_failure("setRecompExecutable", &err);
                    }
                }
            });
        }
    });
    let browse = move |_: ()| {
        if *busy.peek() {
            return;
        }
        alive.set(busy, true);
        let (alive, id) = (alive.clone(), id.clone());
        rt::spawn_detached(async move {
            match api().pick_recomp_executable(&id).await {
                Ok(next) => {
                    alive.set(busy, false);
                    // Cancelled in the file picker: nothing was chosen, the chooser stays.
                    if next.source == RecompExecutableSource::User && alive.get() {
                        let on_chosen = latest_chosen.cloned();
                        on_chosen.call(());
                    }
                }
                Err(err) => {
                    alive.set(busy, false);
                    report_failure("pickRecompExecutable", &err);
                }
            }
        });
    };

    let heading = t.tv(
        "recomp.exeChooser.title",
        translate_vars! { "title" => &title },
    );
    rsx! {
        Portal {
            Modal {
                size: ModalSize::Dialog,
                focus_key: KEY,
                preferred_child_focus_key: match &best_path {
                    Some(path) => option_key(path),
                    None => format!("{KEY}:browse"),
                },
                title: heading.clone(),
                subtitle: t.t("recomp.exeChooser.subtitle"),
                on_close,
                hide_close: true,
                aria_label: heading,
                footer: rsx! {
                    Button {
                        focus_key: "{KEY}:browse",
                        icon: rsx! { FolderOpen {} },
                        on_press: browse,
                        {t.t("recomp.exeChooser.browse")}
                    }
                    Button {
                        focus_key: "{KEY}:cancel",
                        variant: ButtonVariant::Ghost,
                        on_press: on_close,
                        {t.t("recomp.exeChooser.cancel")}
                    }
                },
                div {
                    class: "recomp-exes",
                    role: "listbox",
                    aria_label: t.tv("recomp.exeChooser.listLabel", translate_vars! { "title" => &title }),
                    for exe in choices.list {
                        ExeRow {
                            key: "{exe.path}",
                            focus_key: option_key(&exe.path),
                            badges: exe_choice_badges(&exe, best_path.as_ref() == Some(&exe.path)),
                            on_choose: {
                                let path = exe.path.clone();
                                move |_: ()| choose.call(path.clone())
                            },
                            exe,
                        }
                    }
                }
            }
        }
    }
}
