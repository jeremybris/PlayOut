use dioxus::prelude::*;

use crate::cx;
use crate::dom::{
    self, use_node_ref, EventReply, ListenOptions, ScrollBehavior, ScrollIntoViewOptions,
    ScrollLogicalPosition,
};
use crate::input::focus::{use_focusable, FocusContext, UseFocusableConfig};
use crate::lib::focus_keys::row_focus_key;
use crate::react::{use_effect_with, use_latest, use_mount};
use crate::state::settings::SETTINGS_STORE;
use crate::state::ui::{InputMethod, UI_STORE};

use super::row_track::RowTrackContext;

#[derive(Props, Clone, PartialEq)]
pub struct RowProps {
    /// Row id ('recent', 'platform:steam', ...); also the row_id GameCards in it should use.
    pub id: String,
    #[props(default)]
    pub title: Option<String>,
    /// Small element left of the title (a PlatformBadge of size sm).
    #[props(default)]
    pub badge: Option<Element>,
    /// Count shown after the title ('12 games').
    #[props(default)]
    pub count: Option<String>,
    /// Cards (or any focusables).
    pub children: Element,
    /// Called when focus enters the row (from another row or screen).
    #[props(default)]
    pub on_focus_enter: Option<EventHandler<()>>,
    /// When focus enters the row, scroll the page so the row header sits at the scroll container's
    /// scroll-padding-top. Default false: cards only scroll themselves into view.
    #[props(default)]
    pub anchor: bool,
    /// No card track height: for rows of buttons/chips.
    #[props(default)]
    pub compact: bool,
    #[props(default)]
    pub class: Option<String>,
}

/// Horizontal scroll row: header (badge, title, count) and a native overflow-x track (swipe/trackpad scroll
/// works, scrollbar hidden). A focus container that remembers its last focused child, so moving back
/// into the row restores the card that was focused before. Horizontal wheel / Shift+wheel pans the row;
/// plain vertical wheel is left to the page. The track is published through RowTrackContext so WindowedCards
/// can observe it. Memoised: with a stable on_focus_enter and memoised parents a focus change never reaches it.
#[component]
pub fn Row(props: RowProps) -> Element {
    let RowProps {
        id,
        title,
        badge,
        count,
        children,
        on_focus_enter,
        anchor,
        compact,
        class,
    } = props;
    let focusable = use_focusable(UseFocusableConfig {
        focus_key: Some(row_focus_key(&id)),
        track_children: Some(true),
        save_last_focused_child: Some(true),
        ..Default::default()
    });
    let node = focusable.node;
    let has_focused_child = focusable.has_focused_child;
    let track = use_node_ref();
    use_context_provider(|| RowTrackContext(Some(track)));

    let latest_enter = use_latest(on_focus_enter);
    use_effect_with(
        (has_focused_child, anchor),
        move |&(has_focused_child, anchor)| {
            if !has_focused_child {
                return;
            }
            let on_focus_enter = latest_enter.cloned();
            if let Some(on_focus_enter) = on_focus_enter {
                on_focus_enter.call(());
            }
            if !anchor {
                return;
            }
            let method = UI_STORE.get_state().input_method;
            if matches!(method, InputMethod::Mouse | InputMethod::Touch) {
                return;
            }
            let animations = SETTINGS_STORE
                .get_state()
                .settings
                .as_deref()
                .map_or(true, |settings| settings.ui.animations);
            node.scroll_into_view(ScrollIntoViewOptions {
                block: ScrollLogicalPosition::Start,
                inline: ScrollLogicalPosition::Nearest,
                behavior: if animations {
                    ScrollBehavior::Smooth
                } else {
                    ScrollBehavior::Auto
                },
            });
        },
    );

    use_mount(move || {
        // It prevents the page's own scroll, so the listener has to answer (listen_sync), not just hear of it.
        dom::listen_sync(track, "wheel", ListenOptions::DEFAULT, move |event| {
            let Some(delta) = horizontal_wheel_delta(event.shift_key, event.delta_x, event.delta_y)
            else {
                return EventReply::NONE;
            };
            track.scroll_by(delta * 1.5, 0.0, ScrollBehavior::Auto);
            EventReply::PREVENT_DEFAULT
        })
    });

    let class = cx!("row", compact.then_some("row--compact"), class);
    let count = count.filter(|count| !count.is_empty());
    rsx! {
        FocusContext { value: focusable.focus_key.clone(),
            section {
                "data-ref": "{node}",
                class: "{class}",
                "data-row-id": "{id}",
                "data-focused": has_focused_child.then_some("true"),
                aria_label: title.clone(),
                if title.is_some() || badge.is_some() {
                    header { class: "row__header",
                        if let Some(badge) = badge {
                            span { class: "row__badge", {badge} }
                        }
                        if let Some(title) = &title {
                            h2 { class: "row__title", "{title}" }
                        }
                        if let Some(count) = count {
                            span { class: "row__count", "{count}" }
                        }
                    }
                }
                div { "data-ref": "{track}", class: "row__track", {children} }
            }
        }
    }
}

/// How far a wheel event pans the row; `None` when it is a vertical one, left to the page.
fn horizontal_wheel_delta(shift_key: bool, delta_x: f64, delta_y: f64) -> Option<f64> {
    let horizontal = shift_key || delta_x.abs() > delta_y.abs();
    if !horizontal {
        return None;
    }
    let delta = if shift_key && delta_x == 0.0 {
        delta_y
    } else {
        delta_x
    };
    (delta != 0.0).then_some(delta)
}

// PORT-NOTE: Row.tsx has no test file; this checks its wheel rule.
#[cfg(test)]
mod tests {
    use super::horizontal_wheel_delta;

    #[test]
    fn only_a_horizontal_wheel_pans_the_row() {
        assert_eq!(horizontal_wheel_delta(false, 0.0, 120.0), None);
        assert_eq!(horizontal_wheel_delta(false, 30.0, 120.0), None);
        assert_eq!(horizontal_wheel_delta(false, -40.0, 10.0), Some(-40.0));
        assert_eq!(horizontal_wheel_delta(true, 0.0, 120.0), Some(120.0));
        assert_eq!(horizontal_wheel_delta(true, 15.0, 120.0), Some(15.0));
        assert_eq!(horizontal_wheel_delta(true, 0.0, 0.0), None);
    }
}
