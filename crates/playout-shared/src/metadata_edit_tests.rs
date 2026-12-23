use std::borrow::Cow;

use serde::Serialize;
use serde_json::{json, Value};

use crate::metadata_edit::{
    controls_from_picks, controls_picks, editable_values, effective_game, game_metadata_key,
    is_metadata_field_locked, local_metadata_edit_of_user, locked_metadata_fields, metadata_layers,
    metadata_origins, normalize_key_text, sort_controls_picks, with_metadata_edit,
    without_metadata_edit, ControlsEdit, ControlsPick, MetadataEdit, MetadataEditField,
    MetadataOrigin, CONTROLS_OPTIONS,
};
use crate::types::{Game, GameUserData};

/// The TS tests' `game(overrides)`: a whole Steam game with `overrides` laid over it (a `null` removes the field).
fn game(overrides: Value) -> Game {
    let mut game = json!({
        "id": "steam:620",
        "source": "steam",
        "externalId": "620",
        "platformId": "steam",
        "title": "Portal 2",
        "sortTitle": "portal 2",
        "installed": true,
        "launch": { "kind": "uri", "uri": "steam://rungameid/620" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {
            "description": "Scraped description",
            "developers": ["Valve"],
            "genres": ["Puzzle"],
            "steamTags": { "tags": ["Co-op", "Puzzle"], "controls": { "controller": "full", "vr": null } },
            "hltb": { "main": 8, "extra": 13, "completionist": 22 },
            "reviewScore": { "source": "steam", "score": 98, "count": 400000, "label": "Overwhelmingly Positive" },
            "localPlayers": { "max": 2, "launchboxId": 5 }
        },
        "media": {},
        "metadataStatus": "done",
        "user": {}
    });
    if let (Some(base), Some(overrides)) = (game.as_object_mut(), overrides.as_object()) {
        for (key, value) in overrides {
            if value.is_null() {
                base.shift_remove(key);
            } else {
                base.insert(key.clone(), value.clone());
            }
        }
    }
    serde_json::from_value(game).expect("a game")
}

fn edit(value: Value) -> MetadataEdit {
    serde_json::from_value(value).expect("a metadata edit")
}

fn controls(value: Value) -> ControlsEdit {
    serde_json::from_value(value).expect("controls")
}

fn user(value: Value) -> GameUserData {
    serde_json::from_value(value).expect("user data")
}

/// A value as JSON, for the TS `toEqual` on plain objects.
fn j<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("serializable")
}

fn key(game: &Game) -> Option<String> {
    game_metadata_key(game)
}

mod game_metadata_key_ {
    use super::*;

    #[test]
    fn uses_the_steam_app_id_when_one_is_known_for_any_store() {
        assert_eq!(key(&game(json!({}))).as_deref(), Some("steam-620"));
        assert_eq!(
            key(&game(json!({
                "source": "epic",
                "externalId": "Fn",
                "extra": { "steamAppId": 1172470 }
            })))
            .as_deref(),
            Some("steam-1172470")
        );
    }

    /// Not in the TS tests: JS has one kind of number, so 620.0 is written "620".
    #[test]
    fn reads_a_steam_app_id_stored_as_a_float_as_the_same_id() {
        assert_eq!(
            key(&game(json!({
                "source": "epic",
                "externalId": "Fn",
                "extra": { "steamAppId": 620.0 }
            })))
            .as_deref(),
            Some("steam-620")
        );
    }

    #[test]
    fn uses_source_and_id_for_other_store_games_lower_cased_and_file_name_safe() {
        assert_eq!(
            key(&game(
                json!({ "source": "gog", "externalId": "1207658924" })
            ))
            .as_deref(),
            Some("gog-1207658924")
        );
        assert_eq!(
            key(&game(
                json!({ "source": "epic", "externalId": "Sugar:Cane/1" })
            ))
            .as_deref(),
            Some("epic-sugar-cane-1")
        );
        assert_eq!(
            key(&game(
                json!({ "source": "xbox", "externalId": "9NBLGGH4R315" })
            ))
            .as_deref(),
            Some("xbox-9nblggh4r315")
        );
    }

    fn with(base: &Value, more: Value) -> Value {
        let mut out = base.clone();
        if let (Some(out), Some(more)) = (out.as_object_mut(), more.as_object()) {
            for (k, v) in more {
                out.insert(k.clone(), v.clone());
            }
        }
        out
    }

    #[test]
    fn keys_a_rom_by_its_disc_serial_else_by_system_and_title() {
        let rom = json!({
            "source": "rom",
            "platformId": "ps2",
            "externalId": "ps2/Okami (USA) [SLUS-21115].chd",
            "romPath": "D:\\Roms\\ps2\\Okami (USA) [SLUS-21115].chd",
            "title": "Ōkami"
        });
        assert_eq!(key(&game(rom.clone())).as_deref(), Some("ps2-slus21115"));
        assert_eq!(
            key(&game(with(
                &rom,
                json!({ "extra": { "serial": "SLUS-21115" } })
            )))
            .as_deref(),
            Some("ps2-slus21115")
        );
        assert_eq!(
            key(&game(with(
                &rom,
                json!({ "externalId": "ps2/Okami.chd", "romPath": "D:\\Roms\\ps2\\Okami.chd" })
            )))
            .as_deref(),
            Some("ps2-okami")
        );
        assert_eq!(
            key(&game(with(
                &rom,
                json!({
                    "platformId": "gc",
                    "externalId": "gc/Wind Waker [GZLE01].iso",
                    "romPath": null
                })
            )))
            .as_deref(),
            Some("gc-gzle01")
        );
    }

    #[test]
    fn keys_a_rom_without_a_serial_by_its_file_name_never_by_the_title_scrapers_rewrite() {
        let rom = json!({
            "source": "rom",
            "platformId": "snes",
            "externalId": "snes/Legend of Zelda, The - A Link to the Past (USA) [!].sfc",
            "romPath": "D:\\Roms\\snes\\Legend of Zelda, The - A Link to the Past (USA) [!].sfc",
            "title": "Legend of Zelda, The - A Link to the Past"
        });
        let expected = Some("snes-legend-of-zelda-the-a-link-to-the-past");
        assert_eq!(key(&game(rom.clone())).as_deref(), expected);
        assert_eq!(
            key(&game(with(
                &rom,
                json!({ "title": "The Legend of Zelda: A Link to the Past" })
            )))
            .as_deref(),
            expected
        );
        assert_eq!(
            key(&game(with(
                &rom,
                json!({ "user": { "titleOverride": "Zelda 3" } })
            )))
            .as_deref(),
            expected
        );
        // The same game from another PC's folder, without romPath.
        assert_eq!(
            key(&game(with(&rom, json!({ "romPath": null })))).as_deref(),
            expected
        );
    }

    fn rom(platform_id: &str, file: &str) -> Game {
        game(json!({
            "source": "rom",
            "platformId": platform_id,
            "externalId": format!("{platform_id}/{file}"),
            "title": "X"
        }))
    }

    #[test]
    fn looks_for_serials_only_on_the_systems_that_have_them_in_their_real_shapes() {
        assert_eq!(
            key(&rom("psx", "Final Fantasy VII (GERMAN).bin")).as_deref(),
            Some("psx-final-fantasy-vii")
        );
        assert_eq!(
            key(&rom("psx", "Tomb Raider (GERMAN).bin")).as_deref(),
            Some("psx-tomb-raider")
        );
        assert_eq!(
            key(&rom("gc", "Metroid Prime (EUROPE).iso")).as_deref(),
            Some("gc-metroid-prime")
        );
        assert_eq!(
            key(&rom("gc", "F-Zero GX (SAMPLE).iso")).as_deref(),
            Some("gc-f-zero-gx")
        );
        assert_eq!(
            key(&rom("wii", "Mario Galaxy [RMGE01].iso")).as_deref(),
            Some("wii-rmge01")
        );
        assert_eq!(
            key(&rom("psx", "Crash [SCUS_944.26].bin")).as_deref(),
            Some("psx-scus94426")
        );
        assert_eq!(
            key(&rom("ps2", "SLUS_207.77")).as_deref(),
            Some("ps2-slus20777")
        );
        // A trimmed Xbox image keeps its full dump's key.
        assert_eq!(
            key(&rom("xbox", "Halo (USA).xiso.iso")),
            key(&rom("xbox", "Halo (USA).iso"))
        );
        assert_eq!(
            key(&rom("xbox", "Halo (USA).XISO.iso")).as_deref(),
            Some("rom-xbox-halo")
        );
        // A PlayStation serial in another system's file name is just part of the name; a GameID too.
        assert_eq!(
            key(&rom("snes", "Game SLUS-20777.sfc")).as_deref(),
            Some("snes-game-slus-20777")
        );
        assert_eq!(
            key(&rom("psx", "Game [GALE01].bin")).as_deref(),
            Some("psx-game")
        );
    }

    #[test]
    fn keys_a_game_folder_executable_by_its_folder_not_by_the_file_name_every_such_game_shares() {
        let rom = |platform_id: &str, external_id: &str, rom_path: Option<&str>| -> Game {
            game(json!({
                "source": "rom",
                "platformId": platform_id,
                "externalId": external_id,
                "romPath": rom_path,
                "title": "X"
            }))
        };
        assert_eq!(
            key(&rom("ps4", "ps4/Bloodborne/eboot.bin", None)).as_deref(),
            Some("ps4-bloodborne")
        );
        assert_eq!(
            key(&rom("ps4", "ps4/DRIVECLUB - [EU]/eboot.bin", None)).as_deref(),
            Some("ps4-driveclub")
        );
        assert_eq!(
            key(&rom(
                "ps5",
                "ps5/Astro Bot - [US]/eboot.bin",
                Some("E:\\ps5\\Astro Bot - [US]\\eboot.bin")
            ))
            .as_deref(),
            Some("ps5-astro-bot")
        );
        assert_eq!(
            key(&rom("xbox", "xbox/Halo/default.xbe", None)).as_deref(),
            Some("rom-xbox-halo")
        );
        assert_eq!(
            key(&rom(
                "xbox360",
                "xbox360/Gears of War (USA)/default.xex",
                None
            ))
            .as_deref(),
            Some("xbox360-gears-of-war")
        );
        assert_eq!(
            key(&rom("dos", "dos/Doom/GAME.BAT", None)).as_deref(),
            Some("dos-doom")
        );
        // Two different games no longer share one key.
        assert_ne!(
            key(&rom("ps4", "ps4/A/eboot.bin", None)),
            key(&rom("ps4", "ps4/B/eboot.bin", None))
        );
        // An executable lying in the system folder itself, and a disc image named like one, keep the file's name.
        assert_eq!(
            key(&rom("ps4", "ps4/eboot.bin", None)).as_deref(),
            Some("ps4-eboot")
        );
        assert_eq!(
            key(&rom("ps2", "ps2/Favorites/Game.iso", None)).as_deref(),
            Some("ps2-game")
        );
        assert_eq!(
            key(&rom("psx", "psx/Collection/boot.cue", None)).as_deref(),
            Some("psx-boot")
        );
    }

    #[test]
    fn keeps_rom_keys_apart_from_steam_and_store_keys() {
        assert_eq!(
            key(&rom("steam", "Portal 2.lnk")).as_deref(),
            Some("rom-steam-portal-2")
        );
        assert_eq!(
            key(&rom("xbox", "Halo (USA).iso")).as_deref(),
            Some("rom-xbox-halo")
        );
    }

    #[test]
    fn keys_a_manual_game_by_its_install_folder_and_executable_in_its_own_namespace() {
        let manual_json = |exe_path: &str, title: &str| -> Value {
            json!({
                "source": "manual",
                "externalId": exe_path.to_lowercase(),
                "exePath": exe_path,
                "title": title
            })
        };
        let manual = |exe_path: &str| game(manual_json(exe_path, "Anything"));
        assert_eq!(
            key(&manual("C:\\Games\\Hollow Knight\\hollow_knight.exe")).as_deref(),
            Some("manual-hollow-knight")
        );
        assert_eq!(
            key(&manual("C:\\Games\\To the Moon\\Game.exe")).as_deref(),
            Some("manual-to-the-moon")
        );
        assert_eq!(
            key(&manual("D:\\Indie\\Celeste\\Launcher.exe")).as_deref(),
            Some("manual-celeste-launcher")
        );
        assert_eq!(
            key(&manual(
                "E:\\Super_Game [GOG] v1.2.3\\Binaries\\Win64\\SG-Win64-Shipping.exe"
            ))
            .as_deref(),
            Some("manual-super-game-sg-win64-shipping")
        );
        // The title (scraped, rescanned or edited) never changes it, and it cannot look like a Steam key.
        let steamy = manual_json("C:\\Games\\Steam Prison\\SteamPrison.exe", "Steam Prison");
        assert_eq!(
            key(&game(steamy.clone())).as_deref(),
            Some("manual-steam-prison")
        );
        assert_eq!(
            key(&game(with(&steamy, json!({ "title": "Steam 440" })))).as_deref(),
            Some("manual-steam-prison")
        );
        assert_eq!(
            key(&game(with(
                &steamy,
                json!({ "user": { "titleOverride": "Else" } })
            )))
            .as_deref(),
            Some("manual-steam-prison")
        );
        assert_eq!(
            key(&game(
                json!({ "source": "manual", "externalId": "", "title": "X" })
            )),
            None
        );
    }

    #[test]
    fn has_no_key_for_a_steam_game_without_an_app_id() {
        assert_eq!(
            key(&game(json!({ "externalId": "abc", "title": "Portal 2" }))),
            None
        );
    }

    #[test]
    fn normalizes_text_into_dash_separated_words() {
        assert_eq!(
            normalize_key_text("  The Legend of Zelda™: Breath of the Wild  "),
            "the-legend-of-zelda-breath-of-the-wild"
        );
        assert_eq!(normalize_key_text(&"x".repeat(200)).len(), 120);
    }
}

mod effective_metadata_scraped_cloud_local_edit {
    use super::*;

    #[test]
    fn returns_the_game_itself_without_a_cloud_entry_or_an_edit() {
        let g = game(json!({}));
        assert!(matches!(effective_game(&g, None), Cow::Borrowed(_)));
        assert!(matches!(
            effective_game(&g, Some(&MetadataEdit::default())),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn lays_the_cloud_over_the_scraped_values_and_the_local_edit_over_both_per_field() {
        let g = game(json!({
            "user": { "metadataEdits": { "developers": ["Valve Corporation"], "localPlayers": 4 } }
        }));
        let cloud = edit(json!({
            "title": "Portal 2 (Cloud)",
            "developers": ["Cloud Dev"],
            "description": "Cloud description",
            "hltb": { "main": 9 }
        }));
        let shown = effective_game(&g, Some(&cloud));
        assert_eq!(shown.title, "Portal 2 (Cloud)");
        assert_eq!(shown.sort_title, "portal 2 cloud");
        assert_eq!(
            shown.metadata.description.as_deref(),
            Some("Cloud description")
        );
        assert_eq!(
            shown.metadata.developers,
            Some(vec!["Valve Corporation".to_string()])
        );
        assert_eq!(
            j(&shown.metadata.local_players),
            json!({ "max": 4, "launchboxId": 5 })
        );
        // The edited HLTB replaces every time: extra and completionist are gone.
        assert_eq!(j(&shown.metadata.hltb), json!({ "main": 9 }));
        // Untouched fields stay scraped; the stored game is not changed.
        assert_eq!(shown.metadata.genres, Some(vec!["Puzzle".to_string()]));
        assert_eq!(
            g.metadata.description.as_deref(),
            Some("Scraped description")
        );
        assert_eq!(g.title, "Portal 2");
    }

    #[test]
    fn treats_empty_values_as_none_and_maps_controls_tags_rating_and_genres() {
        let g = game(json!({
            "source": "rom",
            "metadata": {
                "description": "x",
                "genres": ["Action"],
                "launchboxGenres": { "genres": ["Platform"] },
                "steamTags": { "tags": ["A"] },
                "reviewScore": { "source": "steam", "score": 50, "count": 3, "updatedAt": "2026-01-01" }
            }
        }));
        let cloud = edit(json!({
            "description": "",
            "genres": ["RPG", " "],
            "tags": ["Souls-like"],
            "controls": { "controller": "partial", "vr": "none" },
            "reviewScore": { "score": 77, "source": "igdb" },
            "localPlayers": 0
        }));
        let shown = effective_game(&g, Some(&cloud));
        assert_eq!(shown.metadata.description, None);
        assert_eq!(shown.metadata.genres, Some(vec!["RPG".to_string()]));
        assert_eq!(
            shown
                .metadata
                .launchbox_genres
                .as_ref()
                .and_then(|lb| lb.genres.clone()),
            Some(vec!["RPG".to_string()])
        );
        assert_eq!(
            j(&shown.metadata.steam_tags),
            json!({ "tags": ["Souls-like"], "controls": { "controller": "partial", "vr": null } })
        );
        assert_eq!(
            j(&shown.metadata.review_score),
            json!({ "source": "igdb", "score": 77, "updatedAt": "2026-01-01" })
        );
        assert_eq!(
            shown.metadata.local_players.as_ref().and_then(|lp| lp.max),
            None
        );
    }

    #[test]
    fn keeps_the_shown_scores_own_source_for_a_score_edit_without_one_a_cloud_game_mag_ratings_score(
    ) {
        let rom = |source: Option<&str>| -> Game {
            game(json!({
                "source": "rom",
                "metadata": match source {
                    Some(source) => json!({
                        "reviewScore": { "source": source, "score": 80, "updatedAt": "2026-01-01" }
                    }),
                    None => json!({}),
                }
            }))
        };
        let score = edit(json!({ "reviewScore": { "score": 90 } }));
        assert_eq!(
            j(&effective_game(&rom(Some("gmr")), Some(&score))
                .metadata
                .review_score),
            json!({ "source": "gmr", "score": 90, "updatedAt": "2026-01-01" })
        );
        assert_eq!(
            effective_game(&rom(Some("igdb")), Some(&score))
                .metadata
                .review_score
                .as_ref()
                .and_then(|r| r.source)
                .map(|s| s.as_str()),
            Some("igdb")
        );
        assert_eq!(
            j(&effective_game(&rom(None), Some(&score))
                .metadata
                .review_score),
            json!({ "score": 90 })
        );
    }

    #[test]
    fn sets_touch_and_full_mouse_and_keyboard_from_the_controls_edit_and_clears_them_when_it_has_none(
    ) {
        let g = game(json!({
            "metadata": {
                "steamTags": {
                    "tags": ["A"],
                    "controls": { "controller": "full", "vr": null, "touch": "supported", "keyboard": "full" }
                }
            }
        }));
        assert_eq!(
            j(&editable_values(&g).controls),
            json!({ "controller": "full", "vr": "none", "touch": true, "keyboard": true })
        );
        let shown = effective_game(
            &g,
            Some(&edit(
                json!({ "controls": { "controller": "partial", "vr": "none" } }),
            )),
        );
        assert_eq!(
            j(&shown
                .metadata
                .steam_tags
                .as_ref()
                .and_then(|st| st.controls.clone())),
            json!({ "controller": "partial", "vr": null })
        );
        let base = game(json!({}));
        let touch = effective_game(
            &base,
            Some(&edit(
                json!({ "controls": { "controller": "none", "vr": "none", "touch": true } }),
            )),
        );
        assert_eq!(
            j(&touch
                .metadata
                .steam_tags
                .as_ref()
                .and_then(|st| st.controls.clone())),
            json!({ "controller": null, "vr": null, "touch": "supported" })
        );
    }

    /// Every set the Edit sheet's rows can pick (no repeats, Full and Partial never together: Full wins).
    fn all_picks() -> Vec<Vec<ControlsPick>> {
        let picks: Vec<ControlsPick> = CONTROLS_OPTIONS
            .iter()
            .filter_map(|o| o.as_pick())
            .collect();
        let mut out = Vec::new();
        for mask in 1..(1u32 << picks.len()) {
            let set: Vec<ControlsPick> = picks
                .iter()
                .enumerate()
                .filter(|(i, _)| mask & (1 << i) != 0)
                .map(|(_, p)| *p)
                .collect();
            if set.contains(&ControlsPick::Full) && set.contains(&ControlsPick::Partial) {
                continue;
            }
            out.push(set);
        }
        out
    }

    #[test]
    fn round_trips_the_controls_picks_through_the_controls_and_the_metadata() {
        let base = game(json!({}));
        for picks in all_picks() {
            let name = picks
                .iter()
                .map(|p| p.as_str())
                .collect::<Vec<_>>()
                .join("+");
            let controls = controls_from_picks(&picks);
            assert_eq!(controls_picks(&controls), picks, "{name}");
            let shown = effective_game(
                &base,
                Some(&MetadataEdit {
                    controls: Some(controls.clone()),
                    ..Default::default()
                }),
            );
            let back = editable_values(&shown).controls.expect("controls");
            assert_eq!(back, controls, "{name}");
            assert_eq!(controls_picks(&back), picks, "{name}");
        }
    }

    #[test]
    fn maps_picks_to_controls_by_the_documented_rule() {
        let c = |picks: &[&str]| j(&controls_from_picks(picks));
        assert_eq!(
            c(&["keyboard"]),
            json!({ "controller": "none", "vr": "none" })
        );
        assert_eq!(c(&["full"]), json!({ "controller": "full", "vr": "none" }));
        assert_eq!(
            c(&["partial"]),
            json!({ "controller": "partial", "vr": "none" })
        );
        assert_eq!(
            c(&["full", "keyboard"]),
            json!({ "controller": "full", "vr": "none", "keyboard": true })
        );
        assert_eq!(
            c(&["full", "keyboard", "vr"]),
            json!({ "controller": "full", "vr": "supported", "keyboard": true })
        );
        assert_eq!(c(&["vr"]), json!({ "controller": "none", "vr": "only" }));
        assert_eq!(
            c(&["vr", "touch"]),
            json!({ "controller": "none", "vr": "only", "touch": true })
        );
        assert_eq!(
            c(&["keyboard", "vr"]),
            json!({ "controller": "none", "vr": "supported" })
        );
        assert_eq!(
            c(&["full", "vr"]),
            json!({ "controller": "full", "vr": "supported" })
        );
        assert_eq!(
            c(&["touch"]),
            json!({ "controller": "none", "vr": "none", "touch": true })
        );
        assert_eq!(
            c(&["lightgun"]),
            json!({ "controller": "none", "vr": "none", "lightgun": true })
        );
        assert_eq!(
            c(&["keyboard", "touch"]),
            json!({ "controller": "none", "vr": "none", "touch": true, "keyboard": true })
        );
        assert_eq!(
            c(&["keyboard", "lightgun"]),
            json!({ "controller": "none", "vr": "none", "lightgun": true, "keyboard": true })
        );
        assert_eq!(
            c(&["keyboard", "vr", "touch"]),
            json!({ "controller": "none", "vr": "supported", "touch": true })
        );
        assert_eq!(
            c(&["full", "lightgun"]),
            json!({ "controller": "full", "vr": "none", "lightgun": true })
        );
        // Repeats collapse and the order does not matter; Full and Partial together are Full.
        assert_eq!(c(&["vr", "full", "vr"]), c(&["full", "vr"]));
        assert_eq!(c(&["partial", "full"]), c(&["full"]));
        assert_eq!(
            sort_controls_picks(&["vr", "full", "vr", "none"]),
            vec![ControlsPick::Full, ControlsPick::Vr]
        );
    }

    #[test]
    fn reads_every_older_controls_shape_as_the_picks_it_meant() {
        let p = |value: Value| -> Vec<&'static str> {
            controls_picks(&controls(value))
                .iter()
                .map(|pick| pick.as_str())
                .collect()
        };
        // Scraped: full controller with VR supported, partial controller, keyboard and mouse games.
        assert_eq!(
            p(json!({ "controller": "full", "vr": "supported" })),
            vec!["full", "vr"]
        );
        assert_eq!(
            p(json!({ "controller": "partial", "vr": "none" })),
            vec!["partial"]
        );
        assert_eq!(
            p(json!({ "controller": "partial", "vr": "supported" })),
            vec!["partial", "vr"]
        );
        assert_eq!(
            p(json!({ "controller": "none", "vr": "none" })),
            vec!["keyboard"]
        );
        assert_eq!(
            p(json!({ "controller": "none", "vr": "supported" })),
            vec!["keyboard", "vr"]
        );
        // The old 7 Edit sheet choices.
        assert_eq!(p(json!({ "controller": "none", "vr": "only" })), vec!["vr"]);
        assert_eq!(
            p(json!({ "controller": "none", "vr": "none", "touch": true })),
            vec!["touch"]
        );
        assert_eq!(
            p(json!({ "controller": "full", "vr": "none" })),
            vec!["full"]
        );
        assert_eq!(
            p(json!({ "controller": "full", "vr": "none", "keyboard": true })),
            vec!["full", "keyboard"]
        );
        assert_eq!(
            p(json!({ "controller": "full", "vr": "supported", "keyboard": true })),
            vec!["full", "keyboard", "vr"]
        );
        // Odd cloud entries still read as something sensible.
        assert_eq!(
            p(json!({ "controller": "full", "vr": "only", "keyboard": true })),
            vec!["full", "keyboard", "vr"]
        );
        assert_eq!(
            p(json!({ "controller": "none", "vr": "none", "touch": false })),
            vec!["keyboard"]
        );
    }

    #[test]
    fn keeps_showing_an_edited_field_whatever_the_scrapers_write_later() {
        let mut g = game(json!({ "user": { "metadataEdits": { "genres": ["Mine"] } } }));
        g.metadata.genres = Some(vec!["Overwritten by a scraper".to_string()]);
        assert_eq!(
            effective_game(&g, None).metadata.genres,
            Some(vec!["Mine".to_string()])
        );
    }
}

mod locks_and_origins {
    use super::*;

    #[test]
    fn locks_the_fields_a_cloud_entry_or_a_local_edit_sets() {
        let g = game(json!({
            "user": { "titleOverride": "Mine", "metadataEdits": { "genres": ["X"] } }
        }));
        let mut locked: Vec<&str> =
            locked_metadata_fields(&g, Some(&edit(json!({ "description": "c" }))))
                .iter()
                .map(|f| f.as_str())
                .collect();
        locked.sort_unstable();
        assert_eq!(locked, vec!["description", "genres", "title"]);
        assert!(is_metadata_field_locked(
            &g,
            None,
            MetadataEditField::Genres
        ));
        assert!(!is_metadata_field_locked(&g, None, MetadataEditField::Hltb));
        let origins = metadata_origins(&g, Some(&edit(json!({ "genres": ["C"], "hltb": {} }))));
        assert_eq!(origins[&MetadataEditField::Genres], MetadataOrigin::Local);
        assert_eq!(origins[&MetadataEditField::Hltb], MetadataOrigin::Cloud);
        assert_eq!(
            origins[&MetadataEditField::Description],
            MetadataOrigin::Scraped
        );
        assert_eq!(origins[&MetadataEditField::Title], MetadataOrigin::Local);
    }

    #[test]
    fn reports_the_three_layers_for_the_edit_sheet() {
        let g = game(json!({
            "user": { "titleOverride": "Mine", "metadataEdits": { "localPlayers": 3 } }
        }));
        let layers = metadata_layers(&g, Some(&edit(json!({ "tags": ["T"] }))));
        assert_eq!(layers.key.as_deref(), Some("steam-620"));
        assert_eq!(
            j(&layers.local),
            json!({ "title": "Mine", "localPlayers": 3 })
        );
        assert_eq!(j(&layers.cloud), json!({ "tags": ["T"] }));
        let scraped = j(&layers.scraped);
        assert_eq!(scraped["title"], json!("Portal 2"));
        assert_eq!(scraped["developers"], json!(["Valve"]));
        assert_eq!(
            scraped["controls"],
            json!({ "controller": "full", "vr": "none" })
        );
        assert_eq!(
            scraped["hltb"],
            json!({ "main": 8, "extra": 13, "completionist": 22 })
        );
        assert_eq!(
            scraped["reviewScore"],
            json!({ "score": 98, "source": "steam" })
        );
        assert_eq!(scraped["localPlayers"], json!(2));
        assert_eq!(
            metadata_layers(&g, Some(&MetadataEdit::default())).cloud,
            None
        );
    }

    #[test]
    fn reads_a_rom_games_launchbox_genres_as_its_scraped_genres() {
        let rom = game(json!({
            "source": "rom",
            "metadata": { "genres": ["Action"], "launchboxGenres": { "genres": ["Platform"] } }
        }));
        assert_eq!(
            editable_values(&rom).genres,
            Some(vec!["Platform".to_string()])
        );
    }
}

mod changing_the_local_edit {
    use super::*;

    #[test]
    fn merges_fields_keeps_the_title_in_title_override_and_removes_fields() {
        let mut data = with_metadata_edit(
            &GameUserData::default(),
            &edit(json!({ "title": " New ", "genres": ["A"] })),
        );
        assert_eq!(
            j(&data),
            json!({ "titleOverride": "New", "metadataEdits": { "genres": ["A"] } })
        );
        data = with_metadata_edit(
            &data,
            &edit(json!({ "developers": ["D"], "genres": ["B"] })),
        );
        assert_eq!(
            j(&data.metadata_edits),
            json!({ "genres": ["B"], "developers": ["D"] })
        );
        assert_eq!(
            j(&local_metadata_edit_of_user(&data)),
            json!({ "title": "New", "genres": ["B"], "developers": ["D"] })
        );
        data = without_metadata_edit(
            &data,
            Some(&[MetadataEditField::Genres, MetadataEditField::Title]),
        );
        assert_eq!(
            j(&data),
            json!({ "metadataEdits": { "developers": ["D"] } })
        );
        assert_eq!(j(&without_metadata_edit(&data, None)), json!({}));
        // An empty title removes the override.
        assert_eq!(
            j(&with_metadata_edit(
                &user(json!({ "titleOverride": "Old" })),
                &edit(json!({ "title": "" }))
            )),
            json!({})
        );
    }
}
