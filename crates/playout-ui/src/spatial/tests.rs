//! Tests of the engine against a fake page (a [`LayoutAdapter`] that answers from a table of rectangles, one
//! task switch later, as the WebView does), and of the hooks in a headless window.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use dioxus::prelude::*;
use futures::future::LocalBoxFuture;

use crate::dom::NodeRef;
use crate::react::use_mount;
use crate::testing::{advance, settle, ui_test, ui_test_with_root};
use crate::window_local::WindowLocal;

use super::adapter::legacy_key_code;
use super::service::{service, MOUNT_GATE_TIMEOUT_MS};
use super::*;

type Log = Rc<RefCell<Vec<String>>>;

/// `[left, top, width, height]`.
type Rect = [f64; 4];

#[derive(Default)]
struct FakePage {
    rects: RefCell<HashMap<NodeRef, Rect>>,
    names: RefCell<HashMap<NodeRef, String>>,
    inner_width: Cell<Option<f64>>,
    /// The focus keys of every measurement asked for.
    measured: RefCell<Vec<Vec<String>>>,
    /// `focus <name>` / `blur <name>`: what the engine did to the nodes.
    marks: RefCell<Vec<String>>,
    listeners: RefCell<Option<KeyEventListeners>>,
    options: Cell<AdapterOptions>,
}

impl FakePage {
    fn name(&self, node: Option<NodeRef>) -> String {
        node.and_then(|node| self.names.borrow().get(&node).cloned())
            .unwrap_or_else(|| "?".to_string())
    }

    fn marks(&self) -> Vec<String> {
        std::mem::take(&mut *self.marks.borrow_mut())
    }

    fn measured(&self) -> Vec<Vec<String>> {
        std::mem::take(&mut *self.measured.borrow_mut())
    }

    fn codes(key: &str, code: &str) -> KeyCodes {
        KeyCodes {
            key_code: legacy_key_code(key, code),
            code: code.to_string(),
            key: key.to_string(),
        }
    }

    /// A `keydown` on the window. `true` when the engine took it.
    fn key_down(&self, key: &str) -> bool {
        let Some(listeners) = self.listeners.borrow().clone() else {
            return false;
        };
        match (listeners.key_for)(&Self::codes(key, key)) {
            Some(name) => {
                (listeners.key_down)(&name);
                true
            }
            None => false,
        }
    }

    fn key_up(&self, key: &str) {
        let Some(listeners) = self.listeners.borrow().clone() else {
            return;
        };
        if let Some(name) = (listeners.key_for)(&Self::codes(key, key)) {
            (listeners.key_up)(&name);
        }
    }
}

impl LayoutAdapter for FakePage {
    fn add_event_listeners(&self, listeners: KeyEventListeners, options: AdapterOptions) {
        *self.listeners.borrow_mut() = Some(listeners);
        self.options.set(options);
    }

    fn remove_event_listeners(&self) {
        *self.listeners.borrow_mut() = None;
    }

    fn measure_layouts(&self, targets: Vec<MeasureTarget>) -> LocalBoxFuture<'static, MeasuredLayouts> {
        self.measured
            .borrow_mut()
            .push(targets.iter().map(|target| target.focus_key.clone()).collect());
        let layouts = targets
            .iter()
            .map(|target| {
                let rect = target.node.and_then(|node| self.rects.borrow().get(&node).copied());
                match rect {
                    Some([left, top, width, height]) => FocusableComponentLayout {
                        node: target.node,
                        ..FocusableComponentLayout::from_rect(left, top, width, height)
                    },
                    None => FocusableComponentLayout {
                        node: target.node,
                        ..FocusableComponentLayout::default()
                    },
                }
            })
            .collect();
        let window_inner_width = self.inner_width.get();
        Box::pin(async move {
            // The page answers later, never inside the request.
            tokio::task::yield_now().await;
            MeasuredLayouts {
                layouts,
                window_inner_width,
            }
        })
    }

    fn blur_node(&self, node: Option<NodeRef>, _options: AdapterOptions) {
        let name = self.name(node);
        self.marks.borrow_mut().push(format!("blur {name}"));
    }

    fn focus_node(&self, node: Option<NodeRef>, _options: AdapterOptions) {
        let name = self.name(node);
        self.marks.borrow_mut().push(format!("focus {name}"));
    }
}

/// Wait until the engine has nothing left to do.
async fn quiet() {
    for _ in 0..3 {
        settle().await;
        service().idle().await;
    }
    settle().await;
}

struct Harness {
    page: Rc<FakePage>,
    log: Log,
    service: Rc<SpatialNavigationService>,
    payloads: RefCell<HashMap<String, AddFocusablePayload>>,
}

impl Harness {
    fn new() -> Self {
        Self::with(InitConfig::default(), InitExtras::default())
    }

    fn with(config: InitConfig, extras: InitExtras) -> Self {
        let page = Rc::new(FakePage::default());
        let service = service();
        service.init(
            config,
            InitExtras {
                layout_adapter: Some(page.clone() as Rc<dyn LayoutAdapter>),
                ..extras
            },
        );
        Self {
            page,
            log: Log::default(),
            service,
            payloads: RefCell::new(HashMap::new()),
        }
    }

    /// A focusable with the hook's defaults whose handlers write the log.
    fn payload(&self, key: &str, parent: &str, rect: Rect) -> AddFocusablePayload {
        let node = NodeRef::new();
        self.page.rects.borrow_mut().insert(node, rect);
        self.page.names.borrow_mut().insert(node, key.to_string());
        let focus_handler = |what: &'static str| -> FocusHandler {
            let log = self.log.clone();
            let key = key.to_string();
            Rc::new(move |_layout, details: FocusDetails| {
                let source = details.source.map(|source| format!("[{source}]")).unwrap_or_default();
                log.borrow_mut().push(format!("{key} {what}{source}"));
            })
        };
        let flag = |on: &'static str, off: &'static str| -> UpdateFocusHandler {
            let log = self.log.clone();
            let key = key.to_string();
            Rc::new(move |value| log.borrow_mut().push(format!("{key} {}", if value { on } else { off })))
        };
        AddFocusablePayload {
            node: Some(node),
            on_enter_press: {
                let log = self.log.clone();
                let key = key.to_string();
                Rc::new(move |details: KeyPressDetails| {
                    let count = details.pressed_keys.get("enter").copied().unwrap_or(0);
                    log.borrow_mut().push(format!("{key} enter {count}"));
                })
            },
            on_enter_release: {
                let log = self.log.clone();
                let key = key.to_string();
                Rc::new(move || log.borrow_mut().push(format!("{key} enter-release")))
            },
            on_arrow_press: {
                let log = self.log.clone();
                let key = key.to_string();
                Rc::new(move |direction, _details| {
                    log.borrow_mut().push(format!("{key} arrow {direction}"));
                    true
                })
            },
            on_arrow_release: {
                let log = self.log.clone();
                let key = key.to_string();
                Rc::new(move |direction| log.borrow_mut().push(format!("{key} arrow-release {direction}")))
            },
            on_focus: focus_handler("on_focus"),
            on_blur: focus_handler("on_blur"),
            on_update_focus: flag("focused", "unfocused"),
            on_update_has_focused_child: flag("has-child", "no-child"),
            ..AddFocusablePayload::new(key, parent)
        }
    }

    fn add(&self, key: &str, parent: &str, rect: Rect) {
        self.add_with(key, parent, rect, |_| {});
    }

    fn add_with(&self, key: &str, parent: &str, rect: Rect, change: impl FnOnce(&mut AddFocusablePayload)) {
        let mut payload = self.payload(key, parent, rect);
        change(&mut payload);
        self.payloads.borrow_mut().insert(key.to_string(), payload.clone());
        self.service.add_focusable(payload);
    }

    /// A row of leaves, 100 wide and 10 apart, starting at `left`.
    fn add_row(&self, keys: &[&str], parent: &str, left: f64, top: f64) {
        for (index, key) in keys.iter().enumerate() {
            self.add(key, parent, [left + index as f64 * 110.0, top, 100.0, 100.0]);
        }
    }

    /// What a re-render of the component passes: the settings it was added with, changed by `change`.
    fn update(&self, key: &str, change: impl FnOnce(&mut UpdateFocusablePayload)) {
        let added = self.payloads.borrow()[key].clone();
        let mut payload = UpdateFocusablePayload {
            node: added.node,
            preferred_child_focus_key: added.preferred_child_focus_key,
            focusable: added.focusable,
            is_focus_boundary: added.is_focus_boundary,
            focus_boundary_directions: added.focus_boundary_directions,
            on_enter_press: added.on_enter_press,
            on_enter_release: added.on_enter_release,
            on_arrow_press: added.on_arrow_press,
            on_arrow_release: added.on_arrow_release,
            on_focus: added.on_focus,
            on_blur: added.on_blur,
            accessibility_label: added.accessibility_label,
            next_focus_resolver: added.next_focus_resolver,
            measure_children_layout: added.measure_children_layout,
        };
        change(&mut payload);
        self.service.update_focusable(key, payload);
    }

    fn move_to(&self, key: &str, rect: Rect) {
        let node = self.payloads.borrow()[key].node.expect("a node");
        self.page.rects.borrow_mut().insert(node, rect);
    }

    async fn focus(&self, key: &str) {
        self.service.set_focus(key, FocusDetails::default());
        quiet().await;
    }

    async fn go(&self, direction: Direction) -> Option<String> {
        self.service.navigate_by_direction(direction, FocusDetails::default());
        quiet().await;
        self.current()
    }

    fn current(&self) -> Option<String> {
        self.service.get_current_focus_key()
    }

    fn log(&self) -> Vec<String> {
        std::mem::take(&mut *self.log.borrow_mut())
    }
}

fn some(key: &str) -> Option<String> {
    Some(key.to_string())
}

const ROOT: &str = ROOT_FOCUS_KEY;

// ---------------------------------------------------------------------------------------------------------------
// set_focus
// ---------------------------------------------------------------------------------------------------------------

#[test]
fn a_leaf_gets_the_focus_and_the_previous_one_loses_it() {
    ui_test(async {
        let h = Harness::new();
        h.add_row(&["a", "b"], ROOT, 0.0, 0.0);

        h.service.set_focus("a", FocusDetails::default());
        assert_eq!(h.current(), None, "the focus never changes inside the call");
        quiet().await;
        assert_eq!(h.current(), some("a"));
        assert_eq!(h.log(), ["a focused", "a on_focus"]);

        h.service.set_focus("b", FocusDetails::source("mouse"));
        quiet().await;
        assert_eq!(h.current(), some("b"));
        assert_eq!(
            h.log(),
            ["a unfocused", "b focused", "a on_blur[mouse]", "b on_focus[mouse]"]
        );
        assert_eq!(h.page.marks(), ["focus a", "blur a", "focus b"]);

        // Focusing the focused component again reports the focus again, as the original did.
        h.focus("b").await;
        assert_eq!(h.log(), ["b focused", "b on_focus"]);
        assert_eq!(h.page.marks(), ["focus b"]);
    });
}

#[test]
fn on_focus_gets_the_measured_layout() {
    ui_test(async {
        let h = Harness::new();
        let seen: Rc<RefCell<Vec<FocusableComponentLayout>>> = Rc::default();
        h.add_with("a", ROOT, [30.0, 40.0, 120.0, 60.0], |payload| {
            let seen = seen.clone();
            payload.on_focus = Rc::new(move |layout, _| seen.borrow_mut().push(layout));
        });
        h.focus("a").await;
        let seen = seen.borrow();
        assert_eq!(seen.len(), 1);
        let layout = &seen[0];
        assert_eq!(
            (layout.left, layout.top, layout.width, layout.height),
            (30.0, 40.0, 120.0, 60.0)
        );
        assert_eq!(layout.node, h.payloads.borrow()["a"].node);
        assert_eq!(h.service.get_layout("a").as_ref(), Some(layout));
    });
}

#[test]
fn a_container_passes_the_focus_to_its_last_focused_then_preferred_then_nearest_child() {
    ui_test(async {
        let h = Harness::new();
        h.add("row", ROOT, [0.0, 0.0, 400.0, 100.0]);
        h.add("c1", "row", [110.0, 0.0, 100.0, 100.0]);
        h.add("c2", "row", [0.0, 0.0, 100.0, 100.0]);
        h.add("c3", "row", [220.0, 0.0, 100.0, 100.0]);
        h.add("x", ROOT, [0.0, 200.0, 100.0, 100.0]);

        // Nothing remembered, nothing preferred: the child nearest the top left corner.
        h.focus("row").await;
        assert_eq!(h.current(), some("c2"));

        // The child that had the focus last.
        h.focus("c3").await;
        h.focus("x").await;
        h.focus("row").await;
        assert_eq!(h.current(), some("c3"));

        // Forgotten on request.
        h.service.clear_last_focused_child("row");
        h.focus("x").await;
        h.focus("row").await;
        assert_eq!(h.current(), some("c2"));

        // The preferred child, when nothing is remembered ...
        h.update("row", |payload| payload.preferred_child_focus_key = some("c1"));
        h.service.clear_last_focused_child("row");
        h.focus("x").await;
        h.focus("row").await;
        assert_eq!(h.current(), some("c1"));

        // ... and the remembered one before the preferred one.
        h.focus("c3").await;
        h.focus("x").await;
        h.focus("row").await;
        assert_eq!(h.current(), some("c3"));

        // A preferred child that does not take part, or is not below the container, does not count.
        h.service.clear_last_focused_child("row");
        h.update("c1", |payload| payload.focusable = false);
        h.update("row", |payload| payload.preferred_child_focus_key = some("c1"));
        h.focus("x").await;
        h.focus("row").await;
        assert_eq!(h.current(), some("c2"));
        h.service.clear_last_focused_child("row");
        h.update("row", |payload| payload.preferred_child_focus_key = some("x"));
        h.focus("x").await;
        h.focus("row").await;
        assert_eq!(h.current(), some("c2"));
    });
}

#[test]
fn a_container_that_does_not_save_its_last_focused_child_starts_over() {
    ui_test(async {
        let h = Harness::new();
        h.add_with("row", ROOT, [0.0, 0.0, 400.0, 100.0], |payload| {
            payload.save_last_focused_child = false;
            payload.preferred_child_focus_key = some("d2");
        });
        h.add_row(&["d1", "d2", "d3"], "row", 0.0, 0.0);
        h.add("x", ROOT, [0.0, 200.0, 100.0, 100.0]);

        h.focus("d3").await;
        h.focus("x").await;
        h.focus("row").await;
        assert_eq!(h.current(), some("d2"));
    });
}

#[test]
fn the_focus_goes_down_through_nested_containers() {
    ui_test(async {
        let h = Harness::new();
        h.add("screen", ROOT, [0.0, 0.0, 500.0, 300.0]);
        h.add("row2", "screen", [0.0, 110.0, 500.0, 100.0]);
        h.add("row1", "screen", [0.0, 0.0, 500.0, 100.0]);
        h.add_row(&["r1a", "r1b"], "row1", 0.0, 0.0);
        h.add_row(&["r2a", "r2b"], "row2", 0.0, 110.0);

        h.focus("screen").await;
        assert_eq!(h.current(), some("r1a"));
        assert!(h.service.is_descendant_of("r1a", "screen"));
        assert!(h.service.is_descendant_of("r1a", "row1"));
        assert!(h.service.is_descendant_of("r1a", ROOT));
        assert!(!h.service.is_descendant_of("r1a", "row2"));
        assert!(!h.service.is_descendant_of("screen", "row1"));
        assert!(!h.service.is_descendant_of("r1a", "r1a"));
        assert!(!h.service.is_descendant_of("nobody", "screen"));
    });
}

#[test]
fn an_unknown_key_is_remembered_and_focused_when_its_component_arrives() {
    ui_test(async {
        let h = Harness::new();
        h.add("a", ROOT, [0.0, 0.0, 100.0, 100.0]);
        h.focus("a").await;
        h.log();

        h.focus("late").await;
        assert_eq!(h.current(), some("late"));
        assert!(!h.service.does_focusable_exist("late"));
        assert_eq!(h.log(), ["a unfocused", "a on_blur"]);

        h.add("late", ROOT, [0.0, 200.0, 100.0, 100.0]);
        quiet().await;
        assert!(h.service.does_focusable_exist("late"));
        assert_eq!(h.log(), ["late focused", "late on_focus"]);

        // A container that arrives under a preset key passes the focus on to its preferred child, which may
        // arrive even later.
        h.focus("panel").await;
        h.add_with("panel", ROOT, [300.0, 0.0, 300.0, 300.0], |payload| {
            payload.preferred_child_focus_key = some("kid");
        });
        quiet().await;
        assert_eq!(h.current(), some("kid"));
        h.log();
        h.add("kid", "panel", [300.0, 0.0, 100.0, 100.0]);
        quiet().await;
        assert_eq!(h.log(), ["kid focused", "kid on_focus", "panel on_focus"]);
    });
}

#[test]
fn a_preset_key_is_not_focused_when_the_option_is_off() {
    ui_test(async {
        let h = Harness::with(
            InitConfig::default(),
            InitExtras {
                focus_on_preset_key: Some(false),
                ..InitExtras::default()
            },
        );
        h.focus("late").await;
        h.add("late", ROOT, [0.0, 0.0, 100.0, 100.0]);
        quiet().await;
        assert_eq!(h.current(), some("late"));
        assert_eq!(h.log(), Vec::<String>::new());
    });
}

#[test]
fn the_root_key_or_no_key_focuses_the_force_focusable_component_nearest_the_top_left() {
    ui_test(async {
        let h = Harness::new();
        h.add("plain", ROOT, [0.0, 0.0, 50.0, 50.0]);
        h.focus(ROOT).await;
        assert_eq!(h.current(), None, "nothing can be forced");
        assert_eq!(h.go(Direction::Down).await, None);

        h.add_with("f1", ROOT, [300.0, 300.0, 200.0, 100.0], |payload| {
            payload.force_focus = true
        });
        h.add_with("f2", ROOT, [10.0, 60.0, 200.0, 100.0], |payload| {
            payload.force_focus = true
        });
        h.add_row(&["f1a", "f1b"], "f1", 300.0, 300.0);
        h.add_row(&["f2a", "f2b"], "f2", 10.0, 60.0);
        quiet().await;
        assert_eq!(h.service.get_forced_focus_key(), some("f2"));

        h.focus(ROOT).await;
        assert_eq!(h.current(), some("f2a"));

        h.focus("f1b").await;
        h.focus("").await;
        assert_eq!(h.current(), some("f2a"));
    });
}

#[test]
fn navigating_with_nothing_focused_forces_the_focus() {
    ui_test(async {
        let h = Harness::new();
        h.add_with("menu", ROOT, [0.0, 0.0, 300.0, 100.0], |payload| {
            payload.force_focus = true
        });
        h.add_row(&["m1", "m2"], "menu", 0.0, 0.0);
        quiet().await;
        assert_eq!(h.go(Direction::Right).await, some("m1"));

        // Also when the focused component is gone.
        h.service.remove_focusable("m1");
        assert_eq!(h.current(), some("m1"));
        assert_eq!(h.go(Direction::Right).await, some("m2"));
    });
}

// ---------------------------------------------------------------------------------------------------------------
// navigate_by_direction
// ---------------------------------------------------------------------------------------------------------------

#[test]
fn arrows_move_through_a_grid() {
    ui_test(async {
        let h = Harness::new();
        h.add("grid", ROOT, [0.0, 0.0, 330.0, 330.0]);
        for row in 0..3 {
            for column in 0..3 {
                h.add(
                    &format!("g{row}{column}"),
                    "grid",
                    [column as f64 * 110.0, row as f64 * 110.0, 100.0, 100.0],
                );
            }
        }
        h.focus("g11").await;
        assert_eq!(h.go(Direction::Right).await, some("g12"));
        assert_eq!(h.go(Direction::Down).await, some("g22"));
        assert_eq!(h.go(Direction::Left).await, some("g21"));
        assert_eq!(h.go(Direction::Left).await, some("g20"));
        assert_eq!(h.go(Direction::Up).await, some("g10"));
        assert_eq!(h.go(Direction::Up).await, some("g00"));
        // Nothing further up or left: the focus stays.
        assert_eq!(h.go(Direction::Up).await, some("g00"));
        assert_eq!(h.go(Direction::Left).await, some("g00"));
        assert_eq!(h.go(Direction::Right).await, some("g01"));
        assert_eq!(h.go(Direction::Right).await, some("g02"));
        assert_eq!(h.go(Direction::Right).await, some("g02"));
    });
}

#[test]
fn a_sibling_straight_ahead_beats_a_nearer_diagonal_one() {
    ui_test(async {
        let h = Harness::new();
        h.add("from", ROOT, [0.0, 0.0, 100.0, 100.0]);
        h.add("diagonal", ROOT, [110.0, 150.0, 100.0, 100.0]);
        h.add("ahead", ROOT, [200.0, 0.0, 100.0, 100.0]);
        h.focus("from").await;
        assert_eq!(h.go(Direction::Right).await, some("ahead"));
        // And a diagonal one is still reached when nothing is straight ahead.
        h.focus("from").await;
        assert_eq!(h.go(Direction::Down).await, some("diagonal"));
    });
}

#[test]
fn equal_candidates_resolve_to_the_first_registered() {
    ui_test(async {
        let h = Harness::new();
        h.add("from", ROOT, [0.0, 0.0, 100.0, 100.0]);
        h.add("twin-1", ROOT, [110.0, 0.0, 100.0, 100.0]);
        h.add("twin-2", ROOT, [110.0, 0.0, 100.0, 100.0]);
        h.focus("from").await;
        assert_eq!(h.go(Direction::Right).await, some("twin-1"));
    });
}

#[test]
fn navigation_goes_up_to_the_parents_siblings_and_back_into_the_last_focused_child() {
    ui_test(async {
        let h = Harness::new();
        h.add("screen", ROOT, [0.0, 0.0, 500.0, 300.0]);
        h.add_with("row1", "screen", [0.0, 0.0, 500.0, 100.0], |payload| {
            payload.track_children = true
        });
        h.add_with("row2", "screen", [0.0, 110.0, 500.0, 100.0], |payload| {
            payload.track_children = true
        });
        h.add_row(&["r1a", "r1b"], "row1", 0.0, 0.0);
        h.add_row(&["r2a", "r2b"], "row2", 0.0, 110.0);

        h.focus("r1b").await;
        assert_eq!(
            h.log(),
            [
                "r1b focused",
                "row1 has-child",
                "r1b on_focus",
                "row1 on_focus",
                "screen on_focus"
            ]
        );

        // Nothing below r1b in its row: the row below takes the focus and hands it to its first child.
        assert_eq!(h.go(Direction::Down).await, some("r2a"));
        assert_eq!(
            h.log(),
            [
                "r1b unfocused",
                "r2a focused",
                "row1 no-child",
                "row2 has-child",
                "r1b on_blur",
                "r2a on_focus",
                "row1 on_blur",
                "row2 on_focus"
            ]
        );

        assert_eq!(h.go(Direction::Right).await, some("r2b"));
        assert_eq!(h.log(), ["r2a unfocused", "r2b focused", "r2a on_blur", "r2b on_focus"]);

        // Back up: the row remembers where the focus was.
        assert_eq!(h.go(Direction::Up).await, some("r1b"));
        // And nothing above the first row.
        assert_eq!(h.go(Direction::Up).await, some("r1b"));
    });
}

#[test]
fn a_focus_boundary_keeps_navigation_inside() {
    ui_test(async {
        let h = Harness::new();
        h.add("out-left", ROOT, [0.0, 0.0, 100.0, 100.0]);
        h.add_with("modal", ROOT, [200.0, 0.0, 300.0, 100.0], |payload| {
            payload.is_focus_boundary = true
        });
        h.add_row(&["m1", "m2"], "modal", 200.0, 0.0);
        h.add("out-right", ROOT, [600.0, 0.0, 100.0, 100.0]);

        h.focus("m2").await;
        assert_eq!(h.go(Direction::Right).await, some("m2"));
        assert_eq!(h.go(Direction::Left).await, some("m1"));
        assert_eq!(h.go(Direction::Left).await, some("m1"));

        // A boundary for some directions only.
        h.update("modal", |payload| {
            payload.focus_boundary_directions = Some(vec![Direction::Left]);
        });
        assert_eq!(h.go(Direction::Left).await, some("m1"));
        assert_eq!(h.go(Direction::Right).await, some("m2"));
        assert_eq!(h.go(Direction::Right).await, some("out-right"));

        // No boundary at all.
        h.update("modal", |payload| payload.is_focus_boundary = false);
        h.focus("m1").await;
        assert_eq!(h.go(Direction::Left).await, some("out-left"));
    });
}

#[test]
fn a_component_that_is_not_focusable_is_skipped() {
    ui_test(async {
        let h = Harness::new();
        h.add_row(&["a", "b", "c"], ROOT, 0.0, 0.0);
        h.update("b", |payload| payload.focusable = false);
        h.focus("a").await;
        assert_eq!(h.go(Direction::Right).await, some("c"));
        h.update("b", |payload| payload.focusable = true);
        assert_eq!(h.go(Direction::Left).await, some("b"));
    });
}

#[test]
fn a_next_focus_resolver_replaces_the_geometry() {
    ui_test(async {
        let h = Harness::new();
        let asked: Rc<RefCell<Vec<String>>> = Rc::default();
        h.add_with("list", ROOT, [0.0, 0.0, 400.0, 100.0], |payload| {
            let asked = asked.clone();
            payload.next_focus_resolver = Some(Rc::new(move |direction, current, siblings| {
                let keys: Vec<&str> = siblings.iter().map(|sibling| sibling.focus_key.as_str()).collect();
                asked
                    .borrow_mut()
                    .push(format!("{direction} from {current} among {}", keys.join(",")));
                match direction {
                    Direction::Right => Some("c".to_string()),
                    _ => None,
                }
            }));
        });
        h.add_row(&["a", "b", "c"], "list", 0.0, 0.0);
        h.add("below", ROOT, [0.0, 200.0, 100.0, 100.0]);

        h.focus("a").await;
        assert_eq!(h.go(Direction::Right).await, some("c"));
        assert_eq!(asked.borrow().as_slice(), ["right from a among a,b,c"]);
        // No answer: the search goes on from the container.
        assert_eq!(h.go(Direction::Down).await, some("below"));
    });
}

#[test]
fn layouts_are_measured_again_once_they_are_stale() {
    ui_test(async {
        let h = Harness::new();
        h.add_row(&["a", "b", "c"], ROOT, 0.0, 0.0);
        h.focus("a").await;
        h.page.measured();

        // Within a frame of the last measurement only the current component is measured.
        h.move_to("b", [0.0, 500.0, 100.0, 100.0]);
        assert_eq!(h.go(Direction::Right).await, some("b"));
        assert_eq!(h.page.measured()[0], ["a"]);

        // Later the siblings are too, with the current one, in one request.
        h.focus("a").await;
        advance(20).await;
        h.page.measured();
        assert_eq!(h.go(Direction::Right).await, some("c"));
        assert_eq!(h.page.measured()[0], ["a", "b", "c"]);
        assert_eq!(h.go(Direction::Down).await, some("b"));

        // update_all_layouts measures everything.
        h.page.measured();
        h.service.update_all_layouts();
        quiet().await;
        assert_eq!(h.page.measured(), [["a", "b", "c"]]);
    });
}

#[test]
fn right_to_left_measures_the_origin_from_the_right() {
    ui_test(async {
        let h = Harness::with(
            InitConfig {
                rtl: true,
                ..InitConfig::default()
            },
            InitExtras::default(),
        );
        h.page.inner_width.set(Some(1000.0));
        h.add("row", ROOT, [0.0, 0.0, 1000.0, 100.0]);
        h.add("leftmost", "row", [0.0, 0.0, 100.0, 100.0]);
        h.add("middle", "row", [450.0, 0.0, 100.0, 100.0]);
        h.add("rightmost", "row", [900.0, 0.0, 100.0, 100.0]);

        h.focus("row").await;
        assert_eq!(h.current(), some("rightmost"));
        // Left is still left on the screen.
        assert_eq!(h.go(Direction::Left).await, some("middle"));
        assert_eq!(h.go(Direction::Left).await, some("leftmost"));
        assert_eq!(h.go(Direction::Right).await, some("middle"));

        h.service.update_rtl(false);
        h.service.clear_last_focused_child("row");
        h.focus("row").await;
        assert_eq!(h.current(), some("leftmost"));
    });
}

#[test]
fn pause_stops_navigation_but_not_the_direct_calls() {
    ui_test(async {
        let h = Harness::new();
        h.add_row(&["a", "b"], ROOT, 0.0, 0.0);
        h.focus("a").await;
        h.log();

        h.service.pause();
        assert_eq!(h.go(Direction::Right).await, some("a"));
        assert!(h.page.key_down("ArrowRight"));
        quiet().await;
        assert_eq!(h.current(), some("a"));
        assert_eq!(h.log(), Vec::<String>::new());

        // What the app's own input layer calls is not gated, and neither is set_focus.
        assert!(SpatialNavigation::on_arrow_press(
            Direction::Right,
            KeyPressDetails::default()
        ));
        SpatialNavigation::on_enter_press(KeyPressDetails::default());
        assert_eq!(h.log(), ["a arrow right", "a enter 0"]);
        h.focus("b").await;
        assert_eq!(h.current(), some("b"));

        h.service.resume();
        assert_eq!(h.go(Direction::Left).await, some("a"));
    });
}

// ---------------------------------------------------------------------------------------------------------------
// The registry
// ---------------------------------------------------------------------------------------------------------------

#[test]
fn parents_learn_about_their_focused_child_when_they_register_after_it() {
    ui_test(async {
        let h = Harness::new();
        // The child registers and takes the focus first; its container arrives afterwards.
        h.add("leaf", "box", [0.0, 0.0, 100.0, 100.0]);
        h.focus("leaf").await;
        assert_eq!(h.log(), ["leaf focused", "leaf on_focus"]);

        h.add_with("box", ROOT, [0.0, 0.0, 300.0, 100.0], |payload| {
            payload.track_children = true
        });
        quiet().await;
        assert_eq!(h.log(), ["box has-child", "box on_focus"]);

        // The container remembers the child although it was focused before the container existed.
        h.add("other", ROOT, [0.0, 200.0, 100.0, 100.0]);
        h.add("leaf-2", "box", [110.0, 0.0, 100.0, 100.0]);
        h.focus("other").await;
        assert_eq!(
            h.log(),
            [
                "leaf unfocused",
                "other focused",
                "box no-child",
                "leaf on_blur",
                "other on_focus",
                "box on_blur"
            ]
        );
        h.move_to("leaf", [220.0, 0.0, 100.0, 100.0]);
        h.focus("box").await;
        assert_eq!(h.current(), some("leaf"));
    });
}

#[test]
fn the_focus_goes_back_to_the_parent_when_the_focused_component_is_removed() {
    ui_test(async {
        let h = Harness::new();
        h.add("row", ROOT, [0.0, 0.0, 400.0, 100.0]);
        h.add_row(&["a", "b"], "row", 0.0, 0.0);
        h.focus("a").await;
        h.log();

        h.service.remove_focusable("a");
        // The key stays until the focus is restored; the renderer checks does_focusable_exist().
        assert_eq!(h.current(), some("a"));
        assert!(!h.service.does_focusable_exist("a"));
        assert_eq!(h.log(), ["a unfocused"]);

        advance(AUTO_RESTORE_FOCUS_DELAY - 1).await;
        quiet().await;
        assert_eq!(h.current(), some("a"));
        advance(1).await;
        quiet().await;
        assert_eq!(h.current(), some("b"));
        assert_eq!(h.log(), ["b focused", "b on_focus"]);
    });
}

#[test]
fn an_explicit_focus_cancels_the_restore() {
    ui_test(async {
        let h = Harness::new();
        h.add("row", ROOT, [0.0, 0.0, 400.0, 100.0]);
        h.add_row(&["a", "b"], "row", 0.0, 0.0);
        h.add("other", ROOT, [0.0, 200.0, 100.0, 100.0]);
        h.focus("a").await;

        h.service.remove_focusable("a");
        h.focus("other").await;
        advance(AUTO_RESTORE_FOCUS_DELAY * 2).await;
        quiet().await;
        assert_eq!(h.current(), some("other"));
    });
}

#[test]
fn several_removals_restore_the_focus_once_and_a_parent_may_opt_out() {
    ui_test(async {
        let h = Harness::new();
        h.add("screen", ROOT, [0.0, 0.0, 500.0, 300.0]);
        h.add("row", "screen", [0.0, 0.0, 400.0, 100.0]);
        h.add_row(&["a", "b"], "row", 0.0, 0.0);
        h.add("fallback", "screen", [0.0, 200.0, 100.0, 100.0]);
        h.focus("a").await;
        h.log();

        // The focused leaf goes, and a moment later its row (which had the focused child): the delay starts
        // over, and the focus is restored once, to the row's parent.
        h.service.remove_focusable("a");
        advance(100).await;
        h.service.remove_focusable("row");
        advance(AUTO_RESTORE_FOCUS_DELAY - 1).await;
        quiet().await;
        assert_eq!(h.current(), some("a"));
        advance(1).await;
        quiet().await;
        assert_eq!(h.current(), some("fallback"));
        assert_eq!(
            h.log(),
            ["a unfocused", "row unfocused", "fallback focused", "fallback on_focus"]
        );

        // auto_restore_focus: false on the parent.
        h.add_with("silent", ROOT, [600.0, 0.0, 300.0, 100.0], |payload| {
            payload.auto_restore_focus = false;
        });
        h.add_row(&["q1", "q2"], "silent", 600.0, 0.0);
        h.focus("q1").await;
        h.service.remove_focusable("q1");
        advance(AUTO_RESTORE_FOCUS_DELAY * 2).await;
        quiet().await;
        assert_eq!(h.current(), some("q1"));
    });
}

#[test]
fn a_removed_last_focused_child_is_forgotten() {
    ui_test(async {
        let h = Harness::new();
        h.add("row", ROOT, [0.0, 0.0, 400.0, 100.0]);
        h.add_row(&["a", "b", "c"], "row", 0.0, 0.0);
        h.add("other", ROOT, [0.0, 200.0, 100.0, 100.0]);
        h.focus("c").await;
        h.focus("other").await;
        h.service.remove_focusable("c");
        h.focus("row").await;
        assert_eq!(h.current(), some("a"));
    });
}

#[test]
fn components_are_considered_in_javascript_property_order() {
    ui_test(async {
        let h = Harness::new();
        h.add("list", ROOT, [0.0, 0.0, 100.0, 100.0]);
        for key in ["b", "a", "10", "2", "007"] {
            h.add(key, "list", [0.0, 0.0, 100.0, 100.0]);
        }
        // Integer-like keys first, ascending; the others as they were added.
        assert_eq!(h.service.focus_keys(), ["2", "10", "list", "b", "a", "007"]);
        // All children are equally near the origin: the first one wins.
        h.focus("list").await;
        assert_eq!(h.current(), some("2"));

        // A key that registers again keeps its place.
        h.add("b", "list", [0.0, 0.0, 100.0, 100.0]);
        assert_eq!(h.service.focus_keys(), ["2", "10", "list", "b", "a", "007"]);

        // The hook passes the place the component rendered at.
        h.add_with("late", "list", [0.0, 0.0, 100.0, 100.0], |payload| {
            payload.order = Some(0)
        });
        assert_eq!(h.service.focus_keys(), ["2", "10", "late", "list", "b", "a", "007"]);
    });
}

#[test]
fn destroy_forgets_everything_and_a_disabled_engine_does_nothing() {
    ui_test(async {
        let h = Harness::new();
        h.add_row(&["a", "b"], ROOT, 0.0, 0.0);
        h.focus("a").await;
        h.service.set_key_map(KeyMap {
            left: vec!["KeyA".into()],
            ..KeyMap::default()
        });

        h.service.destroy();
        assert_eq!(h.current(), None);
        assert!(!h.service.does_focusable_exist("a"));
        assert_eq!(h.service.get_key_map(), KeyMap::default());
        assert!(h.page.listeners.borrow().is_none());

        // Disabled: set_focus and navigation do nothing.
        h.add_row(&["c", "d"], ROOT, 0.0, 0.0);
        h.focus("c").await;
        assert_eq!(h.current(), None);
        assert_eq!(h.go(Direction::Right).await, None);

        // And it can be started again.
        let h = Harness::new();
        h.add_row(&["e", "f"], ROOT, 0.0, 200.0);
        h.focus("e").await;
        assert_eq!(h.current(), some("e"));
        // init() while enabled changes nothing.
        init(InitConfig {
            rtl: true,
            ..InitConfig::default()
        });
        assert!(h.page.listeners.borrow().is_some());
    });
}

// ---------------------------------------------------------------------------------------------------------------
// Presses
// ---------------------------------------------------------------------------------------------------------------

#[test]
fn presses_go_to_the_focused_component() {
    ui_test(async {
        let h = Harness::new();
        // Nothing focused: nothing to call, and an arrow may navigate.
        SpatialNavigation::on_enter_press(KeyPressDetails::default());
        SpatialNavigation::on_enter_release();
        SpatialNavigation::on_arrow_release(Direction::Up);
        assert!(SpatialNavigation::on_arrow_press(
            Direction::Up,
            KeyPressDetails::default()
        ));

        h.add_row(&["a", "b"], ROOT, 0.0, 0.0);
        h.add_with("stubborn", ROOT, [0.0, 200.0, 100.0, 100.0], |payload| {
            payload.on_arrow_press = Rc::new(|direction, _| direction != Direction::Up);
        });
        h.focus("a").await;
        h.log();

        let details = KeyPressDetails {
            pressed_keys: HashMap::from([("enter".to_string(), 3)]),
        };
        SpatialNavigation::on_enter_press(details);
        SpatialNavigation::on_enter_release();
        assert!(SpatialNavigation::on_arrow_press(
            Direction::Left,
            KeyPressDetails::default()
        ));
        SpatialNavigation::on_arrow_release(Direction::Left);
        assert_eq!(
            h.log(),
            ["a enter 3", "a enter-release", "a arrow left", "a arrow-release left"]
        );

        // A handler that answers false consumes the press.
        h.focus("stubborn").await;
        assert!(!SpatialNavigation::on_arrow_press(
            Direction::Up,
            KeyPressDetails::default()
        ));
        assert!(SpatialNavigation::on_arrow_press(
            Direction::Down,
            KeyPressDetails::default()
        ));

        // A focused component that stopped being focusable gets no enter and no release, but may be left.
        h.focus("a").await;
        h.log();
        h.update("a", |payload| payload.focusable = false);
        SpatialNavigation::on_enter_press(KeyPressDetails::default());
        SpatialNavigation::on_enter_release();
        SpatialNavigation::on_arrow_release(Direction::Left);
        assert_eq!(h.log(), Vec::<String>::new());
        assert!(SpatialNavigation::on_arrow_press(
            Direction::Right,
            KeyPressDetails::default()
        ));
        assert_eq!(h.log(), ["a arrow right"]);
        assert_eq!(h.go(Direction::Right).await, some("b"));

        // The handlers of the latest update are the ones called.
        h.update("b", |payload| {
            let log = h.log.clone();
            payload.on_enter_press = Rc::new(move |_| log.borrow_mut().push("b new handler".into()));
        });
        h.log();
        SpatialNavigation::on_enter_press(KeyPressDetails::default());
        assert_eq!(h.log(), ["b new handler"]);
    });
}

#[test]
fn the_key_listener_drives_the_focused_component() {
    ui_test(async {
        let h = Harness::new();
        h.add_row(&["a", "b", "c"], ROOT, 0.0, 0.0);
        h.add_with("wall", ROOT, [0.0, 200.0, 100.0, 100.0], |payload| {
            payload.on_arrow_press = Rc::new(|_, _| false);
        });
        h.focus("a").await;
        h.log();

        assert!(h.page.key_down("ArrowRight"));
        quiet().await;
        assert_eq!(h.current(), some("b"));
        h.page.key_up("ArrowRight");
        assert_eq!(
            h.log(),
            [
                "a arrow right",
                "a unfocused",
                "b focused",
                "a on_blur",
                "b on_focus",
                "b arrow-release right"
            ]
        );

        // Enter: the number of presses without a release is counted.
        assert!(h.page.key_down("Enter"));
        assert!(h.page.key_down("Enter"));
        h.page.key_up("Enter");
        assert!(h.page.key_down("Enter"));
        assert_eq!(h.log(), ["b enter 1", "b enter 2", "b enter-release", "b enter 1"]);
        h.page.key_up("Enter");
        h.log();

        // A key that is not in the key map is not the engine's.
        assert!(!h.page.key_down("Escape"));
        assert!(!h.page.key_down("a"));

        // A component that consumes the arrow keeps the focus.
        h.focus("wall").await;
        assert!(h.page.key_down("ArrowUp"));
        quiet().await;
        assert_eq!(h.current(), some("wall"));

        // The renderer's key map: nothing bound, the app's own input layer drives the engine.
        let unbound = || vec!["PlayOut:unbound".to_string()];
        h.service.set_key_map(KeyMap {
            left: unbound(),
            right: unbound(),
            up: unbound(),
            down: unbound(),
            enter: unbound(),
        });
        for key in ["ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown", "Enter"] {
            assert!(!h.page.key_down(key), "{key}");
        }

        // A key map with KeyboardEvent.code names.
        h.service.set_key_map(KeyMap {
            right: vec!["KeyD".into()],
            ..KeyMap::default()
        });
        let listeners = h.page.listeners.borrow().clone().expect("listeners");
        let key_d = KeyCodes {
            key_code: legacy_key_code("d", "KeyD"),
            code: "KeyD".into(),
            key: "d".into(),
        };
        assert_eq!((listeners.key_for)(&key_d), some("right"));
        assert_eq!(
            (listeners.key_for)(&FakePage::codes("ArrowLeft", "ArrowLeft")),
            some("left")
        );
        assert_eq!((listeners.key_for)(&FakePage::codes("ArrowRight", "ArrowRight")), None);
    });
}

#[test]
fn enter_with_nothing_focused_forces_the_focus() {
    ui_test(async {
        let h = Harness::new();
        h.add_with("menu", ROOT, [0.0, 0.0, 300.0, 100.0], |payload| {
            payload.force_focus = true
        });
        h.add_row(&["m1", "m2"], "menu", 0.0, 0.0);
        quiet().await;
        assert!(h.page.key_down("Enter"));
        quiet().await;
        assert_eq!(h.current(), some("m1"));
        assert!(!h.log().iter().any(|line| line.contains("enter")));
    });
}

#[test]
fn key_presses_are_throttled() {
    ui_test(async {
        let h = Harness::with(
            InitConfig {
                throttle: 100,
                ..InitConfig::default()
            },
            InitExtras::default(),
        );
        h.add_row(&["a", "b", "c", "d", "e"], ROOT, 0.0, 0.0);
        h.focus("a").await;

        h.page.key_down("ArrowRight");
        quiet().await;
        assert_eq!(h.current(), some("b"));
        // A repeat within the throttle is dropped.
        advance(50).await;
        h.page.key_down("ArrowRight");
        quiet().await;
        assert_eq!(h.current(), some("b"));
        // Releasing the key lifts the throttle: single presses are never dropped.
        h.page.key_up("ArrowRight");
        h.page.key_down("ArrowRight");
        quiet().await;
        assert_eq!(h.current(), some("c"));
        // A held key repeats once per throttle.
        advance(100).await;
        h.page.key_down("ArrowRight");
        quiet().await;
        assert_eq!(h.current(), some("d"));

        // throttle_keypresses: a release does not lift it.
        h.service.set_throttle(SetThrottleOptions {
            throttle: Some(100),
            throttle_keypresses: Some(true),
        });
        h.page.key_down("ArrowLeft");
        quiet().await;
        assert_eq!(h.current(), some("c"));
        h.page.key_up("ArrowLeft");
        h.page.key_down("ArrowLeft");
        quiet().await;
        assert_eq!(h.current(), some("c"));
        advance(100).await;
        h.page.key_down("ArrowLeft");
        quiet().await;
        assert_eq!(h.current(), some("b"));

        // No throttle.
        h.service.set_throttle(SetThrottleOptions::default());
        h.page.key_down("ArrowLeft");
        quiet().await;
        assert_eq!(h.current(), some("a"));
    });
}

#[test]
fn accessibility_labels_are_uttered_for_the_regions_the_focus_enters() {
    ui_test(async {
        let uttered: Rc<RefCell<Vec<String>>> = Rc::default();
        let h = Harness::with(
            InitConfig::default(),
            InitExtras {
                on_utter_text: Some({
                    let uttered = uttered.clone();
                    Rc::new(move |text| uttered.borrow_mut().push(text))
                }),
                ..InitExtras::default()
            },
        );
        fn label(text: &'static str) -> impl FnOnce(&mut AddFocusablePayload) {
            move |payload| payload.accessibility_label = Some(text.to_string())
        }
        h.add_with("screen", ROOT, [0.0, 0.0, 500.0, 300.0], label("Library"));
        h.add_with("row", "screen", [0.0, 0.0, 500.0, 100.0], label("Recently played"));
        h.add_with("a", "row", [0.0, 0.0, 100.0, 100.0], label("Game one"));
        h.add_with("b", "row", [110.0, 0.0, 100.0, 100.0], label("Game two"));
        h.add("silent", "row", [220.0, 0.0, 100.0, 100.0]);

        h.focus("a").await;
        h.focus("b").await;
        h.focus("b").await;
        h.focus("silent").await;
        assert_eq!(
            uttered.borrow().as_slice(),
            ["Library, Recently played, Game one", "Game two"]
        );
    });
}

// ---------------------------------------------------------------------------------------------------------------
// Waiting
// ---------------------------------------------------------------------------------------------------------------

#[test]
fn idle_waits_for_the_focus_to_arrive() {
    ui_test(async {
        let h = Harness::new();
        // Nothing going on: no wait.
        h.service.idle().await;

        h.add("row", ROOT, [0.0, 0.0, 400.0, 100.0]);
        h.add_row(&["a", "b"], "row", 0.0, 0.0);
        h.service.set_focus("row", FocusDetails::default());
        h.service.idle().await;
        assert_eq!(h.current(), some("a"));
        // The handlers have run by then too.
        assert_eq!(h.log(), ["a focused", "a on_focus", "row on_focus"]);

        h.service
            .navigate_by_direction(Direction::Right, FocusDetails::default());
        h.service.idle().await;
        assert_eq!(h.current(), some("b"));
    });
}

#[test]
fn a_focus_request_waits_for_components_that_have_rendered_but_not_registered() {
    ui_test(async {
        let h = Harness::new();
        h.add("screen", ROOT, [0.0, 0.0, 400.0, 100.0]);

        // Two children have rendered; their effects have not run yet.
        h.service.mount_pending();
        h.service.mount_pending();
        h.service.set_focus("screen", FocusDetails::default());
        settle().await;
        assert_eq!(h.current(), None);

        h.add("child-1", "screen", [0.0, 0.0, 100.0, 100.0]);
        h.service.mount_settled();
        settle().await;
        assert_eq!(h.current(), None);
        h.add("child-2", "screen", [110.0, 0.0, 100.0, 100.0]);
        h.service.mount_settled();
        quiet().await;
        assert_eq!(h.current(), some("child-1"));

        // A component that never registers does not hold the focus up for long.
        h.service.mount_pending();
        h.service.set_focus("child-2", FocusDetails::default());
        advance(MOUNT_GATE_TIMEOUT_MS - 1).await;
        assert_eq!(h.current(), some("child-1"));
        advance(1).await;
        quiet().await;
        assert_eq!(h.current(), some("child-2"));
    });
}

// ---------------------------------------------------------------------------------------------------------------
// The hooks
// ---------------------------------------------------------------------------------------------------------------

#[derive(Default)]
struct HookTest {
    /// What rendered and what was reported, in order.
    events: RefCell<Vec<String>>,
    show_first: Cell<Option<Signal<bool>>>,
    second_focusable: Cell<Option<Signal<bool>>>,
    focus_self: RefCell<HashMap<String, Callback<FocusDetails>>>,
}

static HOOK_TEST: WindowLocal<HookTest> = WindowLocal::new(HookTest::default);

fn hook_events() -> Vec<String> {
    std::mem::take(&mut *HOOK_TEST.handle().events.borrow_mut())
}

#[component]
fn Item(name: String, focusable: bool) -> Element {
    let test = HOOK_TEST.handle();
    let on_focus = use_hook(|| {
        let name = name.clone();
        let test = HOOK_TEST.handle();
        let handler: FocusHandler = Rc::new(move |_, details: FocusDetails| {
            let source = details.source.unwrap_or_default();
            test.events.borrow_mut().push(format!("{name} on_focus {source}"));
        });
        handler
    });
    let item = use_focusable(UseFocusableConfig {
        focus_key: Some(name.clone()),
        focusable: Some(focusable),
        on_focus: Some(on_focus),
        ..Default::default()
    });
    test.events
        .borrow_mut()
        .push(format!("{name} focused={}", item.focused));
    test.focus_self.borrow_mut().insert(name.clone(), item.focus_self);
    rsx! {
        div { "data-ref": "{item.node}", "data-focused": item.focused }
    }
}

#[component]
fn Generated() -> Element {
    let item = use_focusable(UseFocusableConfig::default());
    let parent = use_focus_context();
    HOOK_TEST
        .handle()
        .events
        .borrow_mut()
        .push(format!("generated {} in {parent}", item.focus_key));
    rsx! {
        div { "data-ref": "{item.node}" }
    }
}

fn hook_root() -> Element {
    let test = HOOK_TEST.handle();
    use_hook(|| {
        let page = Rc::new(FakePage::default());
        init_with(
            InitConfig::default(),
            InitExtras {
                layout_adapter: Some(page as Rc<dyn LayoutAdapter>),
                ..InitExtras::default()
            },
        );
    });
    let show_first = use_signal(|| true);
    let second_focusable = use_signal(|| true);
    use_hook(|| {
        test.show_first.set(Some(show_first));
        test.second_focusable.set(Some(second_focusable));
    });
    let parent = use_focus_context();
    let screen = use_focusable(UseFocusableConfig {
        focus_key: Some("screen".to_string()),
        track_children: Some(true),
        ..Default::default()
    });
    // What a screen of the renderer does: ask for the focus when it mounts. Its children have rendered by then,
    // but their own mount effects run after this one.
    use_mount(|| set_focus("screen"));
    test.events.borrow_mut().push(format!(
        "screen focused={} has_focused_child={} parent={parent}",
        screen.focused, screen.has_focused_child
    ));
    rsx! {
        FocusContext { value: screen.focus_key.clone(),
            if show_first() {
                Item { name: "item-1", focusable: true }
            }
            Item { name: "item-2", focusable: second_focusable() }
            Generated {}
        }
    }
}

#[test]
fn a_screen_that_asks_for_the_focus_when_it_mounts_ends_on_its_first_child() {
    ui_test_with_root(hook_root, async {
        quiet().await;
        assert_eq!(get_current_focus_key(), some("item-1"));
        assert!(does_focusable_exist("screen"));
        assert!(does_focusable_exist("item-2"));
        assert!(SpatialNavigation::is_descendant_of("item-1", "screen"));
        assert!(SpatialNavigation::is_descendant_of("screen", ROOT_FOCUS_KEY));

        let events = hook_events();
        // The first render of everything, in tree order, before any focus.
        assert_eq!(
            events[..4],
            [
                "screen focused=false has_focused_child=false parent=SN:ROOT",
                "item-1 focused=false",
                "item-2 focused=false",
                "generated sn:focusable-item-1 in screen",
            ]
        );
        // Then the focus arrives: the item and its tracking parent render again, and nothing else does.
        let mut rest = events[4..].to_vec();
        rest.sort();
        assert_eq!(
            rest,
            [
                "item-1 focused=true",
                "item-1 on_focus ",
                "screen focused=false has_focused_child=true parent=SN:ROOT",
            ]
        );

        // The registration order is the render order, whatever order the effects ran in.
        assert_eq!(
            SpatialNavigation::service().focus_keys(),
            ["screen", "item-1", "item-2", "sn:focusable-item-1"]
        );

        // focus_self.
        let focus_self = HOOK_TEST.handle().focus_self.borrow()["item-2"];
        focus_self.call(FocusDetails::source("mouse"));
        quiet().await;
        assert_eq!(get_current_focus_key(), some("item-2"));
        let mut events = hook_events();
        events.sort();
        assert_eq!(
            events,
            ["item-1 focused=false", "item-2 focused=true", "item-2 on_focus mouse"]
        );
    });
}

#[test]
fn a_changed_option_reaches_the_engine_and_the_focus_is_restored_after_an_unmount() {
    ui_test_with_root(hook_root, async {
        quiet().await;
        assert_eq!(get_current_focus_key(), some("item-1"));
        let test = HOOK_TEST.handle();

        // focusable: false on the second item, passed by a re-render.
        let mut second_focusable = test.second_focusable.get().expect("the root rendered");
        second_focusable.set(false);
        quiet().await;
        assert!(!SpatialNavigation::service().is_participating_focusable_component("item-2"));

        // The focused item unmounts: its container gets the focus back, and passes it to what is left.
        let mut show_first = test.show_first.get().expect("the root rendered");
        show_first.set(false);
        quiet().await;
        assert!(!does_focusable_exist("item-1"));
        assert_eq!(get_current_focus_key(), some("item-1"));
        advance(AUTO_RESTORE_FOCUS_DELAY).await;
        quiet().await;
        assert_eq!(get_current_focus_key(), some("sn:focusable-item-1"));

        // Focusable again, and mounted again: the item registers anew.
        second_focusable.set(true);
        show_first.set(true);
        quiet().await;
        assert!(SpatialNavigation::service().is_participating_focusable_component("item-2"));
        assert!(does_focusable_exist("item-1"));
        hook_events();
        set_focus("item-1");
        quiet().await;
        assert_eq!(get_current_focus_key(), some("item-1"));
        let events = hook_events();
        assert!(events.contains(&"item-1 focused=true".to_string()), "{events:?}");
        assert!(events.contains(&"item-1 on_focus ".to_string()), "{events:?}");
    });
}

fn headless_root() -> Element {
    // What input/focus.ts does at start-up, with the engine's own adapter: no page answers in a headless window.
    use_hook(|| {
        init(InitConfig {
            should_focus_dom_node: false,
            should_use_native_events: true,
            throttle: 0,
            throttle_keypresses: false,
            ..InitConfig::default()
        });
        let unbound = || vec!["PlayOut:unbound".to_string()];
        set_key_map(KeyMap {
            left: unbound(),
            right: unbound(),
            up: unbound(),
            down: unbound(),
            enter: unbound(),
        });
    });
    let screen = use_focusable(UseFocusableConfig {
        focus_key: Some("screen".to_string()),
        ..Default::default()
    });
    use_mount(|| set_focus("screen"));
    rsx! {
        FocusContext { value: screen.focus_key.clone(),
            Item { name: "item-1", focusable: true }
            Item { name: "item-2", focusable: true }
        }
    }
}

#[test]
fn the_engine_works_in_a_window_without_a_page() {
    ui_test_with_root(headless_root, async {
        quiet().await;
        // Nothing can be measured: every layout is empty, and the first component in render order wins.
        assert_eq!(get_current_focus_key(), some("item-1"));
        assert_eq!(
            SpatialNavigation::service()
                .get_layout("item-1")
                .map(|layout| layout.width),
            Some(0.0)
        );
        set_focus("item-2");
        idle().await;
        assert_eq!(get_current_focus_key(), some("item-2"));
        navigate_by_direction(Direction::Left, FocusDetails::default());
        idle().await;
        assert!(get_current_focus_key().is_some());
        destroy();
        assert_eq!(get_current_focus_key(), None);
    });
}
