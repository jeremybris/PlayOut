//! The port of PowerMenu.test.tsx: Exit PlayOut and Minimize act at once; Sleep, Restart and Shut down ask first (they
//! affect the whole PC).
//!
//! PORT-NOTE: the original replaced `openModal` with a spy; here the real store is asked which dialogs are open.

mod api;
#[path = "../../components/console_icon_tests/page.rs"]
mod page;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use dioxus::prelude::*;
use playout_shared::types::PowerAction;

use self::api::SpyApi;
use self::page::{page_test, Page};
use super::power_menu::PowerMenu;
use crate::api_ctx::provide_api;
use crate::input::focus::init_focus;
use crate::state::ui::{Modal, UI_STORE};

/// A window with the recording API and `root` in it.
async fn open(root: impl Fn() -> Element + Clone + 'static) -> (Page, Arc<SpyApi>) {
    let api = Arc::new(SpyApi::default());
    let mut page = Page::new(root);
    page.run(|| {
        provide_api(api.clone());
        init_focus();
    });
    page.render();
    page.settle().await;
    (page, api)
}

async fn press(page: &mut Page, label: &str) {
    let item = page
        .host()
        .first(|el| el.attr("role") == Some("menuitem") && el.text().trim() == label);
    assert!(item.is_some(), "{label}");
    page.click(item).await;
}

/// The titles of the open dialogs, the first asked first (`openModal.mock.calls`).
fn asked(page: &Page) -> Vec<String> {
    page.run(|| {
        UI_STORE
            .get_state()
            .modals
            .iter()
            .map(|open| match &open.modal {
                Modal::Confirm { title, .. } => title.clone(),
                _ => panic!("not a confirm dialog"),
            })
            .collect()
    })
}

#[test]
fn power_menu_exits_and_minimizes_without_asking() {
    page_test(async {
        let sent = Rc::new(RefCell::new(Vec::new()));
        let (mut page, api) = open({
            let sent = sent.clone();
            move || {
                let sent = sent.clone();
                rsx! {
                    PowerMenu {
                        focus_key: "power",
                        on_action: move |action: PowerAction| sent.borrow_mut().push(action),
                    }
                }
            }
        })
        .await;
        press(&mut page, "Exit PlayOut").await;
        press(&mut page, "Minimize").await;
        assert!(asked(&page).is_empty());
        assert_eq!(
            *api.power_actions.lock(),
            [PowerAction::Exit, PowerAction::Minimize]
        );
        assert_eq!(sent.borrow().len(), 2);
    });
}

#[test]
fn power_menu_still_asks_before_sleeping_restarting_or_shutting_down() {
    page_test(async {
        let (mut page, api) = open(|| rsx! { PowerMenu { focus_key: "power" } }).await;
        press(&mut page, "Sleep").await;
        press(&mut page, "Restart").await;
        press(&mut page, "Shut down").await;
        assert!(api.power_actions.lock().is_empty());
        assert_eq!(asked(&page), ["Sleep", "Restart", "Shut down"]);
    });
}
