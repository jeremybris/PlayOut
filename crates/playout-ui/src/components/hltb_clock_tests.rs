//! The port of HltbClock.test.tsx.

use dioxus::prelude::*;

use super::console_icon_tests::page::{page_test, El, Page};
use super::hltb_clock::HltbClock;

fn render(step: usize) -> El {
    Page::mount(move || rsx! { HltbClock { step, steps: 6 } })
        .host()
        .first(|el| el.tag == "svg" && el.has_class("hltb-clock"))
        .expect("the clock")
}

fn slice(svg: &El) -> String {
    let path = svg.first(|el| el.tag == "path").expect("the slice");
    path.attr("d").expect("its shape").to_string()
}

#[test]
fn fills_one_seventh_per_band_the_longest_almost_full() {
    page_test(async {
        assert_eq!(render(1).attr("data-fill"), Some("0.143"));
        assert_eq!(render(6).attr("data-fill"), Some("0.857"));
    });
}

#[test]
fn starts_every_slice_at_the_top_of_the_dial() {
    page_test(async {
        for step in 1..=6 {
            let d = slice(&render(step));
            assert!(d.starts_with("M12 13.6 L12 6.6 A"), "{d}");
        }
    });
}

#[test]
fn has_the_twelve_marks_and_grows_with_the_band() {
    page_test(async {
        assert_eq!(render(1).all(&|el| el.tag == "circle").len(), 2 + 12 + 1);
        let width = |step| render(step).attr("style").expect("a style").to_string();
        assert!(width(1).contains("width: calc(19.00 * var(--u));"));
        assert!(width(6).contains("width: calc(38.00 * var(--u));"));
    });
}
