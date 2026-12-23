use super::steam_vdf::{
    decode_vdf, detect_eol, encode_vdf, find_vdf_key, remove_vdf_key, remove_vdf_key_at,
    set_vdf_key, set_vdf_key_at, VdfEditError, VdfRemoveResult, VdfSetResult,
};
use crate::util::vdf::{parse_vdf, vdf_get, vdf_string};

const KEY: &str = "Controller_CheckGuideButton";
const CONFIG_PATH: [&str; 4] = ["InstallConfigStore", "Software", "Valve", "Steam"];
const LOCAL_PATH: [&str; 1] = ["UserLocalConfigStore"];

/// Shaped like the real <Steam>\config\config.vdf (LF, tabs, no BOM).
fn config() -> String {
    [
        "\"InstallConfigStore\"",
        "{",
        "\t\"Software\"",
        "\t{",
        "\t\t\"Valve\"",
        "\t\t{",
        "\t\t\t\"Steam\"",
        "\t\t\t{",
        "\t\t\t\t\"AutoUpdateWindowEnabled\"\t\t\"0\"",
        "\t\t\t\t\"ShaderCacheManager\"",
        "\t\t\t\t{",
        "\t\t\t\t\t\"HasCurrentBucket\"\t\t\"1\"",
        "\t\t\t\t}",
        "\t\t\t\t\"SDL_GamepadBind\"\t\t\"03000000,X360 Controller,a:b0,b:b1\"",
        "\t\t\t}",
        "\t\t}",
        "\t}",
        "\t\"Music\"",
        "\t{",
        "\t\t\"Volume\"\t\t\"0.5\"",
        "\t}",
        "}",
        "",
    ]
    .join("\n")
}

fn local() -> String {
    [
        "\"UserLocalConfigStore\"",
        "{",
        "\t\"Broadcast\"",
        "\t{",
        "\t\t\"Permissions\"\t\t\"1\"",
        "\t}",
        "\t\"system\"",
        "\t{",
        "\t\t\"EnableGameOverlay\"\t\t\"1\"",
        "\t}",
        "}",
        "",
    ]
    .join("\n")
}

/// `String(vdfGet(parseVdf(text), ...keys))`.
fn parsed_value(text: &str, keys: &[&str]) -> Option<String> {
    let parsed = parse_vdf(text).expect("the edited text is still KeyValues");
    vdf_string(vdf_get(&parsed, keys))
}

fn with_key<'a>(path: &[&'a str], key: &'a str) -> Vec<&'a str> {
    let mut keys = path.to_vec();
    keys.push(key);
    keys
}

fn is_syntax_error<T>(result: Result<T, VdfEditError>) -> bool {
    matches!(result, Err(VdfEditError::Syntax(_)))
}

// --- findVdfKey ----------------------------------------------------------------------------------------------------

#[test]
fn find_vdf_key_finds_a_key_at_any_depth_without_case() {
    let text = config().replacen(
        "\"HasCurrentBucket\"\t\t\"1\"",
        "\"HasCurrentBucket\"\t\t\"1\"\n\t\t\t\t\t\"controller_checkguidebutton\"\t\t\"1\"",
        1,
    );
    let hits = find_vdf_key(&text, KEY).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(
        hits[0].path,
        vec![
            "InstallConfigStore",
            "Software",
            "Valve",
            "Steam",
            "ShaderCacheManager"
        ]
    );
    assert_eq!(hits[0].value, "1");
}

#[test]
fn find_vdf_key_does_not_mistake_a_block_name_or_a_value_for_the_key() {
    let text = "\"Root\"\n{\n\t\"Controller_CheckGuideButton\"\n\t{\n\t}\n\t\"x\"\t\t\"Controller_CheckGuideButton\"\n}\n";
    assert!(find_vdf_key(text, KEY).unwrap().is_empty());
}

#[test]
fn find_vdf_key_skips_comments_conditionals_escaped_quotes_and_unquoted_tokens() {
    let text = [
        "// \"Controller_CheckGuideButton\" \"1\"",
        "\"Root\"",
        "{",
        "\t\"Name\"\t\t\"say \\\"hi\\\" {not a block}\"",
        "\t\"Controller_CheckGuideButton\"\t\t\"1\" [$WIN32]",
        "\tBare\tvalue",
        "}",
    ]
    .join("\n");
    let hits = find_vdf_key(&text, KEY).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path, vec!["Root"]);
}

#[test]
fn find_vdf_key_throws_on_something_that_is_not_key_values() {
    assert!(is_syntax_error(find_vdf_key(
        "\"Root\"\n{\n\t\"a\"\t\"b\"\n",
        KEY
    )));
    assert!(is_syntax_error(find_vdf_key("\"Root\"\n{\n\t\"a\n}", KEY)));
    assert!(is_syntax_error(find_vdf_key("}", KEY)));
}

// --- setVdfKey -----------------------------------------------------------------------------------------------------

#[test]
fn set_vdf_key_adds_the_key_to_config_vdf_under_install_config_store_software_valve_steam() {
    let config = config();
    let r = set_vdf_key(&config, KEY, "0", &CONFIG_PATH).unwrap();
    assert!(r.changed);
    assert_eq!(r.previous, None);
    assert_eq!(
        r.text,
        config.replacen(
            "\t\t\t\"Steam\"\n\t\t\t{\n",
            "\t\t\t\"Steam\"\n\t\t\t{\n\t\t\t\t\"Controller_CheckGuideButton\"\t\t\"0\"\n",
            1
        )
    );
    assert_eq!(
        parsed_value(&r.text, &with_key(&CONFIG_PATH, KEY)).as_deref(),
        Some("0")
    );
    // Everything else as it was.
    let mut bucket = CONFIG_PATH.to_vec();
    bucket.extend(["ShaderCacheManager", "HasCurrentBucket"]);
    assert_eq!(parsed_value(&r.text, &bucket).as_deref(), Some("1"));
}

#[test]
fn set_vdf_key_adds_the_key_to_localconfig_vdf_directly_under_user_local_config_store() {
    let r = set_vdf_key(&local(), KEY, "0", &LOCAL_PATH).unwrap();
    assert!(r.text.starts_with(
        "\"UserLocalConfigStore\"\n{\n\t\"Controller_CheckGuideButton\"\t\t\"0\"\n\t\"Broadcast\""
    ));
    assert_eq!(
        parsed_value(&r.text, &["UserLocalConfigStore", KEY]).as_deref(),
        Some("0")
    );
}

#[test]
fn set_vdf_key_matches_the_insert_path_without_case() {
    let r = set_vdf_key(&local(), KEY, "0", &["userlocalconfigstore"]).unwrap();
    assert_eq!(
        parsed_value(&r.text, &["UserLocalConfigStore", KEY]).as_deref(),
        Some("0")
    );
}

#[test]
fn set_vdf_key_replaces_the_value_wherever_the_key_already_is_and_nothing_else() {
    let text = config().replacen(
        "\"AutoUpdateWindowEnabled\"\t\t\"0\"",
        "\"AutoUpdateWindowEnabled\"\t\t\"0\"\n\t\t\t\t\"CONTROLLER_CheckGuideButton\"\t\t\"1\"",
        1,
    );
    let r = set_vdf_key(&text, KEY, "0", &CONFIG_PATH).unwrap();
    assert_eq!(r.previous.as_deref(), Some("1"));
    assert!(r.changed);
    assert_eq!(
        r.text,
        text.replacen(
            "\"CONTROLLER_CheckGuideButton\"\t\t\"1\"",
            "\"CONTROLLER_CheckGuideButton\"\t\t\"0\"",
            1
        )
    );
}

#[test]
fn set_vdf_key_changes_every_occurrence_one_per_file_section() {
    let text = local()
        .replacen(
            "\"Permissions\"\t\t\"1\"",
            "\"Permissions\"\t\t\"1\"\n\t\t\"Controller_CheckGuideButton\"\t\t\"1\"",
            1,
        )
        .replacen(
            "\"EnableGameOverlay\"\t\t\"1\"",
            "\"EnableGameOverlay\"\t\t\"1\"\n\t\t\"Controller_CheckGuideButton\"\t\t\"1\"",
            1,
        );
    let r = set_vdf_key(&text, KEY, "0", &LOCAL_PATH).unwrap();
    let values: Vec<String> = find_vdf_key(&r.text, KEY)
        .unwrap()
        .into_iter()
        .map(|e| e.value)
        .collect();
    assert_eq!(values, vec!["0", "0"]);
}

#[test]
fn set_vdf_key_reports_no_change_when_the_value_is_already_set() {
    let once = set_vdf_key(&local(), KEY, "0", &LOCAL_PATH).unwrap().text;
    let again = set_vdf_key(&once, KEY, "0", &LOCAL_PATH).unwrap();
    assert!(!again.changed);
    assert_eq!(again.previous.as_deref(), Some("0"));
    assert_eq!(again.text, once);
}

#[test]
fn set_vdf_key_keeps_crlf_line_endings() {
    let crlf = config().replace('\n', "\r\n");
    assert_eq!(detect_eol(&crlf), "\r\n");
    let r = set_vdf_key(&crlf, KEY, "0", &CONFIG_PATH).unwrap();
    // not.toMatch(/[^\r]\n/): no line feed comes after anything but a carriage return.
    let bytes = r.text.as_bytes();
    assert!(!bytes
        .windows(2)
        .any(|pair| pair[1] == b'\n' && pair[0] != b'\r'));
    assert!(r.text.contains(
        "\t\t\t{\r\n\t\t\t\t\"Controller_CheckGuideButton\"\t\t\"0\"\r\n\t\t\t\t\"AutoUpdate"
    ));
}

#[test]
fn set_vdf_key_creates_the_blocks_missing_along_the_path() {
    let text = "\"InstallConfigStore\"\n{\n\t\"Music\"\n\t{\n\t}\n}\n";
    let r = set_vdf_key(text, KEY, "0", &CONFIG_PATH).unwrap();
    assert_eq!(
        parsed_value(&r.text, &with_key(&CONFIG_PATH, KEY)).as_deref(),
        Some("0")
    );
    assert_eq!(
        r.text,
        [
            "\"InstallConfigStore\"",
            "{",
            "\t\"Software\"",
            "\t{",
            "\t\t\"Valve\"",
            "\t\t{",
            "\t\t\t\"Steam\"",
            "\t\t\t{",
            "\t\t\t\t\"Controller_CheckGuideButton\"\t\t\"0\"",
            "\t\t\t}",
            "\t\t}",
            "\t}",
            "\t\"Music\"",
            "\t{",
            "\t}",
            "}",
            "",
        ]
        .join("\n")
    );
}

#[test]
fn set_vdf_key_refuses_a_file_without_the_root_block() {
    let err = set_vdf_key("\"Other\"\n{\n}\n", KEY, "0", &LOCAL_PATH).unwrap_err();
    assert!(err.to_string().contains("not found"), "{err}");
}

#[test]
fn set_vdf_key_escapes_quotes_and_backslashes_in_a_value() {
    let r = set_vdf_key(&local(), "Path", "C:\\a \"b\"", &LOCAL_PATH).unwrap();
    assert_eq!(
        find_vdf_key(&r.text, "Path").unwrap()[0].value,
        "C:\\a \"b\""
    );
}

// --- removeVdfKey --------------------------------------------------------------------------------------------------

#[test]
fn remove_vdf_key_removes_the_whole_line_so_set_then_remove_gives_the_file_back() {
    for base in [config(), config().replace('\n', "\r\n")] {
        let added = set_vdf_key(&base, KEY, "0", &CONFIG_PATH).unwrap().text;
        let r = remove_vdf_key(&added, KEY).unwrap();
        assert!(r.changed);
        assert_eq!(r.text, base);
    }
}

#[test]
fn remove_vdf_key_removes_a_trailing_conditional_with_the_entry() {
    let text =
        "\"Root\"\n{\n\t\"Controller_CheckGuideButton\"\t\t\"0\" [$WIN32]\n\t\"a\"\t\t\"b\"\n}\n";
    assert_eq!(
        remove_vdf_key(text, KEY).unwrap().text,
        "\"Root\"\n{\n\t\"a\"\t\t\"b\"\n}\n"
    );
}

#[test]
fn remove_vdf_key_removes_only_the_tokens_when_the_entry_shares_its_line() {
    let text = "\"Root\" { \"a\" \"b\" \"Controller_CheckGuideButton\" \"0\" \"c\" \"d\" }";
    let r = remove_vdf_key(text, KEY).unwrap();
    assert!(find_vdf_key(&r.text, KEY).unwrap().is_empty());
    assert_eq!(find_vdf_key(&r.text, "c").unwrap()[0].value, "d");
}

#[test]
fn remove_vdf_key_reports_no_change_when_absent() {
    let local = local();
    assert_eq!(
        remove_vdf_key(&local, KEY).unwrap(),
        VdfRemoveResult {
            text: local.clone(),
            changed: false
        }
    );
}

// --- decodeVdf / encodeVdf -----------------------------------------------------------------------------------------

#[test]
fn decode_vdf_encode_vdf_keeps_a_bom_and_keeps_its_absence() {
    let local = local();
    let mut with_bom = vec![0xef, 0xbb, 0xbf];
    with_bom.extend_from_slice(local.as_bytes());
    let d = decode_vdf(&with_bom);
    assert!(d.bom);
    assert_eq!(d.text, local);
    assert_eq!(encode_vdf(&d.text, d.bom), with_bom);

    let plain = local.as_bytes().to_vec();
    assert!(!decode_vdf(&plain).bom);
    assert_eq!(encode_vdf(&local, false), plain);
}

#[test]
fn decode_vdf_encode_vdf_round_trips_non_ascii_text_untouched_through_an_edit() {
    let text = local().replacen("\"Permissions\"\t\t\"1\"", "\"Name\"\t\t\"Café ✓ 日本\"", 1);
    let buf = encode_vdf(&text, true);
    let d = decode_vdf(&buf);
    let edited = set_vdf_key(&d.text, KEY, "0", &LOCAL_PATH).unwrap().text;
    let back = remove_vdf_key(&edited, KEY).unwrap().text;
    assert_eq!(encode_vdf(&back, d.bom), buf);
}

// --- block-scoped edits --------------------------------------------------------------------------------------------

fn block_text() -> String {
    [
        "\"AppState\"",
        "{",
        "\t\"UserConfig\"",
        "\t{",
        "\t\t\"DisabledDLC\"\t\t\"1\"",
        "\t}",
        "\t\"MountedConfig\"",
        "\t{",
        "\t\t\"DisabledDLC\"\t\t\"1\"",
        "\t}",
        "}",
        "",
    ]
    .join("\n")
}

#[test]
fn block_scoped_edits_set_vdf_key_at_changes_the_key_in_that_block_only() {
    let text = block_text();
    let r = set_vdf_key_at(&text, &["appstate", "userconfig"], "disableddlc", "2").unwrap();
    assert_eq!(
        r,
        VdfSetResult {
            text: text.replacen("\"DisabledDLC\"\t\t\"1\"", "\"DisabledDLC\"\t\t\"2\"", 1),
            changed: true,
            previous: Some("1".to_string()),
        }
    );
}

#[test]
fn block_scoped_edits_set_vdf_key_at_adds_the_key_to_its_block_even_when_another_block_has_it() {
    let text = block_text();
    let without = remove_vdf_key_at(&text, &["AppState", "UserConfig"], "DisabledDLC").unwrap();
    assert!(without.changed);
    let paths: Vec<Vec<String>> = find_vdf_key(&without.text, "DisabledDLC")
        .unwrap()
        .into_iter()
        .map(|e| e.path)
        .collect();
    assert_eq!(
        paths,
        vec![vec!["AppState".to_string(), "MountedConfig".to_string()]]
    );
    let back = set_vdf_key_at(
        &without.text,
        &["AppState", "UserConfig"],
        "DisabledDLC",
        "1",
    )
    .unwrap();
    assert_eq!(back.text, text);
}

#[test]
fn block_scoped_edits_remove_vdf_key_at_reports_no_change_when_the_block_has_no_such_key() {
    let text = block_text();
    assert_eq!(
        remove_vdf_key_at(&text, &["AppState", "Other"], "DisabledDLC").unwrap(),
        VdfRemoveResult {
            text: text.clone(),
            changed: false
        }
    );
}
