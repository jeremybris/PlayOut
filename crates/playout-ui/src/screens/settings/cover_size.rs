//! The Library cover size's measurements and the covers its preview shows: the port of coverSize.ts.

use dioxus::core::Task;
use dioxus::prelude::*;
use playout_shared::types::Game;
use serde::Deserialize;

use crate::dom::{self, ListenOptions, NodeRef};
use crate::lib::media::cover_url;
use crate::react::*;
use crate::rt::spawn;

/// The cover preview (cover_size_row.rs) stays this long after the last change once the player has left the slider.
pub const PREVIEW_LINGER_MS: u64 = 1500;
/// Covers in the preview: more than fit even at the smallest size on a 32:9 window (22 per row); the strip clips the
/// rest.
pub const PREVIEW_COUNT: usize = 24;

/// What [`cover_size_button_keys`] answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverSizeButtonKeys {
    pub smaller: String,
    pub larger: String,
}

/// The focus keys of the − and + buttons beside the cover-size track whose focus key is `track_key`.
pub fn cover_size_button_keys(track_key: &str) -> CoverSizeButtonKeys {
    CoverSizeButtonKeys {
        smaller: format!("{track_key}:smaller"),
        larger: format!("{track_key}:larger"),
    }
}

/// The covers the preview shows (`count` at most, default PREVIEW_COUNT): the most recently played games with cover art
/// first, then the library's other games with art in their order; hidden games are left out. Empty when no game has art
/// (the preview draws card shapes).
pub fn preview_games(games: &[Game], count: Option<usize>) -> Vec<Game> {
    fn last_played(game: &Game) -> Option<&str> {
        game.last_played.as_deref().filter(|at| !at.is_empty())
    }
    let (mut played, rest): (Vec<&Game>, Vec<&Game>) = games
        .iter()
        .filter(|game| !game.hidden && cover_url(game).is_some())
        .partition(|game| last_played(game).is_some());
    // ISO dates: the newest first, equal ones in the library's order.
    played.sort_by(|a, b| last_played(b).cmp(&last_played(a)));
    played
        .into_iter()
        .chain(rest)
        .take(count.unwrap_or(PREVIEW_COUNT))
        .cloned()
        .collect()
}

/// What the Library grid's layout depends on, in px: the width its columns fill, one --u and the gap between covers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LibraryGridSize {
    pub width: f64,
    pub unit: f64,
    pub gap: f64,
}

// DOM-JS: the probe of measureLibraryGrid() in coverSize.ts (an element that is made, measured and removed in one task).
const MEASURE_LIBRARY_GRID_JS: &str = r#"
const px = (value) => {
  const number = parseFloat(value);
  return Number.isNaN(number) ? null : number;
};
const probe = document.createElement('div');
probe.setAttribute('aria-hidden', 'true');
probe.style.position = 'absolute';
probe.style.visibility = 'hidden';
probe.style.pointerEvents = 'none';
probe.style.top = '0';
probe.style.left = '0';
probe.style.setProperty('width', 'var(--library-grid-inset-x)');
probe.style.setProperty('height', 'calc(100 * var(--u))');
probe.style.setProperty('margin-left', 'var(--library-grid-gap)');
document.body.appendChild(probe);
const style = getComputedStyle(probe);
const answer = {
  windowWidth: window.innerWidth,
  windowHeight: window.innerHeight,
  probeWidth: px(style.width),
  probeHeight: px(style.height),
  probeMarginLeft: px(style.marginLeft)
};
probe.remove();
return answer;
"#;

/// The answer of [`MEASURE_LIBRARY_GRID_JS`]; `None` where the page had no number.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct GridProbe {
    window_width: f64,
    window_height: f64,
    probe_width: Option<f64>,
    probe_height: Option<f64>,
    probe_margin_left: Option<f64>,
}

impl GridProbe {
    fn grid_size(self) -> LibraryGridSize {
        // The probe's height is the tell: when --u did not resolve, neither did the other tokens.
        let resolved = self
            .probe_height
            .map(|height| height / 100.0)
            .filter(|unit| *unit > 0.0);
        let (unit, inset, gap) = match resolved {
            Some(unit) => (unit, self.probe_width, self.probe_margin_left),
            None => {
                let height = if self.window_height > 0.0 {
                    self.window_height
                } else {
                    1080.0
                };
                ((height / 1080.0).clamp(0.62, 2.5), None, None)
            }
        };
        let inset = inset.filter(|px| *px >= 0.0).unwrap_or(88.0 * unit);
        let gap = gap.filter(|px| *px >= 0.0).unwrap_or(36.0 * unit);
        LibraryGridSize {
            width: (self.window_width - 2.0 * inset).max(0.0),
            unit,
            gap,
        }
    }
}

/// The Library grid's size at the current window: the grid spans the window minus --library-grid-inset-x on each side
/// (tokens.css), read with a hidden probe so this follows the same tokens as the Library. Where the tokens cannot be
/// read (tests), their 1080p values: 88u insets and a 36u gap. `None` when there is no page.
pub async fn measure_library_grid() -> Option<LibraryGridSize> {
    let probe: GridProbe = dom::js(MEASURE_LIBRARY_GRID_JS, ()).await?;
    Some(probe.grid_size())
}

/// measure_library_grid, measured again when the window is resized.
///
/// PORT-NOTE: the page answers a moment after the first render, which therefore gets a width of 0: `library_layout`'s
/// "not measured yet" (the counts of a 16:9 screen).
pub fn use_library_grid_size() -> LibraryGridSize {
    let mut size = use_signal(|| LibraryGridSize {
        width: 0.0,
        unit: 1.0,
        gap: 0.0,
    });
    let mut measuring = use_ref(|| None::<Task>);
    // A callback, so the task belongs to this component also when a listener starts it.
    let update = use_callback(move |_: ()| {
        let task = spawn(async move {
            if let Some(next) = measure_library_grid().await {
                set_if_changed(&mut size, next);
            }
        });
        if let Some(previous) = measuring.replace(Some(task)) {
            previous.cancel();
        }
    });
    use_mount(move || {
        update.call(());
        dom::listen(
            NodeRef::window(),
            "resize",
            ListenOptions::FRAME,
            move |_| update.call(()),
        )
    });
    size()
}
