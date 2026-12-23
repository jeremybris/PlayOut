//! The focus engine: spatial navigation between focusable components with the arrow keys / a D-pad.
//!
//! This is a Rust port of the npm package the original renderer used,
//! `@noriginmedia/norigin-spatial-navigation` **3.4.0**, which is nothing but a re-export of
//!
//! - `@noriginmedia/norigin-spatial-navigation-core` **4.2.0**: the engine (`SpatialNavigationService`: the
//!   registry of focusable components, `setFocus`, `smartNavigate`, the distance rules, the key listener, the
//!   scheduler, the layout adapters), ported in [`geometry`], [`scheduler`], [`adapter`] and [`service`];
//! - `@noriginmedia/norigin-spatial-navigation-react` **3.3.0**: `useFocusable` and `FocusContext`, ported in
//!   [`hooks`] for Dioxus.
//!
//! Those are the versions `upstream/package-lock.json` pins. Both packages are Copyright (c) Norigin Media and
//! published under the **MIT license**:
//!
//! > Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated
//! > documentation files (the "Software"), to deal in the Software without restriction, including without
//! > limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the
//! > Software, and to permit persons to whom the Software is furnished to do so, subject to the following
//! > conditions: The above copyright notice and this permission notice shall be included in all copies or
//! > substantial portions of the Software.
//! >
//! > THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED
//! > TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL
//! > THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF
//! > CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
//! > DEALINGS IN THE SOFTWARE.
//!
//! # How it works
//!
//! Every component that calls [`use_focusable`] registers a *focusable* under a focus key; its parent is the
//! focus key of the nearest [`FocusContext`] above it, so the focusables form a tree (leaves: buttons, tiles;
//! containers: rows, panels, screens). Exactly one key is *the focus*.
//!
//! - [`set_focus`] gives the focus to a leaf, or lets a container pass it down: to the child that had it last
//!   (`save_last_focused_child`), else to its `preferred_child_focus_key`, else to the child nearest the top
//!   left corner, level by level.
//! - [`navigate_by_direction`] moves it: among the siblings of the focused component that lie in that direction
//!   the nearest wins ([`geometry`]: siblings overlapping the focused one across the axis of travel count five
//!   times nearer than diagonal ones); when there is none the search goes on among the siblings of the parent,
//!   and so on up, until a container with `is_focus_boundary` stops it.
//! - Positions are measured in the page when they are needed ([`adapter::LayoutAdapter`]); everything else is
//!   plain Rust on the engine's registry.
//!
//! # What differs from the original
//!
//! The original measured the DOM synchronously; here a measurement is a message to the WebView and its answer.
//! So a focus change still never happens inside the call that asks for it (it did not in the original either:
//! the methods were `async`), but it takes until the page has answered rather than a few microtasks. Code that
//! must look at the outcome awaits [`idle`]. The other differences are marked `PORT-NOTE` where they are, and
//! what could not be ported is in `notes/not-ported/ui_spatial.md`.
//!
//! The engine is per window ([`service::service`]).

pub mod adapter;
#[cfg(test)]
mod document_order_tests;
pub mod geometry;
pub mod hooks;
pub(crate) mod scheduler;
pub mod service;
#[cfg(test)]
mod tests;
pub mod types;

use std::future::Future;

pub use adapter::{
    AdapterOptions, BaseWebAdapter, DomNodeFocusOptions, GetBoundingClientRectAdapter, KeyCodes,
    KeyEventListeners, LayoutAdapter, MeasureTarget, MeasuredLayouts,
};
pub use geometry::{DistanceCalculationFunction, DistanceCalculationMethod, WritingDirection};
pub use hooks::{
    use_focus_context, use_focusable, use_focusable_with, FocusContext, UseFocusableConfig, UseFocusableExtras,
    UseFocusableResult,
};
pub use service::{
    AddFocusablePayload, InitExtras, SetThrottleOptions, SpatialNavigationService, UpdateFocusablePayload,
    AUTO_RESTORE_FOCUS_DELAY,
};
pub use types::{
    ArrowPressHandler, ArrowReleaseHandler, Direction, EnterPressHandler, EnterReleaseHandler, FocusDetails,
    FocusHandler, FocusableComponentLayout, FocusableSibling, InitConfig, KeyMap, KeyPressDetails,
    NextFocusResolver, ParseDirectionError, UpdateFocusHandler, UtterTextHandler, ROOT_FOCUS_KEY,
};

use service::service;

/// `init(config)`: configure and enable the engine. A second call while it is enabled does nothing.
pub fn init(config: InitConfig) {
    service().init(config, InitExtras::default());
}

/// [`init`] with the options that are not in [`InitConfig`] (a layout adapter, the distance method, the
/// accessibility callback, ...).
pub fn init_with(config: InitConfig, extras: InitExtras) {
    service().init(config, extras);
}

/// `destroy()`: forget every focusable and disable the engine.
pub fn destroy() {
    service().destroy();
}

/// `setKeyMap(keyMap)`: the keys the engine's own key listener reacts to. Entries are legacy key codes as
/// decimal text (`"37"`) or `KeyboardEvent.code` / `KeyboardEvent.key` names (`"ArrowLeft"`).
pub fn set_key_map(key_map: KeyMap) {
    service().set_key_map(key_map);
}

/// `setThrottle({ throttle, throttleKeypresses })`.
pub fn set_throttle(options: SetThrottleOptions) {
    service().set_throttle(options);
}

/// `void setFocus(focusKey)`: fire and forget (see [`idle`]).
pub fn set_focus(focus_key: &str) {
    service().set_focus(focus_key, FocusDetails::default());
}

/// `void setFocus(focusKey, focusDetails)`.
pub fn set_focus_with(focus_key: &str, details: FocusDetails) {
    service().set_focus(focus_key, details);
}

/// `getCurrentFocusKey()`: the key that was focused last, also when its component has unmounted since (check
/// with [`does_focusable_exist`]); `None` before the first focus and after [`destroy`].
pub fn get_current_focus_key() -> Option<String> {
    service().get_current_focus_key()
}

/// `navigateByDirection(direction, focusDetails)`: fire and forget (see [`idle`]).
pub fn navigate_by_direction(direction: Direction, details: FocusDetails) {
    service().navigate_by_direction(direction, details);
}

/// `pause()`: the engine's own key listener and [`navigate_by_direction`] do nothing until [`resume`].
/// [`set_focus`] and the `SpatialNavigation::on_*` functions are not affected.
pub fn pause() {
    service().pause();
}

/// `resume()`.
pub fn resume() {
    service().resume();
}

/// `updateAllLayouts()`: measure every focusable again.
pub fn update_all_layouts() {
    service().update_all_layouts();
}

/// `doesFocusableExist(focusKey)`.
pub fn does_focusable_exist(focus_key: &str) -> bool {
    service().does_focusable_exist(focus_key)
}

/// `clearLastFocusedChild(focusKey)`: make a container forget which child had the focus last.
pub fn clear_last_focused_child(focus_key: &str) {
    service().clear_last_focused_child(focus_key);
}

/// `updateRtl(rtl)`.
pub fn update_rtl(rtl: bool) {
    service().update_rtl(rtl);
}

/// A future that completes when every focus change that was asked for has been made and reported: nothing
/// waiting, measuring or being delivered. Where the original looked at the focus "one macrotask later"
/// (`setTimeout(.., 0)` after a navigation), await this instead.
///
/// ```ignore
/// navigate_by_direction(Direction::Down, FocusDetails::default());
/// spawn(async move {
///     spatial::idle().await;
///     if get_current_focus_key() == before { /* nowhere to go */ }
/// });
/// ```
pub fn idle() -> impl Future<Output = ()> + 'static {
    service().idle()
}

/// The `SpatialNavigation` singleton of the original, as far as it was used directly (`input/focus.ts` drives
/// the focused component with the app's own input actions through these).
pub struct SpatialNavigation;

impl SpatialNavigation {
    /// The engine of the current window, for everything that has no shortcut here.
    pub fn service() -> std::rc::Rc<SpatialNavigationService> {
        service()
    }

    /// `SpatialNavigation.onEnterPress(details)`: call the focused component's `on_enter_press`.
    pub fn on_enter_press(details: KeyPressDetails) {
        service().on_enter_press(details);
    }

    /// `SpatialNavigation.onEnterRelease()`.
    pub fn on_enter_release() {
        service().on_enter_release();
    }

    /// `SpatialNavigation.onArrowPress(direction, details)`: the focused component's `on_arrow_press`; `false`
    /// when it consumed the press (navigation must not run), `true` otherwise (also when nothing is focused).
    pub fn on_arrow_press(direction: Direction, details: KeyPressDetails) -> bool {
        service().on_arrow_press(direction, details)
    }

    /// `SpatialNavigation.onArrowRelease(direction)`.
    pub fn on_arrow_release(direction: Direction) {
        service().on_arrow_release(direction);
    }

    /// `SpatialNavigation.isDescendantOf(focusKey, ancestorFocusKey)`.
    pub fn is_descendant_of(focus_key: &str, parent_focus_key: &str) -> bool {
        service().is_descendant_of(focus_key, parent_focus_key)
    }

    /// `SpatialNavigation.addFocusable(payload)`: what [`use_focusable`] does when a component mounts.
    pub fn add_focusable(payload: AddFocusablePayload) {
        service().add_focusable(payload);
    }

    /// `SpatialNavigation.removeFocusable({ focusKey })`.
    pub fn remove_focusable(focus_key: &str) {
        service().remove_focusable(focus_key);
    }

    /// `SpatialNavigation.updateFocusable(focusKey, payload)`.
    pub fn update_focusable(focus_key: &str, payload: UpdateFocusablePayload) {
        service().update_focusable(focus_key, payload);
    }

    /// `SpatialNavigation.getKeyMap()`.
    pub fn get_key_map() -> KeyMap {
        service().get_key_map()
    }
}
