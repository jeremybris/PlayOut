use std::cell::Cell;

use dioxus::prelude::*;

use super::use_hltb_times_refresh::{use_hltb_times_refresh_with, HLTB_TIMES_REFRESH_MS};
use crate::store::{create, StoreApi};
use crate::testing::{advance, settle, ui_test_with_root};
use crate::window_local::WindowLocal;

/// How often `api.refreshHltbTimes` and `api.stopHltbTimes` were called.
static REFRESHED: WindowLocal<Cell<u32>> = WindowLocal::new(|| Cell::new(0));
static STOPPED: WindowLocal<Cell<u32>> = WindowLocal::new(|| Cell::new(0));

/// The rendered `<Probe shown={..} />`; None: unmounted.
static RENDERED: StoreApi<Option<bool>> = create(|| None);

#[component]
fn Probe(shown: bool) -> Element {
    use_hltb_times_refresh_with(
        shown,
        || REFRESHED.set(REFRESHED.get() + 1),
        || STOPPED.set(STOPPED.get() + 1),
    );
    rsx! {}
}

#[allow(non_snake_case)]
fn Root() -> Element {
    let rendered = RENDERED.use_select(|shown| *shown);
    rsx! {
        if let Some(shown) = rendered {
            Probe { shown }
        }
    }
}

async fn render(shown: Option<bool>) {
    RENDERED.replace_state(shown);
    settle().await;
}

// describe('useHltbTimesRefresh')

#[test]
fn asks_main_when_the_sort_is_shown_then_every_30_minutes_while_it_stays() {
    ui_test_with_root(Root, async {
        render(Some(true)).await;
        assert_eq!(REFRESHED.get(), 1);
        advance(HLTB_TIMES_REFRESH_MS - 1).await;
        assert_eq!(REFRESHED.get(), 1);
        advance(1).await;
        assert_eq!(REFRESHED.get(), 2);
    });
}

#[test]
fn never_asks_while_the_sort_is_not_shown_and_stops_when_it_is_left() {
    ui_test_with_root(Root, async {
        render(Some(false)).await;
        advance(HLTB_TIMES_REFRESH_MS * 3).await;
        assert_eq!(REFRESHED.get(), 0);
        render(Some(true)).await;
        assert_eq!(REFRESHED.get(), 1);
        render(Some(false)).await;
        advance(HLTB_TIMES_REFRESH_MS * 3).await;
        assert_eq!(REFRESHED.get(), 1);
    });
}

#[test]
fn asks_again_when_the_sort_is_picked_again() {
    ui_test_with_root(Root, async {
        render(Some(true)).await;
        render(Some(false)).await;
        render(Some(true)).await;
        assert_eq!(REFRESHED.get(), 2);
    });
}

// describe('useHltbTimesRefresh stop')

#[test]
fn tells_main_to_stop_when_the_sort_is_left_or_the_library_closes_never_while_it_was_not_shown() {
    ui_test_with_root(Root, async {
        render(Some(false)).await;
        assert_eq!(STOPPED.get(), 0);
        render(Some(true)).await;
        assert_eq!(STOPPED.get(), 0);
        render(Some(false)).await;
        assert_eq!(STOPPED.get(), 1);
        render(Some(true)).await;
        render(None).await;
        assert_eq!(STOPPED.get(), 2);
    });
}
