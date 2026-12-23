//! The cover download bar's paused look (components.css): the paused rules have the same specificity as the base and
//! indeterminate bar rules, so they only win when they come later in the file. A paused bar is muted and still.
//!
//! The text under test is the stylesheet embedded in the binary, i.e. the one the page really gets.

use regex::Regex;

use super::stylesheet;

fn css() -> &'static str {
    stylesheet("styles/components.css").expect("components.css is embedded")
}

/// The start of the top-level rule whose selector list is exactly `selector` (`None` when absent; it orders before
/// every position, as the original's -1 did).
fn rule_at(selector: &str) -> Option<usize> {
    let rule = Regex::new(&format!(r"(?m)^{}\s*\{{", regex::escape(selector))).unwrap();
    rule.find(css()).map(|found| found.start())
}

fn rule_body(selector: &str) -> &'static str {
    let at = rule_at(selector).unwrap_or_else(|| panic!("no rule for {selector}"));
    let rule = &css()[at..];
    let open = rule.find('{').expect("the rule opens");
    let close = rule.find('}').expect("the rule closes");
    &rule[open + 1..close]
}

#[track_caller]
fn assert_matches(body: &str, pattern: &str) {
    assert!(
        Regex::new(pattern).unwrap().is_match(body),
        "{pattern} not found in:{body}"
    );
}

// describe('the paused cover bar')

#[test]
fn comes_after_the_base_indeterminate_and_reduced_motion_bar_rules_so_it_wins() {
    let paused = rule_at(".card__progress--paused::after");
    assert!(paused > rule_at(".card__progress::after"));
    assert!(paused > rule_at(".card__progress--indeterminate::after"));
    assert!(paused > css().find("@media (prefers-reduced-motion: reduce)"));
}

#[test]
fn is_muted_and_still_no_accent_no_width_transition_no_sliding() {
    let body = rule_body(".card__progress--paused::after");
    assert_matches(body, r"background:\s*var\(--color-text-tertiary\)");
    assert_matches(body, r"transition:\s*none");
    assert_matches(body, r"animation:\s*none");
}

#[test]
fn keeps_a_cover_less_card_title_above_the_percent_label_while_it_downloads() {
    let body = rule_body(".card--downloading .card__placeholder");
    assert_matches(body, r"padding-bottom:");
    assert!(body.contains("var(--card-progress-h)"));
    assert!(body.contains("var(--fs-caption)"));
}
