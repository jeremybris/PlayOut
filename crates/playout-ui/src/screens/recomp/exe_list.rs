//! The programs of a recompilation's folder as rows (the Recompilation page's Program list and the UP button's
//! "Which program starts …?" chooser share them).

use dioxus::prelude::*;
use playout_shared::recomp::RecompExecutable;

use super::recomp_view::{exe_badges, exe_file_name, ExeBadge, ExeBadgeKind};
use crate::components::chip::Chip;
use crate::cx;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::icons::AppWindow;

/// One program of the folder: A makes it the one Play starts. Programs that are probably not the game are dimmed
/// (still pickable). `badges` replaces the usual labels (In use / PlayOut's pick / why it is not the game).
#[component]
pub fn ExeRow(
    exe: RecompExecutable,
    #[props(into)] focus_key: String,
    on_choose: EventHandler<()>,
    #[props(default)] badges: Option<Vec<ExeBadge>>,
) -> Element {
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(focus_key),
        on_press: Some(on_choose),
        ..Default::default()
    });
    let badges = badges.unwrap_or_else(|| exe_badges(&exe));
    let helper = exe.note.as_deref().is_some_and(|note| !note.is_empty());
    rsx! {
        div {
            "data-ref": "{control.node}",
            class: cx!(
                "recomp-version",
                "recomp-exe",
                exe.current.then_some("recomp-version--selected"),
                helper.then_some("recomp-exe--helper")
            ),
            role: "option",
            aria_selected: if exe.current { "true" } else { "false" },
            title: "{exe.full}",
            ..control.props,
            AppWindow { class: "recomp-exe__icon", aria_hidden: "true" }
            div { class: "recomp-version__text",
                span { class: "recomp-version__name", {exe_file_name(&exe.path)} }
                span { class: "recomp-exe__path", "{exe.path}" }
            }
            span { class: "recomp-version__badges",
                for badge in badges {
                    Chip {
                        key: "{badge.label}",
                        accent: badge.kind == ExeBadgeKind::Accent,
                        class: (badge.kind == ExeBadgeKind::Warn).then(|| "recomp-chip--warn".to_string()),
                        "{badge.label}"
                    }
                }
            }
        }
    }
}
