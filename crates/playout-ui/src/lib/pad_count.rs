//! How many controllers are plugged in, for split-screen's one player per controller (state/peerparty.rs). The page
//! lists every pad Windows or Linux shows it, and Steam Input adds a virtual pad of its own for each controller it
//! handles, so one DualSense can be listed twice: once read directly and once as Steam's virtual Xbox pad. Those
//! stand-ins are counted once.

use std::sync::LazyLock;

use futures::future::LocalBoxFuture;
use regex::Regex;

use super::format::intl::js_trim;
use crate::dom::{self, GamepadSnapshot};
use crate::rt;

/// Valve's vendor id with the product id of Steam's virtual gamepad (a real Steam Controller or Deck has others).
static STEAM_VIRTUAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:vendor:\s*28de\s+product:\s*11ff|\b28de-11ff\b)").expect("static regex")
});
static STEAM_VIRTUAL_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)steam virtual gamepad").expect("static regex"));
/// XInput pads, as Chromium names them on Windows ("Xbox 360 Controller (XInput STANDARD GAMEPAD)").
static XINPUT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bxinput\b").expect("static regex"));

/// The physical controllers among the pads the page lists (their `Gamepad.id`). A Steam virtual pad (Valve 28de:11ff,
/// or one named "Steam Virtual Gamepad") and an XInput pad may both be Steam Input's stand-in for a controller also
/// read directly (a PlayStation or Switch pad), and on Windows a Steam virtual pad is an XInput pad no one can tell
/// from a real one. So the pads read directly and the possible stand-ins are matched one for one: the count is the
/// larger of the two groups. An Xbox pad next to a PlayStation pad without Steam counts as one too; split-screen starts
/// two players at least, so that only matters from three players on, where starting too few is safer than too many.
pub fn count_controllers(ids: &[String]) -> usize {
    let mut direct = 0;
    let mut stand_ins = 0;
    for raw in ids {
        let id = js_trim(raw);
        if id.is_empty() {
            continue;
        }
        if STEAM_VIRTUAL.is_match(id) || STEAM_VIRTUAL_NAME.is_match(id) || XINPUT.is_match(id) {
            stand_ins += 1;
        } else {
            direct += 1;
        }
    }
    direct.max(stand_ins)
}

/// The ids of the pads connected now (the page's `navigator.getGamepads()` unless a list is given).
// PORT-NOTE: async, since the pads are read from the page (UI_PORTING.md 9.2).
pub async fn connected_pad_ids(list: Option<&[Option<GamepadSnapshot>]>) -> Vec<String> {
    fn connected(list: &[Option<GamepadSnapshot>]) -> Vec<String> {
        list.iter()
            .flatten()
            .filter(|p| p.connected)
            .map(|p| p.id.clone())
            .collect()
    }
    match list {
        Some(list) => connected(list),
        None => connected(&dom::gamepads().await),
    }
}

/// How long split-screen waits for a controller press when the page shows no pad yet.
pub const PAD_WAIT_MS: u64 = 6000;
/// After the first pad shows, how long the others revealed by the same press get to show too.
pub const PAD_SETTLE_MS: u64 = 400;
const PAD_POLL_MS: u64 = 100;

/// Reads the connected pads' ids.
pub type ReadPads = Box<dyn FnMut() -> LocalBoxFuture<'static, Vec<String>>>;
/// Waits this many milliseconds.
pub type Sleep = Box<dyn Fn(u64) -> LocalBoxFuture<'static, ()>>;

/// The options of [`wait_for_pads`]; `Default` is what the app uses.
#[derive(Default)]
pub struct WaitForPadsOptions {
    /// Default: [`connected_pad_ids`].
    pub read: Option<ReadPads>,
    /// Default: [`PAD_WAIT_MS`].
    pub timeout_ms: Option<u64>,
    /// Default: [`PAD_SETTLE_MS`].
    pub settle_ms: Option<u64>,
    /// Default: `rt::sleep_ms`.
    pub sleep: Option<Sleep>,
}

/// The connected pads' ids, waiting for them when there are none yet. Chromium hides every pad from a page until a
/// controller button has been pressed in it since it loaded, so a user who has only used the mouse sees none even with
/// four controllers plugged in. This polls until a pad shows (the press reveals them all), gives the rest PAD_SETTLE_MS
/// to show, and gives up after PAD_WAIT_MS with what it has (none: a PC with no controller).
pub async fn wait_for_pads(options: WaitForPadsOptions) -> Vec<String> {
    let mut read = options
        .read
        .unwrap_or_else(|| Box::new(|| Box::pin(connected_pad_ids(None))));
    let sleep = options
        .sleep
        .unwrap_or_else(|| Box::new(|ms| Box::pin(rt::sleep_ms(ms))));
    let timeout_ms = options.timeout_ms.unwrap_or(PAD_WAIT_MS);
    let mut ids = read().await;
    let mut waited = 0;
    while ids.is_empty() && waited < timeout_ms {
        sleep(PAD_POLL_MS).await;
        ids = read().await;
        waited += PAD_POLL_MS;
    }
    if ids.is_empty() {
        return ids;
    }
    sleep(options.settle_ms.unwrap_or(PAD_SETTLE_MS)).await;
    let after = read().await;
    if after.len() >= ids.len() {
        after
    } else {
        ids
    }
}
