use super::ingame::is_ingame_query;

#[test]
fn is_ingame_query_needs_both_overlay_1_and_ingame_1() {
    assert!(is_ingame_query("?overlay=1&ingame=1"));
    assert!(is_ingame_query("?ingame=1&overlay=1&mock=1"));
    assert!(!is_ingame_query("?overlay=1"));
    assert!(!is_ingame_query("?ingame=1"));
    assert!(!is_ingame_query("?overlay=1&ingame=0"));
    assert!(!is_ingame_query(""));
}
