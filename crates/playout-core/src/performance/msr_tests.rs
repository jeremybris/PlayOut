use super::msr::{
    decode_power_info, decode_power_limit, encode_power_limit, energy_unit_joules,
    intel_watts_range, power_unit_watts, IntelWattsRange, PkgPowerInfo, PkgPowerLimit,
};

// A typical laptop value: PL1 28 W (224 units) enabled + clamp, window 0x6E; PL2 64 W (512 units) enabled.
const SAMPLE: u64 = 0x0042_8200_00dd_80e0;
const U: f64 = 1.0 / 8.0;

// describe('RAPL units')

#[test]
fn reads_the_power_and_energy_units_of_msr_0x606() {
    assert_eq!(power_unit_watts(0xa0e03), 0.125);
    assert_eq!(energy_unit_joules(0xa0e03), 1.0 / 16384.0);
}

// describe('MSR 0x610')

#[test]
fn decodes_pl1_pl2_their_enable_bits_and_the_lock() {
    assert_eq!(
        decode_power_limit(SAMPLE, U),
        PkgPowerLimit {
            pl1: 28.0,
            pl1_enabled: true,
            pl2: 64.0,
            pl2_enabled: true,
            locked: false,
        }
    );
    assert!(decode_power_limit(SAMPLE | (1 << 63), U).locked);
}

#[test]
fn replaces_both_limits_and_keeps_the_time_windows_clamp_bits_and_lock_bit() {
    let next = encode_power_limit(SAMPLE, U, Some(15.0), Some(25.0));
    let decoded = decode_power_limit(next, U);
    assert_eq!(decoded.pl1, 15.0);
    assert_eq!(decoded.pl2, 25.0);
    assert!(decoded.pl1_enabled);
    let field_mask: u64 = 0x7fff | (0x7fff << 32);
    assert_eq!(next & !field_mask, SAMPLE & !field_mask);
    let locked = encode_power_limit(SAMPLE | (1 << 63), U, Some(15.0), None);
    assert_eq!(locked >> 63, 1);
}

#[test]
fn leaves_a_half_alone_when_its_limit_is_null() {
    let next = encode_power_limit(SAMPLE, U, None, Some(40.0));
    assert_eq!(next & 0xffff, SAMPLE & 0xffff);
    assert_eq!(decode_power_limit(next, U).pl2, 40.0);
}

#[test]
fn sets_the_enable_bit_of_a_limit_the_firmware_left_disabled() {
    let next = encode_power_limit(0, U, Some(10.0), Some(12.0));
    let decoded = decode_power_limit(next, U);
    assert!(decoded.pl1_enabled);
    assert!(decoded.pl2_enabled);
}

#[test]
fn rounds_to_the_nearest_unit_and_clamps_to_the_15_bit_field_at_least_1_unit() {
    assert_eq!(
        decode_power_limit(encode_power_limit(0, U, Some(15.07), None), U).pl1,
        15.125
    );
    assert_eq!(
        decode_power_limit(encode_power_limit(0, U, Some(99999.0), None), U).pl1,
        f64::from(0x7fff) / 8.0
    );
    assert_eq!(
        decode_power_limit(encode_power_limit(0, U, Some(0.0), None), U).pl1,
        0.125
    );
}

// describe('MSR 0x614 and the range offered')

#[test]
fn uses_the_reported_min_and_max_when_the_cpu_has_them() {
    let info = decode_power_info((360 << 32) | (40 << 16) | 224, U);
    assert_eq!(
        info,
        PkgPowerInfo {
            tdp: 28.0,
            min: 5.0,
            max: 45.0
        }
    );
    assert_eq!(
        intel_watts_range(&info),
        IntelWattsRange {
            min: 5.0,
            max: 45.0
        }
    );
}

#[test]
fn falls_back_to_2_5_x_tdp_then_115_w() {
    let range = |tdp: f64| {
        intel_watts_range(&PkgPowerInfo {
            tdp,
            min: 0.0,
            max: 0.0,
        })
    };
    assert_eq!(
        range(28.0),
        IntelWattsRange {
            min: 5.0,
            max: 70.0
        }
    );
    assert_eq!(
        range(0.0),
        IntelWattsRange {
            min: 5.0,
            max: 115.0
        }
    );
    assert_eq!(range(2.0), IntelWattsRange { min: 5.0, max: 6.0 });
}
