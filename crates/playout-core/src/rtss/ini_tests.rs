use super::ini::{get_ini_value, ini_is_empty, set_ini_value};

const HOOKING: &str = "[Hooking]\r\nUseDetours=1\r\n";

// --- setIniValue ---

#[test]
fn creates_a_new_file_as_rtss_writes_them_crlf() {
    assert_eq!(
        set_ini_value(None, "Framerate", "Limit", Some("60")),
        "[Framerate]\r\nLimit=60\r\n"
    );
    assert_eq!(
        set_ini_value(Some(""), "Hooking", "EnableHooking", Some("0")),
        "[Hooking]\r\nEnableHooking=0\r\n"
    );
}

#[test]
fn adds_a_missing_section_at_the_end_and_keeps_every_other_line() {
    assert_eq!(
        set_ini_value(Some(HOOKING), "Framerate", "Limit", Some("60")),
        "[Hooking]\r\nUseDetours=1\r\n[Framerate]\r\nLimit=60\r\n"
    );
}

#[test]
fn replaces_a_key_in_place_case_insensitively_keeping_its_spelling_and_the_order() {
    let text =
        "[OSD]\r\nEnableOSD=1\r\n[Framerate]\r\nlimit = 30\r\nLimitDenominator=1\r\n[Hooking]\r\nX=1\r\n";
    assert_eq!(
        set_ini_value(Some(text), "framerate", "Limit", Some("90")),
        "[OSD]\r\nEnableOSD=1\r\n[Framerate]\r\nlimit=90\r\nLimitDenominator=1\r\n[Hooking]\r\nX=1\r\n"
    );
}

#[test]
fn inserts_a_missing_key_after_the_sections_last_setting_before_blank_lines() {
    let text = "[Framerate]\nLimitDenominator=1\n\n[Hooking]\nX=1";
    assert_eq!(
        set_ini_value(Some(text), "Framerate", "Limit", Some("45")),
        "[Framerate]\nLimitDenominator=1\nLimit=45\n\n[Hooking]\nX=1"
    );
    assert_eq!(
        set_ini_value(Some("[Framerate]\r\n"), "Framerate", "Limit", Some("45")),
        "[Framerate]\r\nLimit=45\r\n"
    );
}

#[test]
fn removes_the_key_with_null_and_changes_nothing_when_it_is_not_there() {
    let text = "[Framerate]\r\nLimit=60\r\n; Limit=1 comment\r\nLimit=70\r\n[Other]\r\nLimit=5\r\n";
    assert_eq!(
        set_ini_value(Some(text), "Framerate", "Limit", None),
        "[Framerate]\r\n; Limit=1 comment\r\n[Other]\r\nLimit=5\r\n"
    );
    assert_eq!(
        set_ini_value(Some(HOOKING), "Framerate", "Limit", None),
        HOOKING
    );
    assert_eq!(
        set_ini_value(Some(HOOKING), "Hooking", "Nope", None),
        HOOKING
    );
}

#[test]
fn returns_the_text_itself_when_the_value_is_already_set() {
    let text = "[Hooking]\nEnableHooking=0";
    assert_eq!(
        set_ini_value(Some(text), "Hooking", "EnableHooking", Some("0")),
        text
    );
}

// --- getIniValue / iniIsEmpty ---

#[test]
fn reads_the_first_value_of_a_section() {
    assert_eq!(
        get_ini_value(
            Some("[Framerate]\r\nLimit = 72 \r\nLimit=5"),
            "Framerate",
            "Limit"
        ),
        Some("72".to_string())
    );
    assert_eq!(get_ini_value(Some(HOOKING), "Framerate", "Limit"), None);
    assert_eq!(
        get_ini_value(Some("[Hooking]\r\nLimit=1"), "Framerate", "Limit"),
        None
    );
    assert_eq!(get_ini_value(None, "Framerate", "Limit"), None);
}

#[test]
fn is_empty_with_only_section_headers_and_blank_lines() {
    assert!(ini_is_empty(None));
    assert!(ini_is_empty(Some("[Framerate]\r\n\r\n")));
    assert!(!ini_is_empty(Some("[Framerate]\r\nLimit=0\r\n")));
    assert!(!ini_is_empty(Some(HOOKING)));
}
