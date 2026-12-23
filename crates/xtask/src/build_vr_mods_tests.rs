// Tests for build_vr_mods (the port of scripts/build-vr-mods.test.mjs).
use serde_json::{json, Map, Value};

use super::*;

fn link(owner: &str, repo: &str, tag: Option<&str>) -> Option<GithubLink> {
    Some(GithubLink {
        owner: owner.into(),
        repo: repo.into(),
        tag: tag.map(str::to_string),
    })
}

// ---- parseGithub ------------------------------------------------------------------------------------------------

#[test]
fn parse_github_reads_a_repository_link() {
    assert_eq!(
        parse_github("https://github.com/mark-mon/edge-of-eternity-vr"),
        link("mark-mon", "edge-of-eternity-vr", None)
    );
}

#[test]
fn parse_github_reads_www_github_com_a_trailing_git_query_strings_and_fragments() {
    assert_eq!(
        parse_github("https://www.github.com/Owner/Repo.git"),
        link("Owner", "Repo", None)
    );
    assert_eq!(
        parse_github("https://github.com/momotori01/ENSHROUDED-VR-MOD?v=2"),
        link("momotori01", "ENSHROUDED-VR-MOD", None)
    );
    assert_eq!(
        parse_github("https://github.com/tig3rmast3r/OFXR-Bridge/releases#release-0.3.1-v681"),
        link("tig3rmast3r", "OFXR-Bridge", None)
    );
}

#[test]
fn parse_github_gives_no_tag_for_releases_and_releases_latest() {
    assert_eq!(
        parse_github("https://github.com/a/b/releases").unwrap().tag,
        None
    );
    assert_eq!(
        parse_github("https://github.com/a/b/releases/latest")
            .unwrap()
            .tag,
        None
    );
}

#[test]
fn parse_github_reads_the_tag_of_releases_tag_and_releases_download() {
    assert_eq!(
        parse_github("https://github.com/a/b/releases/tag/v0.9.0%2Bbeta"),
        link("a", "b", Some("v0.9.0+beta"))
    );
    assert_eq!(
        parse_github("https://github.com/a/b/releases/download/installer-1.0.0-rc.4/Setup.exe")
            .unwrap()
            .tag,
        Some("installer-1.0.0-rc.4".to_string())
    );
}

#[test]
fn parse_github_keeps_a_part_with_a_malformed_escape_as_written_instead_of_throwing() {
    assert_eq!(
        parse_github("https://github.com/someone/mod/releases/tag/v1.0-100%"),
        link("someone", "mod", Some("v1.0-100%"))
    );
    // Does not panic (the original: does not throw).
    let _ = parse_github("https://github.com/a%E0%A4%A/b");
}

#[test]
fn parse_github_gives_null_for_a_user_profile_another_host_or_a_non_url() {
    assert_eq!(
        parse_github("https://github.com/King-EJ?tab=repositories"),
        None
    );
    assert_eq!(parse_github("https://gitlab.com/a/b"), None);
    assert_eq!(parse_github("https://www.nexusmods.com/game/mods/1"), None);
    assert_eq!(parse_github("not a url"), None);
}

// ---- extractReleases --------------------------------------------------------------------------------------------

#[test]
fn extract_releases_cuts_the_json_array_out_of_the_page_brackets_inside_strings_do_not_end_it() {
    let html = "<script>\n    const releases = [{\"title\":\"A ] tricky [ title\",\"tags\":[\"x\"]},{\"title\":\"B \\\" quoted\"}];\n    const other = [1, 2];\n    </script>";
    assert_eq!(
        extract_releases(html).unwrap(),
        vec![
            json!({ "title": "A ] tricky [ title", "tags": ["x"] }),
            json!({ "title": "B \" quoted" })
        ]
    );
}

#[test]
fn extract_releases_refuses_a_page_without_the_list_or_with_a_list_that_is_not_json() {
    let missing = extract_releases("<p>nothing</p>").unwrap_err().to_string();
    assert!(missing.contains("no `const releases"), "{missing}");
    let not_json = extract_releases("const releases = [{title: 1}];")
        .unwrap_err()
        .to_string();
    assert!(not_json.contains("not JSON"), "{not_json}");
}

// ---- cleanEntry / buildCatalog ----------------------------------------------------------------------------------

fn raw(over: Value) -> Value {
    let mut entry = json!({
        "date": "2026-10-29",
        "title": "Edge of Eternity VR",
        "author": "markmon",
        "status": "First build",
        "group": "debut",
        "outside": false,
        "accent": "#BAF56A",
        "tags": ["PCVR", "PCVR", " gamepad "],
        "summary": "Summary",
        "highlights": ["One"],
        "source": "https://github.com/mark-mon/edge-of-eternity-vr/releases/latest",
        "evidence": "https://discord.com/channels/1/2",
        "evidenceLabel": "Discord thread ↗",
        "video": null
    });
    let map: &mut Map<String, Value> = entry.as_object_mut().unwrap();
    for (key, value) in over.as_object().cloned().unwrap_or_default() {
        map.insert(key, value);
    }
    entry
}

#[test]
fn clean_entry_keeps_the_page_link_parses_github_and_drops_the_evidence_label() {
    let e = clean_entry(&raw(json!({}))).unwrap();
    assert_eq!(
        e["page"],
        json!("https://github.com/mark-mon/edge-of-eternity-vr/releases/latest")
    );
    assert_eq!(
        e["github"],
        json!({ "owner": "mark-mon", "repo": "edge-of-eternity-vr", "tag": null })
    );
    assert_eq!(e["thread"], json!("https://discord.com/channels/1/2"));
    assert_eq!(e["tags"], json!(["PCVR", "gamepad"]));
    assert_eq!(e["accent"], json!("#baf56a"));
    assert_eq!(e["kind"], json!("debut"));
    assert!(!e.contains_key("evidenceLabel"));
}

#[test]
fn clean_entry_keeps_non_github_pages_without_a_repository() {
    let e = clean_entry(&raw(
        json!({ "source": "https://www.nexusmods.com/silenthilltownfall/mods/122" }),
    ))
    .unwrap();
    assert_eq!(e["github"], Value::Null);
    assert_eq!(
        e["page"],
        json!("https://www.nexusmods.com/silenthilltownfall/mods/122")
    );
}

#[test]
fn build_catalog_gives_a_later_entry_of_the_same_name_a_dated_id_and_lists_newest_first() {
    let cat = build_catalog(&[
        raw(json!({ "date": "2026-10-29", "status": "v2" })),
        raw(json!({ "date": "2026-10-01", "status": "v1" })),
        raw(json!({ "date": "2026-10-15", "title": "Other" })),
    ])
    .unwrap();
    let rows: Vec<(String, String)> = cat["mods"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            let status = m["status"].as_str().unwrap();
            let shown = if status.is_empty() {
                m["title"].as_str().unwrap()
            } else {
                status
            };
            (m["id"].as_str().unwrap().to_string(), shown.to_string())
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            (
                "edge-of-eternity-vr-2026-10-29".to_string(),
                "v2".to_string()
            ),
            ("other".to_string(), "First build".to_string()),
            ("edge-of-eternity-vr".to_string(), "v1".to_string()),
        ]
    );
    assert_eq!(cat["updated"], json!("2026-10-29"));
}

// ---- resources/vr/vr-mods.json ----------------------------------------------------------------------------------

fn committed_catalog() -> (String, Value) {
    let file = output(&crate::workspace_root());
    let text = std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
    let catalog = serde_json::from_str(&text).unwrap();
    (text, catalog)
}

#[test]
fn the_catalog_has_unique_ids_and_github_repositories_for_github_links() {
    let (_, cat) = committed_catalog();
    let mods = cat["mods"].as_array().unwrap();
    assert!(mods.len() > 100);
    let ids: std::collections::HashSet<&str> =
        mods.iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!(ids.len(), mods.len());
    let github = regex::Regex::new(r"^https://(www\.)?github\.com/").unwrap();
    for m in mods {
        if !m["github"].is_null() {
            assert!(
                github.is_match(m["page"].as_str().unwrap_or_default()),
                "{}",
                m["id"]
            );
        }
    }
}

// Not in the original: the committed file was formatted by Prettier, and `serialize` must give the same bytes
// (`--check` compares them).
#[test]
fn serialize_writes_the_committed_catalog_as_prettier_did() {
    let (text, cat) = committed_catalog();
    assert_eq!(serialize(&cat), crate::js::lf(&text));
}

// ---- hand-added VR mods (scripts/vr-mods-extra.json) ------------------------------------------------------------

#[test]
fn hand_added_mods_are_added_unless_the_page_already_lists_the_same_github_project() {
    let page =
        vec![json!({ "title": "A", "source": "https://github.com/Owner/Repo/releases/latest" })];
    let extras = vec![
        json!({ "title": "A again", "source": "https://github.com/owner/repo" }),
        json!({ "title": "B", "source": "https://github.com/Other/Mod" }),
    ];
    let titles: Vec<String> = with_extras(&page, &extras)
        .iter()
        .map(|r| r["title"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(titles, vec!["A", "B"]);
}

#[test]
fn hand_added_mods_all_parse_as_github_mods_and_reach_the_bundled_catalog() {
    let root = crate::workspace_root();
    let extras = read_extras(&extras_file(&root)).unwrap();
    assert!(extras.len() >= 5);
    let (_, catalog) = committed_catalog();
    let mods = catalog["mods"].as_array().unwrap();
    for e in &extras {
        let entry = clean_entry(e).unwrap();
        let github = &entry["github"];
        assert!(!github.is_null(), "{}: not a GitHub link", e["title"]);
        assert!(
            mods.iter().any(|m| m["github"]["owner"] == github["owner"]
                && m["github"]["repo"] == github["repo"]),
            "{}: not in {}",
            e["title"],
            output(&root).display()
        );
    }
}
