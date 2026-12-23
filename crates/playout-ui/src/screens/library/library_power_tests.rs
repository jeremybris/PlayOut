//! The Library is PlayOut's only screen: the Power button (the Home screen's, moved) sits right of the header's X,
//! styled like it, in the same focus row, and opens the Quick panel with its power menu. B has nothing to go back to.
//! The port of Library.power.test.tsx.
//!
//! PORT-NOTE: the original put a stand-in in the place of the Settings panel; here the Settings tab holds the real one,
//! with the in-memory API's data (notes/not-ported/ui_screens_library_2.md).

pub(super) mod library_page;

use std::rc::Rc;

use futures::future::{ready, FutureExt, LocalBoxFuture};

use self::library_page::LibraryPage;
use super::keys::{tab_focus_key, ADD_TAB_KEY, POWER_KEY};
use super::tab_strip_tests::page::{page_test, El};
use crate::dom::NodeRef;
use crate::input::actions::{dispatch_action, Action, ActionSource};
use crate::input::focus::{get_current_focus_key, set_focus, update_all_layouts};
use crate::lib::library_tabs::{new_tab_def, NewTabDefOptions};
use crate::lib::library_view::LIBRARY_SETTINGS_TAB;
use crate::screens::settings::common::nav_focus_key;
use crate::spatial::{
    self, AdapterOptions, FocusableComponentLayout, InitConfig, InitExtras, KeyEventListeners,
    LayoutAdapter, MeasureTarget, MeasuredLayouts,
};
use crate::state::ui::{LibraryFiltersPatch, Modal, SettingsSection, UI_STORE};

/// The Library with two All Games tabs, the first one shown.
async fn page() -> LibraryPage {
    let tabs = ["a", "b"].map(|id| new_tab_def(NewTabDefOptions::default(), Some(id)));
    LibraryPage::new(&tabs).await
}

/// The same on the Settings tab.
async fn settings_page() -> LibraryPage {
    let page = page().await;
    page.run(|| {
        UI_STORE.set_library_filters(LibraryFiltersPatch {
            tab: Some(LIBRARY_SETTINGS_TAB.to_string()),
            ..Default::default()
        });
    });
    page
}

/// The children of the tab strip's row.
fn tabs_group(page: &LibraryPage) -> Vec<El> {
    let group = page
        .find(".library__tabs-group")
        .expect("the tab strip's row");
    group.elements().cloned().collect()
}

/// The Power button is the row's last element, directly right of the RB glyph.
#[track_caller]
fn assert_power_ends_the_row(page: &LibraryPage) {
    let row = tabs_group(page);
    let [.., before, last] = row.as_slice() else {
        panic!("the row has no two elements");
    };
    assert!(last.has_class("library__power"));
    assert!(before.has_class("hint__glyph--rb"));
}

#[track_caller]
fn assert_only_the_quick_panel_is_open(page: &LibraryPage) {
    page.run(|| {
        let state = UI_STORE.get_state();
        assert_eq!(state.modals.len(), 1);
        assert!(matches!(state.modals[0].modal, Modal::Quickpanel { .. }));
    });
}

fn current(page: &LibraryPage) -> Option<String> {
    page.run(get_current_focus_key)
}

impl LibraryPage {
    async fn focus(&mut self, key: &str) {
        self.run(|| set_focus(key));
        self.settle().await;
    }

    async fn press(&mut self, action: Action) {
        self.run(|| {
            dispatch_action(action, ActionSource::Gamepad);
        });
        self.settle().await;
    }

    async fn click_power(&mut self) {
        let power = self.find(".library__power").expect("the Power button");
        self.click(&power).await;
    }
}

// ---- the Library Power button ------------------------------------------------------------------------------------

#[test]
fn power_sits_at_the_top_right_directly_right_of_the_rb_glyph_styled_like_the_x_with_its_name() {
    page_test(async {
        let mut page = page().await;
        page.render().await;
        assert_power_ends_the_row(&page);
        // Only one, and not in the header row any more (the X ends it).
        assert_eq!(page.host().all(".library__power").len(), 1);
        let header = page.find(".library__header").expect("the header");
        assert!(header.first(".library__power").is_none());
        let last = header.elements().last().expect("the header's controls");
        assert!(last.has_class("library__delete-tab"));
        let power = page.find(".library__power").expect("the Power button");
        assert!(power.has_class("library__round-btn"));
        assert!(!power.has_class("library__delete-tab"));
        assert_eq!(power.attr("aria-label"), Some("Power"));
        assert_eq!(power.attr("title"), Some("Power"));
        let icon = power.first(".lucide-power").expect("its icon");
        assert_eq!(icon.tag, "svg");
    });
}

/// The band's controls placed as the CSS row does: the + and then the Power button. Everything else has no size, as in
/// jsdom.
struct BandLayout;

impl LayoutAdapter for BandLayout {
    fn add_event_listeners(&self, _: KeyEventListeners, _: AdapterOptions) {}
    fn remove_event_listeners(&self) {}
    fn measure_layouts(
        &self,
        targets: Vec<MeasureTarget>,
    ) -> LocalBoxFuture<'static, MeasuredLayouts> {
        let layouts = targets
            .into_iter()
            .map(|target| {
                let rect = match target.focus_key.as_str() {
                    ADD_TAB_KEY => FocusableComponentLayout::from_rect(500.0, 0.0, 44.0, 44.0),
                    POWER_KEY => FocusableComponentLayout::from_rect(560.0, 0.0, 44.0, 44.0),
                    _ => FocusableComponentLayout::default(),
                };
                FocusableComponentLayout {
                    node: target.node,
                    ..rect
                }
            })
            .collect();
        ready(MeasuredLayouts {
            layouts,
            window_inner_width: None,
        })
        .boxed_local()
    }
    fn blur_node(&self, _: Option<NodeRef>, _: AdapterOptions) {}
    fn focus_node(&self, _: Option<NodeRef>, _: AdapterOptions) {}
}

#[test]
fn power_is_reached_with_right_from_the_last_tab_control_and_left_goes_back() {
    page_test(async {
        let tabs = ["a", "b"].map(|id| new_tab_def(NewTabDefOptions::default(), Some(id)));
        // The engine is there before init_focus asks for it, with the options init_focus gives it.
        let engine = || {
            let config = InitConfig {
                should_focus_dom_node: false,
                should_use_native_events: true,
                ..InitConfig::default()
            };
            let extras = InitExtras {
                layout_adapter: Some(Rc::new(BandLayout)),
                ..InitExtras::default()
            };
            spatial::init_with(config, extras);
        };
        let mut page = LibraryPage::with_engine(&tabs, engine).await;
        page.render().await;
        page.run(update_all_layouts);
        page.focus(ADD_TAB_KEY).await;
        page.press(Action::Right).await;
        assert_eq!(current(&page).as_deref(), Some(POWER_KEY));
        page.press(Action::Left).await;
        assert_eq!(current(&page).as_deref(), Some(ADD_TAB_KEY));
    });
}

#[test]
fn power_opens_the_quick_panel_when_pressed() {
    page_test(async {
        let mut page = page().await;
        page.render().await;
        page.click_power().await;
        assert_only_the_quick_panel_is_open(&page);
    });
}

// ---- the Settings tab --------------------------------------------------------------------------------------------

#[test]
fn settings_tab_draws_its_gear_left_of_the_lb_glyph_outside_the_scrolling_strip_marked_as_shown() {
    page_test(async {
        let mut page = settings_page().await;
        page.render().await;
        let row = tabs_group(&page);
        let at = row
            .iter()
            .position(|el| el.attr("data-tab-id") == Some(LIBRARY_SETTINGS_TAB))
            .expect("the gear in the row");
        assert!(row[at + 1].has_class("hint__glyph--lb"));
        let strip = page.find(".library__tabs-strip").expect("the strip");
        let gear = format!("[data-tab-id=\"{LIBRARY_SETTINGS_TAB}\"]");
        assert!(strip.first(&gear).is_none());
        assert_eq!(row[at].attr("aria-selected"), Some("true"));
        // No underline under the strip's tabs while the gear's tab shows.
        let underline = page.find(".library__tab-underline").expect("the underline");
        assert!(!page.has_class(&underline, "library__tab-underline--on"));
    });
}

#[test]
fn settings_tab_keeps_the_power_button_and_has_no_header_row_above_the_menu() {
    page_test(async {
        let mut page = settings_page().await;
        page.render().await;
        assert!(page.find(".library__header").is_none());
        assert_power_ends_the_row(&page);
        page.click_power().await;
        assert_only_the_quick_panel_is_open(&page);
    });
}

#[test]
fn settings_tab_leaves_down_from_the_tabs_to_the_settings_menu() {
    page_test(async {
        let mut page = settings_page().await;
        page.render().await;
        page.focus(&tab_focus_key(LIBRARY_SETTINGS_TAB)).await;
        page.press(Action::Down).await;
        assert_eq!(
            current(&page),
            Some(nav_focus_key(SettingsSection::Library))
        );
    });
}

/// PORT-NOTE: new (see `SettingsPanel`): the section list takes the focus on the section shown, not on its first entry.
#[test]
fn settings_tab_goes_from_the_controls_back_to_the_section_shown() {
    page_test(async {
        let mut page = settings_page().await;
        page.render().await;
        page.focus(&nav_focus_key(SettingsSection::Appearance))
            .await;
        page.focus("settings:content").await;
        page.focus("settings:nav").await;
        assert_eq!(
            current(&page),
            Some(nav_focus_key(SettingsSection::Appearance))
        );
    });
}

#[test]
fn settings_tab_has_the_power_button_as_a_focus_target_of_the_library() {
    page_test(async {
        let mut page = settings_page().await;
        page.render().await;
        page.focus(POWER_KEY).await;
        assert_eq!(current(&page).as_deref(), Some(POWER_KEY));
        let power = page.find(".library__power").expect("the Power button");
        assert_eq!(power.attr("data-focused"), Some("true"));
    });
}

// ---- the Library with nothing behind it --------------------------------------------------------------------------

#[test]
fn stays_shown_on_b_with_no_home_screen_to_go_back_to() {
    page_test(async {
        let mut page = page().await;
        page.render().await;
        page.press(Action::Back).await;
        assert!(page.find(".library-page").is_some());
        assert!(page.find(".library__header").is_some());
    });
}

#[test]
fn has_no_home_or_close_hints() {
    page_test(async {
        let mut page = page().await;
        page.render().await;
        let text = page.host().text();
        assert!(!text.contains("Home"), "{text}");
        assert!(!text.contains("Close"), "{text}");
    });
}
