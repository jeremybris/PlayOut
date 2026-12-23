//! Focus isolation for modals and sheets: the port of hooks/useFocusLayer.ts.
//!
//! The returned `node` goes on the modal's root element and `focus_key` into a `FocusContext` around its children
//! (Modal does both). The container is a focus boundary, so directional navigation never leaves it; on mount it pushes
//! an action layer, remembers the focused element and focuses its first (or preferred) focusable; when it is released
//! (the `closing` option turning true, or unmount) it pops the layer and restores the previous focus. When that element
//! vanished with the modal (the card that opened it was hidden or removed), focus lands in the layer that is now on top
//! instead, so directional input keeps working; the root case is the Library view's own focus effects.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use dioxus::prelude::*;

use crate::dom::NodeRef;
use crate::input::actions::{
    layer_order, pop_layer, push_layer, top_layer, top_layer_focus_key, ROOT_LAYER,
};
use crate::input::focus::{
    does_focusable_exist, get_current_focus_key, set_focus, use_focusable, UseFocusableConfig,
};
use crate::react::*;
use crate::rt::{self, Timer};
use crate::window_local::WindowLocal;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FocusLayerOptions {
    /// Focus key of the container; children's keys are conventionally prefixed with it.
    pub focus_key: String,
    /// Child to focus first instead of the one closest to the top-left corner.
    pub preferred_child_focus_key: Option<String>,
    /// Restore the previously focused element on release (default true).
    pub restore_focus: Option<bool>,
    /// Move focus into the layer on mount (default true).
    pub focus_on_mount: Option<bool>,
    /// The owner is playing its exit animation: release the layer now (pop it and restore focus) while the
    /// DOM stays mounted, so the layer below is interactive as soon as the close starts. Unmount releases too.
    pub closing: Option<bool>,
}

#[derive(Clone, PartialEq)]
pub struct FocusLayer {
    /// The original's `ref`: put `"data-ref": "{node}"` on the container's element.
    pub node: NodeRef,
    pub focus_key: String,
    /// Action layer id; provide it through LayerContext so use_action_handlers inside registers on this layer.
    pub layer_id: String,
    pub has_focused_child: bool,
    /// Move focus (back) into the layer, to its remembered/preferred/first child.
    pub focus_first: Callback<()>,
}

/// A layer that was released in the current tick hands its restore target to a layer that mounts right after
/// (a dialog replacing a sheet), so focus goes back to where the sequence started instead of to a focusable that no
/// longer exists.
struct PendingRestore {
    key: Option<String>,
    timer: Timer,
}

static PENDING_RESTORE: WindowLocal<RefCell<Option<PendingRestore>>> =
    WindowLocal::new(|| RefCell::new(None));

type Release = Rc<dyn Fn()>;

/// The releases of layers whose `closing` turned true in a render whose effects have not all run yet, by layer id.
///
/// PORT-NOTE: React ran the effects of one commit in tree order, so a closing modal released its layer before the modal
/// replacing it mounted. Dioxus orders them by the component's depth and then its scope id, so the new modal's may come
/// first: a layer that mounts runs what is due before it looks for a restore target.
static DUE_RELEASES: WindowLocal<RefCell<Vec<(String, Release)>>> =
    WindowLocal::new(|| RefCell::new(Vec::new()));

/// How many layers have rendered but not run their mount effect.
///
/// PORT-NOTE: a layer that goes away is dropped during the render, before the effects of that render have run, and the
/// layer that takes the deferred restore over does so in one of them. A zero timeout waits for those effects
/// (`rt::zero_timeout`), but not without end; the restore waits while this is not 0.
static MOUNTING: WindowLocal<Cell<usize>> = WindowLocal::new(|| Cell::new(0));

/// One layer's count in [`MOUNTING`], until its mount effect ran or it was dropped before that.
struct MountTicket(Cell<bool>);

impl MountTicket {
    fn new() -> Self {
        MOUNTING.set(MOUNTING.get() + 1);
        Self(Cell::new(false))
    }

    fn settle(&self) {
        if !self.0.replace(true) {
            MOUNTING.set(MOUNTING.get().saturating_sub(1));
        }
    }
}

/// `key` when it names a focusable that is there.
fn existing(key: Option<String>) -> Option<String> {
    key.filter(|key| !key.is_empty() && does_focusable_exist(key))
}

/// Pop the layer and, unless told not to, give the focus back to `remembered` once this commit is through.
fn release_layer(layer_id: &str, restore_focus: bool, remembered: Option<String>) {
    let order = layer_order(layer_id);
    pop_layer(layer_id);
    if !restore_focus {
        return;
    }
    let target = existing(remembered);
    // Nested layers releasing in one commit share one deferred restore (the outermost target wins).
    if let Some(pending) = PENDING_RESTORE.take() {
        rt::clear_timeout(pending.timer);
    }
    // Deferred past this commit: on unmount the layer's children are removed after this cleanup and the engine
    // would otherwise schedule its own (wrong) auto-restore; set_focus cancels that. By then every layer that
    // unmounted in this commit has popped and every removed focusable (including a vanished card) is gone, and a
    // modal that replaces this one has mounted and taken over the restore.
    restore_later(target, order);
}

/// Focus `target`, or what stands in for it, in a task of its own. `order` is the released layer's.
fn restore_later(target: Option<String>, order: u64) {
    let key = target.clone();
    let timer = rt::set_timeout(0, move || {
        if MOUNTING.get() > 0 {
            restore_later(target, order);
            return;
        }
        PENDING_RESTORE.set(None);
        // A layer pushed after this one is on top (a modal replaced this one and already holds focus):
        // restoring here would pull focus out from under it.
        let top = top_layer();
        if layer_order(&top) > order {
            return;
        }
        if let Some(target) = existing(target) {
            set_focus(&target);
            return;
        }
        // The restore target disappeared with the modal (hidden/removed game): land on the container of
        // the layer now on top; the engine resolves it to its remembered/preferred/first child.
        if top == ROOT_LAYER {
            return;
        }
        if let Some(fallback) = existing(top_layer_focus_key()) {
            set_focus(&fallback);
        }
    });
    PENDING_RESTORE.set(Some(PendingRestore { key, timer }));
}

/// Focus isolation for modals and sheets (see the module documentation).
///
/// PORT-NOTE: of nested layers that mount together, the inner one is pushed last and ends on top (Dioxus runs a parent's
/// effects first; React ran the child's). Ones that unmount together release from the inside out, so the outermost
/// target is the one restored.
pub fn use_focus_layer(options: FocusLayerOptions) -> FocusLayer {
    let FocusLayerOptions {
        focus_key,
        preferred_child_focus_key,
        restore_focus,
        focus_on_mount,
        closing,
    } = options;
    let restore_focus = restore_focus.unwrap_or(true);
    let focus_on_mount = focus_on_mount.unwrap_or(true);
    let closing = closing.unwrap_or(false);
    let layer_id = use_id();
    let focusable = use_focusable(UseFocusableConfig {
        focus_key: Some(focus_key.clone()),
        preferred_child_focus_key,
        is_focus_boundary: Some(true),
        track_children: Some(true),
        save_last_focused_child: Some(true),
        focusable: Some(true),
        ..Default::default()
    });

    // The element focused before this layer took focus (set on mount).
    let mut previous = use_ref(|| None::<String>);
    // True once this mount's layer was popped (by closing or unmount); the release then runs once.
    let released = use_hook(|| Rc::new(Cell::new(true)));
    let latest_restore = use_latest(restore_focus);

    let release: Release = use_hook(|| {
        let layer_id = layer_id.clone();
        let released = released.clone();
        Rc::new(move || {
            if released.replace(true) {
                return;
            }
            DUE_RELEASES.with_mut(|due| due.retain(|(id, _)| *id != layer_id));
            release_layer(&layer_id, latest_restore(), previous.cloned());
        }) as Release
    });
    let ticket = use_hook(|| Rc::new(MountTicket::new()));
    use_unmount({
        let ticket = ticket.clone();
        move || ticket.settle()
    });
    if closing && !released.get() {
        DUE_RELEASES.with_mut(|due| {
            if due.iter().all(|(id, _)| *id != layer_id) {
                due.push((layer_id.clone(), release.clone()));
            }
        });
    }

    // Mount/unmount only: focus_key and layer_id are stable for the life of the component.
    use_mount({
        let release = release.clone();
        let layer_id = layer_id.clone();
        let focus_key = focus_key.clone();
        move || {
            for (_, release) in DUE_RELEASES.take() {
                release();
            }
            if let Some(pending) = PENDING_RESTORE.take() {
                rt::clear_timeout(pending.timer);
                previous.set(pending.key);
            } else {
                previous.set(existing(get_current_focus_key()));
            }
            released.set(false);
            push_layer(&layer_id, Some(&focus_key));
            if focus_on_mount {
                set_focus(&focus_key);
            }
            ticket.settle();
            move || release()
        }
    });

    // Closing: release now; the owner keeps the DOM for its exit animation and the unmount release is a no-op.
    use_effect_with(closing, move |closing| {
        if *closing {
            release();
        }
    });

    let focus_first = use_callback({
        let focus_key = focus_key.clone();
        move |_: ()| set_focus(&focus_key)
    });

    FocusLayer {
        node: focusable.node,
        focus_key,
        layer_id,
        has_focused_child: focusable.has_focused_child,
        focus_first,
    }
}
