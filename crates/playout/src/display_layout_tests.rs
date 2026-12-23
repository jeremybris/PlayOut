use super::*;

fn display(x: i32, y: i32, width: i32, height: i32, scale: f64) -> Physical {
    Physical {
        bounds: Bounds::new(x, y, width, height),
        scale,
    }
}

#[test]
fn one_display_is_its_size_over_its_scale() {
    assert_eq!(
        layout(&[display(0, 0, 3840, 2160, 2.0)], 0),
        [Bounds::new(0, 0, 1920, 1080)]
    );
}

#[test]
fn displays_of_different_scales_touch_and_never_overlap() {
    // 1080p at 100 %, a 4K TV at 200 % to its right.
    let found = layout(
        &[
            display(0, 0, 1920, 1080, 1.0),
            display(1920, 0, 3840, 2160, 2.0),
        ],
        0,
    );
    assert_eq!(found[1], Bounds::new(1920, 0, 1920, 1080));
    assert_eq!(found[0].intersection_area(&found[1]), 0);
}

#[test]
fn a_display_left_of_or_above_the_primary_one_has_negative_coordinates() {
    let found = layout(
        &[
            display(-2560, 0, 2560, 1440, 1.25),
            display(0, 0, 3840, 2160, 1.5),
            display(0, -1080, 1920, 1080, 1.0),
        ],
        1,
    );
    assert_eq!(found[0], Bounds::new(-2048, 0, 2048, 1152));
    assert_eq!(found[1], Bounds::new(0, 0, 2560, 1440));
    assert_eq!(found[2], Bounds::new(0, -1080, 1920, 1080));
}

#[test]
fn a_display_reached_through_another_is_placed_too() {
    let found = layout(
        &[
            display(3840, 0, 1920, 1080, 1.0),
            display(0, 0, 1920, 1080, 1.0),
            display(1920, 0, 1920, 1080, 1.5),
        ],
        1,
    );
    assert_eq!(found[2], Bounds::new(1920, 0, 1280, 720));
    assert_eq!(found[0], Bounds::new(3200, 0, 1920, 1080));
}

#[test]
fn a_rectangle_goes_to_physical_pixels_on_its_display() {
    assert_eq!(
        to_physical(
            Bounds::new(2020, 50, 100, 200),
            Bounds::new(1920, 0, 1920, 1080),
            Bounds::new(1920, 0, 3840, 2160),
            2.0
        ),
        Bounds::new(2120, 100, 200, 400)
    );
}
