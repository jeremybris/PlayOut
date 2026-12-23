use super::*;

#[test]
fn colours_are_read_in_electrons_order() {
    assert_eq!(parse_color("#1f1f1f"), Some((0x1f, 0x1f, 0x1f, 255)));
    assert_eq!(parse_color("#00000000"), Some((0, 0, 0, 0)));
    assert_eq!(parse_color("#80102030"), Some((0x10, 0x20, 0x30, 0x80)));
    assert_eq!(parse_color("#fff"), Some((255, 255, 255, 255)));
    assert_eq!(parse_color("red"), None);
    assert_eq!(parse_color("#12345é"), None);
}

#[test]
fn the_corners_of_an_edge_resize_both_ways() {
    let at = |x, y| edge_at(x, y, 1000, 600, 14);
    assert_eq!(at(0, 0), HTTOPLEFT);
    assert_eq!(at(999, 3), HTTOPRIGHT);
    assert_eq!(at(3, 599), HTBOTTOMLEFT);
    assert_eq!(at(995, 595), HTBOTTOMRIGHT);
    assert_eq!(at(500, 1), HTTOP);
    assert_eq!(at(500, 598), HTBOTTOM);
    assert_eq!(at(1, 300), HTLEFT);
    assert_eq!(at(998, 300), HTRIGHT);
}
