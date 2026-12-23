//! The user's own filters (settings.library.customFilters; shared custom_filters): pure helpers for Filters > Custom
//! and the game options menu (state/custom_filters.rs changes them). The port of lib/customFilters.ts.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use playout_shared::types::CustomFilter;

/// The game ids of the filters picked (a card any copy of which is among them shows), or `None` when none of `picked`
/// is one of `filters` (nothing picked, or only ids this PC has no filter for: a deleted one, another PC's tab): no
/// narrowing then.
pub fn custom_game_ids(filters: &[CustomFilter], picked: &[String]) -> Option<HashSet<String>> {
    let mut known = filters.iter().filter(|f| picked.contains(&f.id)).peekable();
    known.peek()?;
    Some(known.flat_map(|f| f.game_ids.iter().cloned()).collect())
}

/// Whether a game (any of its copies' ids) is in a filter.
pub fn filter_has_game(filter: &CustomFilter, copy_ids: &[String]) -> bool {
    copy_ids.iter().any(|id| filter.game_ids.contains(id))
}

/// A filter's name by id (tab names, Filters > Custom's value text); `None` for an id with no filter here.
pub fn custom_filter_names(
    filters: &[CustomFilter],
) -> impl Fn(&str) -> Option<String> + Clone + 'static {
    let names: Rc<HashMap<String, String>> = Rc::new(
        filters
            .iter()
            .map(|f| (f.id.clone(), f.name.clone()))
            .collect(),
    );
    move |id: &str| names.get(id).cloned()
}

/// The ids of `picked` that are filters here, in `picked`'s order.
pub fn known_custom_ids(filters: &[CustomFilter], picked: &[String]) -> Vec<String> {
    picked
        .iter()
        .filter(|id| filters.iter().any(|f| f.id == **id))
        .cloned()
        .collect()
}
