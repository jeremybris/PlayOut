use serde_json::{json, Value};

use crate::difficulty::{
    difficulty_label, is_difficulty_id, is_tools_difficulty, picked_difficulty, tag_difficulty,
    EffectiveDifficulty, TagDifficulty, DEFAULT_DIFFICULTY, DIFFICULTIES, DIFFICULTY_IDS,
    TOOLS_DIFFICULTY,
};
use crate::metadata_edit::{
    effective_game, with_metadata_edit, without_metadata_edit, MetadataEdit, MetadataEditField,
};
use crate::types::{DifficultyLevel, Game};

/// The TS `game(patch)`: a Steam game with `patch`'s fields laid over it.
fn game(patch: Value) -> Game {
    let mut base = json!({
        "id": "steam:268910",
        "source": "steam",
        "externalId": "268910",
        "platformId": "steam",
        "title": "Cuphead",
        "sortTitle": "cuphead",
        "installed": true,
        "launch": { "kind": "uri", "uri": "steam://rungameid/268910" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "done",
        "user": {}
    });
    if let (Some(base), Some(patch)) = (base.as_object_mut(), patch.as_object()) {
        for (key, value) in patch {
            base.insert(key.clone(), value.clone());
        }
    }
    serde_json::from_value(base).expect("a game")
}

fn edit(value: Value) -> MetadataEdit {
    serde_json::from_value(value).expect("a metadata edit")
}

fn tagged(tags: &[&str]) -> Game {
    game(json!({ "metadata": { "steamTags": { "tags": tags } } }))
}

fn rule(level: EffectiveDifficulty, tag: &'static str) -> Option<TagDifficulty> {
    Some(TagDifficulty { tag, level })
}

// difficulty levels

#[test]
fn lists_the_five_levels_easiest_first_with_their_names() {
    let ids: Vec<&str> = DIFFICULTY_IDS.iter().map(|id| id.as_str()).collect();
    assert_eq!(ids, ["story", "easy", "medium", "hard", "impossible"]);
    let labels: Vec<&str> = DIFFICULTIES.iter().map(|d| d.label).collect();
    assert_eq!(labels, ["Story", "Easy", "Medium", "Hard", "Impossible"]);
    assert_eq!(difficulty_label("hard"), "Hard");
    assert_eq!(difficulty_label("other"), "other");
    // A game without a pick is Medium.
    assert_eq!(DEFAULT_DIFFICULTY.as_str(), "medium");
}

// pickedDifficulty

#[test]
fn is_the_pick_or_none() {
    assert_eq!(picked_difficulty(&game(json!({}))), None);
    assert_eq!(
        picked_difficulty(&game(json!({ "metadata": { "difficulty": "impossible" } }))),
        Some(DifficultyLevel::Impossible)
    );
    // A level this version does not know is no pick, and the game still reads.
    for odd in [json!("nightmare"), json!(3), json!(null)] {
        let odd = game(json!({ "metadata": { "difficulty": odd, "genres": ["Run and gun"] } }));
        assert_eq!(picked_difficulty(&odd), None);
        assert_eq!(odd.metadata.genres, Some(vec!["Run and gun".to_string()]));
    }
}

#[test]
fn goes_by_the_edit_precedence_local_edit_cloud_none() {
    let plain = game(json!({}));
    let hard = edit(json!({ "difficulty": "hard" }));
    assert_eq!(picked_difficulty(&effective_game(&plain, None)), None);
    assert_eq!(
        picked_difficulty(&effective_game(&plain, Some(&hard))),
        Some(DifficultyLevel::Hard)
    );
    // The user's own edit wins over the cloud's.
    let mut edited = plain.clone();
    edited.user = with_metadata_edit(&plain.user, &edit(json!({ "difficulty": "easy" })));
    assert_eq!(
        picked_difficulty(&effective_game(&edited, Some(&hard))),
        Some(DifficultyLevel::Easy)
    );
    // Default (''): no pick (so Medium), even over a cloud pick.
    let mut reset = plain.clone();
    reset.user = with_metadata_edit(&plain.user, &edit(json!({ "difficulty": "" })));
    assert_eq!(
        picked_difficulty(&effective_game(&reset, Some(&hard))),
        None
    );
    assert_eq!(picked_difficulty(&effective_game(&reset, None)), None);
    // The edit removed: the cloud's pick shows again.
    let mut removed = edited.clone();
    removed.user = without_metadata_edit(&edited.user, Some(&[MetadataEditField::Difficulty]));
    assert_eq!(
        picked_difficulty(&effective_game(&removed, Some(&hard))),
        Some(DifficultyLevel::Hard)
    );
    assert_eq!(picked_difficulty(&effective_game(&removed, None)), None);
}

#[test]
fn keeps_the_stored_game_without_the_pick() {
    let stored = game(json!({ "user": { "metadataEdits": { "difficulty": "impossible" } } }));
    assert_eq!(
        effective_game(&stored, None).metadata.difficulty,
        Some(DifficultyLevel::Impossible)
    );
    assert_eq!(stored.metadata.difficulty, None);
}

// tagDifficulty

#[test]
fn gives_visual_novel_story_casual_free_to_play_and_relaxing_easy_souls_like_and_difficult_hard_any_case(
) {
    assert_eq!(
        tag_difficulty(&tagged(&["Visual Novel"])),
        rule(EffectiveDifficulty::Story, "Visual Novel")
    );
    assert_eq!(
        tag_difficulty(&tagged(&["casual"])),
        rule(EffectiveDifficulty::Easy, "Casual")
    );
    assert_eq!(
        tag_difficulty(&tagged(&[" Souls-like "])),
        rule(EffectiveDifficulty::Hard, "Souls-like")
    );
    assert_eq!(
        tag_difficulty(&tagged(&["Free to Play"])),
        rule(EffectiveDifficulty::Easy, "Free to Play")
    );
    assert_eq!(
        tag_difficulty(&tagged(&["difficult"])),
        rule(EffectiveDifficulty::Hard, "Difficult")
    );
    assert_eq!(
        tag_difficulty(&tagged(&["Relaxing"])),
        rule(EffectiveDifficulty::Easy, "Relaxing")
    );
}

#[test]
fn takes_the_strongest_rule_when_several_tags_are_on_the_game() {
    let level = |tags: &[&str]| tag_difficulty(&tagged(tags)).map(|found| found.level.as_str());
    assert_eq!(level(&["Casual", "Souls-like"]), Some("hard"));
    assert_eq!(level(&["Casual", "Visual Novel"]), Some("story"));
    assert_eq!(level(&["Free to Play", "Souls-like"]), Some("hard"));
    assert_eq!(
        tag_difficulty(&tagged(&["Free to Play", "Casual"])).map(|found| found.tag),
        Some("Casual")
    );
    assert_eq!(level(&["Visual Novel", "Difficult"]), Some("hard"));
    assert_eq!(level(&["Casual", "Difficult"]), Some("hard"));
    assert_eq!(level(&["Relaxing", "Visual Novel"]), Some("story"));
}

#[test]
fn gives_nothing_without_one_of_the_tags() {
    assert_eq!(tag_difficulty(&tagged(&["Action", "Roguelike"])), None);
    assert_eq!(tag_difficulty(&game(json!({}))), None);
}

// N/A (Tools)

#[test]
fn labels_a_game_steam_tags_utilities_any_case_over_every_other_tag_s_level() {
    let level = |tags: &[&str]| tag_difficulty(&tagged(tags)).map(|found| found.level.as_str());
    let utilities = tag_difficulty(&tagged(&["Utilities"])).expect("a rule");
    assert_eq!(utilities.level.as_str(), TOOLS_DIFFICULTY);
    assert_eq!(utilities.tag, "Utilities");
    assert_eq!(level(&[" utilities "]), Some("tools"));
    assert_eq!(level(&["Utilities", "Casual"]), Some("tools"));
    assert_eq!(level(&["Souls-like", "Utilities"]), Some("tools"));
    // Not a level, so no hard-coded English label: callers translate it.
    assert_eq!(difficulty_label(TOOLS_DIFFICULTY), "tools");
    assert!(is_tools_difficulty("tools"));
    assert!(!is_tools_difficulty("medium"));
}

#[test]
fn is_never_a_level_or_a_pick_so_it_is_never_saved_or_sent_to_the_cloud() {
    assert!(!is_difficulty_id("tools"));
    assert!(!DIFFICULTY_IDS.iter().any(|id| id.as_str() == "tools"));
    assert!(!DIFFICULTIES.iter().any(|d| d.id.as_str() == "tools"));
    assert_eq!(EffectiveDifficulty::Tools.level(), None);
    // The tag gives no pick.
    assert_eq!(picked_difficulty(&tagged(&["Utilities"])), None);
    // A stored 'tools' (an old or hand-edited value) is no pick either: it is not a DifficultyLevel.
    let stored = game(json!({ "metadata": { "difficulty": "tools" } }));
    assert_eq!(picked_difficulty(&stored), None);
}
