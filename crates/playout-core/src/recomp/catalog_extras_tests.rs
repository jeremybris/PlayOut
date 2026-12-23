// The recompilations added in PlayOut (the browser's Add, PlayOut's list in the metadata cloud) and the catalog:
// reading a pasted GitHub link, laying the adds into the catalog, and the consoles an add may name.

use indexmap::IndexMap;
use playout_shared::recomp::{
    AddedRecomp, AddedRecompState, CloudRecomp, RecompCatalogFetchedAt, RecompEntry,
    RecompRepoRefusal, RecompSource, RecompTagKind, RecompTitle,
};
use serde_json::json;

use super::catalog::{
    build_catalog, entry_title_key, parse_github_url, with_extras, BuildCatalogOptions, GithubRepo,
    RecompCatalog, WithExtrasOptions,
};
use super::consoles::{is_recomp_console, RECOMP_CONSOLE_IDS};

// --- parseGithubUrl ----------------------------------------------------------------------------------------------

#[test]
fn reads_every_form_a_repository_is_pasted_in() {
    let zelda = GithubRepo {
        owner: "Zelda64Recomp".to_string(),
        repo: "Zelda64Recomp".to_string(),
    };
    for text in [
        "Zelda64Recomp/Zelda64Recomp",
        "github.com/Zelda64Recomp/Zelda64Recomp",
        "www.github.com/Zelda64Recomp/Zelda64Recomp",
        "https://github.com/Zelda64Recomp/Zelda64Recomp",
        "http://github.com/Zelda64Recomp/Zelda64Recomp/",
        "https://www.github.com/Zelda64Recomp/Zelda64Recomp",
        "  https://github.com/Zelda64Recomp/Zelda64Recomp  ",
        "https://github.com/Zelda64Recomp/Zelda64Recomp.git",
        "https://github.com/Zelda64Recomp/Zelda64Recomp/releases/latest",
        "https://github.com/Zelda64Recomp/Zelda64Recomp/tree/dev/src",
        "https://github.com/Zelda64Recomp/Zelda64Recomp/blob/main/README.md#install",
        "https://github.com/Zelda64Recomp/Zelda64Recomp?tab=readme-ov-file",
        "https://github.com/Zelda64Recomp/Zelda64Recomp#readme",
        "git@github.com:Zelda64Recomp/Zelda64Recomp.git",
    ] {
        assert_eq!(parse_github_url(text), Ok(zelda.clone()), "{text}");
    }
    assert_eq!(
        parse_github_url("a/b.c_d-e"),
        Ok(GithubRepo {
            owner: "a".to_string(),
            repo: "b.c_d-e".to_string(),
        })
    );
}

#[test]
fn refuses_another_host_as_not_github_and_anything_unreadable() {
    for text in [
        "https://gitlab.com/a/b",
        "codeberg.org/a/b",
        "https://github.io/a/b",
        "git@gitlab.com:a/b.git",
    ] {
        assert_eq!(
            parse_github_url(text),
            Err(RecompRepoRefusal::NotGithub),
            "{text}"
        );
    }
    let long_owner = format!("https://github.com/{}/b", "a".repeat(40));
    let very_long = "x".repeat(3000);
    for text in [
        "",
        "   ",
        "zelda",
        "https://github.com/onlyowner",
        "https://github.com/a/..",
        "https://github.com/a/.",
        "https://github.com/-bad/b",
        long_owner.as_str(),
        "ftp://github.com/a/b",
        "https://user:pass@github.com/a/b",
        "https://github.com:8443/a/b",
        "a b/c",
        "https://github.com/a/b%2F..",
        very_long.as_str(),
    ] {
        assert_eq!(
            parse_github_url(text),
            Err(RecompRepoRefusal::BadUrl),
            "{text}"
        );
    }
}

const ZELDA: &str = "github:zelda64recomp/zelda64recomp";
const MAJORAS_MASK: &str = "The Legend of Zelda: Majora's Mask";

fn no_extras<'a>() -> WithExtrasOptions<'a> {
    WithExtrasOptions {
        cloud: &[],
        user: &[],
    }
}

/// A loaded catalog with one recompilation of Majora's Mask (the shape buildCatalog makes).
fn base() -> RecompCatalog {
    let key = entry_title_key("n64", MAJORAS_MASK);
    let empty = build_catalog(BuildCatalogOptions {
        finds: None,
        plans: None,
        rl: None,
        fetched_at: RecompCatalogFetchedAt {
            decomp_buddy: None,
            recomplauncher: None,
        },
        offline: Vec::new(),
    });
    let user = [AddedRecomp {
        id: ZELDA.to_string(),
        repo: "Zelda64Recomp/Zelda64Recomp".to_string(),
        game: MAJORAS_MASK.to_string(),
        system_id: "n64".to_string(),
        blurb: None,
        stars: None,
        license: None,
        archived: None,
        fork: None,
        added_at: "2026-01-01T00:00:00.000Z".to_string(),
        state: AddedRecompState::Local,
        pr_url: None,
        refused: None,
    }];
    let zelda = RecompEntry {
        name: "Zelda 64: Recompiled".to_string(),
        sources: vec![RecompSource::DecompBuddy, RecompSource::Recomplauncher],
        ..with_extras(
            &empty,
            WithExtrasOptions {
                cloud: &[],
                user: &user,
            },
        )
        .entries
        .get(ZELDA)
        .cloned()
        .expect("the added entry")
    };
    RecompCatalog {
        entries: IndexMap::from([(ZELDA.to_string(), zelda)]),
        titles: IndexMap::from([(
            key.clone(),
            RecompTitle {
                key,
                game: MAJORAS_MASK.to_string(),
                system_id: "n64".to_string(),
                console: "Nintendo 64".to_string(),
                aliases: None,
                entries: vec![ZELDA.to_string()],
            },
        )]),
        by_repo: IndexMap::from([(ZELDA.to_string(), vec![ZELDA.to_string()])]),
        by_rl: None,
        fetched_at: RecompCatalogFetchedAt {
            decomp_buddy: None,
            recomplauncher: Some("2026-11-27T00:00:00.000Z".to_string()),
        },
        offline: Vec::new(),
    }
}

fn added() -> AddedRecomp {
    AddedRecomp {
        id: "github:someone/mmport".to_string(),
        repo: "someone/MMPort".to_string(),
        game: MAJORAS_MASK.to_string(),
        system_id: "n64".to_string(),
        blurb: Some("Another port.".to_string()),
        stars: Some(12),
        license: None,
        archived: None,
        fork: None,
        added_at: "2026-11-27T00:00:00.000Z".to_string(),
        state: AddedRecompState::Queued,
        pr_url: None,
        refused: None,
    }
}

fn cloud() -> CloudRecomp {
    CloudRecomp {
        id: "github:other/sonicport".to_string(),
        repo: "other/SonicPort".to_string(),
        repo_url: "https://github.com/other/SonicPort".to_string(),
        game: "Sonic the Hedgehog".to_string(),
        system_id: "genesis".to_string(),
        blurb: String::new(),
        added_at: Some("2026-11-01T00:00:00.000Z".to_string()),
    }
}

fn ids(list: &[&str]) -> Vec<String> {
    list.iter().map(|id| id.to_string()).collect()
}

// --- withExtras --------------------------------------------------------------------------------------------------

#[test]
fn joins_a_title_made_of_several_spellings_under_a_members_spelling() {
    // A title the catalog joined (RecompLauncher's "... 2: Going Commando" and decomp-buddy's numberless spelling):
    // an add naming the game either way joins it.
    let mut c = base();
    let zelda = c.entries.get(ZELDA).cloned().expect("the Zelda entry");
    let other = RecompEntry {
        id: "github:x/oldname".to_string(),
        repo: "x/oldname".to_string(),
        game: "Majora's Mask".to_string(),
        ..zelda
    };
    c.entries.insert(other.id.clone(), other.clone());
    let key = c.titles.keys().next().cloned().expect("a title");
    c.titles.get_mut(&key).expect("the title").entries = vec![ZELDA.to_string(), other.id.clone()];
    let user = [AddedRecomp {
        game: "Majora's Mask".to_string(),
        ..added()
    }];
    let next = with_extras(
        &c,
        WithExtrasOptions {
            cloud: &[],
            user: &user,
        },
    );
    assert_eq!(
        next.titles.get(&key).map(|t| t.entries.clone()),
        Some(vec![
            ZELDA.to_string(),
            other.id.clone(),
            "github:someone/mmport".to_string()
        ])
    );
    assert!(!next
        .titles
        .contains_key(&entry_title_key("n64", "Majora's Mask")));
}

#[test]
fn leaves_the_catalog_as_it_is_without_adds() {
    let c = base();
    // PORT-NOTE: the TypeScript returned the very same object (`toBe`); the Rust takes the catalog by reference, so
    // it is an equal copy.
    assert_eq!(with_extras(&c, no_extras()), c);
}

#[test]
fn joins_an_add_to_its_games_title_or_makes_a_title_of_its_own_the_catalog_is_not_changed() {
    let c = base();
    let zelda_key = entry_title_key("n64", MAJORAS_MASK);
    let before = c.titles.get(&zelda_key).expect("the title").entries.clone();
    let merged = with_extras(
        &c,
        WithExtrasOptions {
            cloud: &[cloud()],
            user: &[added()],
        },
    );
    let mut joined = before.clone();
    joined.push("github:someone/mmport".to_string());
    assert_eq!(
        merged.titles.get(&zelda_key).expect("the title").entries,
        joined
    );
    let sonic_key = entry_title_key("genesis", "Sonic the Hedgehog");
    assert_eq!(
        merged.titles.get(&sonic_key),
        Some(&RecompTitle {
            key: sonic_key.clone(),
            game: "Sonic the Hedgehog".to_string(),
            system_id: "genesis".to_string(),
            console: "Genesis / Mega Drive".to_string(),
            aliases: None,
            entries: ids(&["github:other/sonicport"]),
        })
    );
    // The base catalog is untouched (its size tells whether the catalogs were loaded).
    assert_eq!(c.titles.get(&zelda_key).expect("the title").entries, before);
    assert!(!c.entries.contains_key("github:someone/mmport"));
    assert_eq!(
        merged.by_repo.get("github:someone/mmport"),
        Some(&ids(&["github:someone/mmport"]))
    );
    let mine = merged
        .entries
        .get("github:someone/mmport")
        .expect("the added entry");
    let mine_json = serde_json::to_value(mine).expect("serializable");
    let expected = json!({
        "name": "MMPort",
        "author": "someone",
        "repo": "someone/MMPort",
        "repoUrl": "https://github.com/someone/MMPort",
        "console": "Nintendo 64",
        "sources": ["user"],
        "scannedSha256": null,
        "recommended": false,
        "coverUrl": null,
        "stars": 12
    });
    for (field, want) in expected.as_object().expect("an object") {
        assert_eq!(mine_json.get(field), Some(want), "{field}");
    }
    assert_eq!(
        merged
            .entries
            .get("github:other/sonicport")
            .expect("PlayOut's entry")
            .sources,
        vec![RecompSource::Playout]
    );
}

#[test]
fn lets_the_catalog_win_by_repository_and_playouts_list_win_over_this_pcs_add() {
    let c = base();
    let merged = with_extras(
        &c,
        WithExtrasOptions {
            cloud: &[CloudRecomp {
                id: "github:a/b".to_string(),
                repo: "a/b".to_string(),
                repo_url: "https://github.com/a/b".to_string(),
                ..cloud()
            }],
            user: &[
                AddedRecomp {
                    id: "github:zelda64recomp/zelda64recomp".to_string(),
                    repo: "Zelda64Recomp/Zelda64Recomp".to_string(),
                    ..added()
                },
                AddedRecomp {
                    id: "github:a/b".to_string(),
                    repo: "A/B".to_string(),
                    ..added()
                },
            ],
        },
    );
    assert!(!merged
        .entries
        .get("github:zelda64recomp/zelda64recomp")
        .expect("the catalog's entry")
        .sources
        .contains(&RecompSource::User));
    assert_eq!(
        merged
            .entries
            .get("github:a/b")
            .expect("PlayOut's entry")
            .sources,
        vec![RecompSource::Playout]
    );
    assert_eq!(merged.entries.len(), c.entries.len() + 1);
}

#[test]
fn marks_an_archived_add_with_the_warning_tag() {
    let merged = with_extras(
        &base(),
        WithExtrasOptions {
            cloud: &[],
            user: &[AddedRecomp {
                archived: Some(true),
                ..added()
            }],
        },
    );
    let kinds: Vec<RecompTagKind> = merged
        .entries
        .get("github:someone/mmport")
        .expect("the added entry")
        .tags
        .iter()
        .map(|t| t.kind)
        .collect();
    assert_eq!(kinds, vec![RecompTagKind::Warning]);
}

// --- the consoles an add may name --------------------------------------------------------------------------------

#[test]
fn are_all_systems_the_relay_takes_resources_systems_plus_other() {
    // The relay's platforms (metadata-relay/src/platforms.ts, ported as the playout-relay crate).
    let relay = &playout_relay::platforms::DB_PLATFORMS;
    for id in RECOMP_CONSOLE_IDS.iter() {
        assert!(*id == "other" || relay.contains(id), "{id}");
    }
    assert_eq!(RECOMP_CONSOLE_IDS.last().copied(), Some("other"));
    assert!(is_recomp_console("n64"));
    assert!(!is_recomp_console("nope"));
    // `isRecompConsole(undefined)`: a value that is not text cannot be passed to the Rust function.
}
