//! The port of FeatureGrid.test.tsx.
//!
//! The four-square grid right of Play: Recompilation, Upgrade, Split-screen and PeerParty in that order, an empty square
//! for a feature the game does not have, no grid at all for a game with none, and the Upgrade menu anchored to the
//! grid.
//!
//! PORT-NOTE: the original rendered new props into the same root; here each `render` is a window of its own.

/// The headless window the components' tests render in.
#[path = "../../components/console_icon_tests/page.rs"]
#[allow(dead_code)]
mod page;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use dioxus::prelude::*;

use self::page::{page_test, El, Node, Page};
use super::feature_grid::FeatureGrid;
use super::features::{
    features_wait_for_play, play_menu_split_screen, present_features, Features,
    FeaturesWaitForPlayOptions, PeerPartyFeature, PlayMenuSplitScreenOptions, RecompFeature,
    RecompFeatureState, SplitScreenFeature, UpgradeFeature, FEATURE_FOCUS,
};
use crate::dom::NodeRef;
use crate::input::focus::{get_current_focus_key, init_focus, set_focus};

/// `vi.fn()` for a press: how often it was called.
type Presses = Rc<Cell<u32>>;

fn counts(presses: &Presses) -> EventHandler<()> {
    let presses = presses.clone();
    EventHandler::new(move |()| presses.set(presses.get() + 1))
}

fn ignored() -> EventHandler<()> {
    EventHandler::new(|()| {})
}

fn recomp() -> RecompFeature {
    RecompFeature {
        state: RecompFeatureState::Available,
        on_press: ignored(),
        label: "Recompilations".to_string(),
    }
}

fn upgrade() -> UpgradeFeature {
    UpgradeFeature {
        on_press: EventHandler::new(|_: NodeRef| {}),
        open: false,
    }
}

fn peer_party() -> PeerPartyFeature {
    PeerPartyFeature {
        on_press: ignored(),
        busy: false,
        label: None,
        running: false,
    }
}

fn split_screen() -> SplitScreenFeature {
    SplitScreenFeature {
        on_press: ignored(),
        busy: false,
        label: None,
        running: false,
        players: 4,
    }
}

/// The grid mounted in a window. `features` is a closure because handlers are made inside the window.
fn render(features: impl Fn() -> Features + Clone + 'static, play_disabled: bool) -> Page {
    let mut page = Page::new(move || {
        let features = features();
        rsx! {
            FeatureGrid {
                recomp: features.recomp,
                upgrade: features.upgrade,
                split_screen: features.split_screen,
                peer_party: features.peer_party,
                play_disabled,
            }
        }
    });
    page.run(init_focus);
    page.render();
    page
}

fn grid(page: &Page) -> El {
    page.host().class("gdetail__features").expect("the grid")
}

fn square(page: &Page, class: &str) -> El {
    grid(page).class(class).expect("the square")
}

/// The four cells in grid order, by what each is: its square's class, or 'empty'.
fn cells(grid: &El) -> Vec<String> {
    grid.children
        .iter()
        .filter_map(|child| match child {
            Node::El(el) => Some(el),
            Node::Text(_) => None,
        })
        .map(|el| {
            if el.has_class("gdetail__features-empty") {
                return "empty".to_string();
            }
            [
                "gdetail__recomp",
                "gdetail__upgrade",
                "gdetail__splitscreen",
                "gdetail__peerparty",
            ]
            .into_iter()
            .find(|class| el.has_class(class))
            .or_else(|| el.attr("class"))
            .unwrap_or_default()
            .to_string()
        })
        .collect()
}

#[test]
fn shows_nothing_when_the_game_has_none_of_the_four_features() {
    page_test(async {
        let page = render(Features::default, false);
        assert!(page.host().children.is_empty());
        assert_eq!(present_features(&Features::default()), "");
    });
}

#[test]
fn keeps_peer_party_waiting_while_the_game_runs_or_a_stream_starts_or_runs() {
    let idle = FeaturesWaitForPlayOptions::default();
    assert!(!features_wait_for_play(idle));
    assert!(features_wait_for_play(FeaturesWaitForPlayOptions {
        running: true,
        ..idle
    }));
    assert!(features_wait_for_play(FeaturesWaitForPlayOptions {
        just_installed: true,
        ..idle
    }));
    assert!(features_wait_for_play(FeaturesWaitForPlayOptions {
        stream_connecting: true,
        ..idle
    }));
    assert!(features_wait_for_play(FeaturesWaitForPlayOptions {
        stream_live: true,
        ..idle
    }));
}

#[test]
fn keeps_the_play_menus_split_screen_out_under_the_squares_own_gate() {
    let idle = PlayMenuSplitScreenOptions {
        offered: true,
        ..Default::default()
    };
    assert!(play_menu_split_screen(idle));
    for held in [
        PlayMenuSplitScreenOptions {
            offered: false,
            ..idle
        },
        PlayMenuSplitScreenOptions {
            starting: true,
            ..idle
        },
        PlayMenuSplitScreenOptions {
            running: true,
            ..idle
        },
        PlayMenuSplitScreenOptions {
            just_installed: true,
            ..idle
        },
        PlayMenuSplitScreenOptions {
            stream_connecting: true,
            ..idle
        },
        PlayMenuSplitScreenOptions {
            stream_live: true,
            ..idle
        },
    ] {
        assert!(!play_menu_split_screen(held), "{held:?}");
    }
}

#[test]
fn puts_the_squares_in_order_recompilation_upgrade_split_screen_peer_party() {
    page_test(async {
        let all = || Features {
            recomp: Some(recomp()),
            upgrade: Some(upgrade()),
            split_screen: Some(split_screen()),
            peer_party: Some(peer_party()),
        };
        let page = render(all, false);
        assert_eq!(
            cells(&grid(&page)),
            [
                "gdetail__recomp",
                "gdetail__upgrade",
                "gdetail__splitscreen",
                "gdetail__peerparty"
            ]
        );
        assert_eq!(
            page.run(|| present_features(&all())),
            "recomp|upgrade|splitScreen|peerParty"
        );
        let without_split = || Features {
            split_screen: None,
            ..all()
        };
        assert_eq!(
            page.run(|| present_features(&without_split())),
            "recomp|upgrade|peerParty"
        );
    });
}

#[test]
fn starts_split_screen_from_its_square_says_up_to_how_many_players_and_waits_while_play_is_disabled(
) {
    page_test(async {
        let start = Presses::default();
        let with = |change: fn(&mut SplitScreenFeature)| {
            let start = start.clone();
            move || {
                let mut feature = SplitScreenFeature {
                    on_press: counts(&start),
                    ..split_screen()
                };
                change(&mut feature);
                Features {
                    split_screen: Some(feature),
                    ..Default::default()
                }
            }
        };

        let mut page = render(with(|_| {}), false);
        let button = square(&page, "gdetail__splitscreen");
        assert!(button
            .attr("title")
            .is_some_and(|title| title.contains('4')));
        page.click(Some(button)).await;
        assert_eq!(start.get(), 1);

        let mut page = render(
            with(|feature| {
                feature.busy = true;
                feature.label = Some("Starting…".to_string());
            }),
            false,
        );
        let button = square(&page, "gdetail__splitscreen");
        page.click(Some(button.clone())).await;
        assert_eq!(start.get(), 1);
        assert_eq!(button.attr("title"), Some("Starting…"));

        let page = render(with(|feature| feature.running = true), true);
        let button = square(&page, "gdetail__splitscreen");
        assert!(button.attr("disabled").is_some());
        assert!(button.has_class("gdetail__feature--accent"));
    });
}

#[test]
fn leaves_an_empty_unfocusable_square_for_a_missing_feature() {
    page_test(async {
        let page = render(
            || Features {
                upgrade: Some(upgrade()),
                peer_party: Some(peer_party()),
                ..Default::default()
            },
            false,
        );
        let grid = grid(&page);
        assert_eq!(
            cells(&grid),
            ["empty", "gdetail__upgrade", "empty", "gdetail__peerparty"]
        );
        let empty = grid.all(&|el| el.has_class("gdetail__features-empty"));
        assert_eq!(empty.len(), 2);
        for el in empty {
            assert_eq!(el.attr("aria-hidden"), Some("true"));
            assert_eq!(el.tag, "span");
        }
    });
}

#[test]
fn enters_the_grid_on_the_first_square_there() {
    page_test(async {
        let mut page = render(
            || Features {
                upgrade: Some(upgrade()),
                peer_party: Some(peer_party()),
                ..Default::default()
            },
            false,
        );
        page.settle().await;
        page.run(|| set_focus(FEATURE_FOCUS.features));
        page.settle().await;
        assert_eq!(
            page.run(get_current_focus_key).as_deref(),
            Some(FEATURE_FOCUS.upgrade)
        );
    });
}

#[test]
fn marks_an_installed_recompilation_with_the_accent_fill_and_a_busy_one_as_pulsing() {
    page_test(async {
        let page = render(
            || Features {
                recomp: Some(RecompFeature {
                    state: RecompFeatureState::Installed,
                    ..recomp()
                }),
                ..Default::default()
            },
            false,
        );
        let button = square(&page, "gdetail__recomp");
        assert!(button.has_class("gdetail__feature--accent"));
        assert!(!button.has_class("gdetail__feature--busy"));

        let page = render(
            || Features {
                recomp: Some(RecompFeature {
                    state: RecompFeatureState::Busy,
                    label: "Installing…".to_string(),
                    ..recomp()
                }),
                ..Default::default()
            },
            false,
        );
        let button = square(&page, "gdetail__recomp");
        assert!(button.has_class("gdetail__feature--busy"));
        assert_eq!(button.attr("aria-busy"), Some("true"));
        assert_eq!(button.attr("title"), Some("Installing…"));
    });
}

#[test]
fn opens_the_upgrade_menu_anchored_to_the_whole_grid() {
    page_test(async {
        let anchors: Rc<RefCell<Vec<NodeRef>>> = Rc::default();
        let mut page = render(
            {
                let anchors = anchors.clone();
                move || {
                    let anchors = anchors.clone();
                    Features {
                        recomp: Some(recomp()),
                        upgrade: Some(UpgradeFeature {
                            on_press: EventHandler::new(move |anchor| {
                                anchors.borrow_mut().push(anchor)
                            }),
                            open: false,
                        }),
                        ..Default::default()
                    }
                }
            },
            false,
        );
        let button = square(&page, "gdetail__upgrade");
        page.click(Some(button)).await;
        let anchors: Vec<String> = anchors.borrow().iter().map(NodeRef::to_string).collect();
        let grid = grid(&page);
        assert_eq!(anchors, [grid.attr("data-ref").expect("the grid's ref")]);
    });
}

#[test]
fn starts_peer_party_from_its_square_and_not_while_play_is_disabled() {
    page_test(async {
        let start = Presses::default();
        let with = |running: bool| {
            let start = start.clone();
            move || Features {
                peer_party: Some(PeerPartyFeature {
                    on_press: counts(&start),
                    running,
                    ..peer_party()
                }),
                ..Default::default()
            }
        };
        let mut page = render(with(false), false);
        let button = square(&page, "gdetail__peerparty");
        page.click(Some(button)).await;
        assert_eq!(start.get(), 1);

        let page = render(with(true), true);
        let button = square(&page, "gdetail__peerparty");
        assert!(button.attr("disabled").is_some());
        assert!(button.has_class("gdetail__feature--accent"));
    });
}

#[test]
fn ignores_a_press_while_peer_party_is_busy_and_says_how_far_it_got() {
    page_test(async {
        let start = Presses::default();
        let mut page = render(
            {
                let start = start.clone();
                move || Features {
                    peer_party: Some(PeerPartyFeature {
                        on_press: counts(&start),
                        busy: true,
                        label: Some("Downloading PeerParty… 42%".to_string()),
                        running: false,
                    }),
                    ..Default::default()
                }
            },
            false,
        );
        let button = square(&page, "gdetail__peerparty");
        page.click(Some(button.clone())).await;
        assert_eq!(start.get(), 0);
        assert_eq!(button.attr("title"), Some("Downloading PeerParty… 42%"));
        assert_eq!(button.attr("aria-busy"), Some("true"));
        assert!(button.has_class("gdetail__feature--busy"));
    });
}
