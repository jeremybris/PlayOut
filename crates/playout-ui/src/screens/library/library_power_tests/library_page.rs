//! The Library in a window of its own, for the tests of the whole view (the `beforeEach` of Library.power.test.tsx and
//! Library.downloads.test.tsx).

use std::cell::RefCell;
use std::ops::{Deref, DerefMut};
use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::types::{LibraryTabDef, SettingsPatch};
use serde_json::json;

use super::super::tab_strip_tests::page::{El, Layout, Page};
use crate::api::client::api;
use crate::api::mock::{create_mock_api, MockOptions};
use crate::api_ctx;
use crate::input::focus::init_focus;
use crate::rt;
use crate::screens::library::LibraryScreen;
use crate::state::library::LIBRARY_STORE;
use crate::state::settings::SETTINGS_STORE;
use crate::state::ui::{LibraryFiltersPatch, UI_STORE};
use crate::store::Shared;

/// The view is rendered only once the test asks for it: the stores are set up before.
static SHOWN: GlobalSignal<bool> = Signal::global(|| false);

#[allow(non_snake_case)]
fn Root() -> Element {
    rsx! {
        if SHOWN() {
            LibraryScreen {}
        }
    }
}

pub struct LibraryPage(Page);

impl Deref for LibraryPage {
    type Target = Page;
    fn deref(&self) -> &Page {
        &self.0
    }
}

impl DerefMut for LibraryPage {
    fn deref_mut(&mut self) -> &mut Page {
        &mut self.0
    }
}

impl LibraryPage {
    /// A window whose settings have these tabs, the first one ("a") shown; [`LibraryPage::render`] shows the Library.
    pub async fn new(tabs: &[LibraryTabDef]) -> Self {
        Self::with_engine(tabs, || {}).await
    }

    /// The same; `engine` runs before the focus engine is set up.
    pub async fn with_engine(tabs: &[LibraryTabDef], engine: impl FnOnce()) -> Self {
        // As in jsdom, nothing has a size.
        let mut page = Page::new(Root, |_: &El, _: &El| Layout::default());
        page.run(|| {
            // An empty flag string: the in-memory API with its standard data, none of the page's flags.
            api_ctx::provide_api(create_mock_api(MockOptions {
                search: Some(String::new()),
            }));
            engine();
            init_focus();
        });
        page.render().await;

        // The API holds the tabs too: a save (a card's focus, another tab) answers with its whole settings.
        let patch: SettingsPatch = serde_json::from_value(json!({
            "ui": { "libraryTabs": tabs, "libraryTab": "a" },
            "library": { "showUninstalled": true, "showHidden": false, "showDuplicates": false },
        }))
        .expect("a patch");
        let answer = Rc::new(RefCell::new(None));
        page.run(|| {
            let answer = answer.clone();
            rt::spawn_detached(async move {
                let saved = api().update_settings(patch).await;
                *answer.borrow_mut() = Some(saved);
            });
        });
        for _ in 0..100 {
            if answer.borrow().is_some() {
                break;
            }
            page.settle().await;
        }
        let saved = answer.take().expect("an answer").expect("the settings");
        page.run(|| {
            SETTINGS_STORE.set_state(|s| {
                s.settings = Some(Shared::new(saved));
                s.loaded = true;
            });
            LIBRARY_STORE.set_state(|s| s.loaded = true);
            UI_STORE.close_all();
            UI_STORE.set_library_filters(LibraryFiltersPatch {
                tab: Some("a".to_string()),
                ..Default::default()
            });
        });
        page.settle().await;
        Self(page)
    }

    /// Show the Library, and let its focus, its measurements and its zero timeouts come through.
    pub async fn render(&mut self) {
        self.0.run(|| *SHOWN.write() = true);
        self.settle().await;
    }

    /// The original ran the pending timers six times.
    pub async fn settle(&mut self) {
        for _ in 0..6 {
            self.0.settle().await;
        }
    }

    pub async fn click(&mut self, target: &El) {
        self.0.dispatch(target, "click", json!({})).await;
        self.settle().await;
    }
}
