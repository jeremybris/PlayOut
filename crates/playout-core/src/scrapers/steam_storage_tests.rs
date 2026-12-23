use serde_json::{json, Value};

use super::steam_store::{parse_storage_requirement, steam_storage_requirement, SteamAppDetails};

const KB: f64 = 1024.0;
const MB: f64 = 1024.0 * KB;
const GB: f64 = 1024.0 * MB;
const TB: f64 = 1024.0 * GB;

/// A requirements block shaped like Steam's appdetails pc_requirements HTML.
fn steam_list(heading: &str, lines: &[(&str, &str)]) -> String {
    let items: String = lines
        .iter()
        .map(|(k, v)| format!("<li><strong>{k}:</strong> {v}<br></li>"))
        .collect();
    format!("<strong>{heading}:</strong><br><ul class=\"bb_ul\">{items}</ul>")
}

const BASE_LINES: [(&str, &str); 5] = [
    ("OS", "Windows 10 64-bit"),
    ("Processor", "Intel Core i5-4460"),
    ("Memory", "8 GB RAM"),
    ("Graphics", "NVIDIA GeForce GTX 960 4GB"),
    ("DirectX", "Version 11"),
];

/// The base lines followed by one more.
fn base_and(line: (&'static str, &'static str)) -> Vec<(&'static str, &'static str)> {
    BASE_LINES.into_iter().chain([line]).collect()
}

fn details(pc_requirements: Value) -> SteamAppDetails {
    serde_json::from_value(json!({ "pc_requirements": pc_requirements })).expect("app details")
}

fn parse(html: &str) -> Option<f64> {
    parse_storage_requirement(Some(html)).map(|bytes| bytes as f64)
}

/// One storage line in a "Minimum" list.
fn parse_line(label: &str, value: &str) -> Option<f64> {
    parse(&steam_list("Minimum", &[(label, value)]))
}

fn requirement(pc_requirements: Value) -> Option<f64> {
    steam_storage_requirement(&details(pc_requirements)).map(|bytes| bytes as f64)
}

// parseStorageRequirement

#[test]
fn reads_the_storage_line_of_a_steam_requirements_list() {
    let html = steam_list("Minimum", &base_and(("Storage", "8 GB available space")));
    assert_eq!(parse(&html), Some(8.0 * GB));
}

#[test]
fn understands_the_label_variants_stores_use() {
    assert_eq!(parse_line("Hard Drive", "500 MB"), Some(500.0 * MB));
    assert_eq!(parse_line("Hard Disk Space", "1,5 GB"), Some(1.5 * GB));
    assert_eq!(parse_line("HDD", "40GB"), Some(40.0 * GB));
    assert_eq!(parse_line("Disk Space", "700 KB"), Some(700.0 * KB));
    assert_eq!(
        parse("<li><strong>Free Space:</strong> 2 GB</li>"),
        Some(2.0 * GB)
    );
}

#[test]
fn reads_terabytes_and_fractional_sizes() {
    assert_eq!(parse_line("Storage", "1.2 TB"), Some((1.2 * TB).round()));
    assert_eq!(parse_line("Storage", "2.5 GB"), Some(2.5 * GB));
}

#[test]
fn treats_gib_and_mib_as_the_same_binary_units() {
    assert_eq!(parse_line("Storage", "10 GiB available"), Some(10.0 * GB));
    assert_eq!(parse_line("Storage", "300 MiB"), Some(300.0 * MB));
}

#[test]
fn ignores_other_lines_that_mention_a_size_ram_vram() {
    assert_eq!(parse(&steam_list("Minimum", &BASE_LINES)), None);
    assert_eq!(parse("Memory: 8 GB RAM<br>Graphics: 2 GB VRAM<br>"), None);
}

#[test]
fn picks_the_storage_line_even_when_ram_comes_first_on_plain_br_lines() {
    assert_eq!(
        parse("OS: Windows 7<br>Memory: 16 GB RAM<br>Hard Drive: 20 GB available space<br>"),
        Some(20.0 * GB)
    );
}

#[test]
fn handles_nbsp_between_number_and_unit() {
    assert_eq!(
        parse("<li><strong>Storage:</strong> 12&nbsp;GB</li>"),
        Some(12.0 * GB)
    );
}

#[test]
fn skips_a_storage_line_without_a_size() {
    assert_eq!(
        parse(&steam_list(
            "Minimum",
            &base_and(("Storage", "SSD required"))
        )),
        None
    );
    // ...and keeps looking at later lines that have one.
    assert_eq!(
        parse("<li>Storage: SSD recommended</li><li>Hard Drive: 30 GB available space</li>"),
        Some(30.0 * GB)
    );
}

#[test]
fn returns_undefined_for_empty_input() {
    assert_eq!(parse_storage_requirement(None), None);
    assert_eq!(parse(""), None);
    assert_eq!(parse("<ul></ul>"), None);
}

// Steam lists do use this form (e.g. "Storage: 1,000 MB available space").
#[test]
fn reads_a_thousands_separator_in_a_megabyte_figure() {
    assert_eq!(parse_line("Storage", "1,000 MB"), Some(1000.0 * MB));
    assert_eq!(
        parse_line("Storage", "1,200 MB available space"),
        Some(1200.0 * MB)
    );
    assert_eq!(parse_line("Storage", "12,500 MB"), Some(12500.0 * MB));
    assert_eq!(parse_line("Storage", "1,234,567 KB"), Some(1234567.0 * KB));
    assert_eq!(
        parse_line("Storage", "1,024.5 MB"),
        Some((1024.5 * MB).round())
    );
}

#[test]
fn still_reads_a_comma_before_one_two_or_four_digits_as_a_decimal_comma() {
    assert_eq!(parse_line("Storage", "1,5 GB"), Some(1.5 * GB));
    assert_eq!(parse_line("Storage", "2,25 GB"), Some(2.25 * GB));
    assert_eq!(parse_line("Storage", "1,2500 GB"), Some(1.25 * GB));
}

// steamStorageRequirement

fn minimum() -> String {
    steam_list("Minimum", &base_and(("Storage", "50 GB available space")))
}

#[test]
fn prefers_the_recommended_list() {
    let recommended = steam_list(
        "Recommended",
        &base_and(("Storage", "70 GB available space (SSD)")),
    );
    assert_eq!(
        requirement(json!({ "minimum": minimum(), "recommended": recommended })),
        Some(70.0 * GB)
    );
}

#[test]
fn falls_back_to_the_minimum_list() {
    assert_eq!(
        requirement(json!({ "minimum": minimum() })),
        Some(50.0 * GB)
    );
    let recommended = steam_list("Recommended", &BASE_LINES);
    assert_eq!(
        requirement(json!({ "minimum": minimum(), "recommended": recommended })),
        Some(50.0 * GB)
    );
}

#[test]
fn is_undefined_when_steam_has_no_requirements() {
    assert_eq!(requirement(json!([])), None);
    assert_eq!(steam_storage_requirement(&SteamAppDetails::default()), None);
    assert_eq!(requirement(json!({})), None);
    assert_eq!(
        requirement(json!({ "minimum": steam_list("Minimum", &BASE_LINES) })),
        None
    );
}
