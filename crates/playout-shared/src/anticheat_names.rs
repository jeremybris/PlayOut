//! Program names that belong to anti-cheat systems. The PC games' folder scan never picks or suggests them
//! (providers/manual), and the in-game overlay's gate (main/overlay/ingame/gate) refuses a game started through
//! one of them. Names only: folder contents are judged by the gate's own scan.

use std::sync::LazyLock;

use regex::Regex;

/// A pattern of the original's `/.../i`: case-insensitive for ASCII only (`-u`), as JS is without its `u` flag. The
/// `regex` crate's own default would also take U+017F (long s) for an "s" and U+212A (Kelvin sign) for a "k".
fn pattern(source: &str) -> Regex {
    // Every pattern of this file is a literal of the source: it always compiles.
    Regex::new(source).expect("a valid anti-cheat name pattern")
}

/// Anti-cheat services and installers: never a game's program.
pub static ANTICHEAT_NAME_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        pattern(r"(?i-u)anticheat"),
        pattern(r"(?i-u)battleye"),
        pattern(r"(?i-u)beservice"),
    ]
});

/// Programs that start a game under anti-cheat protection (bootstrappers), besides the names above.
pub static ANTICHEAT_BOOTSTRAP_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    let mut patterns: Vec<Regex> = ANTICHEAT_NAME_PATTERNS.clone();
    patterns.extend([
        pattern(r"(?i-u)^start_protected_game\.exe$"),
        pattern(r"(?i-u)_be\.exe$"),
        pattern(r"(?i-u)_eac\.exe$"),
        pattern(r"(?i-u)^eac_launcher\.exe$"),
        pattern(r"(?i-u)easyanticheat"),
    ]);
    patterns
});

/// The file name (no folder) of a program that starts a game under anti-cheat.
pub fn is_anti_cheat_launcher_name(file_name: &str) -> bool {
    // Both separators are ASCII, so the byte index after one is a character boundary.
    let start = file_name.rfind(['\\', '/']).map_or(0, |index| index + 1);
    let name = &file_name[start..];
    ANTICHEAT_BOOTSTRAP_PATTERNS
        .iter()
        .any(|p| p.is_match(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_a_bootstrapper_by_its_file_name_only() {
        assert!(is_anti_cheat_launcher_name("start_protected_game.exe"));
        assert!(is_anti_cheat_launcher_name(
            "C:\\Games\\Elden Ring\\Game\\START_PROTECTED_GAME.EXE"
        ));
        assert!(is_anti_cheat_launcher_name("D:/Games/DayZ/DayZ_BE.exe"));
        assert!(is_anti_cheat_launcher_name("EasyAntiCheat_Setup.exe"));
        assert!(!is_anti_cheat_launcher_name(
            "C:\\Games\\EasyAntiCheat\\game.exe"
        ));
        assert!(!is_anti_cheat_launcher_name("eldenring.exe"));
        // ASCII case only, as the original's `i` flag: a long s is not an "s".
        assert!(is_anti_cheat_launcher_name("BEService_x64.exe"));
        assert!(!is_anti_cheat_launcher_name("be\u{17F}ervice.exe"));
        assert_eq!(ANTICHEAT_NAME_PATTERNS.len(), 3);
        assert_eq!(ANTICHEAT_BOOTSTRAP_PATTERNS.len(), 8);
    }
}
