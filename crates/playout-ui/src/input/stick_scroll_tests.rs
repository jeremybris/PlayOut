//! The tests of input/stickScroll.test.ts. There is no DOM here: each test states what the page would report for the
//! same elements (`ScrollScene`) and checks the choice made from it.

use super::stick_scroll::{
    stick_scroll_step, stick_scroll_target_in, ScrollBox, ScrollScene, STICK_SCROLL_SPEED,
};

/// A box that scrolls.
fn scroll_box(handle: u32, width: f64, height: f64, content: f64, overflow: &str) -> ScrollBox {
    ScrollBox {
        overflow_y: overflow.to_string(),
        client_width: width,
        client_height: height,
        scroll_height: content,
        ..plain(handle)
    }
}

/// An element without a layout of its own.
fn plain(handle: u32) -> ScrollBox {
    ScrollBox {
        handle,
        html: true,
        position: "static".to_string(),
        overflow_y: "visible".to_string(),
        ..ScrollBox::default()
    }
}

fn dialog() -> ScrollBox {
    ScrollBox {
        dialog: true,
        ..plain(100)
    }
}

fn fixed(handle: u32) -> ScrollBox {
    ScrollBox {
        position: "fixed".to_string(),
        ..plain(handle)
    }
}

/// `<html>` and, before it, `<body>`: the end of every chain of ancestors.
fn page() -> [ScrollBox; 2] {
    [
        ScrollBox {
            body: true,
            ..plain(201)
        },
        plain(200),
    ]
}

fn chain(inner: &[ScrollBox]) -> Vec<ScrollBox> {
    inner.iter().cloned().chain(page()).collect()
}

fn target(scene: &ScrollScene) -> Option<u32> {
    stick_scroll_target_in(scene).map(|el| el.handle)
}

const NAV: u32 = 1;
const CONTENT: u32 = 2;
const LIST: u32 = 3;
const FOCUSED: u32 = 9;

// describe('stickScrollTarget')

#[test]
fn picks_a_modals_main_scrolling_box_not_a_narrow_column_beside_it() {
    let nav = scroll_box(NAV, 200.0, 600.0, 700.0, "auto");
    let content = scroll_box(CONTENT, 700.0, 600.0, 1400.0, "auto");
    let boxes = vec![nav.clone(), content.clone()];
    // Focus on the column of sections: the content scrolls.
    let on_nav = ScrollScene {
        ancestors: chain(&[plain(FOCUSED), nav, dialog()]),
        boxes: boxes.clone(),
        page: Some(plain(200)),
    };
    assert_eq!(target(&on_nav), Some(CONTENT));
    // Focus inside the content: the content.
    let in_content = ScrollScene {
        ancestors: chain(&[plain(FOCUSED), content, dialog()]),
        boxes,
        page: Some(plain(200)),
    };
    assert_eq!(target(&in_content), Some(CONTENT));
}

#[test]
fn scrolls_only_an_open_drop_downs_own_list_never_the_page_behind_it() {
    let content = scroll_box(CONTENT, 700.0, 600.0, 1400.0, "auto");
    let list = scroll_box(LIST, 200.0, 300.0, 900.0, "auto");
    let open_menu = ScrollScene {
        ancestors: chain(&[plain(FOCUSED), list, fixed(4)]),
        boxes: vec![content.clone()],
        page: Some(plain(200)),
    };
    assert_eq!(target(&open_menu), Some(LIST));
    // A short list that does not scroll: nothing does.
    let short_menu = ScrollScene {
        ancestors: chain(&[plain(FOCUSED), fixed(5)]),
        boxes: vec![content],
        page: Some(plain(200)),
    };
    assert_eq!(target(&short_menu), None);
}

#[test]
fn skips_boxes_that_do_not_scroll_or_have_nothing_to_scroll() {
    let scene = ScrollScene {
        ancestors: page().to_vec(),
        boxes: vec![
            scroll_box(1, 700.0, 600.0, 1400.0, "hidden"),
            scroll_box(2, 700.0, 600.0, 500.0, "auto"),
        ],
        page: Some(plain(200)),
    };
    assert_eq!(target(&scene), None);
}

// describe('stickScroll')

#[test]
fn scrolls_faster_the_further_the_stick_is_pushed_and_up_for_up() {
    let full = stick_scroll_step(1.0, 1000.0 / 20.0);
    assert!((full - STICK_SCROLL_SPEED / 20.0).abs() < 0.5);
    assert!(stick_scroll_step(0.5, 1000.0 / 20.0) < full / 2.0);
    assert!(stick_scroll_step(-1.0, 1000.0 / 20.0) < 0.0);
}
