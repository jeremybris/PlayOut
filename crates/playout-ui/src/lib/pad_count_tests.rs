use std::cell::Cell;
use std::rc::Rc;

use futures::executor::block_on;

use super::pad_count::{
    connected_pad_ids, count_controllers, wait_for_pads, Sleep, WaitForPadsOptions,
};
use crate::dom::GamepadSnapshot;

const XINPUT: &str = "Xbox 360 Controller (XInput STANDARD GAMEPAD)";
const DUALSENSE: &str =
    "DualSense Wireless Controller (STANDARD GAMEPAD Vendor: 054c Product: 0ce6)";
const SWITCH_PRO: &str = "Pro Controller (STANDARD GAMEPAD Vendor: 057e Product: 2009)";
const STEAM_VIRTUAL_LINUX: &str =
    "Steam Virtual Gamepad (STANDARD GAMEPAD Vendor: 28de Product: 11ff)";
const STEAM_DECK: &str = "Steam Deck (STANDARD GAMEPAD Vendor: 28de Product: 1205)";
const XBOX_LINUX: &str = "Microsoft X-Box 360 pad (STANDARD GAMEPAD Vendor: 045e Product: 028e)";

fn count(ids: &[&str]) -> usize {
    count_controllers(&strings(ids))
}

fn strings(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|id| id.to_string()).collect()
}

fn no_wait() -> Option<Sleep> {
    Some(Box::new(|_ms| Box::pin(async {})))
}

#[test]
fn count_controllers_counts_each_pad_once() {
    assert_eq!(count(&[]), 0);
    assert_eq!(count(&[XINPUT]), 1);
    assert_eq!(count(&[XINPUT, XINPUT, XINPUT]), 3);
    assert_eq!(count(&[DUALSENSE, SWITCH_PRO]), 2);
}

#[test]
fn count_controllers_counts_a_pad_and_steam_inputs_virtual_pad_for_it_once() {
    // Windows: the DualSense read directly, and Steam's virtual Xbox pad for it.
    assert_eq!(count(&[DUALSENSE, XINPUT]), 1);
    // A real Xbox pad, plus a DualSense mirrored by Steam: two controllers.
    assert_eq!(count(&[XINPUT, DUALSENSE, XINPUT]), 2);
    // Linux: two pads, each mirrored by a Steam virtual gamepad.
    assert_eq!(
        count(&[
            XBOX_LINUX,
            DUALSENSE,
            STEAM_VIRTUAL_LINUX,
            STEAM_VIRTUAL_LINUX
        ]),
        2
    );
    // Steam hides the real pads: its virtual pads are the controllers.
    assert_eq!(count(&[STEAM_VIRTUAL_LINUX, STEAM_VIRTUAL_LINUX]), 2);
}

#[test]
fn count_controllers_counts_a_steam_decks_own_controls_which_are_not_steams_virtual_pad() {
    assert_eq!(count(&[STEAM_DECK, DUALSENSE]), 2);
}

#[test]
fn count_controllers_reads_only_the_connected_pads() {
    let pad = |id: &str, connected: bool| {
        Some(GamepadSnapshot {
            id: id.to_string(),
            connected,
            ..Default::default()
        })
    };
    let list = [pad(XINPUT, true), None, pad(DUALSENSE, false)];
    assert_eq!(block_on(connected_pad_ids(Some(&list))), [XINPUT]);
    assert_eq!(block_on(connected_pad_ids(Some(&[]))), Vec::<String>::new());
}

#[test]
fn wait_for_pads_waits_for_the_press_that_shows_the_pads_then_lets_the_rest_show_too() {
    let reads = [
        strings(&[]),
        strings(&[]),
        strings(&["a"]),
        strings(&["a", "b", "c"]),
    ];
    let mut n = 0;
    let found = block_on(wait_for_pads(WaitForPadsOptions {
        read: Some(Box::new(move || {
            let ids = reads[n.min(reads.len() - 1)].clone();
            n += 1;
            Box::pin(async move { ids })
        })),
        sleep: no_wait(),
        ..Default::default()
    }));
    assert_eq!(found, ["a", "b", "c"]);
}

#[test]
fn wait_for_pads_answers_at_once_with_pads_already_shown_and_gives_up_with_none() {
    let found = block_on(wait_for_pads(WaitForPadsOptions {
        read: Some(Box::new(|| Box::pin(async { strings(&["x"]) }))),
        sleep: no_wait(),
        ..Default::default()
    }));
    assert_eq!(found, ["x"]);
    let reads = Rc::new(Cell::new(0));
    let counted = reads.clone();
    let found = block_on(wait_for_pads(WaitForPadsOptions {
        read: Some(Box::new(move || {
            counted.set(counted.get() + 1);
            Box::pin(async { Vec::new() })
        })),
        sleep: no_wait(),
        timeout_ms: Some(500),
        ..Default::default()
    }));
    assert_eq!(found, Vec::<String>::new());
    assert_eq!(reads.get(), 6);
}
