//! Scrolling the Library's tab strip while its tabs do not fit: whether they do, and the drag, the wheel and the right
//! stick that scroll them. The port of useTabScroll.ts.

use std::cell::Cell;

use dioxus::core::Task;
use dioxus::prelude::*;

use crate::dom::{self, ops, Batch, DomEvent, EventReply, ListenOptions, NodeRef};
use crate::input::stick_scroll_x::register_stick_x;
use crate::lib::h_scroll::{carry_step, is_drag, overflows, stick_step_x, wheel_delta_x};
use crate::react::*;
use crate::rt::{self, spawn, Timer};
use crate::state::settings::SETTINGS_STORE;

/// Class the strip's box carries while a pointer drags it (grabbing cursor, no hover colours).
pub const DRAGGING_CLASS: &str = "library__tabs--dragging";

/// How long after a drag's release the click it makes is still expected.
///
/// PORT-NOTE: a zero timeout in the original (the browser sends that click in the same task as the pointerup). Here
/// both arrive as messages of their own, so a zero timeout could run between them and let the click select a tab. The
/// next press ends the wait too, so no click of its own is ever taken.
const SWALLOW_CLICK_MS: u64 = 250;

/// Whether moves should animate: PlayOut's Animations setting and the system's reduced-motion preference.
///
/// PORT-NOTE: async, as the preference is asked of the page.
pub async fn smooth_scrolls() -> bool {
    let animations = SETTINGS_STORE.with(|s| s.settings.as_ref().map_or(true, |s| s.ui.animations));
    animations && !dom::match_media("(prefers-reduced-motion: reduce)").await
}

/// Whether the tab strip's content (`strip_ref`, max-content wide) is wider than its box (`viewport_ref`), kept
/// current as either resizes (the window, a tab added / removed / renamed, the language, the zoom, the display font
/// loading).
///
/// PORT-NOTE: the original measured before paint; the answer comes from the page here, so the bar can appear or go one
/// frame after the tabs that changed it.
pub fn use_strip_overflow(viewport_ref: NodeRef, strip_ref: NodeRef) -> bool {
    let mut overflow = use_signal(|| false);
    let measure = use_callback(move |_: ()| {
        spawn(async move {
            let mut batch = Batch::new();
            let viewport = batch.push(viewport_ref, ops::metrics());
            let strip = batch.push(strip_ref, ops::metrics());
            let Some(done) = batch.run().await else {
                return;
            };
            let (Some(viewport), Some(strip)) = (done.get(viewport), done.get(strip)) else {
                return;
            };
            // The strip is max-content wide: its own width is the content's, also before the viewport has scrolled.
            let content = viewport.scroll_width.max(strip.offset_width);
            set_if_changed(&mut overflow, overflows(content, viewport.client_width));
        });
    });

    // A callback runs in its component's scope, so the task belongs to the component; an effect has no scope to spawn in.
    let measure_with_fonts = use_callback(move |_: ()| {
        spawn(async move {
            dom::fonts_ready().await;
            measure.call(());
        })
    });

    use_effect_every_render(move || measure.call(()));

    use_effect_with((viewport_ref, strip_ref), move |&(viewport, strip)| {
        let stops = unsubscribe_all(vec![
            dom::listen(
                NodeRef::window(),
                "resize",
                ListenOptions::FRAME,
                move |_| measure.call(()),
            ),
            dom::observe_resize(viewport, move |_| measure.call(())),
            dom::observe_resize(strip, move |_| measure.call(())),
        ]);
        let fonts = measure_with_fonts.call(());
        move || {
            fonts.cancel();
            stops();
        }
    });

    overflow()
}

/// A pointer that went down on the strip.
#[derive(Clone, Copy)]
struct Press {
    id: i32,
    x: f64,
    y: f64,
    /// The strip's scroll_left when the pointer went down; `None` until the page has answered.
    left: Option<f64>,
    /// The task asking for it.
    reading: Task,
    /// How far the pointer has moved sideways, once it drags.
    dx: f64,
    dragging: bool,
}

/// Dragging the strip: the state the original kept in its effect. `Copy`; made of refs, so it never re-renders.
///
/// PORT-NOTE: the strip's pointerdown, pointerup, pointercancel and click are answered synchronously (`listen_sync`):
/// the click that ends a drag must find the drag already known here. Moves are only listened to while a pointer is
/// down (the original ignored the others).
#[derive(Clone, Copy)]
struct StripDrag {
    viewport: NodeRef,
    overflow: CopyValue<bool>,
    press: CopyValue<Option<Press>>,
    /// Ends the listeners a press adds.
    press_listeners: CopyValue<Option<Unsubscribe>>,
    swallow_click: CopyValue<bool>,
    swallow_timer: CopyValue<Option<Timer>>,
    /// Asks the page for the press's `left`.
    read_left: Callback<(), Task>,
}

fn use_strip_drag(viewport: NodeRef, overflow: CopyValue<bool>) -> StripDrag {
    let mut press = use_ref(|| None::<Press>);
    let press_listeners = use_ref(|| None::<Unsubscribe>);
    let swallow_click = use_ref(|| false);
    let swallow_timer = use_ref(|| None::<Timer>);
    let read_left = use_callback(move |_: ()| {
        spawn(async move {
            let Some(metrics) = viewport.metrics().await else {
                return;
            };
            let Some(mut current) = press() else {
                return;
            };
            current.left = Some(metrics.scroll_left);
            press.set(Some(current));
            // It dragged meanwhile.
            if current.dragging {
                viewport.set_scroll_left(metrics.scroll_left - current.dx);
            }
        })
    });
    StripDrag {
        viewport,
        overflow,
        press,
        press_listeners,
        swallow_click,
        swallow_timer,
        read_left,
    }
}

impl StripDrag {
    /// A press that ends without dragging anywhere (released off the strip before the threshold) or a mouse that moves
    /// with no button held: forget it, so a later hover never drags and the tabs stay clickable.
    fn drop_press(mut self) {
        let press = self.press.replace(None);
        if let Some(press) = press {
            press.reading.cancel();
            if press.dragging {
                self.viewport.remove_class(DRAGGING_CLASS);
            }
        }
        let stop = self.press_listeners.replace(None);
        if let Some(stop) = stop {
            stop();
        }
    }

    /// The press `event`'s pointer made, while it is down.
    fn press_of(self, event: &DomEvent) -> Option<Press> {
        (self.press)().filter(|press| press.id == event.pointer_id)
    }

    fn stop_swallow_timer(mut self) {
        rt::clear_timeout(self.swallow_timer.replace(None));
    }

    fn on_pointer_down(mut self, event: &DomEvent) {
        self.drop_press();
        self.swallow_click.set(false);
        if !(self.overflow)() {
            return;
        }
        if event.pointer_type == "mouse" && event.button != 0 {
            return;
        }
        let reading = self.read_left.call(());
        self.press.set(Some(Press {
            id: event.pointer_id,
            x: event.client_x,
            y: event.client_y,
            left: None,
            reading,
            dx: 0.0,
            dragging: false,
        }));
        let on_window_end = move |event: &DomEvent| {
            if self.press_of(event).is_some() {
                self.drop_press();
            }
        };
        // Bubble phase, and answered after the strip's own pointerup (a release on the strip): only a release
        // elsewhere.
        self.press_listeners.set(Some(unsubscribe_all(vec![
            dom::listen(
                self.viewport,
                "pointermove",
                ListenOptions::FRAME,
                move |event| self.on_pointer_move(event),
            ),
            dom::listen(
                NodeRef::window(),
                "pointerup",
                ListenOptions::DEFAULT,
                on_window_end,
            ),
            dom::listen(
                NodeRef::window(),
                "pointercancel",
                ListenOptions::DEFAULT,
                on_window_end,
            ),
        ])));
    }

    fn on_pointer_move(self, event: &DomEvent) {
        if self.press_of(event).is_none() {
            return;
        }
        if event.pointer_type == "mouse" && event.buttons & 1 == 0 {
            self.drop_press();
            return;
        }
        self.follow(event);
    }

    /// Scroll the strip with the pointer, once it has moved past the threshold.
    fn follow(mut self, event: &DomEvent) {
        let Some(mut press) = self.press_of(event) else {
            return;
        };
        let dx = event.client_x - press.x;
        if !press.dragging {
            if !is_drag(dx, event.client_y - press.y, None) {
                return;
            }
            press.dragging = true;
            self.viewport.add_class(DRAGGING_CLASS);
            // When the pointer is already gone, the drag simply ends with it.
            self.viewport.set_pointer_capture(event.pointer_id);
        }
        press.dx = dx;
        self.press.set(Some(press));
        if let Some(left) = press.left {
            self.viewport.set_scroll_left(left - dx);
        }
    }

    fn on_pointer_end(mut self, event: &DomEvent) {
        if self.press_of(event).is_none() {
            return;
        }
        let released = event.event_type == "pointerup";
        if released {
            // Moves come once a frame: the last one may still be on its way.
            self.follow(event);
        }
        if let Some(press) = self.press_of(event).filter(|press| press.dragging) {
            if press.left.is_none() {
                // Released before the page said where the strip was: nothing has scrolled it since.
                self.viewport.add_scroll(-press.dx, 0.0);
            }
            // The click this release makes (on the tab under it) must not select that tab.
            self.swallow_click.set(released);
            self.stop_swallow_timer();
            self.swallow_timer
                .set(Some(rt::set_timeout(SWALLOW_CLICK_MS, move || {
                    self.swallow_click.set(false);
                    self.swallow_timer.set(None);
                })));
        }
        self.drop_press();
    }

    fn on_click_capture(mut self) -> EventReply {
        if !self.swallow_click.replace(false) {
            return EventReply::NONE;
        }
        EventReply::PREVENT_AND_STOP
    }
}

/// `dom::listen_sync`; a test reads the answers in `LAST_REPLY`.
fn answer(
    target: NodeRef,
    event: &str,
    options: ListenOptions,
    mut handler: impl FnMut(&DomEvent) -> EventReply + 'static,
) -> Unsubscribe {
    dom::listen_sync(target, event, options, move |event| {
        let reply = handler(event);
        #[cfg(test)]
        LAST_REPLY.set(reply);
        reply
    })
}

/// What the last synchronous listener of the strip answered (a unit test has no page to give the answer to).
#[cfg(test)]
pub(super) static LAST_REPLY: crate::window_local::WindowLocal<Cell<EventReply>> =
    crate::window_local::WindowLocal::new(|| Cell::new(EventReply::NONE));

/// While the tabs overflow: drag the strip with the mouse or a finger (past a small threshold, so a click or tap on a
/// tab still selects it, and the click that ends a drag selects nothing), the wheel over the strip or its bar
/// (`box_ref`, which holds both) scrolls it sideways (a vertical wheel too, without reaching the page behind it), and
/// the right stick's left / right scrolls it on `layer` while `enabled`. When the tabs fit, none of these does anything
/// and the events go on as before.
pub fn use_strip_scrolling(
    viewport_ref: NodeRef,
    box_ref: NodeRef,
    overflow: bool,
    layer: &str,
    enabled: bool,
) {
    let overflow_ref = use_latest(overflow);
    let drag = use_strip_drag(viewport_ref, overflow_ref);
    // A wheel that turns in pages: the page has to say how wide one is.
    let scroll_pages = use_callback(move |pages: f64| {
        spawn(async move {
            if let Some(metrics) = viewport_ref.metrics().await {
                viewport_ref.add_scroll(pages * metrics.client_width, 0.0);
            }
        });
    });

    use_effect_with((viewport_ref, box_ref), move |&(viewport, box_)| {
        let on_wheel = move |event: &DomEvent| {
            if !overflow_ref() {
                return EventReply::NONE;
            }
            // In pages for deltaMode 2, else in pixels.
            let delta = wheel_delta_x(event, 1.0);
            if delta == 0.0 {
                return EventReply::NONE;
            }
            if event.delta_mode == 2 {
                scroll_pages.call(delta);
            } else {
                viewport.add_scroll(delta, 0.0);
            }
            // Over the tabs and their bar the wheel is theirs: the Library's wheel-up at the top of the grid must not
            // see it.
            EventReply::PREVENT_AND_STOP
        };
        let on_pointer_end = move |event: &DomEvent| {
            drag.on_pointer_end(event);
            EventReply::NONE
        };
        let stops = unsubscribe_all(vec![
            answer(
                viewport,
                "pointerdown",
                ListenOptions::DEFAULT,
                move |event| {
                    drag.on_pointer_down(event);
                    EventReply::NONE
                },
            ),
            answer(
                viewport,
                "pointerup",
                ListenOptions::DEFAULT,
                on_pointer_end,
            ),
            answer(
                viewport,
                "pointercancel",
                ListenOptions::DEFAULT,
                on_pointer_end,
            ),
            answer(viewport, "click", ListenOptions::CAPTURE, move |_| {
                drag.on_click_capture()
            }),
            answer(box_, "wheel", ListenOptions::DEFAULT, on_wheel),
        ]);
        move || {
            stops();
            drag.drop_press();
            drag.stop_swallow_timer();
        }
    });

    use_effect_with((layer.to_string(), enabled), move |(layer, enabled)| {
        if !*enabled {
            return no_cleanup();
        }
        // Sub-pixel steps (a light push) add up here instead of being lost to scrollLeft's pixel snapping.
        let carry = Cell::new(0.0);
        Some(register_stick_x(layer, move |deflection, ms| {
            if !overflow_ref() {
                return false;
            }
            let step = carry_step(carry.get(), stick_step_x(deflection, ms));
            carry.set(step.carry);
            if step.px != 0.0 {
                viewport_ref.add_scroll(step.px, 0.0);
            }
            true
        }))
    });
}
