//! The Library's tab strip when its tabs do not fit: the scroll bar shows only then, its pill follows the scroll and is
//! sized by the visible share, the strip drags with the mouse or a finger (a click still selects a tab), the wheel and
//! the right stick scroll it, and LB / RB's new tab scrolls into view. The port of TabStrip.test.tsx.

pub(super) mod page;

use std::cell::{Cell, RefCell};

use dioxus::prelude::*;
use serde_json::{json, Value};

use self::page::{page_test, Calls, Dispatched, El, Layout, Page, Px};
use super::tab_strip::TabStrip;
use crate::input::focus::init_focus;
use crate::input::stick_scroll_x::dispatch_stick_x;
use crate::lib::library_view::LibraryTab;
use crate::window_local::WindowLocal;

const FADE: f64 = 24.0;
const TAB_W: f64 = 200.0;
const TAB_PITCH: f64 = 300.0;

static ON_SELECT: Calls<String> = WindowLocal::new(|| RefCell::new(Vec::new()));
static ON_ADD: WindowLocal<Cell<usize>> = WindowLocal::new(|| Cell::new(0));

/// What the test renders the strip with.
#[derive(Clone, PartialEq)]
struct Shown {
    active: String,
    shown: bool,
}
static SHOWN: GlobalSignal<Shown> = Signal::global(|| Shown {
    active: "t0".to_string(),
    shown: true,
});

#[allow(non_snake_case)]
fn Strip() -> Element {
    let Shown { active, shown } = SHOWN();
    let labels = [
        "All Games",
        "Steam",
        "Epic",
        "G.O.G",
        "EA App",
        "Battle.Net",
    ];
    let tabs: Vec<LibraryTab> = labels
        .iter()
        .enumerate()
        .map(|(i, label)| LibraryTab {
            id: format!("t{i}"),
            label: label.to_string(),
            ..Default::default()
        })
        .collect();
    rsx! {
        TabStrip {
            tabs,
            active,
            on_select: move |id: String| ON_SELECT.with_mut(|calls| calls.push(id)),
            on_add: move |_| ON_ADD.set(ON_ADD.get() + 1),
            shown,
        }
    }
}

/// The strip in its window, and the fake layout: the strip's box and its content, in pixels (the bar's track is 400 by
/// 8).
struct Host {
    page: Page,
    viewport: Px,
    content: Px,
}

impl Host {
    async fn mount_with(content: f64) -> Self {
        let viewport = Px::new(500.0);
        let content = Px::new(content);
        let layout = {
            let (viewport, content) = (viewport.clone(), content.clone());
            move |el: &El, _: &El| {
                let mut layout = Layout::default();
                if el.has_class("library__tabs") {
                    layout.client_width = viewport.get();
                    layout.scroll_width = content.get().max(viewport.get());
                } else if el.has_class("library__tabs-scrollbar") {
                    layout.client_width = 400.0;
                    layout.client_height = 8.0;
                } else if el.has_class("library__tabs-strip") {
                    layout.offset_width = content.get();
                    layout.padding_left = FADE;
                } else if let Some(id) = el.attr("data-tab-id") {
                    // Tab n starts at the strip's 24px side padding (the fade) plus n tab pitches.
                    let n: f64 = id[1..].parse().expect("a tab's number");
                    layout.offset_width = TAB_W;
                    layout.offset_left = FADE + n * TAB_PITCH;
                }
                layout
            }
        };
        let mut page = Page::new(Strip, layout);
        page.run(init_focus);
        page.render().await;
        Self {
            page,
            viewport,
            content,
        }
    }

    async fn mount() -> Self {
        Self::mount_with(2000.0).await
    }

    async fn show(&mut self, active: &str, shown: bool) {
        let next = Shown {
            active: active.to_string(),
            shown,
        };
        self.page.run(|| *SHOWN.write() = next);
        self.page.settle().await;
    }

    fn strip_box(&self) -> El {
        self.page.find(".library__tabs").expect("the strip's box")
    }
    fn bar(&self) -> Option<El> {
        self.page.find(".library__tabs-scrollbar")
    }
    fn thumb(&self) -> El {
        self.page
            .find(".library__tabs-scrollbar-thumb")
            .expect("the pill")
    }
    fn tab(&self, label: &str) -> El {
        self.page
            .host()
            .all("[role=\"tab\"]")
            .into_iter()
            .find(|el| el.text() == label)
            .expect("the tab")
            .clone()
    }
    fn scrolls(&self) -> bool {
        self.page.find(".library__tabs-group--scrolls").is_some()
    }
    fn scroll_left(&self) -> f64 {
        self.page.scroll_left(&self.strip_box())
    }
    fn dragging(&self) -> bool {
        self.page
            .has_class(&self.strip_box(), "library__tabs--dragging")
    }
    fn selected(&self) -> Vec<String> {
        self.page.run(|| ON_SELECT.cloned())
    }

    async fn resize(&mut self) {
        self.page.dispatch_window("resize", json!({})).await;
    }

    /// A mouse pointer event; the left button is held during a down / move.
    async fn pointer(&mut self, event: &str, target: &El, x: f64) {
        let buttons = i32::from(!matches!(event, "pointerup" | "pointercancel"));
        self.page
            .dispatch(target, event, mouse(x, 10.0, buttons))
            .await;
    }

    async fn click(&mut self, target: &El) {
        self.page.dispatch(target, "click", json!({})).await;
    }

    async fn wheel(&mut self, target: &El, delta_y: f64) -> Dispatched {
        self.page
            .dispatch(target, "wheel", json!({ "deltaY": delta_y }))
            .await
    }

    async fn stick(&mut self, deflection: f64) -> bool {
        let handled = self.page.run(|| dispatch_stick_x(deflection, 16.0));
        self.page.settle().await;
        handled
    }
}

fn mouse(x: f64, y: f64, buttons: i32) -> Value {
    json!({
        "button": 0, "buttons": buttons, "clientX": x, "clientY": y, "pointerId": 1, "pointerType": "mouse",
    })
}

#[test]
fn shows_the_bar_only_while_the_tabs_do_not_fit_following_resizes() {
    page_test(async {
        let mut host = Host::mount_with(480.0).await;
        assert!(host.bar().is_none());
        assert!(!host.scrolls());

        host.content.set(2000.0);
        host.resize().await;
        assert_eq!(
            host.bar().expect("the bar").attr("aria-hidden"),
            Some("true")
        );
        assert!(host.scrolls());

        // Wider window: everything fits again, the bar goes.
        host.viewport.set(2100.0);
        host.resize().await;
        assert!(host.bar().is_none());
    });
}

#[test]
fn sizes_the_pill_by_the_visible_share_and_moves_it_with_the_scroll() {
    page_test(async {
        let mut host = Host::mount().await;
        // 500 of 2000 visible on a 400px track: a 100px pill.
        assert_eq!(host.page.style(&host.thumb(), "width"), "100px");
        assert_eq!(
            host.page.style(&host.thumb(), "transform"),
            "translateX(0px)"
        );
        let strip_box = host.strip_box();
        host.page.set_scroll_left(&strip_box, 750.0).await;
        assert_eq!(
            host.page.style(&host.thumb(), "transform"),
            "translateX(150px)"
        );
        // More tabs (a longer strip): a shorter pill.
        host.content.set(4000.0);
        host.resize().await;
        assert_eq!(host.page.style(&host.thumb(), "width"), "50px");
    });
}

#[test]
fn drags_the_strip_past_a_small_threshold_and_the_release_selects_no_tab() {
    page_test(async {
        let mut host = Host::mount().await;
        let steam = host.tab("Steam");
        host.pointer("pointerdown", &steam, 300.0).await;
        host.pointer("pointermove", &steam, 296.0).await;
        assert_eq!(host.scroll_left(), 0.0);
        host.pointer("pointermove", &steam, 240.0).await;
        assert_eq!(host.scroll_left(), 60.0);
        assert!(host.dragging());
        host.pointer("pointerup", &steam, 240.0).await;
        host.click(&steam).await;
        assert!(host.selected().is_empty());
        assert!(!host.dragging());
    });
}

#[test]
fn still_selects_a_tab_on_a_plain_click_or_a_tiny_wobble() {
    page_test(async {
        let mut host = Host::mount().await;
        let epic = host.tab("Epic");
        host.pointer("pointerdown", &epic, 300.0).await;
        host.pointer("pointermove", &epic, 303.0).await;
        host.pointer("pointerup", &epic, 303.0).await;
        host.click(&epic).await;
        assert_eq!(host.selected(), ["t2"]);
        assert_eq!(host.scroll_left(), 0.0);
    });
}

#[test]
fn scrolls_sideways_with_the_wheel_a_vertical_wheel_too_keeping_it_from_the_library_behind() {
    page_test(async {
        let mut host = Host::mount().await;
        let strip_box = host.strip_box();
        let wheel = host.wheel(&strip_box, 120.0).await;
        assert_eq!(host.scroll_left(), 120.0);
        assert!(wheel.default_prevented);
        assert!(!wheel.reached_host);
    });
}

#[test]
fn leaves_the_wheel_alone_when_the_tabs_fit() {
    page_test(async {
        let mut host = Host::mount_with(400.0).await;
        let strip_box = host.strip_box();
        let wheel = host.wheel(&strip_box, -120.0).await;
        assert!(!wheel.default_prevented);
        assert!(wheel.reached_host);
    });
}

#[test]
fn scrolls_with_the_right_stick_while_the_library_is_shown_and_the_tabs_do_not_fit() {
    page_test(async {
        let mut host = Host::mount().await;
        assert!(host.stick(1.0).await);
        let after = host.scroll_left();
        assert!(after > 0.0);
        host.stick(-1.0).await;
        assert!(host.scroll_left() < after);

        // Not shown (a modal over it, leaving): the stick is not the strip's.
        host.show("t0", false).await;
        assert!(!host.stick(1.0).await);

        // Everything fits: nothing to scroll.
        host.content.set(400.0);
        host.show("t0", true).await;
        host.resize().await;
        assert!(!host.stick(1.0).await);
    });
}

#[test]
fn drags_the_pill_and_pages_from_the_track() {
    page_test(async {
        let mut host = Host::mount().await;
        // The pill (100px on a 400px track) dragged 150px: 150 / 300 of the 1500px scroll range.
        let thumb = host.thumb();
        host.pointer("pointerdown", &thumb, 50.0).await;
        assert!(host
            .thumb()
            .has_class("library__tabs-scrollbar-thumb--dragging"));
        host.pointer("pointermove", &thumb, 200.0).await;
        assert_eq!(host.scroll_left(), 750.0);
        host.pointer("pointerup", &thumb, 200.0).await;
        assert!(!host
            .thumb()
            .has_class("library__tabs-scrollbar-thumb--dragging"));

        // A press on the track left of the pill pages back by 0.8 of the visible width.
        let bar = host.bar().expect("the bar");
        host.pointer("pointerdown", &bar, 10.0).await;
        assert_eq!(host.scroll_left(), 750.0 - 400.0);
    });
}

/// Not in the original: its pointerup never scrolled; here the release applies the last move, if there was one.
#[test]
fn a_press_on_the_pill_that_never_moves_leaves_a_scroll_under_way_alone() {
    page_test(async {
        let mut host = Host::mount().await;
        let thumb = host.thumb();
        host.pointer("pointerdown", &thumb, 50.0).await;
        // The page the track was asked for goes on scrolling.
        let strip_box = host.strip_box();
        host.page.set_scroll_left(&strip_box, 300.0).await;
        host.pointer("pointerup", &thumb, 50.0).await;
        assert_eq!(host.scroll_left(), 300.0);
        assert!(!host
            .thumb()
            .has_class("library__tabs-scrollbar-thumb--dragging"));
    });
}

#[test]
fn scrolls_the_tab_lb_rb_moves_to_fully_into_view_clear_of_the_faded_ends() {
    page_test(async {
        let mut host = Host::mount().await;
        assert_eq!(host.scroll_left(), 0.0);
        host.show("t5", true).await;
        // Battle.Net: 1524..1724; the visible area less the 24px fades must hold it whole. The 2000px strip has room
        // for that: it scrolls to 1500 at most.
        let left = host.scroll_left();
        assert_eq!(left, 1724.0 + FADE - 500.0);
        assert!(1524.0 >= left + FADE);
        assert!(1724.0 <= left + 500.0 - FADE);
        // Back to the first tab: it lands past the left fade (scroll_left 0, the strip's own padding).
        host.show("t0", true).await;
        assert_eq!(host.scroll_left(), 0.0);
    });
}

#[test]
fn scrolls_with_the_wheel_over_the_scroll_bar_too_keeping_it_from_the_library_behind() {
    page_test(async {
        let mut host = Host::mount().await;
        for target in [host.bar().expect("the bar"), host.thumb()] {
            let wheel = host.wheel(&target, 100.0).await;
            assert!(wheel.default_prevented);
            assert!(!wheel.reached_host);
        }
        assert_eq!(host.scroll_left(), 200.0);
        // A wheel up over the bar scrolls back, and never reaches the page behind the strip.
        let bar = host.bar().expect("the bar");
        let up = host.wheel(&bar, -500.0).await;
        assert_eq!(host.scroll_left(), 0.0);
        assert!(!up.reached_host);
    });
}

#[test]
fn forgets_a_press_released_off_the_strip_a_later_hover_with_no_button_neither_drags_nor_blocks_clicks(
) {
    page_test(async {
        let mut host = Host::mount().await;
        let steam = host.tab("Steam");
        host.pointer("pointerdown", &steam, 300.0).await;
        host.page
            .dispatch(&steam, "pointermove", mouse(303.0, 60.0, 1))
            .await;
        // Released over the grid / outside the window: the strip never sees this pointerup.
        host.page
            .dispatch_window("pointerup", mouse(303.0, 400.0, 0))
            .await;
        host.page
            .dispatch(&steam, "pointermove", mouse(200.0, 10.0, 0))
            .await;
        assert_eq!(host.scroll_left(), 0.0);
        assert!(!host.dragging());
        host.click(&steam).await;
        assert_eq!(host.selected(), ["t1"]);
    });
}

#[test]
fn ends_a_pending_press_when_a_mouse_moves_with_no_button_held_even_without_a_pointerup() {
    page_test(async {
        let mut host = Host::mount().await;
        let epic = host.tab("Epic");
        host.pointer("pointerdown", &epic, 300.0).await;
        host.page
            .dispatch(&epic, "pointermove", mouse(150.0, 10.0, 0))
            .await;
        host.page
            .dispatch(&epic, "pointermove", mouse(100.0, 10.0, 1))
            .await;
        assert_eq!(host.scroll_left(), 0.0);
        assert!(!host.dragging());
    });
}

#[test]
fn clears_the_drag_on_pointercancel_the_browser_took_the_touch_over_and_the_next_tap_selects() {
    page_test(async {
        let mut host = Host::mount().await;
        let steam = host.tab("Steam");
        host.pointer("pointerdown", &steam, 300.0).await;
        host.pointer("pointermove", &steam, 250.0).await;
        assert!(host.dragging());
        host.pointer("pointercancel", &steam, 250.0).await;
        assert!(!host.dragging());
        host.pointer("pointerdown", &steam, 250.0).await;
        host.pointer("pointerup", &steam, 250.0).await;
        host.click(&steam).await;
        assert_eq!(host.selected(), ["t1"]);
    });
}

#[test]
fn a_drag_that_starts_on_plus_scrolls_and_does_not_add_a_tab() {
    page_test(async {
        let mut host = Host::mount().await;
        let add = host.page.find(".library__tab--add").expect("the +");
        host.pointer("pointerdown", &add, 300.0).await;
        host.pointer("pointermove", &add, 200.0).await;
        host.pointer("pointerup", &add, 200.0).await;
        host.click(&add).await;
        assert_eq!(host.scroll_left(), 100.0);
        assert_eq!(host.page.run(|| ON_ADD.get()), 0);
        // Its own click still adds one.
        host.click(&add).await;
        assert_eq!(host.page.run(|| ON_ADD.get()), 1);
    });
}

#[test]
fn adds_up_a_light_right_stick_push_instead_of_losing_it_to_pixel_snapping() {
    page_test(async {
        let mut host = Host::mount().await;
        // 0.1 deflection over 16ms is about 0.22px a frame: whole pixels must still come through, both ways.
        for _ in 0..20 {
            host.stick(0.1).await;
        }
        let right = host.scroll_left();
        assert!(right >= 4.0);
        for _ in 0..20 {
            host.stick(-0.1).await;
        }
        assert!(host.scroll_left() <= right - 3.0);
    });
}
