//! The recompilation browser: the port of RecompBrowser.tsx.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use dioxus::prelude::*;
use icu_list::options::ListFormatterOptions;
use icu_list::ListFormatter;
use icu_locale_core::{locale, Locale};
use playout_shared::api::ApiError;
use playout_shared::recomp::{
    RecompBrowseEntry, RecompBrowseSort, RecompBrowseTitle, RecompBrowseView, RecompProgress,
    RecompTagKind,
};
use playout_shared::translate_vars;

use super::browse_view::{
    added_mark, added_mark_text, browse_filters, browse_sorts, favorite_titles,
    remove_added_message, search_titles, sort_titles, title_index_of, to_locale_string,
    RecompBrowseFilter,
};
use super::recomp_add_dialog::{AddedHandler, RecompAddDialog};
use super::recomp_versions::use_alive;
use crate::api::client::api;
use crate::assets::media_url;
use crate::components::button::{Button, ButtonVariant};
use crate::components::chip::Chip;
use crate::components::icon_button::{IconButton, IconButtonSize, IconButtonVariant};
use crate::components::modal::{Modal, ModalSize};
use crate::components::select_field::{SelectField, SelectFieldVariant};
use crate::components::spinner::{Spinner, SpinnerSize};
use crate::components::text_field::TextField;
use crate::cx;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::i18n::{self, use_language, use_t, T};
use crate::icons::{
    ArrowBigUp, ArrowDownUp, Check, Download, ExternalLink, Gamepad2, Heart, LibraryBig,
    ListFilter, Plus, RotateCcw, Search, Sparkles, Star, Trash2, UserPlus,
};
use crate::input::focus::{
    does_focusable_exist, get_current_focus_key, set_focus, use_focusable, FocusContext,
    UseFocusableConfig,
};
use crate::lib::format::intl::js_trim;
use crate::lib::format::{format_bytes, format_date, DateStyle};
use crate::lib::ipc_error::ipc_error_message;
use crate::lib::log::{create_log, Log};
use crate::react::*;
use crate::rt;
use crate::screens::settings::sections::recomp_text::{catalog_source_name, progress_text};
use crate::state::library::LIBRARY_STORE;
use crate::state::recomp::{recomp_busy, use_recomp_store, RECOMP_STORE};
use crate::state::ui::{ConfirmOption, Modal as UiModal, ToastKind, UI_STORE};
use crate::store::Shared;

const LOG: Log = create_log("recomp-browser");
const FK: &str = "recomp-browser";
/// Games listed at a time; "Show more" adds this many again.
const PAGE: usize = 60;

fn key(part: &str) -> String {
    format!("{FK}:{part}")
}

/// The key of one game's or recompilation's control.
fn key_of(part: &str, id: &str) -> String {
    format!("{FK}:{part}:{id}")
}

fn toast_error(text: &str) {
    UI_STORE.toast(text, Some(ToastKind::Error), None);
}

/// An error toast about the recompilation `name` (`{name}`, `{error}`).
fn toast_failure(text_key: &str, name: &str, err: &ApiError) {
    let message = ipc_error_message(err);
    let error = if message.is_empty() {
        i18n::t("recomp.browser.unknownError")
    } else {
        message
    };
    toast_error(&i18n::tv(
        text_key,
        translate_vars! { "name" => name, "error" => error },
    ));
}

fn toast_about(text_key: &str, name: &str) {
    UI_STORE.toast(
        &i18n::tv(text_key, translate_vars! { "name" => name }),
        None,
        None,
    );
}

/// Whether an install / update of `id` is queued or running now.
fn busy_now(id: &str) -> bool {
    RECOMP_STORE.with(|s| recomp_busy(s.progress.get(id)))
}

/// `new Intl.ListFormat(language, { type: 'conjunction' })`: "A and B" in the language shown.
fn list_text(language: &str, items: &[String]) -> String {
    let locale = Locale::try_from_str(language).unwrap_or(locale!("en"));
    match ListFormatter::try_new_and((&locale).into(), ListFormatterOptions::default()) {
        Ok(formatter) => formatter.format(items.iter()).to_string(),
        Err(_) => items.join(", "),
    }
}

/// The favourites there when the browser opened (or the sort or search changed).
#[derive(Clone, Debug, Default)]
struct Favorites {
    /// The titles that hold one.
    keys: HashSet<String>,
    ids: HashSet<String>,
}

fn favorites_of(view: &RecompBrowseView) -> Favorites {
    let mut favorites = Favorites::default();
    for title in &view.titles {
        for entry in title.entries.iter().filter(|e| e.favorite) {
            favorites.keys.insert(title.key.clone());
            favorites.ids.insert(entry.id.clone());
        }
    }
    favorites
}

fn install(e: RecompBrowseEntry) {
    if busy_now(&e.id) {
        return;
    }
    // Listed only because someone added it: nobody virus-scanned it, said before the first install.
    if e.unscanned == Some(true) && !e.installed {
        UI_STORE.open_modal(UiModal::Confirm {
            title: i18n::tv(
                "recomp.browser.unscannedTitle",
                translate_vars! { "name" => &e.name },
            ),
            message: i18n::tv(
                "recomp.browser.unscannedMessage",
                translate_vars! { "repo" => &e.repo },
            ),
            confirm_label: Some(i18n::t("recomp.browser.unscannedConfirm")),
            cancel_label: None,
            danger: None,
            option: None,
            on_confirm: Rc::new(move |_checked| start_install(&e)),
        });
        return;
    }
    start_install(&e);
}

fn start_install(e: &RecompBrowseEntry) {
    if busy_now(&e.id) {
        return;
    }
    // Install turns into a progress line: keep a pad's focus on this recompilation's card.
    if get_current_focus_key().as_deref() == Some(&key_of("install", &e.id)) {
        set_focus(&key_of("repo", &e.id));
    }
    let (id, name) = (e.id.clone(), e.name.clone());
    rt::spawn_detached(async move {
        if let Err(err) = api().install_recomp(&id, None).await {
            LOG.error(format_args!("installRecomp failed: {err}"));
            toast_failure("recomp.browser.installFailed", &name, &err);
        }
    });
    toast_about("recomp.browser.installing", &e.name);
}

fn open_repo(e: RecompBrowseEntry) {
    rt::spawn_detached(async move {
        if let Err(err) = api().open_external(&e.repo_url).await {
            LOG.error(format_args!("openExternal failed: {err}"));
            toast_error(&i18n::t("recomp.browser.openRepoFailed"));
        }
    });
}

/// The recompilation browser (Settings › Recompilations › Browse recompilations): every recompilation in the
/// decomp-buddy and RecompLauncher catalogs, by game. Search, sort (recently added, recently updated, GitHub stars),
/// and a game's recompilations side by side with Install, its GitHub page and the game's own Recompilation page. Add
/// (RecompAddDialog) puts a GitHub repository in the browser: "Added by you" at once, sent for approval by the core.
#[component]
pub fn RecompBrowser(on_close: EventHandler<()>) -> Element {
    let t = use_t();
    let language = use_language();
    let version = use_recomp_store(|s| s.version);
    let progress = use_recomp_store(|s| s.progress.clone());
    let mut view = use_signal(|| None::<Shared<RecompBrowseView>>);
    let mut failed = use_signal(|| false);
    let mut query = use_signal(String::new);
    let mut sort = use_signal(|| RecompBrowseSort::Added);
    let mut shown = use_signal(|| PAGE);
    let mut selected = use_signal(|| None::<String>);
    let mut adding = use_signal(|| false);
    // A recompilation to show once the list has it (just added, or Show it).
    let mut reveal = use_signal(|| None::<String>);
    let alive = use_alive();

    let load = use_callback({
        let alive = alive.clone();
        move |_: ()| {
            let alive = alive.clone();
            rt::spawn_detached(async move {
                let answer = api().browse_recomps().await;
                match answer {
                    Ok(next) if alive.get() => {
                        view.set(Some(Shared::new(next)));
                        failed.set(false);
                    }
                    Ok(_) => {}
                    Err(err) => {
                        LOG.error(format_args!("browseRecomps failed: {err}"));
                        alive.set(failed, true);
                    }
                }
            });
        }
    });
    // Read again when the core says something changed (an install finished, the catalog was checked).
    use_effect_with(version, move |_| load.call(()));

    // Games with a favourited recompilation come first, in the chosen order; then the rest. The favourites are the ones
    // there when the browser opened (or the sort or search changed): a heart pressed now does not move the game away
    // from under the focus.
    // Favorites (the filter) lists only those, from the same snapshot.
    // PORT-NOTE: the snapshot was state set during a render; here it is a ref filled by the render that finds it empty
    // (whatever empties it also changes a signal, so that render comes).
    let mut filter = use_signal(|| RecompBrowseFilter::All);
    let mut favorites = use_ref(|| None::<Shared<Favorites>>);
    let current_view = view();
    if let Some(view) = &current_view {
        if favorites.read().is_none() {
            favorites.set(Some(Shared::new(favorites_of(view))));
        }
    }
    let list: Shared<Vec<RecompBrowseTitle>> = use_memo_with(
        (
            current_view.clone(),
            query(),
            sort(),
            filter(),
            favorites.cloned(),
        ),
        |(view, query, sort, filter, favorites)| {
            let (Some(view), Some(favorites)) = (view, favorites) else {
                return Shared::default();
            };
            if *filter == RecompBrowseFilter::Favorites {
                let titles = favorite_titles(&view.titles, &favorites.ids);
                return Shared::new(sort_titles(&search_titles(&titles, query), *sort));
            }
            let sorted = sort_titles(&search_titles(&view.titles, query), *sort);
            let (mut first, rest): (Vec<_>, Vec<_>) = sorted
                .into_iter()
                .partition(|title| favorites.keys.contains(&title.key));
            first.extend(rest);
            Shared::new(first)
        },
    );

    // Show a recompilation (just added, or Show it) once the list has it: its game selected, the list long enough to
    // hold it, and a pad's focus on its row.
    // PORT-NOTE: the original set this state during the render that found it; a signal is written after it.
    let mut revealed = use_signal(|| None::<(String, u32)>);
    use_effect_with((reveal(), list.clone()), move |(id, list)| {
        let Some(at) = id.as_ref().and_then(|id| title_index_of(list, id)) else {
            return;
        };
        reveal.set(None);
        selected.set(Some(at.key.clone()));
        if at.index >= *shown.peek() {
            shown.set(at.index + 1);
        }
        let n = revealed.peek().as_ref().map_or(0, |(_, n)| *n);
        revealed.set(Some((at.key, n + 1)));
    });
    use_effect_with(revealed(), move |revealed| {
        let Some((title_key, _)) = revealed else {
            return no_cleanup();
        };
        let row = key_of("title", title_key);
        let timer = rt::set_timeout(0, move || {
            if does_focusable_exist(&row) {
                set_focus(&row);
            }
        });
        cleanup(move || rt::clear_timeout(timer))
    });
    let show_entry = use_callback(move |id: String| {
        query.set(String::new());
        filter.set(RecompBrowseFilter::All);
        favorites.set(None);
        reveal.set(Some(id));
    });
    let on_added = use_hook(|| {
        let alive = alive.clone();
        AddedHandler::new(move |id| {
            if alive.get() {
                load.call(());
                show_entry.call(id);
            }
        })
    });

    // The game shown on the right is always one of the listed rows.
    let shown_count = shown();
    let visible = &list[..shown_count.min(list.len())];
    let current = {
        let selected = selected.read();
        visible
            .iter()
            .find(|title| Some(&title.key) == selected.as_ref())
            .or(visible.first())
            .cloned()
    };
    let entry_count: usize = current_view
        .as_ref()
        .map_or(0, |view| view.titles.iter().map(|t| t.entries.len()).sum());

    // Once the catalogs are read, a pad starts on the search field (the modal focused Close while it was loading).
    // PORT-NOTE: the modal's own focus request may still be under way (the engine answers later than the original's,
    // and the catalogs sooner), so this waits for it; a second read of the catalogs meanwhile does not stop it.
    let has_view = current_view.is_some();
    use_effect_with(has_view, move |has_view| {
        if !*has_view {
            return;
        }
        // Detached: a closed browser has no search field to focus any more.
        rt::spawn_detached(async move {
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

    // "Show more" moves focus to the first row it added (the button moves down, or goes on the last page).
    let mut focus_row = use_ref(|| None::<String>);
    use_effect_with(shown_count, move |_| {
        let Some(row) = focus_row.take() else {
            return no_cleanup();
        };
        // PORT-NOTE: a parent's effects run before its children's here: the new rows register right after this one.
        let row = key_of("title", &row);
        let timer = rt::set_timeout(0, move || {
            if does_focusable_exist(&row) {
                set_focus(&row);
            }
        });
        cleanup(move || rt::clear_timeout(timer))
    });

    // Favourite: this recompilation only (not its game); its own library card, when it has one, follows.
    // The heart changes at once; the core's 'recomp:changed' re-reads the list once it is saved (a second read here
    // made every press wait on two).
    let set_entry_favorite = use_callback(move |(id, favorite): (String, bool)| {
        let Some(before) = view.peek().clone() else {
            return;
        };
        view.set(Some(before.updated(|view| {
            for entry in view.titles.iter_mut().flat_map(|t| t.entries.iter_mut()) {
                if entry.id == id {
                    entry.favorite = favorite;
                }
            }
        })));
    });
    let toggle_favorite = use_callback({
        let alive = alive.clone();
        move |e: RecompBrowseEntry| {
            let favorite = !e.favorite;
            set_entry_favorite.call((e.id.clone(), favorite));
            let alive = alive.clone();
            rt::spawn_detached(async move {
                if let Err(err) = api().set_recomp_favorite(&e.id, favorite).await {
                    LOG.error(format_args!("setRecompFavorite failed: {err}"));
                    if alive.get() {
                        set_entry_favorite.call((e.id, !favorite));
                    }
                    toast_error(&i18n::t("recomp.browser.favouriteFailed"));
                }
            });
        }
    });
    // Add to library: the recompilation's own card, not installed (whatever else is in the library).
    let toggle_library = use_callback({
        let alive = alive.clone();
        move |e: RecompBrowseEntry| {
            let alive = alive.clone();
            if let Some(game_id) = e.library_game_id.clone().filter(|id| !id.is_empty()) {
                // Only a card whose recompilation is not installed (an installed one is deleted from its page): asked
                // first.
                UI_STORE.open_modal(UiModal::Confirm {
                    title: i18n::t("recomp.browser.removeTitle"),
                    message: i18n::tv(
                        "recomp.browser.removeMessage",
                        translate_vars! { "name" => &e.name },
                    ),
                    confirm_label: Some(i18n::t("recomp.browser.removeConfirm")),
                    cancel_label: None,
                    danger: Some(true),
                    option: None,
                    on_confirm: Rc::new(move |_checked| {
                        let (alive, game_id, name) =
                            (alive.clone(), game_id.clone(), e.name.clone());
                        rt::spawn_detached(async move {
                            match api().remove_game(&game_id).await {
                                Ok(()) => {
                                    LIBRARY_STORE.remove_game(&game_id);
                                    toast_about("recomp.browser.removed", &name);
                                    if alive.get() {
                                        load.call(());
                                    }
                                }
                                Err(err) => {
                                    LOG.error(format_args!("removeGame failed: {err}"));
                                    toast_error(&i18n::t("recomp.browser.removeFailed"));
                                }
                            }
                        });
                    }),
                });
                return;
            }
            rt::spawn_detached(async move {
                match api().add_recomp_to_library(&e.id).await {
                    Ok(_) => {
                        toast_about("recomp.browser.added", &e.name);
                        if alive.get() {
                            load.call(());
                        }
                    }
                    Err(err) => {
                        LOG.error(format_args!("addRecompToLibrary failed: {err}"));
                        toast_failure("recomp.browser.addFailed", &e.name, &err);
                    }
                }
            });
        }
    });
    // Remove: a recompilation added on this PC leaves the browser (a waiting suggestion is not sent); an installed one
    // may go to the Recycle Bin too, or stay installed.
    let remove_added = use_callback(move |e: RecompBrowseEntry| {
        let alive = alive.clone();
        UI_STORE.open_modal(UiModal::Confirm {
            title: i18n::t("recomp.browser.removeAddedTitle"),
            message: remove_added_message(&e),
            confirm_label: Some(i18n::t("recomp.browser.removeAddedConfirm")),
            cancel_label: None,
            danger: Some(true),
            option: e.installed.then(|| ConfirmOption {
                label: i18n::t("recomp.browser.removeAddedUninstall"),
                description: Some(i18n::t("recomp.browser.removeAddedUninstallHint")),
                checked: false,
            }),
            on_confirm: Rc::new(move |uninstall| {
                let uninstall = e.installed && uninstall;
                let (alive, id, name) = (alive.clone(), e.id.clone(), e.name.clone());
                rt::spawn_detached(async move {
                    match api().remove_added_recomp(&id, uninstall).await {
                        Ok(()) => {
                            toast_about("recomp.browser.removedAdded", &name);
                            if alive.get() {
                                load.call(());
                            }
                        }
                        Err(err) => {
                            LOG.error(format_args!("removeAddedRecomp failed: {err}"));
                            toast_failure("recomp.browser.removeAddedFailed", &name, &err);
                        }
                    }
                });
            }),
        });
    });

    let subtitle = current_view.as_ref().map(|view| {
        let mut vars = translate_vars! {
            "recompilations" => t.tv(
                "recomp.recompilationCount",
                translate_vars! { "count" => entry_count },
            ),
            "games" => t.tv(
                "recomp.browser.games",
                translate_vars! { "count" => view.titles.len() },
            ),
        };
        if view.new_count == 0 {
            return t.tv("recomp.browser.subtitle", vars);
        }
        vars.extend(translate_vars! { "newCount" => view.new_count });
        t.tv("recomp.browser.subtitleNew", vars)
    });

    // One Modal for both: it must stay the same one when the catalogs arrive.
    let body = match current_view {
        None => rsx! {
            if failed() {
                div { class: "recomp-browser__empty", role: "status",
                    {t.t("recomp.browser.readFailed")}
                    Button {
                        focus_key: key("retry"),
                        variant: ButtonVariant::Ghost,
                        icon: rsx! { RotateCcw {} },
                        on_press: move |_: ()| load.call(()),
                        {t.t("recomp.tryAgain")}
                    }
                }
            } else {
                Spinner { label: t.t("recomp.browser.reading"), class: "recomp-browser__spinner" }
            }
        },
        Some(view) => {
            let offline: Vec<String> = view
                .catalog
                .offline
                .iter()
                .map(|source| catalog_source_name(source).to_string())
                .collect();
            let typed = query();
            let searched = js_trim(&typed);
            let empty_text = || {
                let about_query =
                    |text_key: &str| t.tv(text_key, translate_vars! { "query" => searched });
                if filter() == RecompBrowseFilter::Favorites {
                    if searched.is_empty() {
                        t.t("recomp.browser.noFavourites")
                    } else {
                        about_query("recomp.browser.noFavouriteMatch")
                    }
                } else if view.titles.is_empty() {
                    t.t("recomp.browser.notRead")
                } else {
                    about_query("recomp.browser.noMatch")
                }
            };
            let more = list.len().saturating_sub(shown_count);
            let next_row = list.get(shown_count).map(|title| title.key.clone());
            let filter_icon = if filter() == RecompBrowseFilter::Favorites {
                rsx! { Heart {} }
            } else {
                rsx! { ListFilter {} }
            };

            rsx! {
                if adding() {
                    RecompAddDialog {
                        on_close: move |_: ()| {
                            adding.set(false);
                            rt::set_timeout(0, || {
                                if does_focusable_exist(&key("add")) {
                                    set_focus(&key("add"));
                                }
                            });
                        },
                        on_added: on_added.clone(),
                        on_show: move |id: String| show_entry.call(id),
                    }
                }
                div { class: "recomp-browser__bar",
                    TextField {
                        focus_key: key("search"),
                        class: "recomp-browser__search",
                        icon: rsx! { Search {} },
                        placeholder: t.t("recomp.browser.searchPlaceholder"),
                        osk_title: t.t("recomp.browser.searchTitle"),
                        clearable: true,
                        value: typed.clone(),
                        on_change: move |next: String| {
                            query.set(next);
                            shown.set(PAGE);
                            favorites.set(None);
                        },
                    }
                    Button {
                        focus_key: key("add"),
                        icon: rsx! { Plus {} },
                        on_press: move |_: ()| adding.set(true),
                        {t.t("recomp.browser.add")}
                    }
                    SelectField {
                        focus_key: key("sort"),
                        variant: SelectFieldVariant::Pill,
                        icon: rsx! { ArrowDownUp {} },
                        label: t.t("recomp.browser.sortBy"),
                        value: sort(),
                        options: browse_sorts(),
                        on_change: move |next: RecompBrowseSort| {
                            sort.set(next);
                            shown.set(PAGE);
                            favorites.set(None);
                        },
                    }
                    SelectField {
                        focus_key: key("filter"),
                        variant: SelectFieldVariant::Pill,
                        icon: filter_icon,
                        label: t.t("recomp.browser.show"),
                        value: filter(),
                        options: browse_filters(),
                        on_change: move |next: RecompBrowseFilter| {
                            filter.set(next);
                            shown.set(PAGE);
                            selected.set(None);
                            favorites.set(None);
                        },
                    }
                }
                if !offline.is_empty() {
                    p { class: "recomp-browser__note",
                        {
                            t.tv(
                                "recomp.browser.offline",
                                translate_vars! { "sources" => list_text(&language, &offline) },
                            )
                        }
                    }
                }
                if list.is_empty() {
                    div { class: "recomp-browser__empty", role: "status", {empty_text()} }
                } else {
                    div { class: "recomp-browser__split",
                        GameList { preferred: current.as_ref().map(|title| key_of("title", &title.key)),
                            for title in visible.iter().cloned() {
                                TitleRow {
                                    key: "{title.key}",
                                    sort: sort(),
                                    selected: current.as_ref().is_some_and(|current| current.key == title.key),
                                    on_select: {
                                        let title_key = title.key.clone();
                                        move |_: ()| {
                                            set_if_changed(&mut selected, Some(title_key.clone()));
                                        }
                                    },
                                    title,
                                }
                            }
                            if more > 0 {
                                Button {
                                    focus_key: key("more"),
                                    variant: ButtonVariant::Ghost,
                                    class: "recomp-browser__more",
                                    on_press: move |_: ()| {
                                        focus_row.set(next_row.clone());
                                        shown += PAGE;
                                    },
                                    {t.tv("recomp.browser.showMore", translate_vars! { "count" => more })}
                                }
                            }
                        }
                        if let Some(title) = current.clone() {
                            TitleDetail {
                                progress: title
                                    .entries
                                    .iter()
                                    .filter_map(|e| progress.get(&e.id).map(|p| (e.id.clone(), p.clone())))
                                    .collect::<HashMap<String, RecompProgress>>(),
                                title,
                                on_install: install,
                                on_repo: open_repo,
                                on_favorite: toggle_favorite,
                                on_library: toggle_library,
                                on_remove: remove_added,
                                on_open_game: |game_id: String| {
                                    UI_STORE.open_modal(UiModal::Recomp {
                                        game_id,
                                        focus: None,
                                        recomp_id: None,
                                    });
                                },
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
            title: t.t("recomp.browser.title"),
            subtitle,
            on_close,
            body_class: "recomp-browser",
            {body}
        }
    }
}

/// The list of games as one focus group: coming back to it (D-pad Left from the recompilations) lands on the game
/// being shown, not on whichever row is level with the button left.
#[component]
fn GameList(#[props(!optional)] preferred: Option<String>, children: Element) -> Element {
    let t = use_t();
    let group = use_focusable(UseFocusableConfig {
        focus_key: Some(key("games")),
        track_children: Some(true),
        save_last_focused_child: Some(false),
        preferred_child_focus_key: preferred,
        ..Default::default()
    });
    rsx! {
        FocusContext { value: group.focus_key,
            div {
                "data-ref": "{group.node}",
                class: "recomp-browser__games",
                role: "listbox",
                aria_label: t.t("recomp.browser.gamesLabel"),
                {children}
            }
        }
    }
}

/// The date of an ISO timestamp, short; None without one.
fn short_date(iso: &Option<String>) -> Option<String> {
    iso.as_deref()
        .filter(|iso| !iso.is_empty())
        .map(|iso| format_date(Some(iso), Some(DateStyle::Short), None))
}

fn best_of(title: &RecompBrowseTitle, sort: RecompBrowseSort, t: &T) -> String {
    if sort == RecompBrowseSort::Stars {
        let stars = title.entries.iter().filter_map(|e| e.stars).max();
        return stars.map_or_else(String::new, to_locale_string);
    }
    let added = sort == RecompBrowseSort::Added;
    let last = title
        .entries
        .iter()
        .map(|e| if added { &e.added_at } else { &e.updated_at })
        .max()
        .and_then(short_date);
    let Some(date) = last else {
        return String::new();
    };
    t.tv(
        if added {
            "recomp.browser.bestAdded"
        } else {
            "recomp.browser.bestUpdated"
        },
        translate_vars! { "date" => date },
    )
}

/// One game in the list: focusing it shows its recompilations on the right.
#[component]
fn TitleRow(
    title: RecompBrowseTitle,
    sort: RecompBrowseSort,
    selected: bool,
    on_select: EventHandler<()>,
) -> Element {
    let t = use_t();
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(key_of("title", &title.key)),
        on_focus: Some(Rc::new(move |_layout, _details| on_select.call(()))),
        on_press: Some(on_select),
        ..Default::default()
    });
    let mut art_failed = use_signal(|| false);
    let fresh = title.entries.iter().any(|e| e.is_new);
    let installed = title.entries.iter().any(|e| e.installed);
    let favourite = title.entries.iter().any(|e| e.favorite);
    let meta = best_of(&title, sort, &t);
    let cover = title
        .cover_url
        .as_deref()
        .filter(|url| !url.is_empty() && !art_failed());
    let count = t.tv(
        "recomp.recompilationCount",
        translate_vars! { "count" => title.entries.len() },
    );
    rsx! {
        div {
            "data-ref": "{control.node}",
            class: cx!("recomp-browser-game", selected.then_some("recomp-browser-game--selected")),
            role: "option",
            aria_selected: if selected { "true" } else { "false" },
            ..control.props,
            span { class: "recomp-browser-game__art", aria_hidden: "true",
                if let Some(cover) = cover {
                    img {
                        src: media_url(cover),
                        alt: "",
                        loading: "lazy",
                        draggable: "false",
                        onerror: move |_| art_failed.set(true),
                    }
                } else {
                    ArrowBigUp {}
                }
            }
            span { class: "recomp-browser-game__text",
                span { class: "recomp-browser-game__name", "{title.game}" }
                span { class: "recomp-browser-game__sub", "{title.console} · {count}" }
                if !meta.is_empty() {
                    span { class: "recomp-browser-game__value",
                        if sort == RecompBrowseSort::Stars {
                            Star { aria_hidden: "true" }
                            {t.tv("recomp.browser.stars", translate_vars! { "stars" => &meta })}
                        } else {
                            "{meta}"
                        }
                    }
                }
            }
            if fresh || installed || favourite {
                span { class: "recomp-browser-game__meta",
                    if favourite {
                        Heart {
                            class: "recomp-browser-game__check",
                            fill: "currentColor",
                            aria_label: t.t("recomp.browser.favourite"),
                        }
                    }
                    if fresh {
                        Chip { accent: true, {t.t("recomp.browser.new")} }
                    }
                    if installed {
                        Check {
                            class: "recomp-browser-game__check",
                            aria_label: t.t("recomp.browser.installed"),
                        }
                    }
                }
            }
        }
    }
}

/// The chosen game's recompilations, side by side. `progress`: the last install / update report of each of them.
#[component]
fn TitleDetail(
    title: RecompBrowseTitle,
    progress: HashMap<String, RecompProgress>,
    on_install: EventHandler<RecompBrowseEntry>,
    on_repo: EventHandler<RecompBrowseEntry>,
    on_favorite: EventHandler<RecompBrowseEntry>,
    on_library: EventHandler<RecompBrowseEntry>,
    on_remove: EventHandler<RecompBrowseEntry>,
    on_open_game: EventHandler<String>,
) -> Element {
    let t = use_t();
    let game_id = title.game_ids.first().filter(|id| !id.is_empty()).cloned();
    let in_library = game_id.is_some();
    let sub: Vec<String> = [
        Some(title.console.clone()),
        Some(if title.entries.len() > 1 {
            t.tv(
                "recomp.browser.toChooseFrom",
                translate_vars! { "count" => title.entries.len() },
            )
        } else {
            t.t("recomp.browser.one")
        }),
        in_library.then(|| t.t("recomp.browser.inYourLibrary")),
    ]
    .into_iter()
    .flatten()
    .filter(|part| !part.is_empty())
    .collect();
    rsx! {
        DetailPane { label: title.game.clone(),
            header { class: "recomp-browser__detail-head",
                div { class: "u-grow",
                    h3 { class: "recomp-browser__detail-title", "{title.game}" }
                    p { class: "recomp-browser__detail-sub", {sub.join(" · ")} }
                }
                if let Some(game_id) = game_id {
                    Button {
                        focus_key: key_of("open-game", &title.key),
                        icon: rsx! { Gamepad2 {} },
                        on_press: move |_: ()| on_open_game.call(game_id.clone()),
                        {t.t("recomp.browser.openGame")}
                    }
                }
            }
            div { class: "recomp-browser__versions",
                for entry in title.entries.iter().cloned() {
                    EntryCard {
                        key: "{entry.id}",
                        progress: progress.get(&entry.id).cloned(),
                        entry,
                        on_install,
                        on_repo,
                        on_favorite,
                        on_library,
                        on_remove,
                    }
                }
            }
            if !in_library {
                p { class: "recomp-browser__note", {t.t("recomp.browser.notInLibrary")} }
            }
        }
    }
}

/// The right column as one focus group, so D-pad Right from the list enters it (not the sort menu above).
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
                class: "recomp-browser__detail",
                aria_label: "{label}",
                {children}
            }
        }
    }
}

/// One recompilation. The handlers get the entry.
#[component]
fn EntryCard(
    entry: RecompBrowseEntry,
    #[props(!optional)] progress: Option<RecompProgress>,
    on_install: EventHandler<RecompBrowseEntry>,
    on_repo: EventHandler<RecompBrowseEntry>,
    on_favorite: EventHandler<RecompBrowseEntry>,
    on_library: EventHandler<RecompBrowseEntry>,
    on_remove: EventHandler<RecompBrowseEntry>,
) -> Element {
    let t = use_t();
    // `() => onInstall(entry)` and the like.
    let press = |handler: EventHandler<RecompBrowseEntry>| {
        let entry = entry.clone();
        move |_: ()| handler.call(entry.clone())
    };
    let busy = recomp_busy(progress.as_ref());
    let running = progress.as_ref().filter(|_| busy).map(progress_text);
    let mine = added_mark(&entry);
    let removable = mine.is_some() && !busy;
    let in_library = entry
        .library_game_id
        .as_deref()
        .is_some_and(|id| !id.is_empty());
    let dated = |text_key: &str, iso: &Option<String>| {
        short_date(iso).map(|date| t.tv(text_key, translate_vars! { "date" => date }))
    };
    let facts: Vec<String> = [
        entry.latest_tag.clone(),
        dated("recomp.browser.updated", &entry.updated_at),
        dated("recomp.browser.listed", &entry.added_at),
        entry
            .download_bytes
            .filter(|bytes| *bytes > 0)
            .map(|bytes| format_bytes(bytes as i64)),
    ]
    .into_iter()
    .flatten()
    .filter(|fact| !fact.is_empty())
    .collect();
    rsx! {
        article { class: "recomp-browser-entry",
            div { class: "recomp-browser-entry__head",
                div { class: "u-grow recomp-browser-entry__titles",
                    span { class: "recomp-browser-entry__name", "{entry.name}" }
                    span { class: "recomp-browser-entry__author",
                        {t.tv("recomp.by", translate_vars! { "author" => &entry.author })}
                    }
                }
                span {
                    class: "recomp-browser-entry__stars",
                    title: t.t("recomp.browser.githubStars"),
                    Star { aria_hidden: "true" }
                    {entry.stars.map_or_else(|| "—".to_string(), to_locale_string)}
                }
                IconButton {
                    focus_key: key_of("favorite", &entry.id),
                    size: IconButtonSize::Sm,
                    variant: IconButtonVariant::Ghost,
                    icon: rsx! { Heart { fill: if entry.favorite { "currentColor" } else { "none" } } },
                    aria_label: t.tv(
                        if entry.favorite {
                            "recomp.browser.removeFavourite"
                        } else {
                            "recomp.browser.addFavourite"
                        },
                        translate_vars! { "name" => &entry.name },
                    ),
                    active: entry.favorite,
                    on_press: press(on_favorite),
                }
            }
            if !entry.blurb.is_empty() {
                p { class: "recomp-browser-entry__blurb", "{entry.blurb}" }
            }
            div { class: "recomp-browser-entry__chips",
                if let Some(mine) = mine {
                    Chip { accent: true, icon: rsx! { UserPlus {} }, title: mine.title.clone(),
                        {added_mark_text(&mine)}
                    }
                } else if entry.is_new {
                    Chip { accent: true, icon: rsx! { Sparkles {} }, {t.t("recomp.browser.new")} }
                }
                if entry.recommended {
                    Chip { accent: true, {t.t("recomp.browser.recommended")} }
                }
                if entry.installed {
                    Chip { icon: rsx! { Check {} }, {t.t("recomp.browser.installed")} }
                }
                for tag in entry.tags.iter().take(6) {
                    Chip {
                        key: "{tag.label}",
                        class: (tag.kind == RecompTagKind::Warning)
                            .then(|| "recomp-browser-entry__warn".to_string()),
                        "{tag.label}"
                    }
                }
            }
            if !facts.is_empty() {
                p { class: "recomp-browser-entry__facts", {facts.join(" · ")} }
            }
            div { class: "recomp-browser-entry__actions",
                if let Some(running) = running {
                    span { class: "recomp-browser-entry__progress", role: "status",
                        Spinner { size: SpinnerSize::Sm }
                        " {running}"
                    }
                } else if !entry.installed {
                    Button {
                        focus_key: key_of("install", &entry.id),
                        variant: ButtonVariant::Primary,
                        icon: rsx! { Download {} },
                        on_press: press(on_install),
                        {t.t("recomp.browser.install")}
                    }
                }
                // Add to library; Remove only while it is not installed (or installing): an installed one is deleted
                // from its page, which takes its card with it.
                if !in_library {
                    Button {
                        focus_key: key_of("library", &entry.id),
                        icon: rsx! { LibraryBig {} },
                        on_press: press(on_library),
                        {t.t("recomp.browser.addToLibrary")}
                    }
                } else if !entry.installed && !busy {
                    Button {
                        focus_key: key_of("library", &entry.id),
                        icon: rsx! { Trash2 {} },
                        on_press: press(on_library),
                        {t.t("recomp.browser.removeFromLibrary")}
                    }
                } else {
                    Chip { icon: rsx! { Check {} }, {t.t("recomp.browser.inLibrary")} }
                }
                Button {
                    focus_key: key_of("repo", &entry.id),
                    icon: rsx! { ExternalLink {} },
                    on_press: press(on_repo),
                    {t.t("recomp.browser.projectPage")}
                }
                if removable {
                    Button {
                        focus_key: key_of("remove", &entry.id),
                        variant: ButtonVariant::Ghost,
                        icon: rsx! { Trash2 {} },
                        on_press: press(on_remove),
                        {t.t("recomp.browser.removeAdded")}
                    }
                }
            }
        }
    }
}
