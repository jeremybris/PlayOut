//! Settings > Library "Icons for tabs": with it on, a tab with filters shows its choices' icons (the Filters sub-menus'
//! ones), its name kept as its accessible name and tooltip; off, every tab shows its name as before. All Games and the
//! Settings tab are unchanged either way, and the strip measures itself again when the setting flips. The port of
//! TabStrip.icons.test.tsx.

use dioxus::prelude::*;
use playout_shared::types::{LibraryTabDef, LibraryTabFilters};
use regex::Regex;

use super::tab_strip::TabStrip;
use super::tab_strip_tests::page::{page_test, El, Layout, Page};
use crate::input::focus::init_focus;
use crate::lib::library_tabs::{new_tab_def, strip_tabs, tab_filters_of, NewTabDefOptions};
use crate::lib::library_view::{LibraryTab, LIBRARY_SETTINGS_TAB};

const LIBRARY_CSS: &str = include_str!("../../../assets/screens/Library/library.css");

#[track_caller]
fn assert_css(pattern: &str) {
    let regex = Regex::new(pattern).expect("a valid pattern");
    assert!(regex.is_match(LIBRARY_CSS), "library.css: {pattern}");
}

/// The fake layout: with icons the tabs are narrower, so the strip fits its 500px box; with words it does not.
fn layout(el: &El, host: &El) -> Layout {
    let strip = host.first(".library__tabs-strip");
    let draws_icons = strip.is_some_and(|strip| strip.first(".library__tab-icons").is_some());
    let content = if draws_icons { 400.0 } else { 1200.0 };
    let mut layout = Layout::default();
    if el.has_class("library__tabs") {
        layout.client_width = 500.0;
        layout.scroll_width = content;
    } else if el.has_class("library__tabs-strip") {
        layout.offset_width = content;
    } else if let Some(id) = el.attr("data-tab-id") {
        layout.offset_width = if draws_icons { 60.0 } else { 200.0 };
        let index = strip
            .map(|strip| strip.all("[data-tab-id]"))
            .and_then(|tabs| tabs.iter().position(|t| t.attr("data-tab-id") == Some(id)));
        if let Some(index) = index {
            layout.offset_left = 24.0 + index as f64 * if draws_icons { 80.0 } else { 220.0 };
        }
    }
    layout
}

fn ids(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

fn tab_def(id: &str, filters: LibraryTabFilters) -> LibraryTabDef {
    let options = NewTabDefOptions {
        filters: Some(tab_filters_of(&filters)),
        ..Default::default()
    };
    new_tab_def(options, Some(id))
}

fn tabs() -> Vec<LibraryTab> {
    let defs = [
        new_tab_def(NewTabDefOptions::default(), Some("all")),
        tab_def(
            "pc",
            LibraryTabFilters {
                stores: ids(&["steam", "epic"]),
                tags: ids(&["rpg"]),
                ..Default::default()
            },
        ),
        tab_def(
            "two",
            LibraryTabFilters {
                stores: ids(&["steam"]),
                tags: ids(&["rpg"]),
                ..Default::default()
            },
        ),
        tab_def(
            "dev",
            LibraryTabFilters {
                developers: Some(ids(&["FromSoftware"])),
                favorites: true,
                ..Default::default()
            },
        ),
        tab_def(
            "devs",
            LibraryTabFilters {
                developers: Some(ids(&["A", "B", "C", "D", "E", "F"])),
                ..Default::default()
            },
        ),
        tab_def(
            "mixed",
            LibraryTabFilters {
                platforms: ids(&["snes", "no-such-system", "psx"]),
                ..Default::default()
            },
        ),
        tab_def(
            "many",
            LibraryTabFilters {
                platforms: ids(&["snes", "psx", "gba"]),
                sizes: ids(&["gb-0-1", "gb-1-5"]),
                hltb: ids(&["h-0-3"]),
                hidden: true,
                ..Default::default()
            },
        ),
    ];
    strip_tabs(&defs, &|id| id.to_uppercase(), None)
}

static ICONS: GlobalSignal<bool> = Signal::global(|| false);

#[allow(non_snake_case)]
fn Strip() -> Element {
    let icons = ICONS();
    let tabs = use_hook(tabs);
    rsx! {
        TabStrip {
            tabs,
            active: "pc",
            on_select: move |_: String| {},
            on_add: move |_| {},
            icons,
        }
    }
}

struct Host {
    page: Page,
}

impl Host {
    async fn mount(icons: bool) -> Self {
        let mut page = Page::new(Strip, layout);
        page.run(|| {
            init_focus();
            *ICONS.write() = icons;
        });
        page.render().await;
        Self { page }
    }

    async fn set_icons(&mut self, icons: bool) {
        self.page.run(|| *ICONS.write() = icons);
        self.page.settle().await;
    }

    fn tab(&self, id: &str) -> El {
        self.page
            .find(&format!("[data-tab-id=\"{id}\"]"))
            .expect("the tab")
    }

    fn label_of(&self, id: &str) -> String {
        let tabs = self.page.run(tabs);
        tabs.into_iter()
            .find(|tab| tab.id == id)
            .expect("the tab")
            .label
    }
}

/// `el.getAttribute('data-choice')` of each.
fn choices<'a>(els: impl IntoIterator<Item = &'a El>) -> Vec<&'a str> {
    els.into_iter()
        .map(|el| el.attr("data-choice").expect("a choice"))
        .collect()
}

#[test]
fn shows_a_tabs_choices_as_icons_its_name_kept_as_aria_label_and_tooltip() {
    page_test(async {
        let host = Host::mount(true).await;
        let pc = host.tab("two");
        assert!(pc.first(".library__tab-icons").is_some());
        assert_eq!(pc.all(".library__tab-choice").len(), 2);
        assert_eq!(pc.text(), "");
        let label = host.label_of("two");
        assert_eq!(pc.attr("aria-label"), Some(label.as_str()));
        assert_eq!(pc.attr("title"), Some(label.as_str()));
        // Two filters, both drawn: no dot, and the same gap as between one filter's choices.
        assert!(pc.first(".library__tab-filter--gap").is_some());
        assert_css(r"\.library__tab-filter\s*\{[^}]*gap:\s*var\(--library-tab-icon-gap\)");
        assert_css(
            r"\.library__tab-filter--gap\s*\{[^}]*margin-left:\s*var\(--library-tab-icon-gap\)",
        );
        assert!(pc.first(".library__tab-sep").is_none());
    });
}

#[test]
fn keeps_the_words_of_a_choice_without_an_icon_a_dot_between_it_and_the_next_filter() {
    page_test(async {
        let host = Host::mount(true).await;
        let dev = host.tab("dev");
        let text = |selector: &str| dev.first(selector).map(El::text);
        assert_eq!(text(".library__tab-word").as_deref(), Some("FromSoftware"));
        assert_eq!(text(".library__tab-sep").as_deref(), Some("·"));
        assert!(dev.first("[data-choice=\"favorites:favorites\"]").is_some());
        assert_eq!(dev.attr("aria-label"), Some(host.label_of("dev").as_str()));
    });
}

#[test]
fn draws_the_first_three_icons_in_one_bubble_as_all_platforms_draws_its_three() {
    page_test(async {
        let host = Host::mount(true).await;
        let pc = host.tab("pc");
        let shared = pc.all(".library__tab-choice");
        assert_eq!(shared.len(), 1);
        let trio = shared[0].first(".tab-trio--choices").expect("the trio");
        let items: Vec<&El> = trio.elements().collect();
        assert!(items.iter().all(|item| item.has_class("tab-trio__item")));
        assert_eq!(
            choices(items.iter().copied()),
            ["store:steam", "store:epic", "genre:rpg"]
        );
        assert!(pc.first(".library__tab-sep").is_none());
        // Each choice drawn as in a bubble of its own, shrunk into its circle (nothing cut).
        let drawn = items
            .iter()
            .flat_map(|item| item.elements())
            .filter(|el| el.has_class("tab-trio__choice"));
        assert_eq!(drawn.count(), 3);
        assert_css(r"\.tab-trio__choice\s*\{[^}]*width:\s*calc\(54[^}]*zoom:\s*0\.43");
    });
}

#[test]
fn draws_at_most_six_choices_three_to_a_shared_bubble_then_n_more() {
    page_test(async {
        let host = Host::mount(true).await;
        let many = host.tab("many");
        assert_eq!(many.all("[data-choice]").len(), 6);
        // Two shared bubbles: the three systems, then the two sizes and the H.L.T.B. band; Hidden is the +1.
        assert_eq!(many.all(".library__tab-choice").len(), 2);
        let bubbles: Vec<Vec<&str>> = many
            .all(".tab-trio--choices")
            .into_iter()
            .map(|bubble| choices(bubble.elements()))
            .collect();
        assert_eq!(
            bubbles,
            [
                ["platform:snes", "platform:psx", "platform:gba"],
                ["size:gb-0-1", "size:gb-1-5", "hltb:h-0-3"],
            ]
        );
        assert!(many.all(".library__tab-filter")[1].has_class("library__tab-filter--gap"));
        let more = many.first(".library__tab-more").map(El::text);
        assert_eq!(more.as_deref(), Some("+1"));
    });
}

#[test]
fn keeps_the_name_of_a_tab_none_of_whose_choices_has_an_icon_all_of_it_with_no_n_more() {
    page_test(async {
        let host = Host::mount(true).await;
        let devs = host.tab("devs");
        assert!(devs.first(".library__tab-icons").is_none());
        assert_eq!(devs.text(), host.label_of("devs"));
        assert_eq!(devs.attr("aria-label"), None);
    });
}

#[test]
fn puts_a_plus_between_an_icon_and_a_choice_kept_as_words_in_one_filter() {
    page_test(async {
        let host = Host::mount(true).await;
        let mixed = host.tab("mixed");
        let filter = mixed.first(".library__tab-filter").expect("the filter");
        let row: Vec<String> = filter
            .elements()
            .map(|el| {
                if el.has_class("library__tab-sep") {
                    el.text()
                } else {
                    el.attr("data-choice").expect("a choice").to_string()
                }
            })
            .collect();
        assert_eq!(
            row,
            [
                "platform:snes",
                "+",
                "platform:no-such-system",
                "+",
                "platform:psx"
            ]
        );
    });
}

#[test]
fn draws_a_dash_between_neighbouring_tabs_never_before_the_plus() {
    assert_css(
        r"\.library-page--tab-icons\s+\.library__tabs-strip\s+>\s+\.library__tab:not\(\.library__tab--add\)\s+\+\s+\.library__tab:not\(\.library__tab--add\)::before\s*\{[^}]*content:\s*''",
    );
}

#[test]
fn draws_the_icons_in_silver_bubbles_the_band_taller_to_fit_and_darkens_the_pale_tinted_ones() {
    assert_css(r"\.library__tab-choice\s*\{[^}]*zoom:\s*1\.333");
    assert_css(r"\.library__tab-bubble,\s*\.library__tab-choice\s*\{[^}]*linear-gradient\(160deg");
    // The active tab's bubbles: a glowing blue ring in place of the underline (Playable first's look).
    assert_css(
        r"\.library__tab--active \.library__tab-choice\s*\{[^}]*border-color:\s*#1a8fff[^}]*box-shadow:[^}]*rgba\(0, 120, 212",
    );
    assert_css(r"\.library-page--tab-icons\s*\{[^}]*--library-band-h:");
    assert_css(
        r"\.library__tab-choice \[style\*='color'\] svg,\s*\.library__tab-choice svg\[style\*='color'\]\s*\{[^}]*filter:\s*brightness\(0\.6\)",
    );
}

#[test]
fn lets_hover_reach_the_tab_so_its_tooltip_is_its_full_name_not_a_badges_own_title() {
    // A store badge keeps its own title; the icon row takes no pointer, so the tab's title is the one shown.
    assert_css(r"\.library__tab-icons\s*\{[^}]*pointer-events:\s*none");
}

#[test]
fn dims_an_inactive_tabs_icons_one_by_one_not_the_row_so_words_and_flags_are_not_dimmed() {
    // A child cannot undo its parent's opacity: the row itself must have none.
    let row = Regex::new(r"\.library__tab-icons\s*\{[^}]*opacity").expect("a valid pattern");
    assert!(!row.is_match(LIBRARY_CSS));
    assert_css(
        r"\.library__tab-choice:where\(:not\(\.library__tab-choice--trio\)\):not\(:has\(\.library__tab-flag\)\)\s*>\s*\*,\s*\.tab-trio__choice:not\(:has\(\.library__tab-flag\)\)\s*>\s*\*\s*\{[^}]*opacity",
    );
    // The shared bubble's choices are dimmed one by one, so a flag among them stays at full strength alone.
    assert_css(r"\.library__tab--active \.tab-trio__choice > \*");
}

#[test]
fn leaves_all_games_and_the_settings_tab_as_they_are() {
    page_test(async {
        let host = Host::mount(true).await;
        assert_eq!(host.tab("all").text(), host.label_of("all"));
        assert_eq!(host.tab("all").attr("aria-label"), None);
        let settings = host.tab(LIBRARY_SETTINGS_TAB);
        assert!(settings.first(".library__tab-icon").is_some());
        assert!(settings.first(".library__tab-icons").is_none());
    });
}

#[test]
fn off_every_tab_shows_its_name_as_before() {
    page_test(async {
        let host = Host::mount(false).await;
        assert!(host.page.find(".library__tab-icons").is_none());
        for id in ["all", "pc", "two", "dev", "many"] {
            let tab = host.tab(id);
            assert_eq!(tab.text(), host.label_of(id));
            assert_eq!(tab.attr("aria-label"), None);
            assert_eq!(tab.attr("title"), None);
        }
    });
}

#[test]
fn measures_the_strip_again_when_the_setting_flips_the_scroll_bar_follows_bubbles_replace_the_underline(
) {
    page_test(async {
        let mut host = Host::mount(false).await;
        let scrolls = |host: &Host| host.page.find(".library__tabs-group--scrolls").is_some();
        let line = |host: &Host| {
            host.page
                .find(".library__tab-underline")
                .expect("the underline")
        };
        let on = |host: &Host| {
            host.page
                .has_class(&line(host), "library__tab-underline--on")
        };
        assert!(scrolls(&host));
        assert!(on(&host));
        let words_x = host.page.style(&line(&host), "--x");
        host.set_icons(true).await;
        assert!(!scrolls(&host));
        // The active tab is drawn as bubbles: their blue outline shows it, so the underline is hidden.
        assert!(!on(&host));
        host.set_icons(false).await;
        assert!(scrolls(&host));
        assert!(on(&host));
        assert_eq!(host.page.style(&line(&host), "--x"), words_x);
    });
}
