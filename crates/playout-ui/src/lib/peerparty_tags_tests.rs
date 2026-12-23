use playout_shared::peerparty::{PEERPARTY_LOCAL_TAGS, PEERPARTY_MULTIPLAYER_TAGS};

use super::local_multiplayer::LOCAL_MULTIPLAYER_TAGS;

#[test]
fn keeps_its_local_tags_equal_to_the_local_multiplayer_filters() {
    assert_eq!(PEERPARTY_LOCAL_TAGS, LOCAL_MULTIPLAYER_TAGS);
}

#[test]
fn counts_every_local_multiplayer_tag_as_multiplayer() {
    for tag in LOCAL_MULTIPLAYER_TAGS {
        assert!(PEERPARTY_MULTIPLAYER_TAGS.contains(tag), "{tag}");
    }
}
