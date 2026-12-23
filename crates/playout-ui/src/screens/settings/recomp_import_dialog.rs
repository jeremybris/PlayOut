//! Importing recompilations other launchers installed: the port of RecompImportDialog.tsx.

use dioxus::prelude::*;
use futures::channel::oneshot;
use indexmap::IndexMap;
use playout_shared::recomp::{
    RecompImportChoice, RecompImportItem, RecompImportMatch, RecompImportPhase,
    RecompImportProgress, RecompImportRequest, RecompImportResult, RecompImportScan,
};
use playout_shared::translate_vars;
use playout_shared::types::{PlayOutEvent, PlayOutEventName};

use super::recomp_import_text::{
    import_phase_text, import_row_state, import_start_choice, search_import_catalog, CHOOSE_OTHER,
    SKIP,
};
use crate::api::client::api;
use crate::api_ctx::use_api_event;
use crate::components::button::{Button, ButtonVariant};
use crate::components::modal::{Modal, ModalSize};
use crate::components::select_field::{SelectField, SelectFieldVariant, SelectOption};
use crate::components::spinner::{Spinner, SpinnerSize};
use crate::components::text_field::TextField;
use crate::hooks::use_park_hold::use_park_hold;
use crate::i18n::{use_t, T};
use crate::lib::format::format_bytes;
use crate::lib::ipc_error::ipc_error_message;
use crate::lib::log::{create_log, Log};
use crate::react::*;
use crate::rt;
use crate::rt::spawn;
use crate::state::ui::{ToastKind, UI_STORE};
use crate::store::Shared;

const LOG: Log = create_log("recomp-import");
const KEY: &str = "recompimport";

#[derive(Clone)]
enum Step {
    Scanning,
    Review { scan: Shared<RecompImportScan> },
    Importing { count: usize },
    Done { result: Shared<RecompImportResult> },
    Error { message: String },
}

/// The user's choice per folder: a recompilation id, or SKIP.
type Picks = IndexMap<String, String>;

/// `picks[folder] ?? SKIP`.
fn pick_of<'a>(picks: &'a Picks, folder: &str) -> &'a str {
    picks.get(folder).map_or(SKIP, String::as_str)
}

/// The rows Import will move, with what each becomes.
fn chosen_of(scan: &RecompImportScan, picks: &Picks) -> Vec<RecompImportRequest> {
    scan.items
        .iter()
        .filter_map(|item| {
            let pick = pick_of(picks, &item.folder);
            import_row_state(item, pick, picks, &scan.catalog)
                .ok
                .then(|| RecompImportRequest {
                    folder: item.folder.clone(),
                    recomp_id: pick.to_string(),
                })
        })
        .collect()
}

/// `ipcErrorMessage(err) || fallback`.
fn message_or(message: String, fallback: impl FnOnce() -> String) -> String {
    if message.is_empty() {
        fallback()
    } else {
        message
    }
}

/// Settings › Recompilations › Import: the folder picker (main opens it), then what PlayOut found in the picked folders
/// (each app folder, the launcher that made it, the recompilation it is and its version, its size and where it moves),
/// with a choice per row (one recompilation of several, any recompilation for a folder nothing matched, or Skip).
/// Nothing moves until Import is pressed; then the moves' progress (Stop: the folder being copied is put back and the
/// rest are not started) and a summary.
#[component]
pub fn RecompImportDialog(on_close: EventHandler<()>) -> Element {
    let t = use_t();
    // The picks and the import's progress are on this page: it is kept while the dialog is open.
    use_park_hold(None);
    let mut step = use_signal(|| Step::Scanning);
    let mut picks = use_signal(Picks::new);
    let mut progress = use_signal(|| None::<RecompImportProgress>);
    let mut stopping = use_signal(|| false);

    // A callback: an effect has no component of its own to start a task in.
    let scan_folders = use_callback({
        let t = t.clone();
        move |_: ()| {
            let t = t.clone();
            let (tell, told) = oneshot::channel::<Result<Option<RecompImportScan>, String>>();
            // Detached: a failure is logged also when the dialog has closed by then.
            rt::spawn_detached(async move {
                let answer = api().scan_recomp_import(None).await.map_err(|err| {
                    LOG.error(format_args!("scanRecompImport failed: {err}"));
                    ipc_error_message(&err)
                });
                let _ = tell.send(answer);
            });
            spawn(async move {
                match told.await {
                    Ok(Ok(None)) => on_close.call(()),
                    Ok(Ok(Some(scan))) => {
                        picks.set(
                            scan.items
                                .iter()
                                .map(|item| (item.folder.clone(), import_start_choice(item)))
                                .collect(),
                        );
                        step.set(Step::Review {
                            scan: Shared::new(scan),
                        });
                    }
                    Ok(Err(message)) => step.set(Step::Error {
                        message: message_or(message, || t.t("settingsRecomp.import.scanFailed")),
                    }),
                    // The window is closing.
                    Err(oneshot::Canceled) => {}
                }
            })
        }
    });
    // Once, when the dialog opens.
    use_mount(move || {
        let task = scan_folders.call(());
        move || task.cancel()
    });

    use_api_event(PlayOutEventName::RecompImportProgress, move |event| {
        if let PlayOutEvent::RecompImportProgress(p) = event {
            set_if_changed(&mut progress, Some(p.clone()));
        }
    });

    // PORT-NOTE: the import and its toast go on should the dialog be gone (the original's promise did); what the
    // dialog shows of the answer is a task of its own.
    let start = use_callback({
        let t = t.clone();
        move |scan: Shared<RecompImportScan>| {
            let chosen = chosen_of(&scan, &picks.peek());
            if chosen.is_empty() {
                return;
            }
            step.set(Step::Importing {
                count: chosen.len(),
            });
            progress.set(None);
            stopping.set(false);
            let (tell, told) = oneshot::channel::<Result<RecompImportResult, String>>();
            {
                let t = t.clone();
                rt::spawn_detached(async move {
                    match api().import_recomps(&chosen).await {
                        Ok(result) => {
                            let count = result.imported.len();
                            let _ = tell.send(Ok(result));
                            if count > 0 {
                                let text = t.tv(
                                    "settingsRecomp.import.toast",
                                    translate_vars! { "count" => count },
                                );
                                UI_STORE.toast(&text, Some(ToastKind::Success), None);
                            }
                        }
                        Err(err) => {
                            LOG.error(format_args!("importRecomps failed: {err}"));
                            let _ = tell.send(Err(message_or(ipc_error_message(&err), || {
                                t.t("settingsRecomp.import.failed")
                            })));
                        }
                    }
                });
            }
            spawn(async move {
                match told.await {
                    Ok(Ok(result)) => step.set(Step::Done {
                        result: Shared::new(result),
                    }),
                    Ok(Err(message)) => step.set(Step::Error { message }),
                    // The window is closing.
                    Err(oneshot::Canceled) => {}
                }
            });
        }
    });

    let current = step();
    let importing = matches!(current, Step::Importing { .. });
    let close = use_callback(move |_: ()| {
        if !matches!(&*step.peek(), Step::Importing { .. }) {
            on_close.call(());
        }
    });

    let (body, footer) = match current {
        Step::Scanning => (
            rsx! {
                p { class: "dialog__message",
                    Spinner { size: SpinnerSize::Sm }
                    " "
                    {t.t("settingsRecomp.import.looking")}
                }
            },
            rsx! {
                Button { focus_key: "{KEY}:cancel", on_press: close,
                    {t.t("settingsRecomp.import.cancel")}
                }
            },
        ),
        Step::Review { scan } => {
            let picked = picks();
            let count = chosen_of(&scan, &picked).len();
            let folders = scan.picked.join(", ");
            let some = !scan.items.is_empty();
            (
                rsx! {
                    p { class: "dialog__message",
                        {t.tv(
                            if some { "settingsRecomp.import.lead" } else { "settingsRecomp.import.nothing" },
                            translate_vars! { "folders" => folders },
                        )}
                    }
                    if scan.ignored > 0 {
                        p { class: "dialog__message",
                            {t.tv(
                                "settingsRecomp.import.ignored",
                                translate_vars! { "count" => scan.ignored },
                            )}
                        }
                    }
                    div { class: "recomp-import__list",
                        for (index, item) in scan.items.iter().enumerate() {
                            ImportRow {
                                key: "{item.folder}",
                                index,
                                scan: scan.clone(),
                                pick: pick_of(&picked, &item.folder).to_string(),
                                picks: picked.clone(),
                                on_pick: {
                                    let folder = item.folder.clone();
                                    move |value: String| {
                                        picks.write().insert(folder.clone(), value);
                                    }
                                },
                            }
                        }
                    }
                    if some {
                        p { class: "dialog__message", {t.t("settingsRecomp.import.afterNote")} }
                    }
                },
                rsx! {
                    Button { focus_key: "{KEY}:cancel", on_press: close,
                        {t.t("settingsRecomp.import.cancel")}
                    }
                    Button {
                        focus_key: "{KEY}:ok",
                        variant: ButtonVariant::Primary,
                        aria_disabled: count == 0,
                        on_press: {
                            let scan = scan.clone();
                            move |_| start.call(scan.clone())
                        },
                        if count > 0 {
                            {t.tv("settingsRecomp.import.start", translate_vars! { "count" => count })}
                        } else {
                            {t.t("settingsRecomp.import.startNone")}
                        }
                    }
                },
            )
        }
        Step::Importing { count } => {
            let progress = progress();
            let percent = progress
                .as_ref()
                .filter(|p| p.phase == RecompImportPhase::Copying)
                .and_then(|p| {
                    let total = p.bytes_total.filter(|total| *total > 0)?;
                    let percent = (p.bytes_done as f64 / total as f64 * 100.0).round();
                    Some((percent as u64).min(100))
                });
            let lead = match &progress {
                Some(p) => t.tv(
                    "settingsRecomp.import.moving",
                    translate_vars! { "name" => &p.name, "index" => p.index, "total" => p.total },
                ),
                None => t.tv(
                    "settingsRecomp.import.starting",
                    translate_vars! { "count" => count },
                ),
            };
            (
                rsx! {
                    p { class: "dialog__message", "{lead}" }
                    if let Some(p) = &progress {
                        p { class: "dialog__message", {import_phase_text(p)} }
                    }
                    if stopping() {
                        p { class: "dialog__message", {t.t("settingsRecomp.import.stopping")} }
                    }
                    span {
                        class: if percent.is_none() { "dlq__bar dlq__bar--indeterminate" } else { "dlq__bar" },
                        style: percent.map(|percent| format!("--p: {percent};")),
                        role: "progressbar",
                        aria_label: t.t("settingsRecomp.import.progressLabel"),
                        aria_valuenow: percent.map(|percent| percent.to_string()),
                        aria_valuemin: "0",
                        aria_valuemax: "100",
                    }
                },
                rsx! {
                    Button {
                        focus_key: "{KEY}:stop",
                        aria_disabled: stopping(),
                        on_press: move |_| {
                            stopping.set(true);
                            rt::spawn_detached(async {
                                if let Err(err) = api().cancel_recomp_import().await {
                                    LOG.error(format_args!("cancelRecompImport {err}"));
                                }
                            });
                        },
                        {t.t("settingsRecomp.import.stop")}
                    }
                },
            )
        }
        Step::Done { result } => (summary(&t, &result), close_footer(&t, close)),
        Step::Error { message } => (
            rsx! {
                p { class: "dialog__message dialog__message--error", "{message}" }
            },
            close_footer(&t, close),
        ),
    };

    rsx! {
        Modal {
            size: ModalSize::Dialog,
            hide_close: true,
            class: "confirm-dialog recomp-import",
            focus_key: KEY,
            preferred_child_focus_key: "{KEY}:ok",
            title: t.t("settingsRecomp.import.title"),
            on_close: close,
            close_on_backdrop: !importing,
            footer,
            {body}
        }
    }
}

/// The Close button of the last step.
fn close_footer(t: &T, close: EventHandler<()>) -> Element {
    rsx! {
        Button { focus_key: "{KEY}:ok", variant: ButtonVariant::Primary, on_press: close,
            {t.t("settingsRecomp.import.close")}
        }
    }
}

/// What the import did, folder by folder.
fn summary(t: &T, result: &RecompImportResult) -> Element {
    let RecompImportResult {
        imported,
        failed,
        not_started,
        ..
    } = result;
    let unknown: Vec<&str> = imported
        .iter()
        .filter(|r| !r.version_known)
        .map(|r| r.name.as_str())
        .collect();
    rsx! {
        if !imported.is_empty() {
            p { class: "dialog__message",
                {t.tv(
                    "settingsRecomp.import.doneImported",
                    translate_vars! { "count" => imported.len() },
                )}
            }
        }
        for r in imported {
            p { key: "{r.folder}", class: "dialog__message u-truncate", title: "{r.dir}",
                {t.tv(
                    "settingsRecomp.import.doneRow",
                    translate_vars! { "name" => &r.name, "path" => &r.dir },
                )}
            }
        }
        for r in imported.iter().filter(|r| r.links_not_fixed > 0) {
            p { key: "links:{r.folder}", class: "dialog__message",
                {t.tv(
                    "settingsRecomp.import.linksNotFixed",
                    translate_vars! { "count" => r.links_not_fixed, "path" => &r.dir },
                )}
            }
        }
        for r in imported.iter().filter(|r| r.left_in_old > 0) {
            p { key: "left:{r.folder}", class: "dialog__message",
                {t.tv(
                    "settingsRecomp.import.leftInOld",
                    translate_vars! { "count" => r.left_in_old, "path" => &r.folder },
                )}
            }
        }
        if !unknown.is_empty() {
            p { class: "dialog__message",
                {t.tv(
                    "settingsRecomp.import.doneVersionUnknown",
                    translate_vars! { "names" => unknown.join(", ") },
                )}
            }
        }
        if !failed.is_empty() {
            p { class: "dialog__message dialog__message--error",
                {t.tv(
                    "settingsRecomp.import.doneFailed",
                    translate_vars! { "count" => failed.len() },
                )}
            }
        }
        for f in failed {
            p { key: "fail:{f.folder}", class: "dialog__message dialog__message--error",
                {t.tv(
                    "settingsRecomp.import.failedRow",
                    translate_vars! { "folder" => &f.folder, "error" => &f.message },
                )}
            }
        }
        if !not_started.is_empty() {
            p { class: "dialog__message",
                {t.tv(
                    "settingsRecomp.import.doneNotStarted",
                    translate_vars! { "count" => not_started.len() },
                )}
            }
        }
        if imported.is_empty() && failed.is_empty() && not_started.is_empty() {
            p { class: "dialog__message", {t.t("settingsRecomp.import.doneNothing")} }
        }
    }
}

/// "Name (Console)".
fn choice_label(choice: &RecompImportChoice) -> String {
    if choice.console.is_empty() {
        choice.name.clone()
    } else {
        format!("{} ({})", choice.name, choice.console)
    }
}

/// A folder nothing (or only its name) matched may be any recompilation of the catalog: found by search.
fn any_of(item: &RecompImportItem) -> bool {
    matches!(
        item.match_,
        RecompImportMatch::None | RecompImportMatch::Title
    )
}

/// The row's dropdown: Skip, its own choices, the one picked by search, and the way to search.
fn row_options(
    t: &T,
    item: &RecompImportItem,
    pick: &str,
    scan: &RecompImportScan,
) -> Vec<SelectOption> {
    let option = |c: &RecompImportChoice| SelectOption::new(c.id.clone(), choice_label(c));
    let mut options = vec![SelectOption::new(
        SKIP.to_string(),
        t.t("settingsRecomp.import.skip"),
    )];
    options.extend(item.choices.iter().map(option));
    // The one picked by search shows as the pill's value.
    if pick != SKIP && pick != CHOOSE_OTHER && !item.choices.iter().any(|c| c.id == pick) {
        options.extend(scan.catalog.iter().filter(|c| c.id == pick).map(option));
    }
    if any_of(item) {
        options.push(SelectOption::new(
            CHOOSE_OTHER.to_string(),
            t.t("settingsRecomp.import.chooseOther"),
        ));
    }
    options
}

/// One folder of the scan (`scan.items[index]`) and what becomes of it.
#[component]
fn ImportRow(
    index: usize,
    scan: Shared<RecompImportScan>,
    pick: String,
    picks: Picks,
    on_pick: EventHandler<String>,
) -> Element {
    let t = use_t();
    let mut query = use_signal(String::new);
    let search = use_memo_with(
        (pick == CHOOSE_OTHER, query(), index, scan.clone()),
        |(searching, query, index, scan)| {
            searching.then(|| {
                let own: Vec<String> = scan
                    .items
                    .get(*index)
                    .map(|item| item.choices.iter().map(|c| c.id.clone()).collect())
                    .unwrap_or_default();
                search_import_catalog(&scan.catalog, query, &own)
            })
        },
    );
    let Some(item) = scan.items.get(index) else {
        return rsx! {};
    };
    let options = row_options(&t, item, &pick, &scan);
    let state = import_row_state(item, &pick, &picks, &scan.catalog);
    let detail = [
        Some(t.t(&format!("settingsRecomp.import.launcher.{}", item.launcher))),
        item.bytes.map(|bytes| format_bytes(bytes as i64)),
        Some(match item.version.as_deref().filter(|v| !v.is_empty()) {
            Some(version) => t.tv(
                "settingsRecomp.import.version",
                translate_vars! { "version" => version },
            ),
            None => t.t("settingsRecomp.import.versionUnknown"),
        }),
    ]
    .into_iter()
    .flatten()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(" · ");
    let blocked = item.blocked.as_deref().is_some_and(|why| !why.is_empty());
    rsx! {
        div { class: "settings-row recomp-import__row",
            div { class: "settings-row__text",
                span { class: "settings-row__label", "{item.name}" }
                span { class: "settings-row__desc u-truncate", title: "{item.folder}", "{detail}" }
                span { class: "settings-row__desc u-truncate", title: "{item.folder}", "{item.folder}" }
                if let Some(message) = state.message.filter(|message| !message.is_empty()) {
                    span {
                        class: if state.ok { "settings-row__desc" } else { "settings-row__desc recomp-import__warn" },
                        "{message}"
                    }
                }
                for note in item.notes.iter() {
                    span { key: "{note}", class: "settings-row__desc", "{note}" }
                }
                if let Some(search) = search {
                    div { class: "recomp-import__search",
                        TextField {
                            label: t.tv(
                                "settingsRecomp.import.searchLabel",
                                translate_vars! { "name" => &item.name },
                            ),
                            placeholder: t.t("settingsRecomp.import.searchHint"),
                            focus_key: "{KEY}:search:{item.folder}",
                            value: query(),
                            on_change: move |next: String| query.set(next),
                            clearable: true,
                            auto_focus: true,
                        }
                        if !query.read().trim().is_empty() && search.results.is_empty() {
                            span { class: "settings-row__desc",
                                {t.t("settingsRecomp.import.searchNone")}
                            }
                        }
                        div { class: "recomp-import__results",
                            for c in search.results.iter() {
                                Button {
                                    key: "{c.id}",
                                    focus_key: "{KEY}:result:{item.folder}:{c.id}",
                                    on_press: {
                                        let id = c.id.clone();
                                        move |_| {
                                            query.set(String::new());
                                            on_pick.call(id.clone());
                                        }
                                    },
                                    {choice_label(c)}
                                }
                            }
                        }
                        if search.more {
                            span { class: "settings-row__desc",
                                {t.tv(
                                    "settingsRecomp.import.searchMore",
                                    translate_vars! { "count" => search.results.len() },
                                )}
                            }
                        }
                    }
                }
            }
            div { class: "settings-row__actions",
                if !blocked {
                    SelectField::<String> {
                        variant: SelectFieldVariant::Pill,
                        label: t.tv(
                            "settingsRecomp.import.pickLabel",
                            translate_vars! { "name" => &item.name },
                        ),
                        focus_key: format!("{KEY}:pick:{}", item.folder),
                        value: pick,
                        options,
                        on_change: on_pick,
                    }
                }
            }
        }
    }
}
