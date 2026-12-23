//! The port of ReviewStarIcon.test.tsx.

use std::collections::HashSet;

use dioxus::prelude::*;

use super::console_icon_tests::page::{page_test, El, Page};
use super::review_star_icon::ReviewStarIcon;
use crate::lib::band_icon::{review_gold, star_visible_fill_below, STAR_INNER};

/// The `span.console-icon` of every star (the star is the svg in it).
fn render_all(steps: &'static [usize]) -> Vec<El> {
    Page::mount(move || {
        rsx! {
            for (i , step) in steps.iter().enumerate() {
                ReviewStarIcon { key: "{i}", step: *step, steps: 9 }
            }
        }
    })
    .host()
    .all(&|el| el.tag == "span" && el.has_class("console-icon"))
}

fn star(icon: &El) -> El {
    icon.first(|el| el.tag == "svg" && el.has_class("review-star"))
        .expect("the star")
}

/// The clip's `y` and height.
fn clip_rect(star: &El) -> (f64, f64) {
    let rect = star
        .first(|el| el.tag == "clipPath")
        .and_then(|clip| clip.first(|el| el.tag == "rect"))
        .expect("the clip");
    let number = |name| {
        rect.attr(name)
            .expect("a number")
            .parse::<f64>()
            .expect("a number")
    };
    (number("y"), number("height"))
}

#[test]
fn fills_one_ninth_per_band_from_the_bottom_the_best_band_full_and_the_lowest_a_sliver() {
    page_test(async {
        let stars: Vec<El> = render_all(&[9, 5, 1]).iter().map(star).collect();
        let fills: Vec<&str> = stars.iter().filter_map(|s| s.attr("data-fill")).collect();
        assert_eq!(fills, ["1.000", "0.556", "0.111"]);
        // The best band's clip covers the whole box.
        assert_eq!(clip_rect(&stars[0]), (0.0, 24.0));
        // Every clip runs to the box's bottom: the fill rises from the feet.
        for star in &stars {
            let (y, height) = clip_rect(star);
            assert!((y + height - 24.0).abs() < 0.05);
        }
        // The lower bands' clips fall inside the star's visible inside (inside the outline), not its outer tips, and
        // fill that inside by their share: 5/9 and a visible 1/9 sliver.
        let ys: Vec<f64> = STAR_INNER.iter().map(|point| point.1).collect();
        let inner_top = ys.iter().copied().fold(f64::INFINITY, f64::min);
        let inner_bottom = ys.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        for star in &stars[1..] {
            let (y, _) = clip_rect(star);
            assert!(y > inner_top && y < inner_bottom, "{y}");
        }
        let shown = |star: &El| star_visible_fill_below(clip_rect(star).0);
        assert!((shown(&stars[1]) - 5.0 / 9.0).abs() < 0.005);
        assert!((shown(&stars[2]) - 1.0 / 9.0).abs() < 0.005);
    });
}

#[test]
fn always_draws_the_outline_at_one_size_for_every_band_hidden_from_screen_readers() {
    page_test(async {
        let icons = render_all(&[9, 1]);
        assert_eq!(icons.len(), 2);
        for icon in &icons {
            let star = star(icon);
            let outline = star
                .first(|el| {
                    el.tag == "path"
                        && el.attr("stroke") == Some("currentColor")
                        && el.attr("fill") == Some("none")
                })
                .expect("the outline");
            assert_eq!(outline.attr("stroke-opacity"), Some("0.45"));
            assert_eq!(icon.attr("aria-hidden"), Some("true"));
            assert_eq!(star.attr("style"), None);
        }
    });
}

#[test]
fn gives_every_star_a_clip_of_its_own() {
    page_test(async {
        let stars: Vec<El> = render_all(&[3, 3, 3, 7]).iter().map(star).collect();
        let ids: Vec<String> = stars
            .iter()
            .map(|star| {
                let clip = star.first(|el| el.tag == "clipPath").expect("the clip");
                clip.attr("id").expect("its id").to_string()
            })
            .collect();
        assert_eq!(ids.iter().collect::<HashSet<_>>().len(), 4);
        for (star, id) in stars.iter().zip(&ids) {
            let path = star
                .first(|el| el.tag == "path" && el.attr("clip-path").is_some())
                .expect("the fill");
            assert_eq!(path.attr("clip-path"), Some(format!("url(#{id})").as_str()));
        }
    });
}

// --- Filters > Reviews gold -----------------------------------------------------------------------------------------

/// The numbers of an `hsl(h s% l%)`.
fn hsl(color: &str) -> Vec<f64> {
    color
        .strip_prefix("hsl(")
        .and_then(|rest| rest.strip_suffix("%)"))
        .expect("an hsl() colour")
        .split(' ')
        .map(|part| part.trim_end_matches('%').parse().expect("a number"))
        .collect()
}

#[test]
fn is_gold_throughout_and_brighter_for_better_bands_95_100_brightest_0_40_dimmest() {
    let golds: Vec<Vec<f64>> = (1..=9)
        .map(|step| hsl(&review_gold(step as f64, 9.0)))
        .collect();
    assert!(
        golds.iter().all(|gold| (40.0..50.0).contains(&gold[0])),
        "{golds:?}"
    );
    assert!(
        golds.windows(2).all(|pair| pair[1][2] > pair[0][2]),
        "{golds:?}"
    );
}

#[test]
fn colours_a_star_only_when_asked_the_sort_menu_keeps_the_text_colour() {
    page_test(async {
        let host = Page::mount(|| {
            rsx! {
                ReviewStarIcon { step: 9, steps: 9, gold: true }
                ReviewStarIcon { step: 9, steps: 9 }
            }
        })
        .host();
        let stars = host.all(&|el| el.tag == "svg");
        assert_eq!(stars.len(), 2);
        assert!(stars[0]
            .attr("style")
            .expect("a style")
            .starts_with("color: "));
        assert_eq!(stars[1].attr("style"), None);
    });
}
