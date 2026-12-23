//! The Settings modal and its panel: the port of Settings.tsx.

use std::rc::Rc;
use std::sync::LazyLock;

use dioxus::prelude::*;

use super::common::{nav_focus_key, use_settings_patch, SectionProps};
use super::sections::about::AboutSection;
use super::sections::appearance::AppearanceSection;
use super::sections::convert::ConvertSection;
use super::sections::emulators::EmulatorsSection;
use super::sections::input::InputSection;
use super::sections::library::LibrarySection;
use super::sections::metadata::MetadataSection;
use super::sections::recompilations::RecompilationsSection;
use super::sections::storage::StorageSection;
use super::sections::streaming::StreamingSection;
use super::sections::system::SystemSection;
use super::sections::vr::VrSection;
use crate::components::button_hints::{ButtonHints, Hint, HintButton};
use crate::components::menu_item::{Menu, MenuItem};
use crate::components::modal::{Modal, ModalSize};
use crate::components::option_menus::use_option_menus_provider;
use crate::components::spinner::Spinner;
use crate::dom::{self, ops, Batch, ListenOptions, NodeRef, ScrollBehavior};
use crate::hooks::use_action_handlers::use_action_handlers;
use crate::i18n::{use_t, T};
use crate::icons::{
    ArrowBigUp, Cast, ChevronDown, Gamepad2, Glasses, HardDrive, Image, Info, Library, LucideIcon,
    Monitor, Palette, Repeat, Settings2,
};
use crate::input::actions::{ActionHandler, ActionSource, ButtonAction};
use crate::input::focus::{set_focus, use_focusable, Direction, FocusContext, UseFocusableConfig};
use crate::lib::host::host;
use crate::react::*;
use crate::rt::spawn;
use crate::spatial::geometry::{
    siblings_in_direction, DistanceCalculationMethod, WritingDirection,
};
use crate::spatial::{use_focusable_with, FocusableSibling, NextFocusResolver, UseFocusableExtras};
use crate::state::settings::use_settings_store;
use crate::state::ui::{SettingsSection, SETTINGS_SECTIONS, UI_STORE};

const CONTENT_FOCUS_KEY: &str = "settings:content";
const NAV_FOCUS_KEY: &str = "settings:nav";

type SectionComponent = fn(SectionProps) -> Element;

/// What a section shows.
#[derive(Clone, Copy)]
struct SectionMeta {
    id: SettingsSection,
    /// The key of the section's name (translated per render, never kept).
    label_key: &'static str,
    icon: LucideIcon,
    component: SectionComponent,
}

impl SectionMeta {
    /// The section's name in the current language.
    fn label(&self, t: &T) -> String {
        t.t(self.label_key)
    }
}

/// What each section shows. A `match`, so a section added to SettingsSection (state/ui.rs) without an entry here does
/// not compile, instead of opening the first section in its place.
///
/// PORT-NOTE: a component that takes no props (or names them its own way) is not a `fn(SectionProps)`; a closure that
/// renders it is. It adds no element to the page.
fn section_meta(id: SettingsSection) -> SectionMeta {
    let (label_key, icon, component): (&'static str, LucideIcon, SectionComponent) = match id {
        SettingsSection::Library => ("settings.sections.library", Library, LibrarySection),
        SettingsSection::Emulators => ("settings.sections.emulators", Gamepad2, EmulatorsSection),
        SettingsSection::Recompilations => (
            "settings.sections.recompilations",
            ArrowBigUp,
            |_| rsx! { RecompilationsSection {} },
        ),
        SettingsSection::Vr => ("settings.sections.vr", Glasses, |_| rsx! { VrSection {} }),
        SettingsSection::Convert => ("settings.sections.convert", Repeat, ConvertSection),
        SettingsSection::Streaming => ("settings.sections.streaming", Cast, StreamingSection),
        SettingsSection::Metadata => ("settings.sections.metadata", Image, MetadataSection),
        SettingsSection::Appearance => ("settings.sections.appearance", Palette, AppearanceSection),
        SettingsSection::Input => ("settings.sections.input", Settings2, InputSection),
        SettingsSection::Storage => (
            "settings.sections.storage",
            HardDrive,
            |_| rsx! { StorageSection {} },
        ),
        SettingsSection::System => ("settings.sections.system", Monitor, SystemSection),
        SettingsSection::About => (
            "settings.sections.about",
            Info,
            |props| rsx! { AboutSection { _props: props } },
        ),
    };
    SectionMeta {
        id,
        label_key,
        icon,
        component,
    }
}

/// A section whose whole feature this system's build does not have (lib/host.rs) is not listed.
fn section_available(id: SettingsSection) -> bool {
    let host = host();
    match id {
        SettingsSection::Recompilations => host.recomp,
        SettingsSection::Vr => host.vr_mods,
        SettingsSection::Convert => host.convert,
        SettingsSection::Streaming => host.streaming,
        SettingsSection::Storage => host.storage_tools,
        SettingsSection::Metadata => host.metadata_services,
        _ => true,
    }
}

/// The sections in the menu's order, which is SETTINGS_SECTIONS' order: the one list of section ids.
static SECTIONS: LazyLock<Vec<SectionMeta>> = LazyLock::new(|| {
    SETTINGS_SECTIONS
        .iter()
        .copied()
        .filter(|&id| section_available(id))
        .map(section_meta)
        .collect()
});

/// The section `delta` steps from `current`, around the ends of the list.
fn section_beside(current: SettingsSection, delta: isize) -> Option<SettingsSection> {
    // A section this build does not list counts as before the first one (`findIndex`'s -1).
    let index = SECTIONS
        .iter()
        .position(|s| s.id == current)
        .map_or(-1, |index| index as isize);
    let count = SECTIONS.len() as isize;
    if count == 0 {
        return None;
    }
    let next = SECTIONS.get(usize::try_from((index + delta + count) % count).ok()?)?;
    Some(next.id)
}

#[derive(Props, Clone, PartialEq)]
pub struct SettingsModalProps {
    /// Section to open first (one of SETTINGS_SECTIONS: 'library', 'emulators', 'streaming', 'metadata', …).
    #[props(default)]
    pub section: Option<String>,
    pub on_close: EventHandler<()>,
}

/// Settings panel: a section list on the left, the active section's controls on the right. LB/RB step
/// through the sections; focusing a list entry shows its section, A on it moves into the controls.
#[component]
pub fn SettingsModal(props: SettingsModalProps) -> Element {
    let SettingsModalProps { section, on_close } = props;
    // Counted while mounted, its exit animation included: the Library's Settings tab shares these focus keys and
    // waits until no Settings modal is left (the focus engine forgets a focusable by key, so the closing modal's
    // unmount would otherwise remove the tab's freshly registered controls).
    use_mount(|| {
        UI_STORE.note_settings_modal(1);
        || UI_STORE.note_settings_modal(-1)
    });
    let mut active = use_signal(|| {
        SETTINGS_SECTIONS
            .iter()
            .copied()
            .find(|id| Some(id.as_str()) == section.as_deref())
            .unwrap_or(SettingsSection::Library)
    });
    // Set when LB/RB changed the section so the list entry takes focus once it is rendered as selected.
    let mut focus_nav = use_ref(|| false);

    let step = use_callback(move |delta: isize| {
        let current = *active.peek();
        let Some(next) = section_beside(current, delta) else {
            return;
        };
        if next == current {
            return;
        }
        focus_nav.set(true);
        active.set(next);
    });
    let on_active = use_callback(move |next: SettingsSection| {
        set_if_changed(&mut active, next);
    });

    use_effect_with(active(), move |active| {
        if !focus_nav.replace(false) {
            return;
        }
        set_focus(&nav_focus_key(*active));
    });
    let t = use_t();

    let hints = [
        (HintButton::Lb, "settings.hints.section"),
        (HintButton::Rb, "settings.hints.section"),
        (HintButton::A, "settings.hints.select"),
        (HintButton::B, "settings.hints.back"),
    ]
    .map(|(button, label)| Hint {
        button,
        label: t.t(label),
    })
    .to_vec();
    rsx! {
        Modal {
            size: ModalSize::Panel,
            scrim: true,
            focus_key: "settings".to_string(),
            preferred_child_focus_key: nav_focus_key(active()),
            title: t.t("settings.title"),
            on_close,
            class: "settings-modal".to_string(),
            body_class: "settings__body".to_string(),
            SectionKeys { on_step: step }
            SettingsPanel { active: active(), on_active }
            ButtonHints { hints }
        }
    }
}

#[derive(Props, Clone, PartialEq)]
pub struct SettingsPanelProps {
    /// The section shown.
    pub active: SettingsSection,
    /// A section's entry took focus or was pressed.
    pub on_active: EventHandler<SettingsSection>,
}

/// The Settings menu itself: the section list on the left, the active section's controls on the right. Shown in
/// the Settings modal and, the same, in the Library's Settings tab (library/settings_tab.rs). Their controls share
/// focus keys, so the two are never mounted together: the tab gives way while the modal is open.
#[component]
pub fn SettingsPanel(props: SettingsPanelProps) -> Element {
    let SettingsPanelProps { active, on_active } = props;
    let settings = use_settings_store(|s| s.settings.clone());
    let patch = use_settings_patch();
    let t = use_t();
    // PORT-NOTE: the list is a focus group of its own, whose child to focus is the section shown. In the original its
    // entries were loose, and Left from the controls went to the one nearest the pane's top edge: always the first, whose
    // focus then showed Library instead of the section one was in.
    let list = use_focusable(UseFocusableConfig {
        focus_key: Some(NAV_FOCUS_KEY.to_string()),
        preferred_child_focus_key: Some(nav_focus_key(active)),
        track_children: Some(true),
        ..Default::default()
    });
    let nav = list.node;
    let more = use_more_below(nav);
    let Some(meta) = SECTIONS
        .iter()
        .find(|s| s.id == active)
        .or_else(|| SECTIONS.first())
        .copied()
    else {
        return rsx! {};
    };
    // Another section is another function, which Dioxus replaces like React replaced a component of another type.
    let Section = meta.component;
    rsx! {
        nav {
            "data-ref": "{nav}",
            class: "settings__nav",
            aria_label: t.t("settings.navLabel"),
            FocusContext { value: list.focus_key.clone(),
                Menu {
                    for entry in SECTIONS.iter().copied() {
                        MenuItem {
                            key: "{entry.id.as_str()}",
                            focus_key: nav_focus_key(entry.id),
                            icon: {
                                let Icon = entry.icon;
                                rsx! {
                                    Icon {}
                                }
                            },
                            label: entry.label(&t),
                            selected: entry.id == active,
                            on_focus: move |_| on_active.call(entry.id),
                            on_press: move |_| {
                                on_active.call(entry.id);
                                set_focus(CONTENT_FOCUS_KEY);
                            },
                        }
                    }
                }
            }
            if more {
                // Sections below the list's visible end (a short or portrait window): an arrow at its bottom says so,
                // and a click or tap scrolls them into view. Gamepad and keyboard reach them by moving down as usual.
                button {
                    r#type: "button",
                    class: "settings__nav-more",
                    tabindex: "-1",
                    aria_label: t.t("settings.moreSections"),
                    title: t.t("settings.moreSections"),
                    onclick: move |_| async move {
                        if let Some(list) = nav.metrics().await {
                            nav.scroll_by(0.0, list.client_height * 0.8, ScrollBehavior::Smooth);
                        }
                    },
                    ChevronDown { aria_hidden: "true" }
                }
            }
        }
        SectionPane { section_id: meta.id, label: meta.label(&t),
            if let Some(settings) = settings {
                Section { settings, patch }
            } else {
                Spinner { label: t.t("settings.loading"), class: "settings-spinner" }
            }
        }
    }
}

/// Whether the scroller `node` (the section list) has an entry cut off below its visible end: re-checked on its scroll
/// and whenever it or its content resizes.
fn use_more_below(node: NodeRef) -> bool {
    let mut more = use_signal(|| false);
    // The last entry cut off by the list's visible end (its bottom padding hidden alone does not count).
    let check = use_callback(move |_: ()| {
        spawn(async move {
            let mut batch = Batch::new();
            let list = batch.push(node, ops::rect());
            let items = batch.push(node, ops::query_all_metrics(".menu__item"));
            let Some(done) = batch.run().await else {
                return;
            };
            let Some(list) = done.get(list) else {
                return;
            };
            let items = done.get(items).unwrap_or_default();
            let cut_off = items
                .last()
                .is_some_and(|last| last.rect.bottom > list.bottom + 1.0);
            set_if_changed(&mut more, cut_off);
        });
    });
    use_effect_with(node, move |&node| {
        check.call(());
        unsubscribe_all(vec![
            dom::listen(node, "scroll", ListenOptions::FRAME, move |_| {
                check.call(())
            }),
            dom::listen(
                NodeRef::window(),
                "resize",
                ListenOptions::FRAME,
                move |_| check.call(()),
            ),
            dom::observe_resize(node, move |_| check.call(())),
            dom::observe_resize(node.query(":scope > :first-child"), move |_| check.call(())),
        ])
    });
    more()
}

/// LB/RB (Tab / Shift+Tab, [ / ]) step through the sections. Rendered inside the Modal so the handlers
/// land on the modal's action layer; registered from SettingsModal itself they would sit on the root layer
/// underneath it and never fire.
#[component]
fn SectionKeys(on_step: EventHandler<isize>) -> Element {
    let stepper = |delta: isize| -> ActionHandler {
        Rc::new(move |_action: ButtonAction, _source: ActionSource| {
            on_step.call(delta);
            true
        })
    };
    use_action_handlers(
        [
            (ButtonAction::Lb, stepper(-1)),
            (ButtonAction::Rb, stepper(1)),
        ]
        .into_iter()
        .collect(),
        None,
    );
    rsx! {}
}

/// Where a direction leads among a section's controls: as everywhere, but Left only to a control on the same line, else
/// (`None`) out of the pane to the section list. The focus engine alone would take any control further left, however
/// far up or down the page, before it left the pane.
fn next_control(
    direction: Direction,
    focus_key: &str,
    controls: &[FocusableSibling],
) -> Option<String> {
    let from = &controls.iter().find(|c| c.focus_key == focus_key)?.layout;
    let others = controls
        .iter()
        .filter(|c| c.focus_key != focus_key)
        .filter(|c| {
            direction != Direction::Left
                || (c.layout.top < from.bottom() && c.layout.bottom() > from.top)
        })
        .collect();
    siblings_in_direction(
        others,
        |control| &control.layout,
        from,
        direction,
        WritingDirection::Ltr,
        DistanceCalculationMethod::Corners,
        None,
    )
    .first()
    .map(|control| control.focus_key.clone())
}

/// The scrollable right pane: a focus container so A on a list entry can jump into its first control. Its controls open
/// lists instead of taking left / right, so Left from any of them leads back to the section list.
#[component]
fn SectionPane(section_id: SettingsSection, label: String, children: Element) -> Element {
    use_option_menus_provider();
    let next_focus_resolver = use_hook(|| -> NextFocusResolver { Rc::new(next_control) });
    let focusable = use_focusable_with(
        UseFocusableConfig {
            focus_key: Some(CONTENT_FOCUS_KEY.to_string()),
            track_children: Some(true),
            save_last_focused_child: Some(true),
            ..Default::default()
        },
        UseFocusableExtras {
            next_focus_resolver: Some(next_focus_resolver),
            ..Default::default()
        },
    );
    let node = focusable.node;
    // A new section starts at the top, whatever the previous one was scrolled to.
    use_effect_with((node, section_id), move |_| {
        node.scroll_to(None, Some(0.0), ScrollBehavior::Auto);
    });
    rsx! {
        FocusContext { value: focusable.focus_key.clone(),
            div {
                "data-ref": "{node}",
                class: "settings__content",
                role: "region",
                aria_label: "{label}",
                {children}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spatial::FocusableComponentLayout;

    fn control(key: &str, left: f64, top: f64, width: f64) -> FocusableSibling {
        FocusableSibling {
            focus_key: key.to_string(),
            layout: FocusableComponentLayout {
                left,
                top,
                width,
                height: 50.0,
                ..Default::default()
            },
        }
    }

    #[test]
    fn left_stays_on_the_line_or_leaves_for_the_section_list() {
        let page = [
            control("all", 700.0, 0.0, 100.0),
            control("missing", 820.0, 0.0, 100.0),
            control("row", 300.0, 100.0, 620.0),
            control("link", 500.0, 900.0, 100.0),
        ];
        let next = |direction, key| next_control(direction, key, &page);
        assert_eq!(next(Direction::Left, "missing").as_deref(), Some("all"));
        assert_eq!(next(Direction::Left, "all"), None);
        assert_eq!(next(Direction::Left, "row"), None);
        assert_eq!(next(Direction::Left, "link"), None);
        // The other directions as everywhere.
        assert_eq!(next(Direction::Down, "all").as_deref(), Some("row"));
        assert_eq!(next(Direction::Down, "row").as_deref(), Some("link"));
        assert_eq!(next(Direction::Up, "link").as_deref(), Some("row"));
        assert_eq!(next(Direction::Right, "all").as_deref(), Some("missing"));
    }
}
