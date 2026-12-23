use super::*;

fn picture(width: u32, height: u32) -> Bitmap {
    Bitmap {
        width,
        height,
        bgra: vec![7; (width * height * 4) as usize],
    }
}

/// `picture` with one byte of each of these pixels changed.
fn with_pixels(picture: &Bitmap, pixels: &[(u32, u32)]) -> Bitmap {
    let mut changed = picture.clone();
    for (x, y) in pixels {
        // The alpha alone counts too.
        changed.bgra[((y * picture.width + x) * 4 + 3) as usize] = 8;
    }
    changed
}

#[test]
fn nothing_changed_is_no_area() {
    let page = picture(8, 5);
    assert_eq!(changed_area(&page, &page.clone()), None);
    assert_eq!(changed_area(&picture(0, 0), &picture(0, 0)), None);
}

#[test]
fn the_area_is_the_smallest_one_around_every_changed_pixel() {
    let page = picture(8, 5);
    let area = |pixels: &[(u32, u32)]| changed_area(&page, &with_pixels(&page, pixels));
    assert_eq!(area(&[(3, 2)]), Some(Bounds::new(3, 2, 1, 1)));
    assert_eq!(area(&[(0, 0)]), Some(Bounds::new(0, 0, 1, 1)));
    assert_eq!(area(&[(7, 4)]), Some(Bounds::new(7, 4, 1, 1)));
    // A later row reaches further to both sides, with an unchanged row between.
    assert_eq!(
        area(&[(4, 1), (2, 3), (6, 3)]),
        Some(Bounds::new(2, 1, 5, 3))
    );
    // A later row lies inside the columns found before.
    assert_eq!(
        area(&[(1, 0), (6, 0), (3, 4)]),
        Some(Bounds::new(1, 0, 6, 5))
    );
    // A later row lies entirely to one side.
    assert_eq!(area(&[(5, 0), (1, 1)]), Some(Bounds::new(1, 0, 5, 2)));
    assert_eq!(area(&[(1, 0), (5, 1)]), Some(Bounds::new(1, 0, 5, 2)));
}

#[test]
fn a_picture_of_another_size_changed_as_a_whole() {
    assert_eq!(
        changed_area(&picture(8, 5), &picture(5, 8)),
        Some(Bounds::new(0, 0, 5, 8))
    );
}
