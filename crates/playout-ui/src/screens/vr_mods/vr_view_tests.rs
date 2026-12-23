use indexmap::IndexMap;
use playout_shared::vr_mods::{
    InstalledVrMod, InstalledVrModVerified, VrModEntry, VrModGithub, VrModKind, VrModProgress,
    VrModProgressPhase,
};

use super::vr_view::{
    filter_counts, filter_mods, is_quest_mod, is_quest_only_mod, mod_action, mod_facts, mod_links,
    search_mods, shown_mods, site_name, sort_mods, vr_progress_text, ModLink, ShownModsOptions,
    VrFilter, VrModAction, VrSort,
};
use crate::lib::format::format_bytes;
use crate::testing::*;

fn entry(id: &str, title: &str) -> VrModEntry {
    VrModEntry {
        id: id.to_string(),
        title: title.to_string(),
        author: String::new(),
        date: Some("2026-10-01".to_string()),
        status: String::new(),
        kind: VrModKind::Debut,
        tags: tags(&["PCVR"]),
        summary: String::new(),
        highlights: Vec::new(),
        page: None,
        github: None,
        thread: None,
        video: None,
        reddit: None,
        outside: false,
        accent: None,
    }
}

fn tags(tags: &[&str]) -> Vec<String> {
    tags.iter().map(ToString::to_string).collect()
}

fn github(owner: &str, repo: &str) -> Option<VrModGithub> {
    Some(VrModGithub {
        owner: owner.to_string(),
        repo: repo.to_string(),
        tag: None,
    })
}

fn date(day: &str) -> Option<String> {
    Some(day.to_string())
}

fn mods() -> Vec<VrModEntry> {
    vec![
        VrModEntry {
            author: "markmon".to_string(),
            date: date("2026-10-29"),
            kind: VrModKind::Alpha,
            github: github("mark-mon", "final-fantasy-16-vr"),
            ..entry("ff16", "Final Fantasy 16 VR")
        },
        VrModEntry {
            date: date("2026-10-12"),
            kind: VrModKind::Tool,
            ..entry("uevr", "UEVR nightly")
        },
        VrModEntry {
            date: date("2026-10-05"),
            tags: tags(&["Quest standalone"]),
            ..entry("pinball", "Pinball")
        },
        VrModEntry {
            date: date("2026-10-05"),
            kind: VrModKind::Profile,
            ..entry("profile", "Alan Wake profile")
        },
    ]
}

fn installed(tag: &str) -> InstalledVrMod {
    InstalledVrMod {
        id: String::new(),
        title: String::new(),
        repo: String::new(),
        dir: String::new(),
        tag: tag.to_string(),
        published_at: None,
        asset: String::new(),
        download_bytes: 0,
        disk_bytes: None,
        sha256: String::new(),
        verified: InstalledVrModVerified::Github,
        release_files: Vec::new(),
        installed_at: String::new(),
        updated_at: String::new(),
    }
}

fn ids(mods: &[VrModEntry]) -> Vec<&str> {
    mods.iter().map(|m| m.id.as_str()).collect()
}

/// The installed record of a test: only its keys matter.
fn none() -> IndexMap<String, ()> {
    IndexMap::new()
}

#[test]
fn searches_titles_authors_tags_and_the_github_repository_accents_and_case_ignored() {
    let mods = mods();
    assert_eq!(ids(&search_mods(&mods, "fantasy")), ["ff16"]);
    assert_eq!(ids(&search_mods(&mods, "MARKMON")), ["ff16"]);
    assert_eq!(ids(&search_mods(&mods, "quest")), ["pinball"]);
    assert_eq!(ids(&search_mods(&mods, "finalfantasy16")), ["ff16"]);
    assert_eq!(search_mods(&mods, "").len(), 4);
}

#[test]
fn filters_by_kind_quest_standalone_and_downloaded() {
    let mods = mods();
    let uevr = IndexMap::from([("uevr".to_string(), ())]);
    assert_eq!(ids(&filter_mods(&mods, VrFilter::Alpha, &none())), ["ff16"]);
    assert_eq!(ids(&filter_mods(&mods, VrFilter::Tool, &none())), ["uevr"]);
    assert_eq!(
        ids(&filter_mods(&mods, VrFilter::Quest, &none())),
        ["pinball"]
    );
    assert_eq!(
        ids(&filter_mods(&mods, VrFilter::Installed, &uevr)),
        ["uevr"]
    );
    let counts = filter_counts(&mods, &none());
    assert_eq!(counts[&VrFilter::All], 4);
    assert_eq!(counts[&VrFilter::Debut], 1);
    assert_eq!(counts[&VrFilter::Profile], 1);
    assert_eq!(counts[&VrFilter::Installed], 0);
}

#[test]
fn tells_quest_standalone_builds_from_pcvr_mods_that_only_mention_a_quest() {
    let tagged = |tag: &str| VrModEntry {
        tags: tags(&[tag]),
        ..entry("x", "X")
    };
    assert!(is_quest_mod(&tagged("Quest 3 standalone")));
    assert!(is_quest_mod(&tagged("experimental Quest APK")));
    assert!(!is_quest_mod(&tagged(
        "PCVR (Quest Link / Air Link tested)"
    )));
    assert!(!is_quest_mod(&tagged("no SideQuest needed")));
}

#[test]
fn sorts_newest_first_oldest_first_list_order_within_a_day_or_by_name() {
    let mods = mods();
    assert_eq!(
        ids(&sort_mods(&mods, VrSort::Newest)),
        ["ff16", "uevr", "pinball", "profile"]
    );
    assert_eq!(
        ids(&sort_mods(&mods, VrSort::Oldest)),
        ["pinball", "profile", "uevr", "ff16"]
    );
    assert_eq!(
        ids(&sort_mods(&mods, VrSort::Title)),
        ["profile", "ff16", "pinball", "uevr"]
    );
    assert_eq!(
        ids(&shown_mods(
            &mods,
            ShownModsOptions {
                query: "pcvr",
                filter: VrFilter::Tool,
                sort: VrSort::Title,
                installed: &none(),
            }
        )),
        ["uevr"]
    );
}

#[test]
fn picks_the_main_action_download_update_page_only_busy() {
    let mods = mods();
    let installed = installed("v1");
    assert_eq!(
        mod_action(&mods[0], None, None, false),
        VrModAction::Download
    );
    assert_eq!(
        mod_action(&mods[0], Some(&installed), Some("v2"), false),
        VrModAction::Update
    );
    assert_eq!(
        mod_action(&mods[0], Some(&installed), None, false),
        VrModAction::Downloaded
    );
    assert_eq!(mod_action(&mods[1], None, None, false), VrModAction::Page);
    assert_eq!(mod_action(&mods[0], None, None, true), VrModAction::Busy);
}

#[test]
fn offers_only_the_page_of_a_quest_only_github_mod() {
    let quest = VrModEntry {
        tags: tags(&["Quest standalone", "native mod"]),
        github: github("o", "r"),
        ..entry("pinball", "Pinball (Quest port)")
    };
    let both = VrModEntry {
        tags: tags(&["Quest standalone and PCVR (Windows build)"]),
        ..quest.clone()
    };
    assert!(is_quest_only_mod(&quest));
    assert!(!is_quest_only_mod(&both));
    assert!(!is_quest_only_mod(&VrModEntry {
        tags: tags(&["PCVR + Quest standalone"]),
        ..entry("x", "X")
    }));
    assert_eq!(mod_action(&quest, None, None, false), VrModAction::Page);
    assert_eq!(mod_action(&both, None, None, false), VrModAction::Download);
    // Downloaded anyway (a release with a PC file): it is updated like any other.
    assert_eq!(
        mod_action(&quest, Some(&installed("v1")), Some("v2"), false),
        VrModAction::Update
    );
}

#[test]
fn words_progress_as_saving_never_installing_and_shows_a_removal() {
    ui_test(async {
        let text = |phase: VrModProgressPhase, message: Option<&str>| {
            vr_progress_text(&VrModProgress {
                id: "a".to_string(),
                phase,
                progress: None,
                bytes: None,
                total: None,
                message: message.map(str::to_string),
                warning: None,
            })
        };
        assert_eq!(
            text(VrModProgressPhase::Installing, None),
            "Saving to the VR Mods folder…"
        );
        assert_eq!(text(VrModProgressPhase::Removing, None), "Removing…");
        assert_eq!(text(VrModProgressPhase::Extracting, None), "Unpacking…");
        assert_eq!(text(VrModProgressPhase::Failed, Some("x")), "Failed: x");
    });
}

#[test]
fn names_the_sites_of_links_and_lists_the_extra_links() {
    ui_test(async {
        assert_eq!(
            site_name(Some("https://www.nexusmods.com/game/mods/1")),
            "Nexus Mods"
        );
        assert_eq!(site_name(Some("https://someone.itch.io/mod")), "itch.io");
        assert_eq!(site_name(Some("https://example.org/x")), "example.org");
        assert_eq!(site_name(None), "");
        assert_eq!(
            mod_links(&VrModEntry {
                video: Some("https://youtu.be/x".to_string()),
                reddit: None,
                thread: Some("https://discord.com/channels/1/2".to_string()),
                ..entry("x", "X")
            }),
            [
                ModLink {
                    id: "video",
                    label: "Video".to_string(),
                    url: "https://youtu.be/x".to_string(),
                },
                ModLink {
                    id: "thread",
                    label: "Source thread (Discord)".to_string(),
                    url: "https://discord.com/channels/1/2".to_string(),
                },
            ]
        );
    });
}

#[test]
fn writes_the_facts_line() {
    ui_test(async {
        let mods = mods();
        assert_eq!(
            mod_facts(
                &VrModEntry {
                    status: "v0.9.0 beta".to_string(),
                    ..mods[0].clone()
                },
                None
            ),
            ["Status: v0.9.0 beta"]
        );
        let bytes = 5 * 1024 * 1024;
        assert_eq!(
            mod_facts(
                &mods[1],
                Some(&InstalledVrMod {
                    verified: InstalledVrModVerified::Unverified,
                    disk_bytes: Some(bytes),
                    ..installed("nightly")
                })
            ),
            [
                "downloaded nightly (not verified)".to_string(),
                format!("{} on disk", format_bytes(bytes)),
            ]
        );
    });
}
