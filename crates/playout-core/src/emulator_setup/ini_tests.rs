//! Port of `src/main/emulator-setup/ini.test.ts`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use indexmap::IndexMap;
use tempfile::TempDir;

use super::ini::{
    ini_section_of, read_ini_section, replace_ini_section, set_ini_values, set_mame_ini,
    set_retro_arch_cfg, set_toml_values, set_yaml_top_level, IniEol, IniStyle,
    ReadIniSectionOptions, ReplaceIniSectionOptions, SetIniValuesOptions, TextEncoding,
};

/// `beforeEach`: a temp folder, and the default file `<dir>/sub/test.ini`.
fn setup() -> (TempDir, PathBuf) {
    let dir = tempfile::Builder::new()
        .prefix("playout-ini-")
        .tempdir()
        .expect("temp dir");
    let file = dir.path().join("sub").join("test.ini");
    (dir, file)
}

fn read(file: &Path) -> String {
    String::from_utf8(std::fs::read(file).expect("read")).expect("utf8")
}

fn vals(pairs: &[(&str, &str)]) -> IndexMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn strings(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|l| l.to_string()).collect()
}

fn tight() -> Option<SetIniValuesOptions> {
    Some(SetIniValuesOptions {
        style: Some(IniStyle::Tight),
        encoding: None,
    })
}

fn tight_latin1() -> Option<SetIniValuesOptions> {
    Some(SetIniValuesOptions {
        style: Some(IniStyle::Tight),
        encoding: Some(TextEncoding::Latin1),
    })
}

fn mtime(file: &Path) -> std::time::SystemTime {
    std::fs::metadata(file)
        .expect("stat")
        .modified()
        .expect("mtime")
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

// --- setIniValues ---

#[tokio::test]
async fn creates_the_file_and_section_with_crlf() {
    let (_dir, file) = setup();
    set_ini_values(&file, "General", &vals(&[("A", "1"), ("B", "x")]), None)
        .await
        .unwrap();
    assert_eq!(read(&file), "[General]\r\nA = 1\r\nB = x\r\n");
}

#[tokio::test]
async fn writes_tight_style() {
    let (_dir, file) = setup();
    set_ini_values(&file, "scummvm", &vals(&[("savepath", "C:\\s")]), tight())
        .await
        .unwrap();
    assert_eq!(read(&file), "[scummvm]\r\nsavepath=C:\\s\r\n");
}

#[tokio::test]
async fn replaces_keys_case_insensitively_in_a_case_insensitive_section_keeping_other_lines_and_lf()
{
    let (dir, _) = setup();
    let file = dir.path().join("g.ini");
    std::fs::write(
        &file,
        "; top comment\n[general]\n  isopath0 = old\nOther = 5\n\n[Next]\nISOPath0 = untouched\n",
    )
    .unwrap();
    set_ini_values(
        &file,
        "General",
        &vals(&[("ISOPath0", "new"), ("NewKey", "v")]),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        read(&file),
        "; top comment\n[general]\n  isopath0 = new\nOther = 5\nNewKey = v\n\n[Next]\nISOPath0 = untouched\n"
    );
}

#[tokio::test]
async fn leaves_commented_keys_alone_and_adds_a_real_one_model_2_emulator_ini() {
    let (dir, _) = setup();
    let file = dir.path().join("EMULATOR.INI");
    std::fs::write(
        &file,
        "[RomDirs]\r\n;Dir1=c:\\Model2\\roms\r\n\r\n[Renderer]\r\nFSAA=0\r\n",
    )
    .unwrap();
    set_ini_values(
        &file,
        "RomDirs",
        &vals(&[("Dir1", "D:\\roms\\model2")]),
        tight(),
    )
    .await
    .unwrap();
    assert_eq!(
        read(&file),
        "[RomDirs]\r\n;Dir1=c:\\Model2\\roms\r\nDir1=D:\\roms\\model2\r\n\r\n[Renderer]\r\nFSAA=0\r\n"
    );
}

#[tokio::test]
async fn appends_a_missing_section_after_a_blank_line() {
    let (dir, _) = setup();
    let file = dir.path().join("a.ini");
    std::fs::write(&file, "[Other]\r\nx=1").unwrap();
    set_ini_values(
        &file,
        "ports.qt",
        &vals(&[("savegamePath", "C:\\s")]),
        tight(),
    )
    .await
    .unwrap();
    assert_eq!(
        read(&file),
        "[Other]\r\nx=1\r\n\r\n[ports.qt]\r\nsavegamePath=C:\\s"
    );
}

#[tokio::test]
async fn strips_a_bom_and_does_not_re_add_it() {
    let (dir, _) = setup();
    let file = dir.path().join("bom.ini");
    std::fs::write(&file, "\u{FEFF}[General]\r\nA = 0\r\n").unwrap();
    set_ini_values(&file, "General", &vals(&[("A", "1")]), None)
        .await
        .unwrap();
    let buf = std::fs::read(&file).unwrap();
    assert_eq!(buf[0], 0x5b);
    assert_eq!(String::from_utf8(buf).unwrap(), "[General]\r\nA = 1\r\n");
}

#[tokio::test]
async fn does_not_rewrite_an_unchanged_file_and_is_idempotent() {
    let (_dir, file) = setup();
    set_ini_values(&file, "General", &vals(&[("A", "1")]), None)
        .await
        .unwrap();
    let first = read(&file);
    let m1 = mtime(&file);
    tokio::time::sleep(Duration::from_millis(20)).await;
    set_ini_values(&file, "General", &vals(&[("A", "1")]), None)
        .await
        .unwrap();
    assert_eq!(read(&file), first);
    assert_eq!(mtime(&file), m1);
}

/// Not in the TypeScript tests: `split(/\r?\n/)` leaves a CR that no LF follows in its line.
#[tokio::test]
async fn keeps_a_lone_cr_at_the_end_of_the_text() {
    let (dir, _) = setup();
    let file = dir.path().join("cr.ini");
    std::fs::write(&file, "[A]\nx = 1\nraw\r").unwrap();
    set_ini_values(&file, "A", &vals(&[("x", "2")]), None)
        .await
        .unwrap();
    assert_eq!(read(&file), "[A]\nx = 2\nraw\r");
    std::fs::write(&file, "[A]\r\nx = 1\r\nraw\r\r\n").unwrap();
    set_ini_values(&file, "A", &vals(&[("x", "2")]), None)
        .await
        .unwrap();
    assert_eq!(read(&file), "[A]\r\nx = 2\r\nraw\r\r\n");
}

// --- setTomlValues ---

#[tokio::test]
async fn creates_tables_with_lf_and_escaped_basic_strings() {
    let (dir, _) = setup();
    let file = dir.path().join("melonDS.toml");
    set_toml_values(
        &file,
        Some("Instance0"),
        &vals(&[("SaveFilePath", "C:/a \"b\"\\c")]),
    )
    .await
    .unwrap();
    assert_eq!(
        read(&file),
        "[Instance0]\nSaveFilePath = \"C:/a \\\"b\\\"\\\\c\"\n"
    );
}

#[tokio::test]
async fn replaces_keys_in_the_right_table_inserting_before_the_next_table_and_root_keys_before_the_first_table(
) {
    let (dir, _) = setup();
    let file = dir.path().join("melonDS.toml");
    std::fs::write(
        &file,
        "LastROMFolder = \"\"\n\n[DS]\nBIOS9Path = \"\"\n\n[DSi]\nBIOS9Path = \"\"\n\n[Instance0.Joystick]\nx = 1\n",
    )
    .unwrap();
    set_toml_values(
        &file,
        Some("DSi"),
        &vals(&[("BIOS9Path", "b9"), ("NANDPath", "n")]),
    )
    .await
    .unwrap();
    set_toml_values(&file, None, &vals(&[("Root", "r")]))
        .await
        .unwrap();
    set_toml_values(&file, Some("Instance0"), &vals(&[("SaveFilePath", "s")]))
        .await
        .unwrap();
    assert_eq!(
        read(&file),
        concat!(
            "LastROMFolder = \"\"\nRoot = \"r\"\n\n[DS]\nBIOS9Path = \"\"\n\n[DSi]\nBIOS9Path = \"b9\"\nNANDPath = \"n\"\n\n",
            "[Instance0.Joystick]\nx = 1\n\n[Instance0]\nSaveFilePath = \"s\"\n"
        )
    );
}

// --- setYamlTopLevel ---

#[tokio::test]
async fn replaces_top_level_keys_with_slashes_and_keeps_nested_maps() {
    let (dir, _) = setup();
    let file = dir.path().join("vfs.yml");
    std::fs::write(
        &file,
        "$(EmulatorDir): \"\"\n/dev_hdd0/: $(EmulatorDir)dev_hdd0/\n/dev_usb***/:\n  /dev_usb000/:\n    Path: x\n",
    )
    .unwrap();
    set_yaml_top_level(
        &file,
        &vals(&[
            ("/dev_hdd0/", "C:/D/storage/rpcs3/dev_hdd0/"),
            ("/games/", "C:/D/roms/ps3/"),
        ]),
    )
    .await
    .unwrap();
    assert_eq!(
        read(&file),
        concat!(
            "$(EmulatorDir): \"\"\n/dev_hdd0/: C:/D/storage/rpcs3/dev_hdd0/\n/dev_usb***/:\n  /dev_usb000/:\n    Path: x\n",
            "/games/: C:/D/roms/ps3/\n"
        )
    );
}

#[tokio::test]
async fn quotes_values_that_are_not_plain_safe() {
    let (dir, _) = setup();
    let file = dir.path().join("v.yml");
    set_yaml_top_level(&file, &vals(&[("a", "x: y"), ("b", "#it's"), ("c", "")]))
        .await
        .unwrap();
    assert_eq!(read(&file), "a: 'x: y'\nb: '#it''s'\nc: ''\n");
}

// --- setMameIni ---

#[tokio::test]
async fn replaces_values_keeping_the_26_column_alignment_quoting_values_with_hash_appending_missing_keys(
) {
    let (dir, _) = setup();
    let file = dir.path().join("mame.ini");
    std::fs::write(
        &file,
        concat!(
            "#\r\n# CORE SEARCH PATH OPTIONS\r\n#\r\nhomepath                  .\r\nrompath                   roms\r\n",
            "hashpath                  hash\r\n"
        ),
    )
    .unwrap();
    set_mame_ini(
        &file,
        &vals(&[
            ("rompath", "C:\\D\\roms;roms"),
            ("nvram_directory", "C:\\#x"),
            ("homepath", "."),
        ]),
    )
    .await
    .unwrap();
    assert_eq!(
        read(&file),
        concat!(
            "#\r\n# CORE SEARCH PATH OPTIONS\r\n#\r\nhomepath                  .\r\nrompath                   C:\\D\\roms;roms\r\n",
            "hashpath                  hash\r\nnvram_directory           \"C:\\#x\"\r\n"
        )
    );
}

#[tokio::test]
async fn creates_a_new_file_with_crlf() {
    let (dir, _) = setup();
    let file = dir.path().join("new").join("mame.ini");
    set_mame_ini(&file, &vals(&[("a_very_long_option_name_over_26", "v")]))
        .await
        .unwrap();
    assert_eq!(read(&file), "a_very_long_option_name_over_26 v\r\n");
}

// --- setRetroArchCfg ---

#[tokio::test]
async fn replaces_and_appends_double_quoted_values() {
    let (dir, _) = setup();
    let file = dir.path().join("retroarch.cfg");
    std::fs::write(
        &file,
        "video_driver = \"gl\"\nsystem_directory = \"default\"\n",
    )
    .unwrap();
    set_retro_arch_cfg(
        &file,
        &vals(&[
            ("system_directory", "C:\\D\\bios"),
            ("savefile_directory", "C:\\D\\saves"),
        ]),
    )
    .await
    .unwrap();
    assert_eq!(
        read(&file),
        "video_driver = \"gl\"\nsystem_directory = \"C:\\D\\bios\"\nsavefile_directory = \"C:\\D\\saves\"\n"
    );
}

// --- readIniSection ---

#[tokio::test]
async fn returns_null_for_a_missing_file_or_section() {
    let (dir, file) = setup();
    assert_eq!(read_ini_section(&file, "Pad1", None).await.unwrap(), None);
    std::fs::write(dir.path().join("a.ini"), "[Main]\r\nA = 1\r\n").unwrap();
    assert_eq!(
        read_ini_section(dir.path().join("a.ini"), "Pad1", None)
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn returns_the_raw_body_of_the_first_matching_section_case_insensitively_without_separators()
{
    let (dir, _) = setup();
    let file = dir.path().join("a.ini");
    std::fs::write(
        &file,
        "\u{FEFF}[Main]\r\nA = 1\r\n\r\n[pad1]\r\n; comment\r\nUp = Keyboard/W\r\nUp = SDL-0/DPadUp\r\n\r\n\r\n[Pad2]\r\nType = None\r\n",
    )
    .unwrap();
    assert_eq!(
        read_ini_section(&file, "Pad1", None).await.unwrap(),
        Some(strings(&[
            "; comment",
            "Up = Keyboard/W",
            "Up = SDL-0/DPadUp"
        ]))
    );
    assert_eq!(
        read_ini_section(&file, "PAD2", None).await.unwrap(),
        Some(strings(&["Type = None"]))
    );
}

#[tokio::test]
async fn returns_an_empty_array_for_an_empty_section_and_handles_names_with_spaces_and_hash() {
    let (dir, _) = setup();
    let file = dir.path().join("a.ini");
    std::fs::write(
        &file,
        "[Empty]\n[gba.input-profile.XInput Controller #1]\nkeyA=0\n",
    )
    .unwrap();
    assert_eq!(
        read_ini_section(&file, "Empty", None).await.unwrap(),
        Some(Vec::new())
    );
    assert_eq!(
        read_ini_section(&file, "gba.input-profile.XInput Controller #1", None)
            .await
            .unwrap(),
        Some(strings(&["keyA=0"]))
    );
}

// --- replaceIniSection ---

#[tokio::test]
async fn creates_the_file_with_crlf_or_lf_when_asked() {
    let (dir, file) = setup();
    replace_ini_section(
        &file,
        "Pad1",
        &strings(&["Type = AnalogController", "Up = SDL-0/DPadUp"]),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        read(&file),
        "[Pad1]\r\nType = AnalogController\r\nUp = SDL-0/DPadUp\r\n"
    );
    let lf = dir.path().join("lf.ini");
    replace_ini_section(
        &lf,
        "GCPad1",
        &strings(&["Device = XInput/0/Gamepad"]),
        Some(ReplaceIniSectionOptions {
            eol: Some(IniEol::Lf),
            encoding: None,
        }),
    )
    .await
    .unwrap();
    assert_eq!(read(&lf), "[GCPad1]\nDevice = XInput/0/Gamepad\n");
}

#[tokio::test]
async fn replaces_only_the_body_of_the_first_matching_section_keeping_the_others_and_the_separators(
) {
    let (dir, _) = setup();
    let file = dir.path().join("a.ini");
    std::fs::write(
        &file,
        "[Main]\nA = 1\n\n[PAD1]\nUp = Keyboard/W\nDown = Keyboard/S\n\n[Pad2]\nType = None\n",
    )
    .unwrap();
    replace_ini_section(
        &file,
        "Pad1",
        &strings(&["Up = Keyboard/W", "Up = SDL-0/DPadUp"]),
        Some(ReplaceIniSectionOptions {
            eol: Some(IniEol::Crlf),
            encoding: None,
        }),
    )
    .await
    .unwrap();
    // The existing file keeps its LF line endings and the header its spelling.
    assert_eq!(
        read(&file),
        "[Main]\nA = 1\n\n[PAD1]\nUp = Keyboard/W\nUp = SDL-0/DPadUp\n\n[Pad2]\nType = None\n"
    );
}

#[tokio::test]
async fn appends_a_missing_section_after_a_blank_line_and_is_idempotent() {
    let (dir, _) = setup();
    let file = dir.path().join("a.ini");
    std::fs::write(&file, "[Main]\r\nA = 1\r\n").unwrap();
    let lines = strings(&["Type = DualShock2"]);
    replace_ini_section(&file, "Pad1", &lines, None)
        .await
        .unwrap();
    replace_ini_section(&file, "Pad1", &lines, None)
        .await
        .unwrap();
    assert_eq!(
        read(&file),
        "[Main]\r\nA = 1\r\n\r\n[Pad1]\r\nType = DualShock2\r\n"
    );
    let before = mtime(&file);
    tokio::time::sleep(Duration::from_millis(20)).await;
    replace_ini_section(&file, "Pad1", &lines, None)
        .await
        .unwrap();
    assert_eq!(mtime(&file), before);
}

#[tokio::test]
async fn replaces_the_last_section_of_a_file_without_a_final_line_break() {
    let (dir, _) = setup();
    let file = dir.path().join("a.ini");
    std::fs::write(&file, "[Main]\nA = 1\n[Pad1]\nOld = 1").unwrap();
    replace_ini_section(&file, "pad1", &strings(&["New = 2", "New = 3"]), None)
        .await
        .unwrap();
    assert_eq!(read(&file), "[Main]\nA = 1\n[Pad1]\nNew = 2\nNew = 3");
}

// --- encoding 'latin1' ---

/// An ANSI (Windows-1252) file: 'é' is the single byte 0xE9, '±' is 0xB1.
fn ansi() -> Vec<u8> {
    let mut bytes = b"[RomDirs]\r\n;Dir1=C:/Jeux/".to_vec();
    bytes.push(0xe9);
    bytes.extend_from_slice(b"t\r\n\r\n[Input]\r\nXInput=0\t;");
    bytes.push(0xb1);
    bytes.extend_from_slice(b"\r\n");
    bytes
}

fn latin1_string(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| char::from(b)).collect()
}

fn latin1_bytes(text: &str) -> Vec<u8> {
    text.chars().map(|c| (c as u32 & 0xFF) as u8).collect()
}

#[tokio::test]
async fn keeps_every_byte_of_an_ansi_file_through_set_ini_values_and_replace_ini_section() {
    let (dir, _) = setup();
    let file = dir.path().join("a.ini");
    std::fs::write(&file, ansi()).unwrap();
    set_ini_values(&file, "Input", &vals(&[("XInput", "1")]), tight_latin1())
        .await
        .unwrap();
    replace_ini_section(
        &file,
        "Extra",
        &strings(&["A=1"]),
        Some(ReplaceIniSectionOptions {
            eol: None,
            encoding: Some(TextEncoding::Latin1),
        }),
    )
    .await
    .unwrap();
    let bytes = std::fs::read(&file).unwrap();
    let expected = latin1_bytes(
        &(latin1_string(&ansi()).replacen("XInput=0\t;\u{00b1}", "XInput=1", 1)
            + "\r\n[Extra]\r\nA=1\r\n"),
    );
    assert_eq!(bytes, expected);
    assert!(bytes.contains(&0xe9));
    assert!(!contains_bytes(&bytes, &[0xc3, 0xa9]));
}

#[tokio::test]
async fn reads_ansi_bytes_one_to_one_and_leaves_an_unchanged_file_alone() {
    let (dir, _) = setup();
    let file = dir.path().join("a.ini");
    std::fs::write(&file, ansi()).unwrap();
    assert_eq!(
        read_ini_section(
            &file,
            "RomDirs",
            Some(ReadIniSectionOptions {
                encoding: Some(TextEncoding::Latin1)
            })
        )
        .await
        .unwrap(),
        Some(strings(&[";Dir1=C:/Jeux/\u{00e9}t"]))
    );
    set_ini_values(
        &file,
        "Input",
        &vals(&[("XInput", "0\t;\u{00b1}")]),
        tight_latin1(),
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), ansi());
}

#[tokio::test]
async fn is_what_corrupts_the_file_without_it_utf_8_replaces_the_byte() {
    let (dir, _) = setup();
    let file = dir.path().join("a.ini");
    std::fs::write(&file, ansi()).unwrap();
    set_ini_values(&file, "Input", &vals(&[("XInput", "1")]), tight())
        .await
        .unwrap();
    assert!(contains_bytes(
        &std::fs::read(&file).unwrap(),
        &[0xef, 0xbf, 0xbd]
    ));
}

// --- iniSectionOf ---

#[test]
fn reads_sections_of_text_already_read_like_read_ini_section() {
    let text = "\u{FEFF}[UI]\r\nA = 1\r\n\r\n[GameList]\r\nPaths = C:/x\r\nPaths = D:/y\r\n";
    assert_eq!(
        ini_section_of(text, "gamelist"),
        Some(strings(&["Paths = C:/x", "Paths = D:/y"]))
    );
    assert_eq!(ini_section_of(text, "UI"), Some(strings(&["A = 1"])));
    assert_eq!(ini_section_of(text, "Folders"), None);
    assert_eq!(ini_section_of("", "UI"), None);
}
