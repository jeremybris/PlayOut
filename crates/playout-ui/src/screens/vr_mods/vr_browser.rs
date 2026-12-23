//! The VR mod browser: the port of VrBrowser.tsx.

use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;
use indexmap::IndexMap;
use playout_shared::api::ApiError;
use playout_shared::recomp::{InstalledRecomp, InstalledRecompVerified, RecompCloudState};
use playout_shared::translate_vars;
use playout_shared::vr_mods::{
    InstalledVrMod, InstalledVrModVerified, VrModEntry, VrModProgress, VrModProgressPhase,
    VrModRelease, VrModsView,
};

use super::vr_view::{
    filter_counts, is_quest_mod, is_quest_only_mod, kind_label, mod_action, mod_facts, mod_links,
    progress_worth_showing, shown_mods, site_name, vr_filters, vr_progress_text, vr_sorts,
    ShownModsOptions, VrFilter, VrModAction, VrSort,
};
use crate::api::client::api;
use crate::components::button::{Button, ButtonVariant};
use crate::components::chip::Chip;
use crate::components::modal::{Modal, ModalSize};
use crate::components::select_field::{SelectField, SelectFieldVariant};
use crate::components::spinner::{Spinner, SpinnerSize};
use crate::components::text_field::TextField;
use crate::cx;
use crate::dom::{NodeRef, ScrollBehavior};
use crate::hooks::use_action_handlers::use_action_handlers;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::i18n::{self, use_t, T};
use crate::icons::{
    ArrowBigUp, ArrowDownUp, Check, ChevronDown, Download, ExternalLink, FolderOpen, Glasses,
    History, RefreshCw, RotateCcw, Search, Trash2, TriangleAlert,
};
use crate::input::actions::{ActionHandler, ButtonAction};
use crate::input::focus::{
    does_focusable_exist, get_current_focus_key, set_focus, use_focusable, FocusContext,
    UseFocusableConfig,
};
use crate::lib::format::intl::{js_round, js_trim};
use crate::lib::format::{format_bytes, format_date, DateStyle};
use crate::lib::ipc_error::ipc_error_message;
use crate::lib::log::{create_log, Log};
use crate::react::*;
use crate::rt;
use crate::rt::spawn;
use crate::screens::recomp::markdown::Markdown;
use crate::screens::recomp::recomp_view::{
    release_install_kind, shown_releases, ReleaseInstallKind,
};
use crate::state::ui::{Modal as UiModal, ToastKind, UI_STORE};
use crate::state::vr_mods::{clear_vr_mod_progress, use_vr_mods_store, vr_mod_busy, VR_MODS_STORE};
use crate::store::Shared;

const LOG: Log = create_log("vr-browser");
const FK: &str = "vr-browser";
/// Mods listed at a time; "Show more" adds this many again.
const PAGE: usize = 60;
/// Right-stick scroll of the detail, as a share of its height.
const STICK_SCROLL: f64 = 0.6;

fn key(part: &str) -> String {
    format!("{FK}:{part}")
}

/// The key of one mod's, filter's or release's control.
fn key_of(part: &str, id: &str) -> String {
    format!("{FK}:{part}:{id}")
}

/// The text when there is some: an empty one counts as missing, as it was falsy in the original.
fn given(text: Option<&str>) -> Option<&str> {
    text.filter(|text| !text.is_empty())
}

/// What is read from the core when it is asked for.
#[derive(Clone, PartialEq)]
enum Remote<T> {
    Loading,
    Error { message: String },
    Ready { value: T },
}

fn fail(what: &str, fallback: &str, err: &ApiError) {
    LOG.error(format_args!("{what} failed: {err}"));
    let message = ipc_error_message(err);
    let text = if message.is_empty() {
        fallback
    } else {
        &message
    };
    UI_STORE.toast(text, Some(ToastKind::Error), None);
}

/// A text about the mod `title` (`{title}`).
fn about(text_key: &str, title: &str) -> String {
    i18n::tv(text_key, translate_vars! { "title" => title })
}

/// Whether a download or removal of `id` is queued or running now.
fn busy_now(id: &str) -> bool {
    VR_MODS_STORE.with(|s| vr_mod_busy(s.progress.get(id)))
}

fn download(entry: &VrModEntry, tag: Option<String>) {
    if busy_now(&entry.id) {
        return;
    }
    let id = entry.id.clone();
    // The button turns into a progress line: keep a pad's focus on this mod.
    let current = get_current_focus_key();
    if current.is_some_and(|current| {
        current == key_of("download", &id) || current == key_of("update", &id)
    }) {
        set_focus(&key_of("page", &id));
    }
    let downloading = about("vrMods.toast.downloading", &entry.title);
    let failed = about("vrMods.toast.downloadFailed", &entry.title);
    rt::spawn_detached(async move {
        match api().download_vr_mod(&id, tag.as_deref()).await {
            Ok(()) => {
                UI_STORE.toast(&downloading, None, None);
            }
            Err(err) => fail("downloadVrMod", &failed, &err),
        }
    });
}

fn open_url(url: String) {
    let failed = i18n::t("vrMods.toast.openPageFailed");
    rt::spawn_detached(async move {
        if let Err(err) = api().open_external(&url).await {
            fail("openExternal", &failed, &err);
        }
    });
}

fn open_folder(id: String) {
    let failed = i18n::t("vrMods.toast.openFolderFailed");
    rt::spawn_detached(async move {
        if let Err(err) = api().open_vr_mod_folder(Some(&id)).await {
            fail("openVrModFolder", &failed, &err);
        }
    });
}

/// After a removal the mod's Remove / Open folder buttons (and, under "Downloaded", its row) go away: a pad's focus
/// moves to its Download button, its page, its row, the first row or the search field, whichever is there (as the
/// recompilation page focuses its main button after an uninstall).
fn refocus_removed(id: &str, first_row: Option<&str>) {
    let lost = match get_current_focus_key() {
        None => true,
        Some(current) => {
            current.is_empty()
                || !does_focusable_exist(&current)
                || current == key_of("remove", id)
                || current == key_of("folder", id)
                || current == FK
        }
    };
    if !lost {
        return;
    }
    let target = [
        Some(key_of("download", id)),
        Some(key_of("page", id)),
        Some(key_of("mod", id)),
        given(first_row).map(|row| key_of("mod", row)),
        Some(key("search")),
    ]
    .into_iter()
    .flatten()
    .find(|target| does_focusable_exist(target));
    if let Some(target) = target {
        set_focus(&target);
    }
}

/// What a removal needs of the browser once it resolves: the browser may be closed by then, so this is shared state of
/// its own (as the original's refs were) and not its signals.
#[derive(Default)]
struct AfterRemove {
    /// `refocusAfterRemove`: the mod removed, until the list is read again without it.
    id: RefCell<Option<String>>,
    /// `listRef.current[0]?.id`: the first row of the list shown.
    first_row: RefCell<Option<String>>,
}

fn remove(entry: &VrModEntry, after: Rc<AfterRemove>) {
    if busy_now(&entry.id) {
        return;
    }
    let (id, title) = (entry.id.clone(), entry.title.clone());
    UI_STORE.open_modal(UiModal::Confirm {
        title: about("vrMods.remove.title", &title),
        message: i18n::t("vrMods.remove.message"),
        confirm_label: Some(i18n::t("vrMods.remove.confirm")),
        cancel_label: None,
        danger: Some(true),
        option: None,
        on_confirm: Rc::new(move |_checked| {
            let (id, title, after) = (id.clone(), title.clone(), after.clone());
            rt::spawn_detached(async move {
                if let Err(err) = api().remove_vr_mod(&id).await {
                    fail(
                        "removeVrMod",
                        &about("vrMods.toast.removeFailed", &title),
                        &err,
                    );
                    return;
                }
                clear_vr_mod_progress(&id);
                UI_STORE.toast(
                    &about("vrMods.toast.removed", &title),
                    Some(ToastKind::Success),
                    None,
                );
                // The list may be read again before or after this: refocus now, and again once it is.
                after.id.replace(Some(id.clone()));
                rt::set_timeout(0, move || {
                    let first_row = after.first_row.borrow().clone();
                    refocus_removed(&id, first_row.as_deref());
                });
            });
        }),
    });
}

/// The VR mod browser (Settings › VR › Browse VR mods): every mod on the Flat2VR release list. Search, filters (new
/// mods, updates, tools, profiles, Quest standalone, downloaded), sort, and the chosen mod on the right: its summary,
/// highlights and links, and for a GitHub mod Download / Update / Remove, its releases and README. Downloads are only
/// kept in the VR Mods folder: PlayOut never runs them.
#[component]
pub fn VrBrowser(on_close: EventHandler<()>) -> Element {
    let t = use_t();
    let version = use_vr_mods_store(|s| s.version);
    let progress = use_vr_mods_store(|s| s.progress.clone());
    let mut view = use_signal(|| None::<Shared<VrModsView>>);
    let mut failed = use_signal(|| false);
    let mut query = use_signal(String::new);
    let mut filter = use_signal(VrFilter::default);
    let mut sort = use_signal(VrSort::default);
    let mut shown = use_signal(|| PAGE);
    let mut selected = use_signal(|| None::<String>);

    let load = use_callback(move |_: ()| {
        spawn(async move {
            match api().get_vr_mods().await {
                Ok(next) => {
                    view.set(Some(Shared::new(next)));
                    failed.set(false);
                }
                Err(err) => {
                    LOG.error(format_args!("getVrMods failed: {err}"));
                    failed.set(true);
                }
            }
        });
    });
    // Read again when the core says something changed (a download finished, updates were found).
    use_effect_with(version, move |_| load.call(()));

    let current_view = view();
    let list: Shared<Vec<VrModEntry>> = use_memo_with(
        (current_view.clone(), query(), filter(), sort()),
        |(view, query, filter, sort)| {
            view.as_ref().map_or_else(Shared::default, |view| {
                Shared::new(shown_mods(
                    &view.mods,
                    ShownModsOptions {
                        query,
                        filter: *filter,
                        sort: *sort,
                        installed: &view.installed,
                    },
                ))
            })
        },
    );
    let counts: Shared<IndexMap<VrFilter, usize>> = use_memo_with(current_view.clone(), |view| {
        view.as_ref().map_or_else(Shared::default, |view| {
            Shared::new(filter_counts(&view.mods, &view.installed))
        })
    });
    let shown_count = shown();
    let visible = &list[..shown_count.min(list.len())];
    let current = {
        let selected = selected.read();
        visible
            .iter()
            .find(|m| Some(&m.id) == selected.as_ref())
            .or(visible.first())
            .cloned()
    };

    // Once the list is read, a pad starts on the search field (the modal focused Close while it was loading).
    // PORT-NOTE: the modal's own focus request may still be under way (the engine answers later than the original's,
    // and the list sooner), so this waits for it; a second read of the list meanwhile does not stop it.
    // (A callback, as `load` is: it gives the task this component's scope, which an effect does not have.)
    let focus_search = use_callback(move |_: ()| {
        spawn(async move {
            rt::zero_timeout().await;
            crate::spatial::idle().await;
            let stray = match get_current_focus_key() {
                None => true,
                Some(current) => {
                    current.is_empty()
                        || current == FK
                        || current == key("close")
                        || current == key("retry")
                }
            };
            if stray && does_focusable_exist(&key("search")) {
                set_focus(&key("search"));
            }
        });
    });
    use_effect_with(current_view.is_some(), move |has_view| {
        if *has_view {
            focus_search.call(());
        }
    });

    // "Show more" moves focus to the first row it added.
    let mut focus_row = use_ref(|| None::<String>);
    use_effect_with(shown_count, move |_| {
        let Some(row) = focus_row.take() else {
            return no_cleanup();
        };
        // PORT-NOTE: a parent's effects run before its children's here: the new rows register right after this one.
        let row = key_of("mod", &row);
        let timer = rt::set_timeout(0, move || {
            if does_focusable_exist(&row) {
                set_focus(&row);
            }
        });
        cleanup(move || rt::clear_timeout(timer))
    });

    // After a removal (refocus_removed): tried once the removal resolves and again once the list is read again,
    // whichever comes last.
    let after_remove = use_hook(|| Rc::new(AfterRemove::default()));
    use_effect_with((current_view.clone(), list.clone()), {
        let after = after_remove.clone();
        move |(view, list)| {
            let first_row = list.first().map(|m| m.id.clone());
            after.first_row.replace(first_row.clone());
            let Some(view) = view else {
                return no_cleanup();
            };
            let gone = after
                .id
                .borrow()
                .as_ref()
                .is_some_and(|id| !view.installed.contains_key(id));
            if !gone {
                return no_cleanup();
            }
            let Some(id) = after.id.take() else {
                return no_cleanup();
            };
            let timer = rt::set_timeout(0, move || refocus_removed(&id, first_row.as_deref()));
            cleanup(move || rt::clear_timeout(timer))
        }
    });

    let subtitle = current_view.as_ref().map(|view| {
        [
            t.tv(
                "vrMods.mods",
                translate_vars! { "count" => view.mods.len() },
            ),
            t.tv(
                "vrMods.downloadedCount",
                translate_vars! { "count" => view.installed.len() },
            ),
        ]
        .join(" · ")
    });

    // One Modal for both: it must stay the same one when the list arrives.
    let body = match current_view {
        None => rsx! {
            if failed() {
                div { class: "vr-browser__empty", role: "status",
                    {t.t("vrMods.readFailed")}
                    Button {
                        focus_key: key("retry"),
                        variant: ButtonVariant::Ghost,
                        icon: rsx! { RotateCcw {} },
                        on_press: move |_: ()| load.call(()),
                        {t.t("vrMods.tryAgain")}
                    }
                }
            } else {
                Spinner { label: t.t("vrMods.reading"), class: "vr-browser__spinner" }
            }
        },
        Some(view) => {
            let typed = query();
            let searched = js_trim(&typed);
            let empty_text = || {
                if view.mods.is_empty() {
                    t.t("vrMods.listEmpty")
                } else if searched.is_empty() {
                    t.t("vrMods.noneHere")
                } else {
                    t.tv("vrMods.noMatch", translate_vars! { "query" => searched })
                }
            };
            let more = list.len().saturating_sub(shown_count);
            let next_row = list.get(shown_count).map(|m| m.id.clone());

            rsx! {
                div { class: "vr-browser__bar",
                    TextField {
                        focus_key: key("search"),
                        class: "vr-browser__search",
                        icon: rsx! { Search {} },
                        placeholder: t.t("vrMods.searchPlaceholder"),
                        osk_title: t.t("vrMods.searchTitle"),
                        clearable: true,
                        value: typed.clone(),
                        on_change: move |next: String| {
                            query.set(next);
                            shown.set(PAGE);
                        },
                    }
                    SelectField {
                        focus_key: key("sort"),
                        variant: SelectFieldVariant::Pill,
                        icon: rsx! { ArrowDownUp {} },
                        label: t.t("vrMods.sortBy"),
                        value: sort(),
                        options: vr_sorts(),
                        on_change: move |next: VrSort| {
                            sort.set(next);
                            shown.set(PAGE);
                        },
                    }
                }
                div {
                    class: "vr-browser__filters",
                    role: "group",
                    aria_label: t.t("vrMods.show"),
                    for (f , count) in vr_filters()
                        .into_iter()
                        .map(|f| {
                            let count = counts.get(&f.value).copied().unwrap_or(0);
                            (f, count)
                        })
                    {
                        Button {
                            key: "{f.value}",
                            focus_key: key_of("filter", f.value.as_str()),
                            variant: if filter() == f.value { ButtonVariant::Primary } else { ButtonVariant::Ghost },
                            class: "vr-browser__filter",
                            aria_label: format!("{} ({count})", f.label),
                            on_press: move |_: ()| {
                                filter.set(f.value);
                                shown.set(PAGE);
                            },
                            "{f.label}"
                            span { class: "vr-browser__filter-count", "{count}" }
                        }
                    }
                }
                if list.is_empty() {
                    div { class: "vr-browser__empty", role: "status", {empty_text()} }
                } else {
                    div { class: "vr-browser__split",
                        ModList { preferred: current.as_ref().map(|m| key_of("mod", &m.id)),
                            for entry in visible.iter().cloned() {
                                ModRow {
                                    key: "{entry.id}",
                                    installed: view.installed.contains_key(&entry.id),
                                    update: given(view.updates.get(&entry.id).map(String::as_str)).is_some(),
                                    busy: vr_mod_busy(progress.get(&entry.id)),
                                    selected: current.as_ref().is_some_and(|current| current.id == entry.id),
                                    on_select: {
                                        let id = entry.id.clone();
                                        move |_: ()| {
                                            set_if_changed(&mut selected, Some(id.clone()));
                                        }
                                    },
                                    entry,
                                }
                            }
                            if more > 0 {
                                Button {
                                    focus_key: key("more"),
                                    variant: ButtonVariant::Ghost,
                                    class: "vr-browser__more",
                                    on_press: move |_: ()| {
                                        focus_row.set(next_row.clone());
                                        shown += PAGE;
                                    },
                                    {t.tv("vrMods.showMore", translate_vars! { "count" => more })}
                                }
                            }
                        }
                        // A list of one: the key makes another mod a new detail (its releases and README closed).
                        for entry in current.iter().cloned() {
                            ModDetail {
                                key: "{entry.id}",
                                installed: view.installed.get(&entry.id).cloned(),
                                update: view.updates.get(&entry.id).cloned(),
                                progress: progress.get(&entry.id).cloned(),
                                on_download: {
                                    let entry = entry.clone();
                                    move |tag: Option<String>| download(&entry, tag)
                                },
                                on_open_folder: {
                                    let id = entry.id.clone();
                                    move |_: ()| open_folder(id.clone())
                                },
                                on_remove: {
                                    let (entry, after) = (entry.clone(), after_remove.clone());
                                    move |_: ()| remove(&entry, after.clone())
                                },
                                on_open_url: open_url,
                                entry,
                            }
                        }
                    }
                }
            }
        }
    };

    rsx! {
        Modal {
            size: ModalSize::Panel,
            scrim: true,
            focus_key: FK,
            preferred_child_focus_key: key("search"),
            title: t.t("vrMods.title"),
            subtitle,
            on_close,
            body_class: "vr-browser",
            {body}
        }
    }
}

/// The list as one focus group: coming back to it (D-pad Left) lands on the mod being shown.
#[component]
fn ModList(#[props(!optional)] preferred: Option<String>, children: Element) -> Element {
    let t = use_t();
    let group = use_focusable(UseFocusableConfig {
        focus_key: Some(key("mods")),
        track_children: Some(true),
        save_last_focused_child: Some(false),
        preferred_child_focus_key: preferred,
        ..Default::default()
    });
    rsx! {
        FocusContext { value: group.focus_key,
            div {
                "data-ref": "{group.node}",
                class: "vr-browser__mods",
                role: "listbox",
                aria_label: t.t("vrMods.listLabel"),
                {children}
            }
        }
    }
}

/// One mod in the list: focusing it shows it on the right. `installed`, `update`: whether it is downloaded, and has a
/// newer release.
#[component]
fn ModRow(
    entry: VrModEntry,
    installed: bool,
    update: bool,
    busy: bool,
    selected: bool,
    on_select: EventHandler<()>,
) -> Element {
    let t = use_t();
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(key_of("mod", &entry.id)),
        on_focus: Some(Rc::new(move |_layout, _details| on_select.call(()))),
        on_press: Some(on_select),
        ..Default::default()
    });
    let sub = [
        entry.author.clone(),
        given(entry.date.as_deref()).map_or_else(String::new, |date| {
            format_date(Some(date), Some(DateStyle::Short), None)
        }),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(" · ");
    let mut value = kind_label(entry.kind);
    if !entry.status.is_empty() {
        value.push_str(&format!(" · {}", entry.status));
    }
    if entry.github.is_none() {
        let site = site_name(entry.page.as_deref());
        let site = if site.is_empty() {
            t.t("vrMods.row.noDownloadLink")
        } else {
            site
        };
        value.push_str(&format!(" · {site}"));
    }
    let accent = given(entry.accent.as_deref()).map(|accent| format!("--vr-accent: {accent};"));
    rsx! {
        div {
            "data-ref": "{control.node}",
            class: cx!("vr-browser-mod", selected.then_some("vr-browser-mod--selected")),
            role: "option",
            aria_selected: if selected { "true" } else { "false" },
            ..control.props,
            span { class: "vr-browser-mod__art", aria_hidden: "true", style: accent, Glasses {} }
            span { class: "vr-browser-mod__text",
                span { class: "vr-browser-mod__name", "{entry.title}" }
                span { class: "vr-browser-mod__sub", "{sub}" }
                span { class: "vr-browser-mod__value", "{value}" }
            }
            if installed || busy {
                span { class: "vr-browser-mod__meta",
                    if busy {
                        Spinner { size: SpinnerSize::Sm }
                    }
                    if update && !busy {
                        Chip { accent: true, {t.t("vrMods.row.update")} }
                    }
                    if installed && !busy {
                        Check {
                            class: "vr-browser-mod__check",
                            aria_label: t.t("vrMods.row.downloaded"),
                        }
                    }
                }
            }
        }
    }
}

/// The right column as one focus group, so D-pad Right from the list enters it; the right stick scrolls it.
#[component]
fn DetailPane(label: String, children: Element) -> Element {
    let group = use_focusable(UseFocusableConfig {
        focus_key: Some(key("detail")),
        track_children: Some(true),
        ..Default::default()
    });
    rsx! {
        FocusContext { value: group.focus_key,
            section {
                "data-ref": "{group.node}",
                class: "vr-browser__detail",
                aria_label: "{label}",
                ScrollKeys { scroll_node: group.node }
                {children}
            }
        }
    }
}

/// The right stick scrolls the detail (the summary, README and notes are text the D-pad cannot reach).
#[component]
fn ScrollKeys(scroll_node: NodeRef) -> Element {
    let scroll = move |direction: f64| -> ActionHandler {
        Rc::new(move |_action, _source| {
            rt::spawn_detached(async move {
                if let Some(metrics) = scroll_node.metrics().await {
                    let top = direction * metrics.client_height * STICK_SCROLL;
                    scroll_node.scroll_by(0.0, top, ScrollBehavior::Smooth);
                }
            });
            true
        })
    };
    use_action_handlers(
        [
            (ButtonAction::RsUp, scroll(-1.0)),
            (ButtonAction::RsDown, scroll(1.0)),
        ]
        .into_iter()
        .collect(),
        None,
    );
    rsx! {}
}

/// `on_download`: the release to download, None = the newest.
#[component]
fn ModDetail(
    entry: VrModEntry,
    #[props(!optional)] installed: Option<InstalledVrMod>,
    #[props(!optional)] update: Option<String>,
    #[props(!optional)] progress: Option<VrModProgress>,
    on_download: EventHandler<Option<String>>,
    on_open_folder: EventHandler<()>,
    on_remove: EventHandler<()>,
    on_open_url: EventHandler<String>,
) -> Element {
    let t = use_t();
    let update = update.filter(|update| !update.is_empty());
    let busy = vr_mod_busy(progress.as_ref());
    let action = mod_action(&entry, installed.as_ref(), update.as_deref(), busy);
    let links = mod_links(&entry);
    let site = site_name(entry.page.as_deref());
    let page = given(entry.page.as_deref()).map(str::to_string);
    let is_installed = installed.is_some();
    let sub = [
        given(Some(&entry.author))
            .map(|author| t.tv("vrMods.detail.by", translate_vars! { "author" => author })),
        given(entry.date.as_deref())
            .map(|date| format_date(Some(date), Some(DateStyle::Medium), None)),
    ]
    .into_iter()
    .flatten()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(" · ");
    let page_label = if action != VrModAction::Page {
        t.t("vrMods.detail.projectPage")
    } else if site.is_empty() {
        t.t("vrMods.detail.openPage")
    } else {
        t.tv(
            "vrMods.detail.openPageOn",
            translate_vars! { "site" => &site },
        )
    };
    let note = if entry.github.is_some() {
        if is_quest_only_mod(&entry) && !is_installed {
            t.t("vrMods.detail.questOnly")
        } else if is_quest_mod(&entry) {
            t.t("vrMods.detail.savedHereQuest")
        } else {
            t.t("vrMods.detail.savedHere")
        }
    } else if page.is_none() {
        t.t("vrMods.detail.noLink")
    } else if site.is_empty() {
        t.t("vrMods.detail.notOnGithub")
    } else {
        t.tv(
            "vrMods.detail.notOnGithubSite",
            translate_vars! { "site" => &site },
        )
    };
    let worth_showing = progress
        .as_ref()
        .filter(|_| progress_worth_showing(progress.as_ref(), busy));
    rsx! {
        DetailPane { label: entry.title.clone(),
            header { class: "vr-browser__detail-head",
                div { class: "u-grow",
                    h3 { class: "vr-browser__detail-title", "{entry.title}" }
                    p { class: "vr-browser__detail-sub", "{sub}" }
                }
            }

            article { class: "vr-browser-entry",
                div { class: "vr-browser-entry__chips",
                    Chip { accent: true, {kind_label(entry.kind)} }
                    if is_installed {
                        Chip { icon: rsx! { Check {} }, {t.t("vrMods.detail.downloaded")} }
                    }
                    if let Some(update) = update.as_ref().filter(|_| !busy) {
                        Chip { accent: true,
                            {t.tv("vrMods.detail.available", translate_vars! { "version" => update })}
                        }
                    }
                    if entry.outside {
                        Chip { {t.t("vrMods.detail.outside")} }
                    }
                    // PORT-NOTE: the text alone was the key here and below. The list may repeat one: React only warned
                    // about equal keys, Dioxus panics on them (debug builds), so the index goes with it.
                    for (i , tag) in entry.tags.iter().take(8).enumerate() {
                        Chip { key: "{i}:{tag}", "{tag}" }
                    }
                }
                if !entry.summary.is_empty() {
                    p { class: "vr-browser-entry__blurb", "{entry.summary}" }
                }
                if !entry.highlights.is_empty() {
                    ul { class: "vr-browser-entry__highlights",
                        for (i , highlight) in entry.highlights.iter().enumerate() {
                            li { key: "{i}:{highlight}", "{highlight}" }
                        }
                    }
                }
                p { class: "vr-browser-entry__facts",
                    {mod_facts(&entry, installed.as_ref()).join(" · ")}
                }
                if let Some(progress) = worth_showing {
                    ProgressStatus { progress: progress.clone(), busy }
                }
                div { class: "vr-browser-entry__actions",
                    if action == VrModAction::Download {
                        Button {
                            focus_key: key_of("download", &entry.id),
                            variant: ButtonVariant::Primary,
                            icon: rsx! { Download {} },
                            on_press: move |_: ()| on_download.call(None),
                            {t.t("vrMods.detail.download")}
                        }
                    } else if action == VrModAction::Update {
                        Button {
                            focus_key: key_of("update", &entry.id),
                            variant: ButtonVariant::Primary,
                            icon: rsx! { ArrowBigUp {} },
                            on_press: move |_: ()| on_download.call(None),
                            {
                                t.tv(
                                    "vrMods.detail.updateTo",
                                    translate_vars! { "version" => update.as_deref().unwrap_or_default() },
                                )
                            }
                        }
                    }
                    if is_installed {
                        Button {
                            focus_key: key_of("folder", &entry.id),
                            icon: rsx! { FolderOpen {} },
                            on_press: on_open_folder,
                            {t.t("vrMods.detail.openFolder")}
                        }
                    }
                    if let Some(page) = page {
                        Button {
                            focus_key: key_of("page", &entry.id),
                            variant: if action == VrModAction::Page { ButtonVariant::Primary } else { ButtonVariant::Secondary },
                            icon: rsx! { ExternalLink {} },
                            on_press: move |_: ()| on_open_url.call(page.clone()),
                            "{page_label}"
                        }
                    }
                    if is_installed {
                        Button {
                            focus_key: key_of("remove", &entry.id),
                            variant: ButtonVariant::Ghost,
                            icon: rsx! { Trash2 {} },
                            on_press: on_remove,
                            aria_disabled: busy,
                            {t.t("vrMods.detail.remove")}
                        }
                    }
                }
                if !links.is_empty() {
                    div { class: "vr-browser-entry__links",
                        for link in links {
                            Button {
                                key: "{link.id}",
                                focus_key: format!("{FK}:link:{}:{}", entry.id, link.id),
                                variant: ButtonVariant::Ghost,
                                icon: rsx! { ExternalLink {} },
                                on_press: move |_: ()| on_open_url.call(link.url.clone()),
                                "{link.label}"
                            }
                        }
                    }
                }
                p { class: "vr-browser__note", "{note}" }
            }

            if entry.github.is_some() {
                ReleasesSection {
                    entry: entry.clone(),
                    installed,
                    busy,
                    on_download: move |tag: String| on_download.call(Some(tag)),
                }
                ReadmeSection { entry }
            }
        }
    }
}

/// The detail's status line: a running download or removal, or how the last one went wrong.
///
/// PORT-NOTE: part of ModDetail's JSX in the original.
#[component]
fn ProgressStatus(progress: VrModProgress, busy: bool) -> Element {
    let failed = progress.phase == VrModProgressPhase::Failed;
    let downloading = progress.phase == VrModProgressPhase::Downloading;
    let percent = js_round(progress.progress.unwrap_or(0.0) * 100.0);
    let warning = given(progress.warning.as_deref());
    rsx! {
        div { class: "vr-browser-entry__status", aria_live: "polite",
            span {
                class: cx!(
                    "vr-browser-entry__progress", failed.then_some("vr-browser-entry__error")
                ),
                if busy {
                    Spinner { size: SpinnerSize::Sm }
                }
                " {vr_progress_text(&progress)}"
            }
            if busy {
                span {
                    class: cx!(
                        "update-progress", (!downloading).then_some("update-progress--indeterminate")
                    ),
                    style: "--p: {percent};",
                }
            }
            if let Some(warning) = warning {
                span { class: "vr-browser-entry__warn",
                    TriangleAlert { aria_hidden: "true" }
                    "{warning}"
                }
            }
        }
    }
}

fn repo_url(entry: &VrModEntry) -> String {
    match &entry.github {
        Some(github) => format!("https://github.com/{}/{}", github.owner, github.repo),
        None => entry.page.clone().unwrap_or_default(),
    }
}

/// A downloaded mod as the Recompilation page's release_install_kind takes it.
///
/// PORT-NOTE: the original passed the mod itself (`Pick<InstalledRecomp, 'tag' | 'installedAt' | 'updatedAt'>`); the
/// other fields are not read.
fn as_installed_recomp(installed: &InstalledVrMod) -> InstalledRecomp {
    let size = |bytes: i64| u64::try_from(bytes).unwrap_or(0);
    InstalledRecomp {
        id: installed.id.clone(),
        dir: installed.dir.clone(),
        tag: installed.tag.clone(),
        published_at: installed.published_at.clone(),
        asset: installed.asset.clone(),
        download_bytes: size(installed.download_bytes),
        disk_bytes: installed.disk_bytes.map(size),
        sha256: installed.sha256.clone(),
        verified: match installed.verified {
            InstalledVrModVerified::Github => InstalledRecompVerified::Github,
            InstalledVrModVerified::Unverified => InstalledRecompVerified::Unverified,
        },
        exe: None,
        exe_chosen: None,
        auto_exe: None,
        exe_identified: None,
        image_ask_after: None,
        installed_at: installed.installed_at.clone(),
        updated_at: installed.updated_at.clone(),
        release_files: Vec::new(),
        auto_update: false,
        game_files: IndexMap::new(),
        save_paths: Vec::new(),
        save_source: None,
        save_suggestions: None,
        save_copy_folder: None,
        old_copy_adopted: None,
        cloud: RecompCloudState {
            enabled: false,
            synced_hash: None,
            local_hash: None,
            synced_at: None,
            pending: false,
            error: None,
            conflict: None,
            fresh_start: None,
        },
        prev_tag: None,
        pinned_tag: None,
        imported: None,
    }
}

/// The chevron of a button that opens something below it.
fn chevron(open: bool) -> Element {
    rsx! {
        ChevronDown { class: cx!("recomp__chevron", open.then_some("recomp__chevron--open")) }
    }
}

/// The mod's GitHub releases, read when opened (GitHub allows 60 anonymous calls an hour, so moving through the list
/// never asks it).
#[component]
fn ReleasesSection(
    entry: VrModEntry,
    #[props(!optional)] installed: Option<InstalledVrMod>,
    busy: bool,
    on_download: EventHandler<String>,
) -> Element {
    let t = use_t();
    let mut open = use_signal(|| false);
    let mut releases = use_signal(|| None::<Remote<Shared<Vec<VrModRelease>>>>);
    // The task is the component's own: it ends with it (`mounted` in the original).
    let fetch_releases = use_callback({
        let id = entry.id.clone();
        move |_: ()| {
            releases.set(Some(Remote::Loading));
            let id = id.clone();
            spawn(async move {
                match api().get_vr_mod_releases(&id).await {
                    Ok(list) => releases.set(Some(Remote::Ready {
                        value: Shared::new(list),
                    })),
                    Err(err) => {
                        LOG.warn(format_args!("getVrModReleases failed: {err}"));
                        releases.set(Some(Remote::Error {
                            message: ipc_error_message(&err),
                        }));
                    }
                }
            });
        }
    });

    let is_open = open();
    let body = match releases().filter(|_| is_open) {
        None => None,
        Some(Remote::Loading) => Some(rsx! {
            Spinner { size: SpinnerSize::Sm, label: t.t("vrMods.releases.asking") }
        }),
        Some(Remote::Error { message }) => {
            let message = if message.is_empty() {
                t.t("vrMods.releases.unreachable")
            } else {
                message
            };
            Some(rsx! {
                div { class: "vr-browser-entry__actions",
                    p { class: "vr-browser__note", "{message}" }
                    Button {
                        focus_key: key("releases-retry"),
                        icon: rsx! { RefreshCw {} },
                        on_press: move |_: ()| fetch_releases.call(()),
                        {t.t("vrMods.tryAgain")}
                    }
                }
            })
        }
        Some(Remote::Ready { value: all }) => {
            let list = shown_releases(&all, None);
            Some(if list.is_empty() {
                rsx! {
                    p { class: "vr-browser__note", {t.t("vrMods.releases.none")} }
                }
            } else {
                let as_recomp = installed.as_ref().map(as_installed_recomp);
                let repo = repo_url(&entry);
                rsx! {
                    div { class: "recomp-releases",
                        for release in list {
                            ReleaseRow {
                                key: "{release.tag}",
                                installed_tag: installed.as_ref().map(|installed| installed.tag.clone()),
                                label: download_label(
                                    release_install_kind(&release, &all, as_recomp.as_ref()),
                                    &t,
                                ),
                                busy,
                                repo: repo.clone(),
                                on_download: {
                                    let tag = release.tag.clone();
                                    move |_: ()| on_download.call(tag.clone())
                                },
                                release,
                            }
                        }
                    }
                }
            })
        }
    };

    rsx! {
        section { class: "vr-browser__section", aria_label: t.t("vrMods.releases.label"),
            Button {
                focus_key: key("releases"),
                variant: ButtonVariant::Ghost,
                icon: rsx! { History {} },
                icon_right: chevron(is_open),
                on_press: move |_: ()| {
                    let was_open = open();
                    let unread = matches!(&*releases.peek(), None | Some(Remote::Error { .. }));
                    if !was_open && unread {
                        fetch_releases.call(());
                    }
                    open.set(!was_open);
                },
                {t.t(if is_open { "vrMods.releases.hide" } else { "vrMods.releases.show" })}
            }
            {body}
        }
    }
}

/// A release's button: the Recompilation page's words, but VR mods are downloaded, never installed.
fn download_label(kind: ReleaseInstallKind, t: &T) -> String {
    match kind {
        ReleaseInstallKind::Update => t.t("vrMods.releases.update"),
        ReleaseInstallKind::Back => t.t("vrMods.releases.back"),
        ReleaseInstallKind::Install => t.t("vrMods.releases.download"),
    }
}

#[component]
fn ReleaseRow(
    release: VrModRelease,
    #[props(!optional)] installed_tag: Option<String>,
    label: String,
    busy: bool,
    repo: String,
    on_download: EventHandler<()>,
) -> Element {
    let t = use_t();
    let mut open = use_signal(|| false);
    let is_open = open();
    let current = installed_tag.as_ref() == Some(&release.tag);
    let notes = js_trim(&release.notes).to_string();
    let has_notes = !notes.is_empty();
    let name = given(Some(&release.name)).filter(|name| *name != release.tag);
    let meta = [
        format_date(
            release.published_at.as_deref(),
            Some(DateStyle::Medium),
            None,
        ),
        match &release.asset {
            Some(asset) => format!(
                "{} · {}",
                asset.name,
                format_bytes(i64::try_from(asset.size).unwrap_or(i64::MAX))
            ),
            None => t.t("vrMods.releases.noFile"),
        },
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(" · ");
    rsx! {
        div { class: cx!("recomp-release", current.then_some("recomp-release--current")),
            div { class: "recomp-release__head",
                div { class: "recomp-release__text",
                    span { class: "recomp-release__tag",
                        "{release.tag}"
                        if let Some(name) = name {
                            span { class: "recomp-release__name", " · {name}" }
                        }
                    }
                    span { class: "recomp-release__meta",
                        "{meta}"
                        if release.prerelease {
                            Chip { {t.t("vrMods.releases.prerelease")} }
                        }
                        if current {
                            Chip { accent: true, {t.t("vrMods.releases.downloaded")} }
                        }
                    }
                }
                div { class: "recomp-release__actions",
                    if has_notes {
                        Button {
                            focus_key: key_of("release-notes", &release.tag),
                            variant: ButtonVariant::Ghost,
                            icon_right: chevron(is_open),
                            on_press: move |_: ()| open.toggle(),
                            {t.t(if is_open { "vrMods.releases.hideNotes" } else { "vrMods.releases.notes" })}
                        }
                    }
                    if !current && release.asset.is_some() {
                        Button {
                            focus_key: key_of("release", &release.tag),
                            icon: rsx! { Download {} },
                            disabled: busy,
                            on_press: on_download,
                            "{label}"
                        }
                    }
                }
            }
            if is_open && has_notes {
                Markdown { class: "recomp-release__notes", text: notes, base_url: repo }
            }
        }
    }
}

#[component]
fn ReadmeSection(entry: VrModEntry) -> Element {
    let t = use_t();
    let mut open = use_signal(|| false);
    let mut readme = use_signal(|| None::<Remote<Shared<String>>>);
    let fetch_readme = {
        let id = entry.id.clone();
        move || {
            readme.set(Some(Remote::Loading));
            let id = id.clone();
            // The task is the component's own: it ends with it (`mounted` in the original).
            spawn(async move {
                match api().get_vr_mod_readme(&id).await {
                    Ok(text) => readme.set(Some(Remote::Ready {
                        value: Shared::new(text),
                    })),
                    Err(err) => {
                        LOG.warn(format_args!("getVrModReadme failed: {err}"));
                        readme.set(Some(Remote::Error {
                            message: ipc_error_message(&err),
                        }));
                    }
                }
            });
        }
    };

    let is_open = open();
    let body = readme().filter(|_| is_open).map(|readme| match readme {
        Remote::Loading => rsx! {
            Spinner { size: SpinnerSize::Sm, label: t.t("vrMods.readme.reading") }
        },
        Remote::Ready { value } if !js_trim(&value).is_empty() => rsx! {
            Markdown {
                class: "recomp-readme",
                text: value.to_string(),
                base_url: repo_url(&entry),
            }
        },
        Remote::Error { .. } | Remote::Ready { .. } => rsx! {
            p { class: "vr-browser__note", {t.t("vrMods.readme.none")} }
        },
    });

    rsx! {
        section { class: "vr-browser__section", aria_label: "README",
            Button {
                focus_key: key("readme"),
                variant: ButtonVariant::Ghost,
                icon_right: chevron(is_open),
                on_press: move |_: ()| {
                    let was_open = open();
                    let unread = matches!(&*readme.peek(), None | Some(Remote::Error { .. }));
                    if !was_open && unread {
                        let mut fetch_readme = fetch_readme.clone();
                        fetch_readme();
                    }
                    open.set(!was_open);
                },
                {t.t(if is_open { "vrMods.readme.hide" } else { "vrMods.readme.show" })}
            }
            {body}
        }
    }
}
