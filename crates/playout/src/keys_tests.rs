use super::*;

#[test]
fn the_keys_the_backend_asks_about_have_their_dom_names() {
    let name = |vk| dom_key(vk, false);
    assert_eq!(name(0x7A).as_deref(), Some("F11"));
    assert_eq!(name(0x70).as_deref(), Some("F1"));
    assert_eq!(name(0x1B).as_deref(), Some("Escape"));
    assert_eq!(name(0x25).as_deref(), Some("ArrowLeft"));
    assert_eq!(name(0x27).as_deref(), Some("ArrowRight"));
}

#[test]
fn letters_follow_shift_and_layout_keys_have_no_name() {
    assert_eq!(dom_key(0x41, false).as_deref(), Some("a"));
    assert_eq!(dom_key(0x41, true).as_deref(), Some("A"));
    assert_eq!(dom_key(0x31, false).as_deref(), Some("1"));
    assert_eq!(dom_key(0x31, true), None);
    assert_eq!(dom_key(0xBA, false), None);
}
