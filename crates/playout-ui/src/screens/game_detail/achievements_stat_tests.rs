//! The port of achievements-stat.test.ts.

use playout_shared::types::{AchievementsInfo, AchievementsProvider, Game};
use serde_json::{json, Value};

use super::achievements_stat::{
    achievements_stat, provider_link, AchievementsStat, AchievementsStatLabel,
};

const RECOMP: &str = "github:someone/game-recomp";

const ACHIEVEMENTS: AchievementsStat = AchievementsStat {
    show: true,
    label: AchievementsStatLabel::Achievements,
};
const RETRO: AchievementsStat = AchievementsStat {
    show: true,
    label: AchievementsStatLabel::Retro,
};

/// `{ ...base, ...over }`; a null in `over` takes the field away (`romPath: undefined`).
fn merged(mut base: Value, over: Value) -> Value {
    let fields = base.as_object_mut().expect("an object");
    let Value::Object(over) = over else {
        panic!("an object");
    };
    for (key, value) in over {
        if value.is_null() {
            fields.shift_remove(&key);
        } else {
            fields.insert(key, value);
        }
    }
    base
}

fn game(over: Value) -> Game {
    let base = json!({
        "id": "rom:xbox360:abc",
        "source": "rom",
        "externalId": "abc",
        "platformId": "xbox360",
        "title": "Some Game",
        "sortTitle": "some game",
        "installed": true,
        "romPath": "C:\\Roms\\xbox360\\Some Game.iso",
        "launch": {
            "kind": "emulator",
            "systemId": "xbox360",
            "romPath": "C:\\Roms\\xbox360\\Some Game.iso"
        },
        "tracking": { "mode": "spawned" },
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
    serde_json::from_value(merged(base, over)).expect("a game")
}

fn with_recomp(achievements: Option<&[&str]>, over: Value) -> Game {
    let mut recomp = json!({
        "titleKey": "xbox360:some game",
        "count": 1,
        "installed": [RECOMP],
        "preferred": RECOMP,
        "updatedAt": ""
    });
    if let Some(achievements) = achievements {
        recomp["achievements"] = json!(achievements);
    }
    game(merged(json!({ "metadata": { "recomp": recomp } }), over))
}

/// `{ hostId: 'h' } as never`, with the fields the type requires.
fn host() -> Value {
    json!({
        "hostId": "h",
        "hostName": "",
        "hostGameId": "",
        "streamable": false,
        "downloadable": false
    })
}

// --- achievements_stat ----------------------------------------------------------------------------------------------

#[test]
fn shows_an_xbox_360_card_whose_recompilation_has_achievements_as_achievements() {
    assert_eq!(
        achievements_stat(&with_recomp(Some(&[RECOMP]), json!({}))),
        ACHIEVEMENTS
    );
}

#[test]
fn shows_a_recompilation_only_card_the_same_way() {
    let card = with_recomp(
        Some(&[RECOMP]),
        json!({ "installed": false, "romPath": null, "extra": { "recompOnly": "k" } }),
    );
    assert_eq!(achievements_stat(&card), ACHIEVEMENTS);
}

#[test]
fn leaves_out_an_xbox_360_card_whose_recompilation_playout_cannot_read_achievements_of() {
    assert!(!achievements_stat(&with_recomp(None, json!({}))).show);
    assert!(!achievements_stat(&game(json!({}))).show);
}

#[test]
fn keeps_retro_achievements_on_a_rom_whose_recompilation_has_none_playout_reads() {
    let n64 = with_recomp(None, json!({ "platformId": "n64" }));
    assert_eq!(achievements_stat(&n64), RETRO);
}

#[test]
fn names_a_paired_hosts_counts_that_came_from_its_recompilation_achievements() {
    let card = game(json!({
        "remote": host(),
        "metadata": {
            "achievements": { "unlocked": 2, "total": 10, "updatedAt": "" },
            "sources": { "recomp-achievements": RECOMP }
        }
    }));
    assert_eq!(achievements_stat(&card), ACHIEVEMENTS);
}

#[test]
fn does_not_take_stale_counts_of_a_recompilation_no_longer_installed_for_its_own() {
    // The core clears them; until it has, the card is a ROM again (RetroAchievements).
    let card = game(json!({
        "platformId": "n64",
        "metadata": {
            "achievements": { "unlocked": 2, "total": 10, "updatedAt": "" },
            "sources": { "recomp-achievements": RECOMP }
        }
    }));
    assert_eq!(achievements_stat(&card), RETRO);
}

#[test]
fn leaves_a_steam_card_with_an_installed_recompilation_to_steam() {
    let steam = with_recomp(
        Some(&[RECOMP]),
        json!({ "source": "steam", "platformId": "steam" }),
    );
    assert_eq!(achievements_stat(&steam), ACHIEVEMENTS);
}

#[test]
fn leaves_a_paired_hosts_game_to_its_hosts_counts() {
    let remote = with_recomp(Some(&[RECOMP]), json!({ "remote": host() }));
    assert!(!achievements_stat(&remote).show);
}

#[test]
fn keeps_steam_games_as_before() {
    assert_eq!(
        achievements_stat(&game(json!({ "source": "steam", "platformId": "steam" }))),
        ACHIEVEMENTS
    );
}

#[test]
fn leaves_out_a_steam_game_steam_says_has_no_achievements_call_of_duty_united_offensive() {
    let none = game(json!({
        "source": "steam",
        "platformId": "steam",
        "metadata": { "sources": { "steam-achievements": "none" } }
    }));
    assert!(!achievements_stat(&none).show);
}

#[test]
fn keeps_the_stat_of_a_steam_game_not_read_yet_or_read_while_signed_out_and_counts_beat_a_mark() {
    assert!(
        achievements_stat(&game(
            json!({ "source": "steam", "platformId": "steam", "metadata": {} })
        ))
        .show
    );
    let counted = game(json!({
        "source": "steam",
        "platformId": "steam",
        "metadata": {
            "achievements": { "unlocked": 1, "total": 5, "updatedAt": "" },
            "sources": { "steam-achievements": "none" }
        }
    }));
    assert!(achievements_stat(&counted).show);
}

// --- achievements_stat: a paired host's ROMs and GOG games ----------------------------------------------------------

fn host_rom(over: Value) -> Game {
    game(merged(
        json!({
            "id": "remote:h:rom:snes:x",
            "platformId": "snes",
            "romPath": null,
            "installed": false,
            "remote": {
                "hostId": "h",
                "hostName": "Den",
                "hostGameId": "rom:snes:x",
                "streamable": true,
                "downloadable": true
            }
        }),
        over,
    ))
}

#[test]
fn shows_a_hosts_rom_file_as_retro_achievements_without_counts_this_pcs_account_reads_it() {
    assert_eq!(achievements_stat(&host_rom(json!({}))), RETRO);
    // Known without: this PC's (or the host's) "none", or a system RetroAchievements does not cover.
    assert!(
        !achievements_stat(&host_rom(
            json!({ "metadata": { "sources": { "retroachievements": "none" } } })
        ))
        .show
    );
    assert!(!achievements_stat(&host_rom(json!({ "platformId": "xbox360" }))).show);
    // A card with no file to download (its recompilation plays) is left to the host's counts.
    let mut kept = host_rom(json!({}));
    kept.remote.as_mut().expect("the host").downloadable = false;
    assert!(!achievements_stat(&kept).show);
}

#[test]
fn shows_a_gog_game_unless_gog_said_it_has_none_and_leaves_one_with_a_steam_app_id_to_steams_rules()
{
    let gog = |over: Value| {
        game(merged(
            json!({ "id": "gog:1", "source": "gog", "platformId": "gog", "romPath": null }),
            over,
        ))
    };
    assert_eq!(achievements_stat(&gog(json!({}))), ACHIEVEMENTS);
    assert!(
        !achievements_stat(&gog(
            json!({ "metadata": { "sources": { "gog-achievements": "none" } } })
        ))
        .show
    );
    assert!(!achievements_stat(&gog(json!({ "extra": { "steamAppId": 22380 } }))).show);
}

#[test]
fn shows_an_epic_game_with_its_sandbox_id_unless_epic_said_it_has_none_also_with_a_steam_app_id() {
    let epic = |over: Value| {
        game(merged(
            json!({
                "id": "epic:Hades",
                "source": "epic",
                "platformId": "epic",
                "romPath": null,
                "extra": { "epicNamespace": "min" }
            }),
            over,
        ))
    };
    assert_eq!(achievements_stat(&epic(json!({}))), ACHIEVEMENTS);
    assert!(
        achievements_stat(&epic(
            json!({ "extra": { "epicNamespace": "min", "steamAppId": 1145360 } })
        ))
        .show
    );
    assert!(
        !achievements_stat(&epic(
            json!({ "metadata": { "sources": { "epic-achievements": "none" } } })
        ))
        .show
    );
    // Without a sandbox id PlayOut cannot ask Epic: only counts on the card show the stat.
    assert!(!achievements_stat(&epic(json!({ "extra": {} }))).show);
}

// --- provider_link --------------------------------------------------------------------------------------------------

#[test]
fn opens_only_an_https_page_of_the_lists_own_provider() {
    use AchievementsProvider::{Epic, Gog, Recomp, Retroachievements, Steam};
    let link = |provider: AchievementsProvider, url: &str| {
        provider_link(&AchievementsInfo {
            provider: Some(provider),
            url: Some(url.to_string()),
            total: 1,
            unlocked: 0,
            ..Default::default()
        })
    };
    for (provider, url) in [
        (Retroachievements, "https://retroachievements.org/game/228"),
        (Steam, "https://steamcommunity.com/stats/620/achievements"),
        (Gog, "https://www.gog.com/game/x"),
        (Epic, "https://store.epicgames.com/en-US/p/hades"),
    ] {
        assert_eq!(link(provider, url).as_deref(), Some(url));
    }
    assert_eq!(link(Epic, "https://www.gog.com/game/x"), None);
    // A paired host's answer naming another site, a look-alike or plain http gets no link.
    for (provider, url) in [
        (Retroachievements, "https://evil.example/game/1"),
        (
            Retroachievements,
            "https://retroachievements.org.evil.example/",
        ),
        (Retroachievements, "http://retroachievements.org/game/1"),
        (Steam, "not a url"),
        (Recomp, "https://retroachievements.org/"),
    ] {
        assert_eq!(link(provider, url), None, "{url}");
    }
}
