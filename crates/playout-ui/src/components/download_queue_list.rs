//! The install queue as a list: the port of DownloadQueueList.tsx.

use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::translate_vars;
use playout_shared::types::{
    InstallProgress, InstallQueueEntry, InstallQueueEntryKind, InstallQueueEntryState,
    InstallState, RomDownloadProgressState,
};

use crate::components::button::{Button, ButtonVariant};
use crate::components::icon_button::{IconButton, IconButtonSize, IconButtonVariant};
use crate::cx;
use crate::dom;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::i18n::{use_t, T};
use crate::icons::{ArrowDown, ArrowUp, CircleStop, Download, Hourglass, Pause, Play, X};
use crate::input::focus::{
    does_focusable_exist, get_current_focus_key, set_focus, use_focusable, FocusContext,
    UseFocusableConfig,
};
use crate::lib::focus_keys::{
    download_queue_all_key, download_queue_empty_key, download_queue_row_key,
    download_queue_safe_focus_key,
};
use crate::lib::streaming::{host_offline_wait, rom_download_progress_view, ProgressView};
use crate::react::*;
use crate::rt;
use crate::state::install_queue::{
    queue_all_paused, queue_move_focus_part, queue_paused_text, queue_place_text, queue_starting,
    queue_starting_view, use_install_queue, INSTALL_QUEUE_STORE,
};
use crate::state::installs::{
    format_bytes, install_percent, install_stalled, use_install_progress,
};
use crate::state::streaming::use_rom_download;
use crate::state::ui::{Modal, UI_STORE};

#[derive(Props, Clone, PartialEq)]
pub struct DownloadQueueListProps {
    /// Container focus key; every row's buttons are keyed under it.
    #[props(into)]
    pub focus_key: String,
    /// Where focus goes when the list empties under it (the list unmounts its last button).
    #[props(default, into)]
    pub fallback_focus_key: Option<String>,
}

/// The install queue (state/install_queue.rs) as a list: the game downloading now with its live bar (a store install's
/// tracked progress, or a ROM download from another PC), then the waiting games in order. Waiting rows move up / down
/// or leave the queue; the active row stops once confirmed (Stop tracking for a store, Cancel download for a host
/// ROM). Every row pauses / resumes (a paused row says "Paused"; the store install PlayOut cannot pause says to pause it
/// in the store too), and "Pause all" / "Resume all" sits above the rows. Used by the quick panel and the overlay's
/// Downloads tab; "No downloads" when the queue is empty.
#[component]
pub fn DownloadQueueList(props: DownloadQueueListProps) -> Element {
    let DownloadQueueListProps {
        focus_key,
        fallback_focus_key,
    } = props;
    let t = use_t();
    let entries = use_install_queue();
    let empty_key = download_queue_empty_key(&focus_key);
    let empty = entries.is_empty();
    let list = use_focusable(UseFocusableConfig {
        focus_key: Some(focus_key.clone()),
        track_children: Some(true),
        save_last_focused_child: Some(true),
        // Entering the list lands on the first row's title, never on the running download's stop button; on an empty
        // queue, on the "No downloads" line (never on the list itself, which has nothing to move to).
        preferred_child_focus_key: Some(
            download_queue_safe_focus_key(&focus_key, &entries)
                .unwrap_or_else(|| empty_key.clone()),
        ),
        ..Default::default()
    });
    let list_key = list.focus_key.clone();
    // The last row went while focused (it finished, or was removed here or in the other window): focus that was left
    // on the list or on a row that no longer exists moves to the "No downloads" line.
    use_effect_with(
        (empty, list_key.clone(), empty_key.clone()),
        |(empty, list_key, empty_key)| {
            if !*empty {
                return no_cleanup();
            }
            let list_key = list_key.clone();
            let empty_key = empty_key.clone();
            Some(dom::request_animation_frame(move |_now| {
                let stranded = get_current_focus_key().is_some_and(|current| {
                    current == list_key
                        || (current.starts_with(&format!("{list_key}:"))
                            && !does_focusable_exist(&current))
                });
                if stranded && does_focusable_exist(&empty_key) {
                    set_focus(&empty_key);
                }
            }))
        },
    );
    let waiting = entries
        .iter()
        .filter(|entry| entry.state == InstallQueueEntryState::Waiting)
        .count();
    // Each entry with its 1-based place among the waiting games (0 for the active one).
    let mut before = 0;
    let rows: Vec<(InstallQueueEntry, usize)> = entries
        .iter()
        .map(|entry| {
            let place = if entry.state == InstallQueueEntryState::Waiting {
                before += 1;
                before
            } else {
                0
            };
            (entry.clone(), place)
        })
        .collect();
    rsx! {
        FocusContext { value: list_key.clone(),
            div { "data-ref": "{list.node}", class: "dlq",
                if !empty {
                    PauseAllButton {
                        focus_key: download_queue_all_key(&list_key),
                        all_paused: queue_all_paused(&entries),
                    }
                }
                div {
                    class: "dlq__rows",
                    role: "list",
                    aria_label: t.t("components.downloadQueue.label"),
                    if empty {
                        EmptyLine { focus_key: empty_key }
                    }
                    for (entry, place) in rows {
                        QueueRow {
                            key: "{entry.game_id}",
                            entry,
                            list_key: list_key.clone(),
                            fallback_focus_key: fallback_focus_key.clone(),
                            place,
                            last: place == waiting,
                        }
                    }
                }
            }
        }
    }
}

/// "No downloads": a focus stop (no action) so focus in an empty list rests on something visible.
#[component]
fn EmptyLine(focus_key: String) -> Element {
    let t = use_t();
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(focus_key),
        ..Default::default()
    });
    rsx! {
        div { "data-ref": "{control.node}", class: "dlq__empty", ..control.props,
            {t.t("components.downloadQueue.empty")}
        }
    }
}

/// "Pause all" while any game downloads or waits unpaused, else "Resume all" (same focus key: focus stays on it).
#[component]
fn PauseAllButton(focus_key: String, all_paused: bool) -> Element {
    let t = use_t();
    let text = if all_paused {
        t.t("components.downloadQueue.resumeAll")
    } else {
        t.t("components.downloadQueue.pauseAll")
    };
    let icon = if all_paused {
        rsx! { Play {} }
    } else {
        rsx! { Pause {} }
    };
    rsx! {
        div { class: "dlq__toolbar",
            Button {
                focus_key,
                variant: ButtonVariant::Ghost,
                icon,
                on_press: move |_| {
                    rt::spawn_detached(async move {
                        if all_paused {
                            INSTALL_QUEUE_STORE.resume(None).await;
                        } else {
                            INSTALL_QUEUE_STORE.pause(None).await;
                        }
                    });
                },
                "{text}"
            }
        }
    }
}

/// A row's title and detail: a focus stop of its own (no action) so focus can rest on a row without arming a button.
#[component]
fn RowInfo(focus_key: String, children: Element) -> Element {
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(focus_key),
        ..Default::default()
    });
    rsx! {
        div { "data-ref": "{control.node}", class: "dlq__main", ..control.props, {children} }
    }
}

/// After a change the pressed button can be gone (the row left or started): focus the first of `keys` that exists,
/// else the list (its remembered or first button, or "No downloads"), else the fallback. A button that still exists
/// keeps focus (a disabled one too: move_and_refocus handles an arrow that turned disabled).
fn refocus(keys: Vec<String>, list_key: String, fallback_focus_key: Option<String>) {
    dom::request_animation_frame(move |_now| {
        if get_current_focus_key()
            .is_some_and(|current| !current.is_empty() && does_focusable_exist(&current))
        {
            return;
        }
        let target = keys
            .into_iter()
            .chain([list_key])
            .chain(fallback_focus_key)
            .find(|key| !key.is_empty() && does_focusable_exist(key));
        if let Some(target) = target {
            set_focus(&target);
        }
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopKind {
    Remove,
    CancelDownload,
    CancelInstall,
    StopTracking,
}

struct StopTexts {
    /// The button's own words, and the confirm button's.
    label: String,
    /// What assistive tech reads for the button: the words and the game.
    aria: String,
    /// The confirmation asked before stopping the running download (not asked when leaving the queue).
    confirm_title: String,
    confirm_message: String,
}

/// A row's stop button: Remove from queue for a waiting game, else what stopping the running one means (Cancel download
/// for a host ROM, Cancel install for a store install not seen yet, Stop tracking for one the store is downloading).
/// Whole sentences per kind, so a translation can word each one its own way.
fn stop_texts(kind: StopKind, entry: &InstallQueueEntry, t: &T) -> StopTexts {
    let vars = translate_vars! { "title" => &entry.title, "from" => &entry.from };
    match kind {
        StopKind::Remove => StopTexts {
            label: t.t("components.downloadQueue.stop.remove.label"),
            aria: t.tv("components.downloadQueue.stop.remove.aria", vars),
            confirm_title: String::new(),
            confirm_message: String::new(),
        },
        StopKind::CancelDownload => StopTexts {
            label: t.t("components.downloadQueue.stop.cancelDownload.label"),
            aria: t.tv(
                "components.downloadQueue.stop.cancelDownload.aria",
                vars.clone(),
            ),
            confirm_title: t.t("components.downloadQueue.stop.cancelDownload.confirmTitle"),
            confirm_message: t.tv(
                "components.downloadQueue.stop.cancelDownload.confirmMessage",
                vars,
            ),
        },
        StopKind::CancelInstall => StopTexts {
            label: t.t("components.downloadQueue.stop.cancelInstall.label"),
            aria: t.tv(
                "components.downloadQueue.stop.cancelInstall.aria",
                vars.clone(),
            ),
            confirm_title: t.t("components.downloadQueue.stop.cancelInstall.confirmTitle"),
            confirm_message: t.tv(
                "components.downloadQueue.stop.cancelInstall.confirmMessage",
                vars,
            ),
        },
        StopKind::StopTracking => StopTexts {
            label: t.t("components.downloadQueue.stop.stopTracking.label"),
            aria: t.tv(
                "components.downloadQueue.stop.stopTracking.aria",
                vars.clone(),
            ),
            confirm_title: t.t("components.downloadQueue.stop.stopTracking.confirmTitle"),
            confirm_message: t.tv(
                "components.downloadQueue.stop.stopTracking.confirmMessage",
                vars,
            ),
        },
    }
}

#[component]
fn QueueRow(
    entry: InstallQueueEntry,
    list_key: String,
    fallback_focus_key: Option<String>,
    /// 1-based place among the waiting games; 0 for the active one.
    place: usize,
    last: bool,
) -> Element {
    let t = use_t();
    let active = entry.state == InstallQueueEntryState::Active;
    let store = entry.kind == InstallQueueEntryKind::Store;
    let paused = entry.paused == Some(true);
    let info_key = download_queue_row_key(&list_key, &entry.game_id, "info");
    let pause_key = download_queue_row_key(&list_key, &entry.game_id, "pause");
    let up_key = download_queue_row_key(&list_key, &entry.game_id, "up");
    let down_key = download_queue_row_key(&list_key, &entry.game_id, "down");
    let remove_key = download_queue_row_key(&list_key, &entry.game_id, "remove");
    // Move this row, then keep focus on it: the engine keeps a disabled button registered (and focused), so when the
    // pressed arrow turned disabled (the row reached the top or the bottom) focus goes to the other arrow, else Remove.
    let move_and_refocus = {
        let game_id = entry.game_id.clone();
        let list_key = list_key.clone();
        let fallback_focus_key = fallback_focus_key.clone();
        Rc::new(move |pressed: &'static str| {
            let game_id = game_id.clone();
            let list_key = list_key.clone();
            let fallback_focus_key = fallback_focus_key.clone();
            rt::spawn_detached(async move {
                let delta = if pressed == "up" { -1 } else { 1 };
                INSTALL_QUEUE_STORE.move_(&game_id, delta).await;
                dom::request_animation_frame(move |_now| {
                    let state = INSTALL_QUEUE_STORE.get_state();
                    let Some(part) = queue_move_focus_part(&state.entries, &game_id, pressed)
                    else {
                        refocus(Vec::new(), list_key, fallback_focus_key);
                        return;
                    };
                    let pressed_key = download_queue_row_key(&list_key, &game_id, pressed);
                    if part != pressed && get_current_focus_key().as_ref() == Some(&pressed_key) {
                        set_focus(&download_queue_row_key(&list_key, &game_id, part));
                    }
                });
            });
        })
    };
    let from = if store {
        entry.from.clone()
    } else {
        t.tv(
            "components.downloadQueue.fromHost",
            translate_vars! { "host" => &entry.from },
        )
    };
    // A store install handed off but not yet seen in the store ("Starting…"): nothing is known to download yet.
    let install = use_install_progress((active && store).then_some(entry.game_id.as_str()));
    let starting = active
        && store
        && queue_starting(
            Some(0),
            install.as_ref().map(|install| install.state.as_str()),
        );
    // Held back rather than next in line (a ROM whose PC is offline: "Waiting for <host> to come back online"), from
    // the core's queue; until that arrives, from the download's own 'failed' event saying so.
    let download = use_rom_download((!active && !store).then_some(entry.game_id.as_str()));
    let held_back = entry
        .waiting_for
        .clone()
        .or_else(|| host_offline_wait(download.as_ref()));
    // A paused ROM download from another PC keeps what it reached (it continues from there when resumed).
    let paused_at = download
        .as_ref()
        .filter(|d| d.state == RomDownloadProgressState::Paused && d.bytes_total > 0)
        .map(|d| d.percent);
    let stop = stop_texts(
        if !active {
            StopKind::Remove
        } else if !store {
            StopKind::CancelDownload
        } else if starting {
            StopKind::CancelInstall
        } else {
            StopKind::StopTracking
        },
        &entry,
        &t,
    );
    let title_vars = translate_vars! { "title" => &entry.title };
    let pause_label = if paused {
        t.tv("components.downloadQueue.resume", title_vars.clone())
    } else {
        t.tv("components.downloadQueue.pause", title_vars.clone())
    };
    // The row stays (a paused download from another PC moves below the next one, which starts): focus stays on this
    // button, now the other way round.
    let on_pause = {
        let game_id = entry.game_id.clone();
        let info_key = info_key.clone();
        let list_key = list_key.clone();
        let fallback_focus_key = fallback_focus_key.clone();
        move |_: ()| {
            let game_id = game_id.clone();
            let info_key = info_key.clone();
            let list_key = list_key.clone();
            let fallback_focus_key = fallback_focus_key.clone();
            rt::spawn_detached(async move {
                if paused {
                    INSTALL_QUEUE_STORE.resume(Some(&game_id)).await;
                } else {
                    INSTALL_QUEUE_STORE.pause(Some(&game_id)).await;
                }
                refocus(vec![info_key], list_key, fallback_focus_key);
            });
        }
    };
    let on_remove = {
        let game_id = entry.game_id.clone();
        let confirm_title = stop.confirm_title;
        let confirm_message = stop.confirm_message;
        let confirm_label = stop.label;
        move |_: ()| {
            let run = {
                let game_id = game_id.clone();
                let list_key = list_key.clone();
                let fallback_focus_key = fallback_focus_key.clone();
                move || {
                    let game_id = game_id.clone();
                    let list_key = list_key.clone();
                    let fallback_focus_key = fallback_focus_key.clone();
                    rt::spawn_detached(async move {
                        INSTALL_QUEUE_STORE.remove(&game_id).await;
                        refocus(Vec::new(), list_key, fallback_focus_key);
                    });
                }
            };
            if !active {
                run();
                return;
            }
            // Stopping the running download is asked first: focus entering the list lands on this button.
            UI_STORE.open_modal(Modal::Confirm {
                title: confirm_title.clone(),
                message: confirm_message.clone(),
                confirm_label: Some(confirm_label.clone()),
                cancel_label: None,
                danger: Some(!store),
                option: None,
                on_confirm: Rc::new(move |_checked| run()),
            });
        }
    };
    let on_up = {
        let move_and_refocus = move_and_refocus.clone();
        move |_: ()| move_and_refocus("up")
    };
    let on_down = move |_: ()| move_and_refocus("down");
    let waiting_detail = (!active).then(|| {
        let status = if paused {
            queue_paused_text(&entry, paused_at)
        } else {
            held_back.unwrap_or_else(|| t.t("components.downloadQueue.waiting"))
        };
        t.tv(
            "components.downloadQueue.waitingDetail",
            translate_vars! {
                "from" => &from,
                "status" => status,
                "place" => queue_place_text(place.try_into().unwrap_or_default()),
            },
        )
    });
    let pause_icon = if paused {
        rsx! { Play {} }
    } else {
        rsx! { Pause {} }
    };
    let stop_icon = if active {
        rsx! { CircleStop {} }
    } else {
        rsx! { X {} }
    };
    rsx! {
        div {
            class: cx!(
                "dlq__row",
                active.then_some("dlq__row--active"),
                paused.then_some("dlq__row--paused")
            ),
            role: "listitem",
            span { class: "dlq__icon", aria_hidden: "true",
                if paused {
                    Pause {}
                } else if active {
                    Download {}
                } else {
                    Hourglass {}
                }
            }
            RowInfo { focus_key: info_key,
                span { class: "dlq__title u-truncate", "{entry.title}" }
                if let Some(detail) = waiting_detail {
                    span { class: "dlq__detail u-truncate", "{detail}" }
                } else {
                    ActiveProgress { entry: entry.clone(), from }
                }
            }
            div { class: "dlq__actions",
                IconButton {
                    focus_key: pause_key,
                    icon: pause_icon,
                    aria_label: pause_label,
                    size: IconButtonSize::Sm,
                    variant: IconButtonVariant::Ghost,
                    on_press: on_pause,
                }
                if !active {
                    IconButton {
                        focus_key: up_key,
                        icon: rsx! { ArrowUp {} },
                        aria_label: t.tv("components.downloadQueue.moveUp", title_vars.clone()),
                        size: IconButtonSize::Sm,
                        variant: IconButtonVariant::Ghost,
                        disabled: place <= 1,
                        on_press: on_up,
                    }
                    IconButton {
                        focus_key: down_key,
                        icon: rsx! { ArrowDown {} },
                        aria_label: t.tv("components.downloadQueue.moveDown", title_vars),
                        size: IconButtonSize::Sm,
                        variant: IconButtonVariant::Ghost,
                        disabled: last,
                        on_press: on_down,
                    }
                }
                IconButton {
                    focus_key: remove_key,
                    icon: stop_icon,
                    aria_label: stop.aria,
                    size: IconButtonSize::Sm,
                    variant: IconButtonVariant::Ghost,
                    on_press: on_remove,
                }
            }
        }
    }
}

/// The parts of a tracked install the progress block reads.
fn install_view(install: InstallProgress) -> ProgressView {
    ProgressView {
        state: install.state,
        percent: install.percent,
        bytes_done: install.bytes_done,
        bytes_total: install.bytes_total,
        message: install.message,
        stalled: install.stalled,
    }
}

/// The active row's second line and bar, from the store install's progress or the host ROM's download.
#[component]
fn ActiveProgress(entry: InstallQueueEntry, from: String) -> Element {
    let t = use_t();
    let store = entry.kind == InstallQueueEntryKind::Store;
    let paused = entry.paused == Some(true);
    let install = use_install_progress(store.then_some(entry.game_id.as_str()));
    let download = use_rom_download(Some(&entry.game_id));
    // A host ROM whose turn came holds the ended attempt before it (the "Waiting for <host>…" of a PC that went
    // offline) until its first progress: it is starting again, not failed.
    let view: Option<ProgressView> = if store {
        install.map(install_view)
    } else {
        Some(match &download {
            Some(download) if !queue_starting(Some(0), Some(download.state.as_str())) => {
                rom_download_progress_view(download)
            }
            _ => queue_starting_view(),
        })
    };
    // An ended attempt still in the queue shows its message on an indeterminate bar, not the last percent.
    let failed = view
        .as_ref()
        .is_some_and(|view| view.state == InstallState::Failed);
    let percent = if failed {
        None
    } else {
        install_percent(view.as_ref())
    };
    let bytes = view.as_ref().and_then(|view| {
        let (done, total) = (view.bytes_done?, view.bytes_total?);
        Some(t.tv(
            "components.downloadQueue.bytes",
            translate_vars! { "done" => format_bytes(done), "total" => format_bytes(total) },
        ))
    });
    // A store install the store stopped moving ("No progress from <Store> for 30 minutes…") keeps its percent and says
    // why it does not move in place of the bytes.
    let stalled = install_stalled(view.as_ref());
    let message = view.and_then(|view| view.message);
    // Paused while the store downloads (PlayOut cannot pause it): no live percent, and where to pause it.
    let status = if paused {
        queue_paused_text(&entry, percent)
    } else if let Some(percent) = percent {
        let shown = t.tv(
            "components.downloadQueue.percent",
            translate_vars! { "percent" => percent.round() },
        );
        [Some(shown), if stalled { message } else { bytes }]
            .into_iter()
            .flatten()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" · ")
    } else {
        message.unwrap_or_else(|| t.t("components.downloadQueue.starting"))
    };
    rsx! {
        span { class: "dlq__detail u-truncate",
            {t.tv(
                "components.downloadQueue.activeDetail",
                translate_vars! { "from" => &from, "status" => &status },
            )}
        }
        span {
            class: cx!(
                "dlq__bar",
                (percent.is_none() && !paused).then_some("dlq__bar--indeterminate"),
                paused.then_some("dlq__bar--paused")
            ),
            style: percent.map(|percent| format!("--p: {percent};")),
            role: "progressbar",
            aria_label: t.tv(
                "components.downloadQueue.progressLabel",
                translate_vars! { "title" => &entry.title, "status" => &status },
            ),
            aria_valuenow: percent.map(|percent| percent.to_string()),
            aria_valuemin: "0",
            aria_valuemax: "100",
        }
    }
}
