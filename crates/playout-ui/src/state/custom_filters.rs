//! The user's own filters (settings.library.custom_filters): made from a game's options menu (Create a filter, which
//! puts the game in it), games added and removed there, renamed, given another icon or deleted from Filters > Custom.
//! Every change is saved to settings at once (the settings store applies it first). The port of state/customFilters.ts.

use std::rc::Rc;

use playout_shared::custom_filters::{
    clean_filter_name, custom_filter_icon, filter_name_problem, new_custom_filter_id,
    FilterNameProblem, MAX_CUSTOM_FILTERS, MAX_CUSTOM_FILTER_GAMES, MAX_CUSTOM_FILTER_NAME,
};
use playout_shared::translate_vars;
use playout_shared::types::{
    CustomFilter, LibrarySettingsPatch, LibraryTabDef, LibraryTabFilters, SettingsPatch,
};

use super::favorite::copies_for;
use super::library::LIBRARY_STORE;
use super::library_tabs::{library_tab_defs, set_tabs_with};
use super::settings::{current_settings, use_settings_store, SETTINGS_STORE};
use super::streaming::STREAMING_STORE;
use super::ui::{CustomFilterFocus, LibraryFiltersPatch, Modal, ToastKind, UI_STORE};
use crate::i18n::{t, tv};
use crate::lib::custom_filters::filter_has_game;
use crate::lib::library::display_title;
use crate::lib::streaming::find_game;
use crate::rt;

/// The user's filters as they stand.
pub fn custom_filters_now() -> Vec<CustomFilter> {
    current_settings().library.custom_filters.clone()
}

/// The user's filters, for a component (re-renders when they change).
pub fn use_custom_filters() -> Vec<CustomFilter> {
    use_settings_store(|s| {
        s.settings
            .as_ref()
            .map_or_else(Vec::new, |settings| settings.library.custom_filters.clone())
    })
}

/// The settings patch that replaces the filters.
fn filters_patch(next: Vec<CustomFilter>) -> SettingsPatch {
    SettingsPatch {
        library: Some(LibrarySettingsPatch {
            custom_filters: Some(next),
            ..Default::default()
        }),
        ..Default::default()
    }
}

async fn save(next: Vec<CustomFilter>) -> bool {
    SETTINGS_STORE.update(filters_patch(next)).await
}

/// `filters` with the one called `filter_id` changed.
fn with_change(
    filters: &[CustomFilter],
    filter_id: &str,
    change: impl FnOnce(&mut CustomFilter),
) -> Vec<CustomFilter> {
    let mut next = filters.to_vec();
    if let Some(filter) = next.iter_mut().find(|f| f.id == filter_id) {
        change(filter);
    }
    next
}

/// Every id the card of a game stands for (its copies), the game's own first.
fn copy_ids_of(game_id: &str) -> Vec<String> {
    let mut ids = vec![game_id.to_string()];
    for copy in copies_for(game_id) {
        if !ids.contains(&copy.id) {
            ids.push(copy.id);
        }
    }
    ids
}

fn title_of(game_id: &str) -> String {
    // A paired host's game (Streaming) is not in the library store.
    find_game(
        game_id,
        &LIBRARY_STORE.get_state().by_id,
        STREAMING_STORE.get_state().remote.as_deref(),
    )
    .map_or_else(|| game_id.to_string(), |game| display_title(&game))
}

/// The message for a name that cannot be used.
pub fn name_problem_text(problem: FilterNameProblem) -> String {
    tv(
        &format!("customFilter.problem.{}", problem.as_str()),
        translate_vars! { "max" => MAX_CUSTOM_FILTER_NAME },
    )
}

fn toast_error(text: &str) {
    UI_STORE.toast(text, Some(ToastKind::Error), None);
}

fn toast_success(text: &str) {
    UI_STORE.toast(text, Some(ToastKind::Success), None);
}

/// Make a filter called `name` with `icon`, with `game_id` in it (Create a filter from a game's options menu). Resolves
/// to the new filter, or `None` when it was not made (the name cannot be used, there are MAX_CUSTOM_FILTERS already, or
/// the save failed; a toast says which).
pub async fn create_custom_filter(
    name: &str,
    icon: &str,
    game_id: Option<&str>,
) -> Option<CustomFilter> {
    let game_id = game_id.filter(|id| !id.is_empty());
    let filters = custom_filters_now();
    if let Some(problem) = filter_name_problem(name, &filters, None) {
        toast_error(&name_problem_text(problem));
        return None;
    }
    if filters.len() >= MAX_CUSTOM_FILTERS {
        toast_error(&tv(
            "customFilter.toast.tooMany",
            translate_vars! { "max" => MAX_CUSTOM_FILTERS },
        ));
        return None;
    }
    let filter = CustomFilter {
        id: new_custom_filter_id(&filters, None),
        name: clean_filter_name(name),
        icon: custom_filter_icon(icon).as_str().to_string(),
        game_ids: game_id.map(str::to_string).into_iter().collect(),
        game_keys: None,
    };
    let mut next = filters;
    next.push(filter.clone());
    if !save(next).await {
        return None;
    }
    toast_success(&match game_id {
        Some(game_id) => tv(
            "customFilter.toast.createdWith",
            translate_vars! { "name" => &filter.name, "title" => title_of(game_id) },
        ),
        None => tv(
            "customFilter.toast.created",
            translate_vars! { "name" => &filter.name },
        ),
    });
    Some(filter)
}

/// Whether a game's card (any of its copies) is in the filter.
pub fn game_in_filter(filter: &CustomFilter, game_id: &str) -> bool {
    filter_has_game(filter, &copy_ids_of(game_id))
}

/// Put a game in a filter, or take it out when it is in it already (every copy of it): the options menu's
/// "Add to …" / "Remove from …". Resolves to whether it was saved.
pub async fn toggle_game_in_filter(filter_id: &str, game_id: &str) -> bool {
    let filters = custom_filters_now();
    let Some(filter) = filters.iter().find(|f| f.id == filter_id) else {
        return false;
    };
    let copies = copy_ids_of(game_id);
    let removing = filter_has_game(filter, &copies);
    if !removing && filter.game_ids.len() >= MAX_CUSTOM_FILTER_GAMES {
        toast_error(&tv(
            "customFilter.toast.full",
            translate_vars! { "name" => &filter.name, "max" => MAX_CUSTOM_FILTER_GAMES },
        ));
        return false;
    }
    let next = with_change(&filters, filter_id, |filter| {
        if removing {
            filter.game_ids.retain(|id| !copies.contains(id));
        } else {
            filter.game_ids.push(game_id.to_string());
        }
    });
    let saved = save(next).await;
    if saved {
        toast_success(&tv(
            if removing {
                "customFilter.toast.removed"
            } else {
                "customFilter.toast.added"
            },
            translate_vars! { "name" => &filter.name, "title" => title_of(game_id) },
        ));
    }
    saved
}

/// What [`edit_custom_filter`] changes; `None` keeps it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EditCustomFilterOptions {
    pub name: Option<String>,
    pub icon: Option<String>,
}

/// Rename a filter and / or give it another icon (Filters > Custom's Rename / Change icon). Resolves to whether it was
/// saved; a name that cannot be used is refused with a toast.
pub async fn edit_custom_filter(filter_id: &str, change: EditCustomFilterOptions) -> bool {
    let filters = custom_filters_now();
    let Some(filter) = filters.iter().find(|f| f.id == filter_id) else {
        return false;
    };
    let name = change
        .name
        .map_or_else(|| filter.name.clone(), |name| clean_filter_name(&name));
    if let Some(problem) = filter_name_problem(&name, &filters, Some(filter_id)) {
        toast_error(&name_problem_text(problem));
        return false;
    }
    let icon = change.icon.map_or_else(
        || filter.icon.clone(),
        |icon| custom_filter_icon(icon.as_str()).as_str().to_string(),
    );
    if name == filter.name && icon == filter.icon {
        return true;
    }
    let next = with_change(&filters, filter_id, |filter| {
        filter.name = name.clone();
        filter.icon = icon;
    });
    let saved = save(next).await;
    if saved {
        toast_success(&tv(
            "customFilter.toast.saved",
            translate_vars! { "name" => name },
        ));
    }
    saved
}

/// `defs` with the filter's id taken out of every tab's Filters > Custom (the same list when no tab had it).
pub fn tabs_without_filter(defs: &[LibraryTabDef], filter_id: &str) -> Vec<LibraryTabDef> {
    defs.iter()
        .map(|def| {
            let Some(custom) = def
                .filters
                .custom
                .as_ref()
                .filter(|custom| custom.iter().any(|id| id == filter_id))
            else {
                return def.clone();
            };
            let custom: Vec<String> = custom
                .iter()
                .filter(|id| *id != filter_id)
                .cloned()
                .collect();
            LibraryTabDef {
                filters: LibraryTabFilters {
                    // An empty list is left out.
                    custom: (!custom.is_empty()).then_some(custom),
                    ..def.filters.clone()
                },
                ..def.clone()
            }
        })
        .collect()
}

/// Delete a filter: it goes from settings and from every tab that had it picked (the shown one's view too), in one
/// settings write. Its games stay in the library. Resolves to whether it was saved. (A tab naming a filter that is gone
/// anyway, say one synced from an older copy, is harmless: matching ignores ids with no filter.)
pub async fn delete_custom_filter(filter_id: &str) -> bool {
    let filters = custom_filters_now();
    let Some(filter) = filters.iter().find(|f| f.id == filter_id) else {
        return false;
    };
    let rest: Vec<CustomFilter> = filters
        .iter()
        .filter(|f| f.id != filter_id)
        .cloned()
        .collect();
    let defs = library_tab_defs();
    let next = tabs_without_filter(&defs, filter_id);
    let saved = if next != defs {
        set_tabs_with(next, filters_patch(rest)).await
    } else {
        save(rest).await
    };
    if !saved {
        return false;
    }
    // The view, when its tab was not saved with the filter picked (nothing to reload from the tab).
    let custom = UI_STORE.with(|s| s.library.custom.clone());
    if custom.iter().any(|id| id == filter_id) {
        UI_STORE.set_library_filters(LibraryFiltersPatch {
            custom: Some(custom.into_iter().filter(|id| id != filter_id).collect()),
            ..Default::default()
        });
    }
    toast_success(&tv(
        "customFilter.toast.deleted",
        translate_vars! { "name" => &filter.name },
    ));
    true
}

/// Ask before deleting a filter (Filters > Custom's Delete).
pub fn confirm_delete_custom_filter(filter_id: &str) {
    let filters = custom_filters_now();
    let Some(filter) = filters.iter().find(|f| f.id == filter_id) else {
        return;
    };
    let filter_id = filter_id.to_string();
    UI_STORE.open_modal(Modal::Confirm {
        title: tv(
            "customFilter.delete.title",
            translate_vars! { "name" => &filter.name },
        ),
        message: tv(
            "customFilter.delete.message",
            translate_vars! { "count" => filter.game_ids.len() },
        ),
        confirm_label: Some(t("customFilter.delete.confirm")),
        cancel_label: None,
        danger: Some(true),
        option: None,
        on_confirm: Rc::new(move |_checked| {
            let filter_id = filter_id.clone();
            rt::spawn_detached(async move {
                delete_custom_filter(&filter_id).await;
            });
        }),
    });
}

/// The Create a filter dialog for a game (its options menu).
pub fn open_create_custom_filter(game_id: &str) {
    UI_STORE.open_modal(Modal::CustomFilter {
        game_id: Some(game_id.to_string()),
        filter_id: None,
        focus: None,
    });
}

/// The dialog that renames a filter or changes its icon (Filters > Custom). `focus`: where it starts, default the name.
pub fn open_edit_custom_filter(filter_id: &str, focus: Option<CustomFilterFocus>) {
    UI_STORE.open_modal(Modal::CustomFilter {
        game_id: None,
        filter_id: Some(filter_id.to_string()),
        focus: Some(focus.unwrap_or(CustomFilterFocus::Name)),
    });
}
