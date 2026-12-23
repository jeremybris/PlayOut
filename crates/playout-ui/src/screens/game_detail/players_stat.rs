//! The "Players" stat of a Steam game: the port of PlayersStat.tsx.

use dioxus::prelude::*;
use icu_decimal::input::Decimal;
use icu_decimal::DecimalFormatter;
use icu_locale_core::Locale;
use playout_shared::translate_vars;
use playout_shared::types::GameMetadata;

use crate::components::stat::Stat;
use crate::cx;
use crate::i18n::use_t;
use crate::lib::format::format_compact_count;
use crate::lib::format::intl::system_locale;
use crate::lib::players::{current_share, players_of};

/// `value.toLocaleString()`: a whole number grouped as `locale` does it (English's way for an unknown locale).
fn to_locale_string(value: i64, locale: &str) -> String {
    let locale = Locale::try_from_str(locale).unwrap_or(icu_locale_core::locale!("en-US"));
    match DecimalFormatter::try_new((&locale).into(), Default::default()) {
        Ok(formatter) => formatter.format(&Decimal::from(value)).to_string(),
        Err(_) => value.to_string(),
    }
}

/// Steam games' "Players" on the action bar: overlapping bars (green = the all-time peak, orange = online now) with
/// the two numbers right of them, the peak over a line and the number online now under it (6.7K, 1.2M).
#[component]
pub fn PlayersStat(meta: GameMetadata, #[props(default, into)] class: Option<String>) -> Element {
    let t = use_t();
    let Some(players) = players_of(&meta) else {
        return rsx! {};
    };
    let (current, peak) = (players.current, players.peak);
    let compact = |count: Option<i64>| {
        count.map_or_else(
            || "—".to_string(),
            |count| format_compact_count(count as f64),
        )
    };
    let peak_text = compact(peak);
    let current_text = compact(current);
    let whole = |count: i64| to_locale_string(count, system_locale());
    // One whole sentence for each of the four cases (a number known or not), never fragments glued together.
    let aria_label = match (peak, current) {
        (Some(peak), Some(current)) => t.tv(
            "gameDetail.stats.players.ariaBoth",
            translate_vars! { "peak" => whole(peak), "current" => whole(current) },
        ),
        (Some(peak), None) => t.tv(
            "gameDetail.stats.players.ariaPeakOnly",
            translate_vars! { "peak" => whole(peak) },
        ),
        (None, Some(current)) => t.tv(
            "gameDetail.stats.players.ariaCurrentOnly",
            translate_vars! { "current" => whole(current) },
        ),
        (None, None) => t.t("gameDetail.stats.players.ariaNone"),
    };
    let label = t.t("gameDetail.stats.players.label");
    rsx! {
        Stat {
            label: rsx! { "{label}" },
            class: cx!("gdetail__online", class),
            value: rsx! {
                span { class: "gdetail__online-body", role: "img", aria_label: "{aria_label}",
                    span { class: "gdetail__online-chart", aria_hidden: "true",
                        if peak.is_some() {
                            span { class: "gdetail__online-bar gdetail__online-bar--peak" }
                        }
                        span {
                            class: "gdetail__online-bar gdetail__online-bar--current",
                            style: "width: {current_share(current, peak)}%;",
                        }
                    }
                    span { class: "gdetail__online-numbers", aria_hidden: "true",
                        span {
                            class: "gdetail__online-peak",
                            title: t.t("gameDetail.stats.players.peakTitle"),
                            "{peak_text}"
                        }
                        span {
                            class: "gdetail__online-current",
                            title: t.t("gameDetail.stats.players.currentTitle"),
                            "{current_text}"
                        }
                    }
                }
            },
        }
    }
}

// PORT-NOTE: PlayersStat.tsx has no test file; this checks what stands in for `toLocaleString`.
#[cfg(test)]
mod tests {
    use super::to_locale_string;

    #[test]
    fn whole_numbers_are_grouped_as_the_locale_does() {
        for (locale, thousand, million) in [
            ("en-US", "1,234", "1,234,567"),
            ("de-DE", "1.234", "1.234.567"),
            ("es-ES", "1234", "1.234.567"),
            ("hi-IN", "1,234", "12,34,567"),
            ("not a locale", "1,234", "1,234,567"),
        ] {
            assert_eq!(to_locale_string(1234, locale), thousand, "{locale}");
            assert_eq!(to_locale_string(1_234_567, locale), million, "{locale}");
        }
        assert_eq!(to_locale_string(340, "en-US"), "340");
    }
}
