//! Button-action handlers of a component: the port of hooks/useActionHandlers.ts.

use std::rc::Rc;

use dioxus::prelude::*;

use crate::input::actions::{
    register_action_handlers, ActionHandler, ActionHandlers, ActionSource, ButtonAction,
    BUTTON_ACTIONS, ROOT_LAYER,
};
use crate::react::*;

/// The layer a component registers its action handlers on. Modal (via use_focus_layer) provides its own layer
/// id to its children; everything outside a modal is on the root layer.
///
/// `<LayerContext.Provider value={layerId}>` is
/// `use_context_provider(|| Signal::new(LayerContext(layer_id.clone())))` in the component that owns the layer.
/// A Dioxus context reaches the providing component's own later hooks too, so the owner registers its handlers with
/// [`use_action_handlers_on_layer`] and an explicit id, as the original did.
#[derive(Clone, Debug, PartialEq)]
pub struct LayerContext(pub String);

/// The id of the action layer the calling component lives in.
pub fn use_layer_id() -> String {
    try_use_context::<Signal<LayerContext>>()
        .map(|context| context.read().0.clone())
        .unwrap_or_else(|| ROOT_LAYER.to_string())
}

/// Register button-action handlers on an explicit layer (Modal and OnScreenKeyboard register on the layer
/// they own). The newest handlers are the ones called, so passing fresh closures every render is fine.
/// `enabled` defaults to true.
pub fn use_action_handlers_on_layer(
    layer_id: &str,
    handlers: ActionHandlers,
    enabled: Option<bool>,
) {
    let latest = use_latest(handlers);
    use_effect_with(
        (layer_id.to_string(), enabled.unwrap_or(true)),
        move |(layer_id, enabled)| {
            if !*enabled {
                return no_cleanup();
            }
            let forward: ActionHandlers = BUTTON_ACTIONS
                .iter()
                .map(|&action| {
                    let handler: ActionHandler =
                        Rc::new(move |action: ButtonAction, source: ActionSource| {
                            // Copied out first: the handler may re-render this component.
                            let handler = latest.read().get(&action).cloned();
                            handler.is_some_and(|handler| handler(action, source))
                        });
                    (action, handler)
                })
                .collect();
            Some(register_action_handlers(layer_id, forward))
        },
    );
}

/// Register handlers for back / x / y / lb / rb / start / select / lt / rt on the component's layer.
/// Only the topmost layer receives these actions, so a screen under a modal is never triggered. A handler
/// that returns false declines the action and lets an earlier registration on the same layer handle it.
/// `enabled` defaults to true.
///
/// ```ignore
/// use_action_handlers([(ButtonAction::Back, on_back), (ButtonAction::X, on_x)].into_iter().collect(), None);
/// ```
pub fn use_action_handlers(handlers: ActionHandlers, enabled: Option<bool>) {
    let layer_id = use_layer_id();
    use_action_handlers_on_layer(&layer_id, handlers, enabled);
}
