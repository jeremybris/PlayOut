//! Not in the original (useFocusLayer.ts has no test file): the hand-over between a layer that goes and the one that
//! replaces it, which React's effect order gave for free.

use dioxus::prelude::*;

use super::use_focus_layer::{use_focus_layer, FocusLayerOptions};
use crate::input::actions::{top_layer, ROOT_LAYER};
use crate::input::focus::{
    get_current_focus_key, init_focus, set_focus, use_focusable, UseFocusableConfig,
};
use crate::spatial::idle;
use crate::store::{create, StoreApi};
use crate::testing::{advance, settle, ui_test_with_root};

#[derive(Clone, Debug)]
struct Shown {
    /// The sheet is mounted; true: it is closing.
    sheet: Option<bool>,
    dialog: bool,
}

static SHOWN: StoreApi<Shown> = create(|| Shown {
    sheet: None,
    dialog: false,
});

#[component]
fn Card() -> Element {
    use_focusable(UseFocusableConfig {
        focus_key: Some("card".to_string()),
        ..Default::default()
    });
    rsx! {}
}

#[component]
fn Layer(focus_key: String, closing: bool) -> Element {
    use_focus_layer(FocusLayerOptions {
        focus_key,
        closing: Some(closing),
        ..Default::default()
    });
    rsx! {}
}

/// One component deeper than the dialog, so Dioxus runs the sheet's effects after the dialog's.
#[component]
fn Sheet(closing: bool) -> Element {
    rsx! {
        Layer { focus_key: "sheet".to_string(), closing }
    }
}

#[allow(non_snake_case)]
fn Root() -> Element {
    use_hook(init_focus);
    let sheet = SHOWN.use_select(|shown| shown.sheet);
    let dialog = SHOWN.use_select(|shown| shown.dialog);
    rsx! {
        Card {}
        if let Some(closing) = sheet {
            Sheet { closing }
        }
        if dialog {
            Layer { focus_key: "dialog".to_string(), closing: false }
        }
    }
}

/// Let renders, effects, the deferred restore and the focus engine finish.
async fn quiet() {
    for _ in 0..3 {
        settle().await;
        idle().await;
        advance(5).await;
    }
    idle().await;
}

async fn show(sheet: Option<bool>, dialog: bool) {
    SHOWN.set_state(|shown| {
        shown.sheet = sheet;
        shown.dialog = dialog;
    });
    quiet().await;
}

fn focused() -> String {
    get_current_focus_key().unwrap_or_default()
}

/// The card focused, then the sheet opened over it.
async fn open_sheet() {
    quiet().await;
    set_focus("card");
    quiet().await;
    assert_eq!(focused(), "card");
    show(Some(false), false).await;
    assert_eq!(focused(), "sheet");
    assert_ne!(top_layer(), ROOT_LAYER);
}

#[test]
fn a_closing_layer_gives_the_focus_back_while_it_is_still_mounted() {
    ui_test_with_root(Root, async {
        open_sheet().await;
        show(Some(true), false).await;
        assert_eq!(focused(), "card");
        assert_eq!(top_layer(), ROOT_LAYER);
        show(None, false).await;
        assert_eq!(focused(), "card");
    });
}

#[test]
fn a_layer_that_replaces_a_closing_one_gives_the_focus_back_to_where_the_sequence_started() {
    ui_test_with_root(Root, async {
        open_sheet().await;
        show(Some(true), true).await;
        assert_eq!(focused(), "dialog");
        show(None, true).await;
        assert_eq!(focused(), "dialog");
        show(None, false).await;
        assert_eq!(focused(), "card");
        assert_eq!(top_layer(), ROOT_LAYER);
    });
}

#[test]
fn a_layer_that_replaces_an_unmounted_one_gives_the_focus_back_to_where_the_sequence_started() {
    ui_test_with_root(Root, async {
        open_sheet().await;
        show(None, true).await;
        assert_eq!(focused(), "dialog");
        show(None, false).await;
        assert_eq!(focused(), "card");
        assert_eq!(top_layer(), ROOT_LAYER);
    });
}
