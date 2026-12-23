use playout_shared::overlay::WindowsPowerMode;

use super::asus::{
    asus_caps, asus_mode_value, asus_watts_writes, dsts_present, AsusCaps, AsusModeDevice,
    AsusProbe, AsusWrite, ATK_DEVID,
};
use super::limits::{clamp_watts, resolve_limits, WattsRange};

fn probe(vivo: i64, rog: i64, pl1: i64, pl2: i64) -> AsusProbe {
    AsusProbe {
        vivo,
        rog,
        pl1,
        pl2,
    }
}

// --- dstsPresent ---

#[test]
fn needs_the_presence_bit_of_a_successful_call() {
    assert!(dsts_present(Some(0x2203_0000))); // the Zenbook Duo's thermal policy
    assert!(dsts_present(Some(0x0001_0000)));
    assert!(!dsts_present(Some(0x0002_0000)));
    assert!(!dsts_present(Some(-1)));
    assert!(!dsts_present(None));
}

// --- asusCaps ---

#[test]
fn reads_the_zenbook_duo_vivo_thermal_policy_in_standard_no_ppt_device_ids() {
    assert_eq!(
        asus_caps(Some(&probe(0x2203_0000, -1, -1, -1))),
        AsusCaps {
            mode_device: Some(AsusModeDevice::Vivo),
            mode_value: Some(0),
            watts: false
        }
    );
}

#[test]
fn prefers_the_rog_policy_as_g_helper_does_and_needs_both_ppt_ids_for_watts() {
    assert_eq!(
        asus_caps(Some(&probe(0x10000, 0x10002, 0x10000, 0x10000))),
        AsusCaps {
            mode_device: Some(AsusModeDevice::Rog),
            mode_value: Some(2),
            watts: true
        }
    );
    assert!(!asus_caps(Some(&probe(-1, -1, 0x10000, -1))).watts);
}

#[test]
fn gives_no_value_when_the_low_bits_are_not_a_mode() {
    assert_eq!(
        asus_caps(Some(&probe(0x1ffff, -1, -1, -1))).mode_value,
        None
    );
}

#[test]
fn is_empty_on_a_pc_without_atkacpi() {
    assert_eq!(
        asus_caps(None),
        AsusCaps {
            mode_device: None,
            mode_value: None,
            watts: false
        }
    );
}

// --- asusModeValue ---

#[test]
fn maps_windows_modes_to_whisper_standard_performance_and_silent_balanced_turbo() {
    let modes = [
        WindowsPowerMode::Efficiency,
        WindowsPowerMode::Balanced,
        WindowsPowerMode::Performance,
    ];
    assert_eq!(
        modes
            .iter()
            .map(|m| asus_mode_value(AsusModeDevice::Vivo, *m))
            .collect::<Vec<_>>(),
        vec![1, 0, 2]
    );
    assert_eq!(
        modes
            .iter()
            .map(|m| asus_mode_value(AsusModeDevice::Rog, *m))
            .collect::<Vec<_>>(),
        vec![2, 0, 1]
    );
}

// --- asusWattsWrites ---

#[test]
fn writes_pl1_first_then_pl2_pl1_plus_1_when_the_profile_has_no_boost() {
    assert_eq!(
        asus_watts_writes(Some(15), Some(25)),
        vec![
            AsusWrite {
                devid: ATK_DEVID.pl1,
                value: 15
            },
            AsusWrite {
                devid: ATK_DEVID.pl2,
                value: 25
            }
        ]
    );
    assert_eq!(
        asus_watts_writes(Some(15), None),
        vec![
            AsusWrite {
                devid: ATK_DEVID.pl1,
                value: 15
            },
            AsusWrite {
                devid: ATK_DEVID.pl2,
                value: 16
            }
        ]
    );
    assert_eq!(
        asus_watts_writes(None, Some(30)),
        vec![AsusWrite {
            devid: ATK_DEVID.pl2,
            value: 30
        }]
    );
    assert_eq!(asus_watts_writes(None, None), vec![]);
}

// --- resolveLimits ---

fn range() -> WattsRange {
    WattsRange {
        min: 5.0,
        max: 30.0,
    }
}

/// `resolveLimits(...)` as the pair the TS tests compare: (watts, boostWatts).
fn limits(
    watts: Option<f64>,
    boost_watts: Option<f64>,
    range: &WattsRange,
) -> (Option<f64>, Option<f64>) {
    let r = resolve_limits(watts, boost_watts, range);
    (r.watts, r.boost_watts)
}

#[test]
fn clamps_and_rounds() {
    assert_eq!(clamp_watts(2.0, &range()), 5.0);
    assert_eq!(clamp_watts(99.0, &range()), 30.0);
    assert_eq!(
        limits(Some(12.4), Some(20.6), &range()),
        (Some(12.0), Some(21.0))
    );
}

#[test]
fn keeps_boost_at_least_1_w_above_sustained() {
    assert_eq!(
        limits(Some(20.0), Some(15.0), &range()),
        (Some(20.0), Some(21.0))
    );
    assert_eq!(
        limits(Some(40.0), Some(40.0), &range()),
        (Some(29.0), Some(30.0))
    );
}

#[test]
fn leaves_null_limits_null_and_ignores_non_finite_values() {
    assert_eq!(limits(None, Some(25.0), &range()), (None, Some(25.0)));
    assert_eq!(limits(Some(f64::NAN), None, &range()), (None, None));
    assert_eq!(
        limits(
            Some(10.0),
            Some(12.0),
            &WattsRange {
                min: 10.0,
                max: 5.0
            }
        ),
        (None, None)
    );
}
