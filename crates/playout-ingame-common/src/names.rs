//! Case-insensitive matching of file base names against the anti-cheat lists. Port of C++ `common/names.h`
//! (a trailing `*` matches a prefix).

/// `text` in lower case (ASCII and the common Latin letters; enough for file names). Mirrors C++ `Lower` (`towlower`).
pub fn lower(text: &str) -> String {
    text.to_lowercase()
}

/// The part of `path` after its last backslash or slash. Mirrors C++ `BaseName`.
pub fn base_name(path: &str) -> &str {
    match path.rfind(['\\', '/']) {
        Some(cut) => &path[cut + 1..],
        None => path,
    }
}

/// Whether the lower-case base name `name` matches `pattern` (lower case): equal, or, for a pattern ending in `*`,
/// starting with the rest of it. Mirrors C++ `NameMatches`.
pub fn name_matches(name: &str, pattern: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix('*') {
        name.len() >= prefix.len() && &name[..prefix.len()] == prefix
    } else {
        name == pattern
    }
}

/// The first pattern of `list` that the base name `name` (any case) matches, or `None`. Mirrors C++ `FirstMatch`.
pub fn first_match<'a>(name: &str, list: &'a [&'a str]) -> Option<&'a str> {
    let lowered = lower(name);
    list.iter().copied().find(|pattern| name_matches(&lowered, pattern))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_name_takes_the_last_segment() {
        assert_eq!(base_name("C:\\dir\\file.sys"), "file.sys");
        assert_eq!(base_name("dir/file.sys"), "file.sys");
        assert_eq!(base_name("file.sys"), "file.sys");
    }

    #[test]
    fn name_matches_exact_and_prefix() {
        assert!(name_matches("vgk.sys", "vgk.sys"));
        assert!(!name_matches("vgk.sys", "vgk.sy"));
        assert!(name_matches("equ8_driver.sys", "equ8*"));
        assert!(!name_matches("equ.sys", "equ8*"));
    }

    #[test]
    fn first_match_is_case_insensitive() {
        let list = ["vgk.sys", "equ8*"];
        assert_eq!(first_match("VGK.SYS", &list), Some("vgk.sys"));
        assert_eq!(first_match("EQU8_abc", &list), Some("equ8*"));
        assert_eq!(first_match("other.sys", &list), None);
    }
}
