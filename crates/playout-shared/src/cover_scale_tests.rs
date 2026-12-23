use crate::cover_scale::{
    cover_scale_index, library_layout, nearest_cover_scale, step_columns, step_cover_scale,
    LibraryLayout, LibraryLayoutInput, COVER_SCALE_STEPS,
};

/// vitest's `toBeCloseTo(expected, 6)`: within 0.5e-6.
fn assert_close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 0.5e-6,
        "{actual} is not close to {expected}"
    );
}

fn layout(width: f64, unit: f64, gap: f64, scale: f64) -> LibraryLayout {
    library_layout(LibraryLayoutInput {
        width,
        unit,
        gap,
        scale,
    })
}

// --- cover scale steps ---------------------------------------------------------------------------------------

#[test]
fn runs_from_60_to_150_with_todays_size_as_a_step() {
    assert_eq!(
        COVER_SCALE_STEPS.to_vec(),
        vec![0.6, 0.67, 0.75, 0.86, 1.0, 1.2, 1.5]
    );
    assert!(COVER_SCALE_STEPS.contains(&1.0));
    for i in 1..COVER_SCALE_STEPS.len() {
        assert!(COVER_SCALE_STEPS[i] > COVER_SCALE_STEPS[i - 1]);
    }
}

#[test]
fn finds_the_nearest_step_and_clamps_to_the_ends_older_saved_sizes_included() {
    assert_eq!(nearest_cover_scale(1.0), 1.0);
    assert_eq!(nearest_cover_scale(0.94), 1.0);
    assert_eq!(nearest_cover_scale(0.9), 0.86);
    assert_eq!(nearest_cover_scale(0.7), 0.67);
    assert_eq!(nearest_cover_scale(0.8), 0.75);
    assert_eq!(nearest_cover_scale(1.15), 1.2);
    assert_eq!(nearest_cover_scale(1.3), 1.2);
    assert_eq!(nearest_cover_scale(1.45), 1.5);
    assert_eq!(nearest_cover_scale(1.6), 1.5);
    assert_eq!(nearest_cover_scale(0.1), 0.6);
    assert_eq!(nearest_cover_scale(9.0), 1.5);
    assert_eq!(nearest_cover_scale(f64::NAN), 1.0);
    // `undefined` in the original: not a number at all.
    assert_eq!(nearest_cover_scale(None), 1.0);
    assert_eq!(cover_scale_index(1.0), 4);
}

#[test]
fn steps_one_bigger_or_smaller_and_stays_at_the_ends() {
    assert_eq!(step_cover_scale(1.0, 1), 1.2);
    assert_eq!(step_cover_scale(1.0, -1), 0.86);
    assert_eq!(step_cover_scale(0.6, -1), 0.6);
    assert_eq!(step_cover_scale(1.5, 1), 1.5);
    assert_eq!(step_cover_scale(0.97, 1), 1.2);
}

// --- libraryLayout -------------------------------------------------------------------------------------------

/// The grid's width at a window size: the window minus the 88u insets on both sides.
fn grid_width(window_width: f64, unit: f64) -> f64 {
    window_width - 2.0 * 88.0 * unit
}

fn columns_at(width: f64, unit: f64) -> Vec<u32> {
    COVER_SCALE_STEPS
        .iter()
        .map(|scale| layout(width, unit, 36.0 * unit, *scale).columns)
        .collect()
}

#[test]
fn gives_10_down_to_4_covers_per_row_at_1920x1080_each_row_filling_the_width_exactly() {
    let width = grid_width(1920.0, 1.0);
    assert_eq!(width, 1744.0);
    assert_eq!(columns_at(width, 1.0), vec![10, 9, 8, 7, 6, 5, 4]);
    for scale in COVER_SCALE_STEPS {
        let l = layout(width, 1.0, 36.0, scale);
        let columns = f64::from(l.columns);
        assert_close(columns * l.card_width + (columns - 1.0) * 36.0, width);
        assert_close(l.card_height, l.card_width * 1.5);
        assert_close(l.effective_scale, l.card_width / 240.0);
    }
    // today's size: six 263.3px covers (a little bigger than 240px, the blank sides gone)
    let today = layout(width, 1.0, 36.0, 1.0);
    assert_close(today.card_width, (1744.0 - 5.0 * 36.0) / 6.0);
}

#[test]
fn keeps_the_same_counts_at_a_16_10_window_and_gives_more_at_21_9() {
    let u = 800.0 / 1080.0;
    assert_eq!(
        columns_at(grid_width(1280.0, u), u),
        vec![10, 9, 8, 7, 6, 5, 4]
    );
    let wide = columns_at(grid_width(2560.0, 1.0), 1.0);
    assert_eq!(wide[4], 9);
    assert_eq!(wide, vec![15, 13, 12, 10, 9, 8, 6]);
    for scale in COVER_SCALE_STEPS {
        let l = layout(grid_width(2560.0, 1.0), 1.0, 36.0, scale);
        let columns = f64::from(l.columns);
        assert_close(columns * l.card_width + (columns - 1.0) * 36.0, 2384.0);
    }
}

#[test]
fn gives_every_step_its_own_count_while_the_covers_stay_between_96u_and_450u_wide() {
    for width in [500.0, 800.0, 1100.0, 1744.0, 2384.0, 3400.0] {
        let counts = step_columns(width, 1.0, 36.0);
        let most = ((width + 36.0) / (96.0 + 36.0)).floor() as u32;
        let least = ((width + 36.0) / (450.0 + 36.0)).ceil() as u32;
        for i in 1..counts.len() {
            assert!(counts[i] <= counts[i - 1]);
            // strictly fewer unless the floor (96u) or the ceiling (450u) stops it
            if counts[i - 1] < most && counts[i] > least {
                assert!(counts[i] < counts[i - 1]);
            }
        }
        for scale in COVER_SCALE_STEPS {
            let l = layout(width, 1.0, 36.0, scale);
            assert!(l.card_width >= 96.0 - 1e-9);
            assert!(l.card_width <= 450.0 + 1e-9);
        }
    }
    assert_eq!(step_columns(1744.0, 1.0, 36.0), vec![10, 9, 8, 7, 6, 5, 4]);
    assert_eq!(step_columns(1100.0, 1.0, 36.0), vec![8, 7, 6, 5, 4, 3, 3]);
    assert_eq!(
        step_columns(3400.0, 1.0, 36.0),
        vec![20, 18, 16, 14, 12, 10, 8]
    );
    // 800px: 3 at today's size, the smaller steps stopped by the 96u floor at 6, the bigger by the 450u ceiling at 2
    assert_eq!(step_columns(800.0, 1.0, 36.0), vec![6, 6, 5, 4, 3, 2, 2]);
}

#[test]
fn keeps_todays_size_at_the_plain_fit_on_narrow_and_portrait_windows() {
    let middle = COVER_SCALE_STEPS
        .iter()
        .position(|step| *step == 1.0)
        .unwrap();
    for (w, h) in [
        (960.0, 1080.0),
        (800.0, 1280.0),
        (1080.0, 1920.0),
        (412.0, 915.0),
        (1280.0, 800.0),
        (1920.0, 1080.0),
        (2560.0, 1080.0),
    ] {
        let u: f64 = h / 1080.0;
        let width = grid_width(w, u);
        // Math.round: halves go up.
        let base = (((width + 36.0 * u) / (276.0 * u)) + 0.5).floor().max(1.0) as u32;
        assert_eq!(step_columns(width, u, 36.0 * u)[middle], base);
    }
    // 960x1080: three covers at today's size (237u, about 240u as before), not four
    assert_eq!(
        step_columns(grid_width(960.0, 1.0), 1.0, 36.0),
        vec![6, 6, 5, 4, 3, 2, 2]
    );
    // a portrait phone: one cover at today's size, as one 240u cover fits
    let phone = 915.0 / 1080.0;
    assert_eq!(
        step_columns(grid_width(412.0, phone), phone, 36.0 * phone),
        vec![2, 2, 2, 2, 1, 1, 1]
    );
}

#[test]
fn keeps_one_cover_per_row_at_tiny_widths_and_uses_the_steps_own_size_before_the_width_is_known() {
    assert_eq!(columns_at(100.0, 1.0), vec![1, 1, 1, 1, 1, 1, 1]);
    assert_eq!(layout(100.0, 1.0, 36.0, 1.5).card_width, 100.0);
    let unmeasured = layout(0.0, 1.0, 36.0, 0.6);
    assert_eq!(
        unmeasured,
        LibraryLayout {
            columns: 10,
            card_width: 144.0,
            card_height: 216.0,
            effective_scale: 0.6,
        }
    );
    assert_eq!(layout(0.0, 0.0, 0.0, 1.0).columns, 6);
}
