//! The body of the Library's Settings tab: the port of SettingsTab.tsx.

use dioxus::prelude::*;

use super::keys::{LIBRARY_KEY, SETTINGS_TAB_KEY};
use crate::cx;
use crate::i18n::use_t;
use crate::input::focus::{
    does_focusable_exist, get_current_focus_key, is_focus_within, set_focus, use_focusable,
    FocusContext, UseFocusableConfig,
};
use crate::lib::library_view::LIBRARY_SETTINGS_TAB;
use crate::react::*;
use crate::rt;
use crate::screens::settings::common::{nav_focus_key, section_of_nav_key};
use crate::screens::settings::SettingsPanel;
use crate::spatial;
use crate::state::ui::{use_ui_store, SettingsSection, UI_STORE};

/// The section a request names (`isSection(request.section) ? request.section : ...`): read through the key of its
/// navigation entry, which only a real section has.
fn requested_section(section: Option<&str>) -> Option<SettingsSection> {
    section.and_then(|id| section_of_nav_key(Some(&format!("settings:nav:{id}"))))
}

/// The body of the Library's Settings tab: the Settings menu (the same panel as the Settings modal: the section
/// list, the section's controls). The section last shown is remembered in the ui store (`library_focus[settings]`),
/// so a tab switch or the next start of PlayOut comes back to it. A container of the focus engine that seeds its own
/// focus whenever the view is interactive and the focused control is gone (the card or header field the tab switch
/// unmounted). The Settings modal is never opened over it (UI_STORE.open_modal sends the request here:
/// `settings_tab_request`), and library.rs unmounts it should one be open anyway: the two share their controls' focus
/// keys.
///
/// `active`: the Library view is interactive (not leaving, no modal over it): the panel seeds its own focus while so.
/// `direction`: slide direction of the entrance (a tab switch): 1 = from the right, -1 = from the left, 0 = fade only.
#[component]
pub fn SettingsTab(active: bool, direction: i32) -> Element {
    let t = use_t();
    let mut section = use_signal(|| {
        let state = UI_STORE.get_state();
        section_of_nav_key(
            state
                .library_focus
                .get(LIBRARY_SETTINGS_TAB)
                .map(String::as_str),
        )
        .unwrap_or(SettingsSection::Library)
    });
    let on_active = use_callback(move |next: SettingsSection| {
        set_if_changed(&mut section, next);
        UI_STORE.remember_library_focus(LIBRARY_SETTINGS_TAB, &nav_focus_key(next));
    });
    let focusable = use_focusable(UseFocusableConfig {
        focus_key: Some(SETTINGS_TAB_KEY.to_string()),
        track_children: Some(true),
        save_last_focused_child: Some(true),
        preferred_child_focus_key: Some(nav_focus_key(section())),
        ..Default::default()
    });

    // Settings asked for while this tab shows (Start, a "go to Settings" button): its section here, focus on it.
    // Waits while a modal is over the view, so focus never goes underneath it.
    let request = use_ui_store(|s| s.settings_tab_request.clone());
    use_effect_with(
        (request, active, section()),
        move |(request, active, section)| {
            let Some(request) = request else { return };
            if !*active {
                return;
            }
            UI_STORE.clear_settings_tab_request();
            let target = requested_section(request.section.as_deref()).unwrap_or(*section);
            on_active.call(target);
            set_focus(&nav_focus_key(target));
        },
    );

    // Deferred past the tab switch's own unmounts, as library.rs does; focus on the tab strip stays there.
    use_effect_with(active, |active| {
        if !*active {
            return no_cleanup();
        }
        // PORT-NOTE: a focus move measures in the page first, so the ones already asked for (a closed modal giving the
        // focus back) are waited for; in the original they were over before the timeout ran.
        let task = rt::spawn_detached(async {
            rt::zero_timeout().await;
            spatial::idle().await;
            let current = get_current_focus_key().filter(|key| !key.is_empty());
            if current.is_some_and(|key| does_focusable_exist(&key)) && is_focus_within(LIBRARY_KEY)
            {
                return;
            }
            set_focus(SETTINGS_TAB_KEY);
        });
        cleanup(move || task.cancel())
    });

    rsx! {
        FocusContext { value: focusable.focus_key.clone(),
            div {
                "data-ref": "{focusable.node}",
                class: cx!(
                    "library__settings",
                    (direction == 1).then_some("library__viewport--from-right"),
                    (direction == -1).then_some("library__viewport--from-left")
                ),
                role: "region",
                aria_label: t.t("library.settingsLabel"),
                SettingsPanel { active: section(), on_active }
            }
        }
    }
}
