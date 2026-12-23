//! Moving the Emulation folder: the port of EmulationMoveDialog.tsx.

use std::cell::Cell;
use std::rc::Rc;

use dioxus::prelude::*;
use futures::channel::oneshot;
use playout_shared::emulation_move::{
    EmulationMoveMode, EmulationMovePlan, EmulationMoveProgress, EmulationMoveProgressPhase,
    EmulationMoveRequest, EmulationMoveResult,
};
use playout_shared::translate_vars;
use playout_shared::types::{PlayOutEvent, PlayOutEventName};

use crate::api::client::api;
use crate::api_ctx::use_api_event;
use crate::components::button::{Button, ButtonVariant};
use crate::components::modal::{Modal, ModalSize};
use crate::components::spinner::{Spinner, SpinnerSize};
use crate::hooks::use_park_hold::use_park_hold;
use crate::i18n::{use_t, T};
use crate::lib::format::format_bytes;
use crate::lib::ipc_error::ipc_error_message;
use crate::lib::log::{create_log, Log};
use crate::react::*;
use crate::rt;
use crate::rt::spawn;
use crate::state::ui::{ToastKind, UI_STORE};

const LOG: Log = create_log("emulation-move");
const KEY: &str = "emumove";

#[derive(Props, Clone, PartialEq)]
pub struct EmulationMoveDialogProps {
    pub request: EmulationMoveRequest,
    /// Opened at startup because the Emulation folder is inside PlayOut's install folder: the question is worded for
    /// it, and any answer is remembered (not asked again).
    #[props(default)]
    pub offer: bool,
    /// After the Emulation folder changed (moved or switched): its new path.
    #[props(default)]
    pub on_done: Option<EventHandler<String>>,
    pub on_close: EventHandler<()>,
}

#[derive(Clone, PartialEq)]
enum Step {
    Planning,
    Plan {
        plan: EmulationMovePlan,
    },
    Moving {
        plan: EmulationMovePlan,
    },
    Done {
        plan: EmulationMovePlan,
        result: EmulationMoveResult,
    },
    Error {
        message: String,
        plan: Option<EmulationMovePlan>,
    },
}

/// Why the plan cannot go ahead for now, when there is a reason.
fn blocked(plan: &EmulationMovePlan) -> Option<&str> {
    plan.blocked.as_deref().filter(|why| !why.is_empty())
}

/// The plan's lines: from, to, what moves and how.
fn plan_lines(t: &T, plan: &EmulationMovePlan) -> Vec<String> {
    let mut lines = vec![
        t.tv(
            "emulationMove.from",
            translate_vars! { "path" => &plan.from },
        ),
        t.tv("emulationMove.to", translate_vars! { "path" => &plan.to }),
    ];
    if !plan.has_content {
        lines.push(t.t("emulationMove.nothingToMove"));
        return lines;
    }
    lines.push(t.tv(
        "emulationMove.size",
        translate_vars! { "size" => format_bytes(plan.bytes), "count" => plan.files },
    ));
    lines.push(
        t.t(match (plan.target_has_content, plan.target_is_emulation) {
            (true, true) => "emulationMove.targetIsEmulation",
            (true, false) => "emulationMove.targetNotEmpty",
            (false, _) if plan.same_drive => "emulationMove.sameDrive",
            (false, _) => "emulationMove.otherDrive",
        }),
    );
    if let Some(free) = plan.free_bytes.filter(|_| plan.needed_bytes > 0) {
        lines.push(t.tv(
            "emulationMove.free",
            translate_vars! { "free" => format_bytes(free) },
        ));
    }
    lines
}

fn phase_text(t: &T, p: Option<&EmulationMoveProgress>) -> String {
    use EmulationMoveProgressPhase as Phase;
    t.t(match p.map(|p| p.phase) {
        Some(Phase::Copying) => "emulationMove.phase.copying",
        Some(Phase::Verifying) => "emulationMove.phase.verifying",
        Some(Phase::Switching) => "emulationMove.phase.switching",
        Some(Phase::Cleaning) => "emulationMove.phase.cleaning",
        Some(Phase::Measuring | Phase::Moving | Phase::Done) | None => "emulationMove.phase.moving",
    })
}

/// Remember that the offer was answered, once.
fn answer_offer(offer: bool, answered: &Cell<bool>) {
    if !offer || answered.replace(true) {
        return;
    }
    rt::spawn_detached(async {
        if let Err(err) = api().answer_emulation_folder_offer().await {
            LOG.error(format_args!("answerEmulationFolderOffer {err}"));
        }
    });
}

/// Settings › Library › Emulation Folder: moving the Emulation folder. Shows what would move (from, to, size, drive,
/// free space), then the move's progress (Cancel stops it: nothing moved), then the result. A new place that already
/// holds files asks: move into it (newer files there are kept) or use it as it is.
#[component]
pub fn EmulationMoveDialog(props: EmulationMoveDialogProps) -> Element {
    let EmulationMoveDialogProps {
        request,
        offer,
        on_done,
        on_close,
    } = props;
    let t = use_t();
    // The move's progress and its answer are on this page: it is kept while the dialog is open.
    use_park_hold(None);
    let mut step = use_signal(|| Step::Planning);
    let mut progress = use_signal(|| None::<EmulationMoveProgress>);
    // Outlives the dialog: the end of a move answers the offer even then.
    let answered = use_hook(|| Rc::new(Cell::new(false)));

    // A callback: an effect has no component of its own to start a task in.
    let ask_plan = use_callback(move |request: EmulationMoveRequest| {
        let (tell, told) = oneshot::channel::<Result<EmulationMovePlan, String>>();
        // Detached: a failure is logged also when the dialog has closed by then.
        rt::spawn_detached(async move {
            let answer = api().plan_emulation_move(request).await.map_err(|err| {
                LOG.error(format_args!("planEmulationMove failed: {err}"));
                ipc_error_message(&err)
            });
            let _ = tell.send(answer);
        });
        spawn(async move {
            match told.await {
                Ok(Ok(plan)) => step.set(Step::Plan { plan }),
                Ok(Err(message)) => step.set(Step::Error {
                    message,
                    plan: None,
                }),
                // The window is closing.
                Err(oneshot::Canceled) => {}
            }
        })
    });
    use_effect_with(request, move |request| {
        let task = ask_plan.call(request.clone());
        move || task.cancel()
    });

    use_api_event(PlayOutEventName::EmulationMoveProgress, move |event| {
        if let PlayOutEvent::EmulationMoveProgress(p) = event {
            set_if_changed(&mut progress, Some(p.clone()));
        }
    });

    // PORT-NOTE: the move, its toast and the offer's answer go on should the dialog be gone (the original's promise
    // did); what the dialog shows, and `on_done` (a handler of the component that shows it), are a task of its own.
    let start = use_callback({
        let t = t.clone();
        let answered = answered.clone();
        move |(plan, mode): (EmulationMovePlan, EmulationMoveMode)| {
            step.set(Step::Moving { plan: plan.clone() });
            progress.set(None);
            let (tell, told) = oneshot::channel::<Result<EmulationMoveResult, String>>();
            {
                let to = plan.to.clone();
                let t = t.clone();
                let answered = answered.clone();
                rt::spawn_detached(async move {
                    match api().start_emulation_move(&to, mode).await {
                        Ok(result) => {
                            answer_offer(offer, &answered);
                            let key = if result.moved {
                                "emulationMove.toastMoved"
                            } else {
                                "emulationMove.toastSwitched"
                            };
                            let text = t.tv(key, translate_vars! { "path" => &result.dir });
                            let _ = tell.send(Ok(result));
                            UI_STORE.toast(&text, Some(ToastKind::Success), None);
                        }
                        Err(err) => {
                            LOG.error(format_args!("startEmulationMove failed: {err}"));
                            let _ = tell.send(Err(ipc_error_message(&err)));
                        }
                    }
                });
            }
            spawn(async move {
                match told.await {
                    Ok(Ok(result)) => {
                        let dir = result.dir.clone();
                        step.set(Step::Done { plan, result });
                        if let Some(on_done) = on_done {
                            on_done.call(dir);
                        }
                    }
                    Ok(Err(message)) => step.set(Step::Error {
                        message,
                        plan: Some(plan),
                    }),
                    // The window is closing.
                    Err(oneshot::Canceled) => {}
                }
            });
        }
    });

    let current = step();
    let moving = matches!(current, Step::Moving { .. });
    let close = use_callback(move |_: ()| {
        match &*step.peek() {
            Step::Moving { .. } => return,
            // Only a real "Not now" (a move that could have gone ahead) is remembered: a plan refused for now (a game
            // running, a setup, too little room) or a failed move leaves the offer for the next start.
            Step::Plan { plan } if blocked(plan).is_none() && !plan.same => {
                answer_offer(offer, &answered);
            }
            _ => {}
        }
        on_close.call(());
    });

    let (body, footer) = match current {
        Step::Planning => (
            rsx! {
                p { class: "dialog__message",
                    Spinner { size: SpinnerSize::Sm }
                    " "
                    {t.t("emulationMove.measuring")}
                }
            },
            rsx! {
                Button { focus_key: "{KEY}:cancel", on_press: close,
                    {t.t("emulationMove.cancel")}
                }
            },
        ),
        Step::Plan { plan } => {
            let lines = plan_lines(&t, &plan);
            let why = blocked(&plan).map(str::to_string);
            let ok = why.is_none() && !plan.same;
            let has_content = plan.has_content;
            let run = move |plan: &EmulationMovePlan, mode: EmulationMoveMode| {
                let plan = plan.clone();
                move |_: ()| start.call((plan.clone(), mode))
            };
            (
                rsx! {
                    if offer {
                        p { class: "dialog__message", {t.t("emulationMove.offerLead")} }
                    }
                    if plan.same {
                        p { class: "dialog__message",
                            {t.tv("emulationMove.same", translate_vars! { "path" => &plan.to })}
                        }
                    } else {
                        for line in lines {
                            p { key: "{line}", class: "dialog__message", "{line}" }
                        }
                    }
                    if let Some(why) = why {
                        p { class: "dialog__message dialog__message--error", "{why}" }
                    }
                },
                rsx! {
                    Button { focus_key: "{KEY}:cancel", on_press: close,
                        if offer {
                            {t.t("emulationMove.notNow")}
                        } else {
                            {t.t("emulationMove.cancel")}
                        }
                    }
                    if ok && has_content && plan.target_has_content {
                        Button {
                            focus_key: "{KEY}:switch",
                            on_press: run(&plan, EmulationMoveMode::Switch),
                            {t.t("emulationMove.useAsIs")}
                        }
                        Button {
                            focus_key: "{KEY}:ok",
                            variant: ButtonVariant::Primary,
                            on_press: run(&plan, EmulationMoveMode::Merge),
                            {t.t("emulationMove.moveInto")}
                        }
                    } else if ok {
                        Button {
                            focus_key: "{KEY}:ok",
                            variant: ButtonVariant::Primary,
                            on_press: run(
                                &plan,
                                if has_content { EmulationMoveMode::Move } else { EmulationMoveMode::Switch },
                            ),
                            if has_content {
                                {t.t("emulationMove.move")}
                            } else {
                                {t.t("emulationMove.use")}
                            }
                        }
                    }
                },
            )
        }
        Step::Moving { plan } => {
            let progress = progress();
            let progress = progress.as_ref();
            // 0 until it is known, then the plan's.
            let known = |number: Option<i64>, planned: i64| match number {
                Some(number) if number != 0 => number,
                _ => planned,
            };
            let total = known(progress.map(|p| p.bytes_total), plan.bytes);
            let done = progress.map_or(0, |p| p.bytes_done);
            let copying = progress.is_some_and(|p| p.phase == EmulationMoveProgressPhase::Copying);
            let percent = (copying && total > 0)
                .then(|| ((done as f64 / total as f64 * 100.0).round() as i64).min(100));
            let file = progress
                .and_then(|p| p.current.clone())
                .filter(|file| !file.is_empty());
            (
                rsx! {
                    p { class: "dialog__message", {phase_text(&t, progress)} }
                    if copying {
                        p { class: "dialog__message",
                            {t.tv(
                                "emulationMove.progress",
                                translate_vars! {
                                    "done" => format_bytes(done),
                                    "total" => format_bytes(total),
                                    "files" => progress.map_or(0, |p| p.files_done),
                                    "filesTotal" => known(progress.map(|p| p.files_total), plan.files),
                                },
                            )}
                        }
                    }
                    if let Some(file) = file {
                        p { class: "dialog__message u-truncate", "{file}" }
                    }
                    span {
                        class: if percent.is_none() { "dlq__bar dlq__bar--indeterminate" } else { "dlq__bar" },
                        style: percent.map(|percent| format!("--p: {percent};")),
                        role: "progressbar",
                        aria_label: t.t("emulationMove.progressLabel"),
                        aria_valuenow: percent.map(|percent| percent.to_string()),
                        aria_valuemin: "0",
                        aria_valuemax: "100",
                    }
                },
                rsx! {
                    Button {
                        focus_key: "{KEY}:stop",
                        on_press: move |_| {
                            rt::spawn_detached(async {
                                if let Err(err) = api().cancel_emulation_move().await {
                                    LOG.error(format_args!("cancel {err}"));
                                }
                            });
                        },
                        {t.t("emulationMove.cancel")}
                    }
                },
            )
        }
        Step::Done { plan, result } => (
            rsx! {
                p { class: "dialog__message",
                    {t.tv(
                        if result.moved { "emulationMove.doneMoved" } else { "emulationMove.doneSwitched" },
                        translate_vars! { "path" => &result.dir },
                    )}
                }
                p { class: "dialog__message", {t.t("emulationMove.doneEmulators")} }
                if result.left_in_old > 0 {
                    p { class: "dialog__message",
                        {t.tv(
                            "emulationMove.leftInOld",
                            translate_vars! { "count" => result.left_in_old, "path" => &plan.from },
                        )}
                    }
                }
                if result.kept_older > 0 {
                    p { class: "dialog__message",
                        {t.tv(
                            "emulationMove.keptOlder",
                            translate_vars! { "count" => result.kept_older },
                        )}
                    }
                }
            },
            close_footer(&t, close),
        ),
        Step::Error { message, plan } => (
            rsx! {
                p { class: "dialog__message dialog__message--error", "{message}" }
                if let Some(plan) = plan {
                    p { class: "dialog__message",
                        {t.tv("emulationMove.unchanged", translate_vars! { "path" => &plan.from })}
                    }
                }
            },
            close_footer(&t, close),
        ),
    };

    rsx! {
        Modal {
            size: ModalSize::Dialog,
            narrow: true,
            hide_close: true,
            class: "confirm-dialog emumove",
            focus_key: KEY,
            preferred_child_focus_key: "{KEY}:ok",
            title: if offer { t.t("emulationMove.offerTitle") } else { t.t("emulationMove.title") },
            on_close: close,
            close_on_backdrop: !moving,
            footer,
            {body}
        }
    }
}

/// The Close button of the last step.
fn close_footer(t: &T, close: EventHandler<()>) -> Element {
    rsx! {
        Button { focus_key: "{KEY}:ok", variant: ButtonVariant::Primary, on_press: close,
            {t.t("emulationMove.close")}
        }
    }
}
