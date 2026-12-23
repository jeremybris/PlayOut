//! The port of SizePie.test.tsx.

use dioxus::prelude::*;

use super::console_icon_tests::page::{page_test, El, Page};
use super::size_pie::SizePie;
use crate::lib::band_icon::size_color;

fn render(step: usize) -> El {
    Page::mount(move || rsx! { SizePie { step, steps: 7 } })
        .host()
        .first(|el| el.tag == "svg" && el.has_class("size-pie"))
        .expect("the pie")
}

#[test]
fn fills_one_eighth_per_band_the_largest_almost_full() {
    page_test(async {
        assert_eq!(render(1).attr("data-fill"), Some("0.125"));
        assert_eq!(render(4).attr("data-fill"), Some("0.500"));
        assert_eq!(render(7).attr("data-fill"), Some("0.875"));
    });
}

#[test]
fn starts_every_slice_at_the_top() {
    page_test(async {
        for step in 1..=7 {
            let path = render(step)
                .first(|el| el.tag == "path")
                .expect("the slice");
            let d = path.attr("d").expect("its shape");
            assert!(d.starts_with("M12 12 L12 2 A"), "{d}");
        }
    });
}

#[test]
fn grows_the_whole_pie_with_the_band() {
    page_test(async {
        let style = |step| render(step).attr("style").expect("a style").to_string();
        assert!(style(1).contains("width: calc(19.00 * var(--u));"));
        assert!(style(7).contains("width: calc(38.00 * var(--u));"));
    });
}

// --- Filters > Size colours -----------------------------------------------------------------------------------------

fn hue(hsl: &str) -> i64 {
    hsl.strip_prefix("hsl(")
        .and_then(|rest| rest.split(' ').next())
        .and_then(|hue| hue.parse().ok())
        .expect("an hsl() colour")
}

#[test]
fn goes_from_blue_0_1_gb_through_yellow_to_red_100_gb() {
    let hues: Vec<i64> = (1..=7)
        .map(|step| hue(&size_color(step as f64, 7.0)))
        .collect();
    assert_eq!(hues[0], 215); // blue
    assert_eq!(hues[3], 50); // yellow in the middle
    assert_eq!(hues[6], 0); // red
    assert!(hues.windows(2).all(|pair| pair[1] < pair[0]), "{hues:?}");
}

#[test]
fn colours_a_pie_only_when_asked_the_sort_menu_keeps_the_text_colour() {
    page_test(async {
        let host = Page::mount(|| {
            rsx! {
                SizePie { step: 7, steps: 7, colored: true }
                SizePie { step: 7, steps: 7 }
            }
        })
        .host();
        let pies = host.all(&|el| el.tag == "svg");
        assert_eq!(pies.len(), 2);
        assert!(pies[0]
            .attr("style")
            .expect("a style")
            .contains(" color: hsl("));
        assert!(!pies[1].attr("style").expect("a style").contains("color:"));
    });
}
