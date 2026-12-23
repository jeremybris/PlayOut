use super::acf::{
    acf_shows_download, is_downloading, parse_id_list, read_acf_dlc, write_user_disabled_dlc,
    AcfDlcState,
};

/// The shape of TowerFall's manifest on the test PC (2026-11-15), DLC 337840 installed and turned off.
fn acf() -> String {
    [
        "\"AppState\"",
        "{",
        "\t\"appid\"\t\t\"251470\"",
        "\t\"name\"\t\t\"TowerFall Ascension\"",
        "\t\"StateFlags\"\t\t\"4\"",
        "\t\"installdir\"\t\t\"TowerFall\"",
        "\t\"InstalledDepots\"",
        "\t{",
        "\t\t\"251471\"",
        "\t\t{",
        "\t\t\t\"manifest\"\t\t\"123\"",
        "\t\t\t\"size\"\t\t\"1000\"",
        "\t\t}",
        "\t\t\"337841\"",
        "\t\t{",
        "\t\t\t\"manifest\"\t\t\"456\"",
        "\t\t\t\"size\"\t\t\"200\"",
        "\t\t\t\"dlcappid\"\t\t\"337840\"",
        "\t\t}",
        "\t}",
        "\t\"UserConfig\"",
        "\t{",
        "\t\t\"DisabledDLC\"\t\t\"337840,400\"",
        "\t\t\"language\"\t\t\"english\"",
        "\t}",
        "\t\"MountedConfig\"",
        "\t{",
        "\t\t\"DisabledDLC\"\t\t\"400\"",
        "\t\t\"language\"\t\t\"english\"",
        "\t}",
        "}",
        "",
    ]
    .join("\r\n")
}

const NO_DLC: Vec<i64> = Vec::new();

// parseIdList

#[test]
fn reads_a_comma_list_dropping_junk_and_repeats() {
    assert_eq!(parse_id_list(Some("1, 2,2,x,,-3,4.5,7")), vec![1_i64, 2, 7]);
    assert_eq!(parse_id_list(None), NO_DLC);
    assert_eq!(parse_id_list(Some("")), NO_DLC);
}

// readAcfDlc

#[test]
fn reads_both_disabled_dlc_lists_and_the_installed_dlc() {
    assert_eq!(
        read_acf_dlc(&acf()).unwrap(),
        AcfDlcState {
            app_id: Some(251470),
            state_flags: 4,
            user_disabled: vec![337840, 400],
            mounted_disabled: vec![400],
            installed_dlc: vec![337840],
        }
    );
}

#[test]
fn reads_a_manifest_without_dlc_keys_as_nothing_turned_off() {
    let text = "\"AppState\"\n{\n\t\"appid\"\t\t\"10\"\n\t\"UserConfig\"\n\t{\n\t\t\"language\"\t\t\"english\"\n\t}\n}\n";
    let state = read_acf_dlc(text).unwrap();
    assert_eq!(state.user_disabled, NO_DLC);
    assert_eq!(state.mounted_disabled, NO_DLC);
    assert_eq!(state.installed_dlc, NO_DLC);
}

#[test]
fn throws_on_a_file_that_is_not_a_manifest() {
    assert!(read_acf_dlc("\"Other\"\n{\n}\n").is_err());
    assert!(read_acf_dlc("\"AppState\"\n{\n\t\"appid\" \"1").is_err());
}

// writeUserDisabledDlc

#[test]
fn replaces_only_the_user_config_value_and_keeps_every_other_byte() {
    let result = write_user_disabled_dlc(&acf(), &[500, 337840]).unwrap();
    assert!(result.changed);
    assert_eq!(
        result.text,
        acf().replacen(
            "\"DisabledDLC\"\t\t\"337840,400\"",
            "\"DisabledDLC\"\t\t\"500,337840\"",
            1
        )
    );
    // MountedConfig is Steam's own record.
    assert_eq!(
        read_acf_dlc(&result.text).unwrap().mounted_disabled,
        vec![400]
    );
}

#[test]
fn removes_the_key_its_whole_line_for_an_empty_list() {
    let result = write_user_disabled_dlc(&acf(), &[]).unwrap();
    assert!(result.changed);
    assert_eq!(
        result.text,
        acf().replacen("\t\t\"DisabledDLC\"\t\t\"337840,400\"\r\n", "", 1)
    );
    assert_eq!(
        read_acf_dlc(&result.text).unwrap().mounted_disabled,
        vec![400]
    );
}

#[test]
fn adds_the_key_to_user_config_when_it_is_missing_there() {
    let without = write_user_disabled_dlc(&acf(), &[]).unwrap().text;
    let text = write_user_disabled_dlc(&without, &[337840]).unwrap().text;
    let state = read_acf_dlc(&text).unwrap();
    assert_eq!(state.user_disabled, vec![337840]);
    assert_eq!(state.mounted_disabled, vec![400]);
    assert!(text.contains(
        "\t\"UserConfig\"\r\n\t{\r\n\t\t\"DisabledDLC\"\t\t\"337840\"\r\n\t\t\"language\""
    ));
}

#[test]
fn creates_the_user_config_block_when_the_manifest_has_none() {
    let text = "\"AppState\"\n{\n\t\"appid\"\t\t\"10\"\n}\n";
    let out = write_user_disabled_dlc(text, &[3, 2]).unwrap().text;
    assert_eq!(
        out,
        "\"AppState\"\n{\n\t\"UserConfig\"\n\t{\n\t\t\"DisabledDLC\"\t\t\"2,3\"\n\t}\n\t\"appid\"\t\t\"10\"\n}\n"
    );
    assert_eq!(read_acf_dlc(&out).unwrap().user_disabled, vec![2, 3]);
}

#[test]
fn reports_no_change_when_the_list_is_the_same() {
    let same = write_user_disabled_dlc(&acf(), &[400, 337840]).unwrap();
    assert_eq!((same.text, same.changed), (acf(), false));
    let none = "\"AppState\"\n{\n\t\"appid\"\t\t\"10\"\n}\n";
    let same = write_user_disabled_dlc(none, &[]).unwrap();
    assert_eq!((same.text.as_str(), same.changed), (none, false));
}

// download state

#[test]
fn counts_running_bits_not_a_paused_or_merely_required_update() {
    assert!(!is_downloading(4));
    assert!(!is_downloading(6));
    assert!(is_downloading(1030));
    assert!(!is_downloading(1026 | 4 | 512));
    assert!(is_downloading(4 | 1048576));
}

#[test]
fn reads_state_flags_from_the_text() {
    let with_flags = |flags: &str| {
        acf().replacen(
            "\"StateFlags\"\t\t\"4\"",
            &format!("\"StateFlags\"\t\t\"{flags}\""),
            1,
        )
    };
    assert!(!acf_shows_download(&acf()));
    assert!(!acf_shows_download(&with_flags("1542")));
    assert!(acf_shows_download(&with_flags("1030")));
    assert!(!acf_shows_download("garbage"));
}
