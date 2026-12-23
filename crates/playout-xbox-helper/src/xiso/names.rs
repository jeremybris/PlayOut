//! Host-safe names for extracted entries (XISOSharp's `XisoEntryNames` with `ExtractNamePolicy.Sanitize`):
//! the extractor and the check that follows it both map names through here, so they always agree.

use std::collections::HashSet;

/// A string as .NET's `StringComparer.OrdinalIgnoreCase` compares it: every character replaced by its
/// one-character upper case (a character whose upper case is several characters, like 'ß', stays as it is).
pub fn ordinal_ignore_case_key(text: &str) -> String {
    text.chars()
        .map(|c| {
            let mut upper = c.to_uppercase();
            match (upper.next(), upper.next()) {
                (Some(single), None) => single,
                _ => c,
            }
        })
        .collect()
}

/// The names already taken in one host folder, compared without regard to case on Windows (as the
/// original's set was: `OrdinalIgnoreCase` there, `Ordinal` elsewhere).
pub struct UsedNames(HashSet<String>);

impl UsedNames {
    pub fn new() -> Self {
        UsedNames(HashSet::new())
    }

    /// Takes the name; false when it is taken already.
    pub fn add(&mut self, name: &str) -> bool {
        if cfg!(windows) {
            self.0.insert(ordinal_ignore_case_key(name))
        } else {
            self.0.insert(name.to_string())
        }
    }
}

impl Default for UsedNames {
    fn default() -> Self {
        Self::new()
    }
}

/// The longest name a host file system takes.
const MAX_HOST_NAME: usize = 255;

const RESERVED_DOS_NAMES: [&str; 6] = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];

/// XISOSharp's `IsStructurallyInvalidEntryName`: a name no directory entry can carry - empty, or holding a
/// path separator. "." and ".." pass: the walkers skip those entries themselves.
pub fn is_structurally_invalid_entry_name(name: &str) -> bool {
    if name.is_empty() {
        return true;
    }
    if name == "." || name == ".." {
        return false;
    }
    name.contains(['/', '\\'])
}

/// XISOSharp's `IsInvalidEntryName`, the audit's test of a name: structurally invalid, or (on Windows) one
/// the host cannot keep as it is - a colon, a trailing dot or space, a device name. Other characters
/// Windows refuses (`* ? < > " |`, control characters) pass here; they are only replaced when extracting.
pub fn is_invalid_entry_name(name: &str) -> bool {
    if name.is_empty() || name.contains(['/', '\\']) {
        return true;
    }
    if name == "." || name == ".." {
        return false;
    }
    if cfg!(windows) {
        if name.contains(':') || name.ends_with(['.', ' ']) {
            return true;
        }
        if is_reserved_dos_name(name) {
            return true;
        }
    }
    false
}

fn is_reserved_dos_name(name: &str) -> bool {
    // The device is named by what stands before the first dot, trailing spaces aside.
    let stem = name.split('.').next().unwrap_or("").trim_end_matches(' ').to_ascii_uppercase();
    if RESERVED_DOS_NAMES.contains(&stem.as_str()) {
        return true;
    }
    let bytes = stem.as_bytes();
    bytes.len() == 4
        && (stem.starts_with("COM") || stem.starts_with("LPT"))
        && (b'1'..=b'9').contains(&bytes[3])
}

/// Replaces what a host file name cannot hold with `_`.
pub fn sanitize_entry_name(name: &str) -> String {
    let mut chars: Vec<char> = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | '\0' => '_',
            ':' | '<' | '>' | '"' | '|' | '?' | '*' if cfg!(windows) => '_',
            c if cfg!(windows) && (c as u32) < 0x20 => '_',
            c => c,
        })
        .collect();
    if cfg!(windows) {
        let current: String = chars.iter().collect();
        if is_reserved_dos_name(&current) {
            if let Some(first) = chars.first_mut() {
                *first = '_';
            }
        }
        // Windows drops trailing dots and spaces: keep the name's length and make them visible.
        let mut end = chars.len();
        while end > 0 && (chars[end - 1] == '.' || chars[end - 1] == ' ') {
            chars[end - 1] = '_';
            end -= 1;
        }
    }
    chars.into_iter().collect()
}

/// `name`, or `name~1`, `name~2`... (before the extension) when the folder already has it.
pub fn make_unique_extraction_name(name: &str, used: &mut UsedNames) -> String {
    if used.add(name) {
        return name.to_string();
    }
    let chars: Vec<char> = name.chars().collect();
    let dot = chars.iter().rposition(|&c| c == '.');
    let (stem, extension): (&[char], &[char]) = match dot {
        Some(dot) if dot > 0 && dot < chars.len() - 1 => (&chars[..dot], &chars[dot..]),
        _ => (&chars[..], &[]),
    };
    let mut index = 1u32;
    loop {
        let suffix = format!("~{index}");
        let room = MAX_HOST_NAME.saturating_sub(suffix.len() + extension.len()).max(1);
        let kept = stem.len().min(room);
        let candidate: String =
            stem[..kept].iter().chain(suffix.chars().collect::<Vec<_>>().iter()).chain(extension.iter()).collect();
        if used.add(&candidate) {
            return candidate;
        }
        index += 1;
    }
}

/// The host name an image entry is extracted under: sanitized, and unique within its folder.
pub fn resolve_extraction_name(name: &str, used: &mut UsedNames) -> String {
    let safe = if name.is_empty() || name == "." || name == ".." { "_".to_string() } else { sanitize_entry_name(name) };
    let safe = if safe.is_empty() { "_".to_string() } else { safe };
    make_unique_extraction_name(&safe, used)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_audit_flags_only_what_the_original_flagged() {
        assert!(is_invalid_entry_name(""));
        assert!(is_invalid_entry_name("a/txt"));
        assert!(!is_invalid_entry_name(".."));
        for kept in ["a*txt", "a?txt", "a<txt", "a|txt", "a\u{1}txt", " a.txt", "..a.t", "a\u{ff}txt"] {
            assert!(!is_invalid_entry_name(kept), "{kept:?}");
        }
        if cfg!(windows) {
            for flagged in ["a:txt", "a.tx.", "a.tx ", "CON.t", "aux  ", ".....", "lpt1", "ConOut$.log"] {
                assert!(is_invalid_entry_name(flagged), "{flagged:?}");
            }
            assert!(!is_invalid_entry_name("com0"));
            assert!(!is_invalid_entry_name("console"));
        }
    }

    #[test]
    fn ignore_case_keys_fold_one_character_at_a_time() {
        assert_eq!(ordinal_ignore_case_key("a\u{e9}.Txt"), "A\u{c9}.TXT");
        assert_eq!(ordinal_ignore_case_key("stra\u{df}e"), "STRA\u{df}E");
    }

    #[test]
    fn plain_names_are_kept() {
        let mut used = UsedNames::new();
        assert_eq!(resolve_extraction_name("default.xbe", &mut used), "default.xbe");
        assert_eq!(resolve_extraction_name("Media", &mut used), "Media");
    }

    #[test]
    fn collisions_get_a_counter_before_the_extension() {
        let mut used = UsedNames::new();
        assert_eq!(resolve_extraction_name("a.txt", &mut used), "a.txt");
        assert_eq!(resolve_extraction_name("A.TXT", &mut used), "A~1.TXT");
        assert_eq!(resolve_extraction_name("a.txt", &mut used), "a~2.txt");
        assert_eq!(resolve_extraction_name("noext", &mut used), "noext");
        assert_eq!(resolve_extraction_name("NOEXT", &mut used), "NOEXT~1");
    }

    #[test]
    fn unsafe_names_are_replaced() {
        let mut used = UsedNames::new();
        assert_eq!(resolve_extraction_name("..", &mut used), "_");
        assert_eq!(resolve_extraction_name("a/b", &mut used), "a_b");
        if cfg!(windows) {
            assert_eq!(resolve_extraction_name("what?.bin", &mut used), "what_.bin");
            assert_eq!(resolve_extraction_name("con.txt", &mut used), "_on.txt");
            assert_eq!(resolve_extraction_name("name. ", &mut used), "name__");
        }
    }
}
