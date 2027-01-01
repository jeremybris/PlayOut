//! An ES-DE command template expanded for one game into a spawnable `{ file, args }` (port of
//! `src/main/emulation/launch-command.ts`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::FutureExt;
use playout_shared::emulators::{
    effective_emulator_command, EffectiveEmulatorCommandOptions, EmulatorChoiceOrigin,
};
use playout_shared::translate_vars;
use playout_shared::types::{
    EmulatorCommand, EmulatorStatus, Game, LaunchError, LaunchErrorKind, LaunchSpec, Settings,
    SystemDefinition,
};
use regex::{Captures, NoExpand, Regex};

use super::find_rules::{process_env, search_path, CoreResolution, EmulatorResolver};
use super::rom_scanner::rom_game_folder;
use super::systems::emulator_ids_in_command;
use super::types::{LaunchResolution, ResolvedLaunch};
use crate::host::host;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::util::fs::{ensure_dir, is_file, stat_safe};
use crate::util::paths::{known_folders, lexical_normalize, resolve};

/// The two methods of the emulator resolver a launch needs (TS `Pick<EmulatorResolver, 'resolveEmulator' |
/// 'resolveCore'>`): the seam the tests fake.
#[async_trait]
pub trait LaunchEmulatorResolver: Send + Sync {
    /// Resolve one emulator by its %EMULATOR_X% name.
    async fn resolve_emulator(&self, id: &str) -> EmulatorStatus;
    /// Locate `%CORE_X%\file`.
    async fn resolve_core(&self, core_id: &str, file: &str) -> CoreResolution;
}

#[async_trait]
impl LaunchEmulatorResolver for EmulatorResolver {
    async fn resolve_emulator(&self, id: &str) -> EmulatorStatus {
        EmulatorResolver::resolve_emulator(self, id).await
    }

    async fn resolve_core(&self, core_id: &str, file: &str) -> CoreResolution {
        EmulatorResolver::resolve_core(self, core_id, file).await
    }
}

pub struct LaunchCommandDeps {
    pub resolver: Arc<dyn LaunchEmulatorResolver>,
    pub get_settings: Arc<dyn Fn() -> Settings + Send + Sync>,
    /// Directory of the PlayOut executable (%ESPATH%).
    pub exe_dir: PathBuf,
    pub log: Logger,
    /// The environment the PATH search reads (default: the process's own).
    pub env: Option<HashMap<String, String>>,
    /// Read a Windows shortcut (.lnk) for %RPCS3_AUTO%; fails when the file is not a readable shortcut. Defaults to
    /// the host's `read_shortcut_link` on Windows ([`read_shortcut_with_electron`]).
    pub read_shortcut: Option<ReadShortcut>,
}

/// What a Windows shortcut points at (Electron's shell.readShortcutLink).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShortcutLink {
    pub target: String,
    /// The shortcut's raw argument string, as shown in its properties dialog.
    pub args: Option<String>,
    pub cwd: Option<String>,
}

pub type ReadShortcut =
    Arc<dyn Fn(&Path) -> BoxFuture<'static, anyhow::Result<ShortcutLink>> + Send + Sync>;

/// Electron's shell.readShortcutLink (here the host's `read_shortcut_link`); Windows only.
pub async fn read_shortcut_with_electron(file: &Path) -> anyhow::Result<ShortcutLink> {
    if !cfg!(windows) {
        anyhow::bail!(t_main("mainEmulation.launch.shortcutsWindowsOnly", None));
    }
    let host = host();
    let file = file.to_path_buf();
    let link = crate::host::os::run_blocking(move || host.read_shortcut_link(&file)).await??;
    Ok(ShortcutLink {
        target: link.target,
        args: link.args,
        cwd: link.cwd,
    })
}

/// [`read_shortcut_with_electron`] as a [`ReadShortcut`].
fn default_read_shortcut() -> ReadShortcut {
    Arc::new(|file: &Path| {
        let file = file.to_path_buf();
        async move { read_shortcut_with_electron(&file).await }.boxed()
    })
}

const FLAG_RUN_IN_BACKGROUND: &str = "%RUNINBACKGROUND%";
const FLAG_HIDE_WINDOW: &str = "%HIDEWINDOW%";
const FLAG_ESCAPE_SPECIALS: &str = "%ESCAPESPECIALS%";
const FLAG_ENABLE_SHORTCUTS: &str = "%ENABLESHORTCUTS%";
const MAX_INJECT_BYTES: u64 = 4096;
const RPCS3_AUTO: &str = "%RPCS3_AUTO%";
/// Files Windows itself starts: what such a command can launch when the system has no emulator.
const SHELL_FILES: [&str; 5] = [".lnk", ".url", ".bat", ".cmd", ".exe"];

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid pattern")
}

/// ES-DE's "open the file with Windows" command (`%EMULATOR_OS-SHELL% /C %ROM%`, the Shortcut ones).
static OPENS_WITH_WINDOWS: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)%EMULATOR_OS-SHELL%\s+/C\s+%ROM%"));
/// A PS3 title id: four letters and five digits (BLUS30443, NPUB30024).
static PS3_SERIAL: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^[A-Z]{4}[0-9]{5}$"));
static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)PLACEHOLDER"));
static PRECOMMAND: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^%PRECOMMAND_[^%]+%$"));
static POSTCOMMAND: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^%POSTCOMMAND(_[^%]+)?%$"));
static FILEINJECT_ALONE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^%FILEINJECT%$"));
static EMULATOR_TOKEN: LazyLock<Regex> = LazyLock::new(|| re(r"^%EMULATOR_[^%]+%$"));
static EMULATOR_IN_TOKEN: LazyLock<Regex> = LazyLock::new(|| re(r"%EMULATOR_([^%]+)%"));
static CORE_IN_TOKEN: LazyLock<Regex> = LazyLock::new(|| re(r"^(.*?)%CORE_([^%]+)%[\\/]?(.*)$"));
static STARTDIR: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^%STARTDIR%="));
static INJECT: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^(.*?)%(?:FILE)?INJECT%=(.+)$"));
static LEFTOVER: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)%[A-Z0-9_()-]+%"));
static SIMPLE_PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| re(r"%[A-Z]+%"));
static ESPATH: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)%ESPATH%"));
static TRAILING_SEPARATORS: LazyLock<Regex> = LazyLock::new(|| re(r"[\\/]+$"));

// --- Node's `path` and string rules, on text (the command is built from path text) ---------------------------------

/// What JS `/\s/` matches.
pub(crate) fn is_js_whitespace(ch: char) -> bool {
    matches!(
        ch,
        '\t' | '\n' | '\u{000B}' | '\u{000C}' | '\r' | ' ' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// JS `String.prototype.trim`.
pub(crate) fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_whitespace)
}

fn text_of(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

/// Node's `basename(p)`.
fn basename(p: &str) -> String {
    Path::new(p)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Node's `dirname(p)`: `.` for a bare name, a root for a root.
fn dirname(p: &str) -> String {
    match Path::new(p).parent() {
        Some(parent) if parent.as_os_str().is_empty() => ".".to_string(),
        Some(parent) => text_of(parent),
        None => p.to_string(),
    }
}

/// Node's `extname(p)`: from the last dot of the name, `''` when there is none or the name starts with it.
fn extname(p: &str) -> String {
    let name = basename(p);
    if name == ".." {
        return String::new();
    }
    match name.rfind('.') {
        Some(dot) if dot > 0 => name[dot..].to_string(),
        _ => String::new(),
    }
}

/// Node's `normalize(p)`.
fn normalize(p: &str) -> String {
    text_of(lexical_normalize(p))
}

/// Node's `join(a, b)`.
fn join(a: &str, b: &str) -> String {
    text_of(lexical_normalize(Path::new(a).join(b)))
}

/// Node's `isAbsolute(p)`: on Windows a path that starts at a root (`\x`, `/x`) or at a drive's root (`C:\x`).
fn is_absolute(p: &str) -> bool {
    let bytes = p.as_bytes();
    if cfg!(windows) {
        let is_sep = |b: u8| b == b'\\' || b == b'/';
        match bytes.first() {
            None => false,
            Some(&first) if is_sep(first) => true,
            Some(first) => {
                first.is_ascii_alphabetic()
                    && bytes.get(1) == Some(&b':')
                    && bytes.get(2).is_some_and(|b| is_sep(*b))
            }
        }
    } else {
        bytes.first() == Some(&b'/')
    }
}

/// Node's `resolve(base, p)`.
fn resolve_from(base: &str, p: &str) -> String {
    text_of(resolve(Path::new(base).join(p)))
}

/// JS `text.length` (UTF-16 units).
fn js_length(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Split an ES-DE command template into words with the Win32 argv rules that CreateProcessW applies to ES-DE's
/// expanded command line: whitespace separates words, double quotes group them (and are removed), and backslashes
/// are literal unless they precede a quote (2n backslashes + quote = n backslashes and a quote toggle, 2n+1
/// backslashes + quote = n backslashes and a literal quote). A backslash before a space is NOT an escape, because
/// Windows paths end in backslashes (`-mmc=.\ %ROM%`, `%GAMEDIR%\;`).
pub fn tokenize(command: &str) -> Vec<String> {
    let chars: Vec<char> = command.chars().collect();
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut has_token = false;
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' {
            let mut count = 0;
            while chars.get(i + count) == Some(&'\\') {
                count += 1;
            }
            if chars.get(i + count) == Some(&'"') {
                current.push_str(&"\\".repeat(count / 2));
                has_token = true;
                if count % 2 == 1 {
                    current.push('"');
                } else {
                    in_quotes = !in_quotes;
                }
                i += count + 1;
                continue;
            }
            current.push_str(&"\\".repeat(count));
            has_token = true;
            i += count;
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
            has_token = true;
            i += 1;
            continue;
        }
        if !in_quotes && is_js_whitespace(ch) {
            if has_token {
                tokens.push(std::mem::take(&mut current));
                has_token = false;
            }
            i += 1;
            continue;
        }
        current.push(ch);
        has_token = true;
        i += 1;
    }
    if has_token {
        tokens.push(current);
    }
    tokens
}

/// Pick the command to run: the explicitly requested emulator, then the game's own choice, then the scan's choice
/// for the ROM (launch.emulatorId), then the preferred emulator for the system, then the system's default (first)
/// command. Ids and ES-DE labels are both accepted, also those of commands a merged command replaced (aliases).
pub fn select_command(
    system: &SystemDefinition,
    game: &Game,
    requested: Option<&str>,
    settings: &Settings,
    log: Option<&Logger>,
) -> anyhow::Result<EmulatorCommand> {
    // The scan's pick for this kind of ROM comes before the preferred emulator: a PS4 game folder runs through
    // shadPS4's eboot.bin command, which the system's default shortcut command and a serial-based preference cannot
    // take.
    let origin_text = |origin: EmulatorChoiceOrigin| -> String {
        match origin {
            EmulatorChoiceOrigin::Request => "launch option".to_string(),
            EmulatorChoiceOrigin::Game => format!("game {}", game.id),
            EmulatorChoiceOrigin::Scan => format!("scan of {}", game.id),
            EmulatorChoiceOrigin::Preferred => "settings.emulators.preferred".to_string(),
        }
    };
    let command = effective_emulator_command(
        system,
        game,
        Some(&settings.emulators.preferred),
        EffectiveEmulatorCommandOptions {
            requested: requested.map(str::to_string),
            on_unknown: Some(Box::new(|name: &str, origin: EmulatorChoiceOrigin| {
                if let Some(log) = log {
                    log.warn(format!(
                        "{} names unknown emulator '{name}' for {}; falling back",
                        origin_text(origin),
                        system.id
                    ));
                }
            })),
        },
    );
    command.ok_or_else(|| anyhow::anyhow!("{} has no launch command", system.id))
}

/// Whether a launch of this game (no emulator requested) runs `emulator_id` (a %EMULATOR_X% name such as 'PCSX2'):
/// the command select_command picks names that emulator.
///
/// PORT-NOTE: a system without any command made the TS throw; here it is `false` (no command runs the emulator).
pub fn launches_with(
    system: &SystemDefinition,
    game: &Game,
    settings: &Settings,
    emulator_id: &str,
) -> bool {
    select_command(system, game, None, settings, None).is_ok_and(|command| {
        emulator_ids_in_command(&command.command)
            .iter()
            .any(|id| id == emulator_id)
    })
}

fn fail(error: LaunchError) -> LaunchResolution {
    Err(error)
}

fn failed(message: String) -> LaunchResolution {
    fail(LaunchError {
        kind: LaunchErrorKind::Failed,
        message,
        emulator_id: None,
        core_file: None,
    })
}

fn describe_search(searched: &[String]) -> String {
    const LIMIT: usize = 12;
    if searched.is_empty() {
        return String::new();
    }
    let shown = &searched[..searched.len().min(LIMIT)];
    let more = if searched.len() > shown.len() {
        format!(
            "\n{}",
            t_main(
                "mainEmulation.launch.searchedMore",
                Some(&translate_vars! { "count" => searched.len() - shown.len() })
            )
        )
    } else {
        String::new()
    };
    format!(
        "\n{}\n{}{more}",
        t_main("mainEmulation.launch.lookedIn", None),
        shown.join("\n")
    )
}

fn stem_of(name: &str) -> &str {
    match name.rfind('.') {
        Some(dot) if dot > 0 => &name[..dot],
        _ => name,
    }
}

/// Strip a trailing path separator (but keep "C:\").
fn trim_separator(p: &str) -> String {
    if js_length(p) > 3 {
        TRAILING_SEPARATORS.replace(p, "").into_owned()
    } else {
        p.to_string()
    }
}

/// ES-DE's %ESCAPESPECIALS% rule (docs/research/esde-systems.md §4.2): prefix each of `^ & ( ) = ; ,` (in that
/// order) with `^`, and when any was found also turn every space into `^ `. The result is meant for cmd.exe, which
/// re-parses `/C <command>` as a command line: without the carets `ROMs\steam\Ratchet & Clank.url` runs `Ratchet`
/// and `Clank.url` as two commands. The argv quoting only adds the outer `"…"` for paths with spaces, which cmd
/// strips again before honouring the carets, so the resulting command line is exactly the one ES-DE builds.
pub fn escape_cmd_specials(path: &str) -> String {
    let mut out = path.to_string();
    for c in ['^', '&', '(', ')', '=', ';', ','] {
        out = out.replace(c, &format!("^{c}"));
    }
    if out == path {
        path.to_string()
    } else {
        out.replace(' ', "^ ")
    }
}

/// The values the placeholders of one launch stand for (the TS closure `substitute`).
struct Substitution<'a> {
    user_profile: String,
    emulator_paths: &'a HashMap<String, String>,
    simple: HashMap<&'static str, String>,
}

impl Substitution<'_> {
    fn apply(&self, token: &str) -> String {
        let out = match token.strip_prefix('~') {
            Some(rest) => format!("{}{rest}", self.user_profile),
            None => token.to_string(),
        };
        let out = EMULATOR_IN_TOKEN.replace_all(&out, |caps: &Captures<'_>| {
            self.emulator_paths
                .get(&caps[1])
                .cloned()
                .unwrap_or_else(|| caps[0].to_string())
        });
        SIMPLE_PLACEHOLDER
            .replace_all(&out, |caps: &Captures<'_>| {
                self.simple
                    .get(&caps[0])
                    .cloned()
                    .unwrap_or_else(|| caps[0].to_string())
            })
            .into_owned()
    }
}

/// Expand the system's command template for one game into a spawnable { file, args } (never a shell string).
/// Placeholder semantics follow docs/research/esde-systems.md §4; values are substituted raw because the launcher
/// passes an argv array and quotes it. The one exception is %ESCAPESPECIALS% (the `%EMULATOR_OS-SHELL% /C %ROM%`
/// systems: steam, epic, windows, desktop, kodi, ports, ...): cmd.exe parses %ROM% as a command line, so the ROM path
/// is caret-escaped the way ES-DE does it (see escape_cmd_specials).
///
/// `Err` only where the TS threw (a system without any command, an inject file that cannot be read); everything a
/// launch reports to the user is the inner `LaunchResolution`.
pub async fn resolve_launch_command(
    game: &Game,
    system: &SystemDefinition,
    requested_emulator: Option<&str>,
    deps: &LaunchCommandDeps,
) -> anyhow::Result<LaunchResolution> {
    let log = &deps.log;
    let env: HashMap<String, String> = deps.env.clone().unwrap_or_else(process_env);
    let settings = (deps.get_settings)();
    let folders = known_folders();
    let exe_dir = text_of(&deps.exe_dir);

    let rom_path: Option<String> = game.rom_path.clone().or_else(|| match &game.launch {
        LaunchSpec::Emulator { rom_path, .. } => Some(rom_path.clone()),
        _ => None,
    });
    let Some(rom_path) = rom_path.filter(|p| !p.is_empty()) else {
        return Ok(failed(t_main(
            "mainEmulation.launch.noRomPath",
            Some(&translate_vars! { "title" => &game.title }),
        )));
    };
    let Some(rom_stat) = stat_safe(&rom_path).await else {
        return Ok(fail(LaunchError {
            kind: LaunchErrorKind::FileMissing,
            message: t_main(
                "mainEmulation.launch.romNotFound",
                Some(&translate_vars! { "path" => &rom_path }),
            ),
            emulator_id: None,
            core_file: None,
        }));
    };

    let command = select_command(system, game, requested_emulator, &settings, Some(log))?;
    if PLACEHOLDER.is_match(&command.command) {
        return Ok(failed(t_main(
            "mainEmulation.launch.placeholderSystem",
            Some(&translate_vars! { "system" => &system.name }),
        )));
    }
    if !rom_stat.is_dir()
        && system
            .emulators
            .iter()
            .all(|e| OPENS_WITH_WINDOWS.is_match(&e.command))
        && !SHELL_FILES.contains(&extname(&rom_path).to_lowercase().as_str())
    {
        // A system with no emulator (Nintendo Switch 2, PlayStation 5): only shortcuts and scripts start; a game
        // file would only bring up Windows' "How do you want to open this file?". A dumped game folder (a PS5
        // game's eboot.bin) is named by its folder, and a shortcut goes beside that folder (inside it, it is not
        // listed).
        let folder_game = rom_game_folder(&rom_path, game);
        let what = match &folder_game {
            Some(folder) => basename(folder),
            None => basename(&rom_path),
        };
        let key = if folder_game.is_some() {
            "mainEmulation.launch.noEmulatorFolder"
        } else {
            "mainEmulation.launch.noEmulatorFile"
        };
        return Ok(failed(t_main(
            key,
            Some(&translate_vars! { "system" => &system.name, "game" => what }),
        )));
    }

    // Paths. A directory-as-file whose name is repeated inside (Game.m3u\Game.m3u) launches that inner file; ES-DE
    // then cuts %BASENAME% at the first dot.
    let is_directory = rom_stat.is_dir();
    let rom_name = basename(&rom_path);
    let mut launch_path = normalize(&rom_path);
    let mut base_name = if is_directory {
        rom_name.clone()
    } else {
        stem_of(&rom_name).to_string()
    };
    if is_directory {
        let inner = join(&rom_path, &rom_name);
        if is_file(&inner).await {
            launch_path = inner;
            base_name = rom_name.split('.').next().unwrap_or_default().to_string();
        }
    }
    let file_name = format!("{base_name}{}", extname(&launch_path));
    let game_dir = dirname(&launch_path);
    let entry_dir = if is_directory {
        normalize(&rom_path)
    } else {
        dirname(&rom_path)
    };
    let roms_root = trim_separator(
        &settings
            .library
            .roms_root
            .clone()
            .or_else(|| roms_root_from_external_id(game, &rom_path))
            .unwrap_or_else(|| dirname(&game_dir)),
    );

    let mut tokens = tokenize(&command.command);

    // 1. Flags.
    let run_in_background = tokens.iter().any(|t| t == FLAG_RUN_IN_BACKGROUND);
    let hide_window = tokens.iter().any(|t| t == FLAG_HIDE_WINDOW);
    let escape_specials = tokens.iter().any(|t| t == FLAG_ESCAPE_SPECIALS);
    // %ESCAPESPECIALS% applies to %ROM% only (ES-DE §4.3 step 10); %ROMRAW% and %GAMEDIR% stay raw.
    // The carets are cmd.exe's; on Linux the ROM path is one argv entry of `bash <file>` and needs no escaping.
    let escaped_rom = if escape_specials && cfg!(windows) {
        escape_cmd_specials(&launch_path)
    } else {
        launch_path.clone()
    };
    if escaped_rom != launch_path {
        log.debug(format!(
            "{FLAG_ESCAPE_SPECIALS}: %ROM% passed to the command shell as {escaped_rom}"
        ));
    }
    tokens.retain(|t| {
        t != FLAG_RUN_IN_BACKGROUND && t != FLAG_HIDE_WINDOW && t != FLAG_ESCAPE_SPECIALS
    });
    if tokens.iter().any(|t| t == FLAG_ENABLE_SHORTCUTS) {
        // Linux: the placeholder belongs there (it lets ES-DE read .desktop files); PlayOut runs scripts only.
        if cfg!(windows) {
            log.warn(format!(
                "{FLAG_ENABLE_SHORTCUTS} is a Unix/macOS placeholder and was dropped from the {} command",
                system.id
            ));
        }
        tokens.retain(|t| t != FLAG_ENABLE_SHORTCUTS);
    }
    let dropped: Vec<String> = tokens
        .iter()
        .filter(|t| PRECOMMAND.is_match(t) || POSTCOMMAND.is_match(t))
        .cloned()
        .collect();
    if !dropped.is_empty() {
        log.warn(format!(
            "unsupported placeholder(s) dropped from the {} command: {}",
            system.id,
            dropped.join(" ")
        ));
        tokens.retain(|t| !dropped.contains(t));
    }
    tokens.retain(|t| !FILEINJECT_ALONE.is_match(t));

    // 2. Emulator binary (%EMULATOR_X% through the find rules, else the first word searched on PATH).
    let mut emulator_paths: HashMap<String, String> = HashMap::new();
    let mut file: Option<String> = None;
    let mut emulator_id: Option<String> = None;
    let emulator_index = match tokens.iter().position(|t| EMULATOR_TOKEN.is_match(t)) {
        Some(index) => index,
        None => {
            let Some(first) = tokens.first().filter(|t| !t.is_empty()).cloned() else {
                return Ok(failed(t_main(
                    "mainEmulation.launch.commandEmpty",
                    Some(&translate_vars! { "system" => &system.name }),
                )));
            };
            let mut searched: Vec<String> = Vec::new();
            let Some(found) =
                find_bare_executable(&first, &deps.exe_dir, &env, &mut searched).await
            else {
                return Ok(fail(LaunchError {
                    kind: LaunchErrorKind::EmulatorMissing,
                    message: t_main(
                        "mainEmulation.launch.emulatorNotFound",
                        Some(&translate_vars! {
                            "emulator" => &first,
                            "searched" => describe_search(&searched),
                        }),
                    ),
                    emulator_id: Some(first),
                    core_file: None,
                }));
            };
            file = Some(found);
            0
        }
    };
    for token in &tokens {
        let Some(id) = EMULATOR_IN_TOKEN
            .captures(token)
            .map(|caps| caps[1].to_string())
        else {
            continue;
        };
        if emulator_paths.contains_key(&id) {
            continue;
        }
        let status = deps.resolver.resolve_emulator(&id).await;
        let Some(path) = status.path.clone().filter(|p| !p.is_empty()) else {
            return Ok(fail(LaunchError {
                kind: LaunchErrorKind::EmulatorMissing,
                message: t_main(
                    "mainEmulation.launch.emulatorMissing",
                    Some(&translate_vars! {
                        "name" => &status.name,
                        "id" => &id,
                        "searched" => describe_search(&status.searched_paths),
                    }),
                ),
                emulator_id: Some(id),
                core_file: None,
            }));
        };
        emulator_paths.insert(id, path);
    }
    if file.is_none() {
        let id = EMULATOR_IN_TOKEN
            .captures(&tokens[emulator_index])
            .map(|caps| caps[1].to_string())
            .unwrap_or_default();
        file = emulator_paths.get(&id).cloned();
        if file.is_some() {
            emulator_id = Some(id);
        }
    }
    let Some(file) = file.filter(|f| !f.is_empty()) else {
        return Ok(failed(t_main(
            "mainEmulation.launch.noExecutable",
            Some(&translate_vars! { "system" => &system.name }),
        )));
    };
    let emu_dir = dirname(&file);
    // The executable token leaves the argument list now, before %STARTDIR% / %INJECT% move the other tokens around.
    tokens.remove(emulator_index);

    // 3. Cores (%CORE_X%\file).
    for token in tokens.iter_mut() {
        let Some((prefix, core_id, core_file)) = CORE_IN_TOKEN.captures(token).map(|caps| {
            (
                caps[1].to_string(),
                caps[2].to_string(),
                caps[3].to_string(),
            )
        }) else {
            continue;
        };
        let core = deps.resolver.resolve_core(&core_id, &core_file).await;
        let Some(path) = core.path.as_ref().map(text_of).filter(|p| !p.is_empty()) else {
            return Ok(fail(LaunchError {
                kind: LaunchErrorKind::CoreMissing,
                message: t_main(
                    "mainEmulation.launch.coreNotFound",
                    Some(&translate_vars! {
                        "core" => &core_id,
                        "file" => &core.core_file,
                        "searched" => describe_search(&core.searched_paths),
                    }),
                ),
                emulator_id: Some(core_id),
                core_file: Some(core.core_file.clone()),
            }));
        };
        *token = format!("{prefix}{path}");
    }

    let substitution = Substitution {
        user_profile: text_of(&folders.user_profile),
        emulator_paths: &emulator_paths,
        simple: HashMap::from([
            ("%ROM%", escaped_rom.clone()),
            ("%ROMRAW%", launch_path.clone()),
            ("%ROMPATH%", roms_root),
            ("%BASENAME%", base_name),
            ("%FILENAME%", file_name),
            ("%GAMEDIR%", game_dir.clone()),
            ("%GAMEDIRRAW%", game_dir.clone()),
            ("%GAMEENTRYDIR%", entry_dir),
            ("%EMUDIR%", emu_dir.clone()),
            ("%EMUPATH%", emu_dir),
            ("%ESPATH%", exe_dir),
        ]),
    };

    // 4. %STARTDIR%=<dir>.
    let mut cwd: Option<String> = None;
    if let Some(start_index) = tokens.iter().position(|t| STARTDIR.is_match(t)) {
        let token = tokens.remove(start_index);
        let value = &token["%STARTDIR%=".len()..];
        let expanded = substitution.apply(value);
        if !expanded.is_empty() {
            let folder = normalize(&if cfg!(windows) {
                expanded.replace('/', "\\")
            } else {
                expanded
            });
            if let Err(err) = ensure_dir(&folder).await {
                return Ok(failed(t_main(
                    "mainEmulation.launch.startDirFailed",
                    Some(&translate_vars! { "folder" => &folder, "error" => err.to_string() }),
                )));
            }
            cwd = Some(folder);
        }
    }

    // 5. %INJECT%=<file> (repeatable): the file's content replaces the placeholder where it stands, which may be in
    // the middle of a word (`-id=%INJECT%=%BASENAME%.3dsen`); the file name runs to the end of the word. PlayOut
    // reads the file itself, so a %ROM% in its name is the real path, never the caret-escaped one %ESCAPESPECIALS%
    // gives cmd.
    let mut i = 0;
    while i < tokens.len() {
        let Some((prefix, name)) = INJECT
            .captures(&tokens[i])
            .map(|caps| (caps[1].to_string(), caps[2].to_string()))
        else {
            i += 1;
            continue;
        };
        let spec = substitution.apply(&name.replace("%ROM%", "%ROMRAW%"));
        let injected = read_inject_file(&spec, &game_dir, log).await?;
        let replacement = tokenize(&format!("{prefix}{injected}"));
        let count = replacement.len();
        tokens.splice(i..=i, replacement);
        i += count;
    }

    // 5b. %RPCS3_AUTO%: what RPCS3 boots for this game (a folder, a serial, or a file), decided per ROM.
    let mut rpcs3_auto: Option<String> = None;
    if tokens.iter().any(|t| t == RPCS3_AUTO) {
        let target = rpcs3_target(
            &launch_path,
            is_directory && launch_path == normalize(&rom_path),
            deps.read_shortcut.clone(),
        )
        .await;
        match target {
            Rpcs3Target::Failed { message } => return Ok(failed(message)),
            Rpcs3Target::Ok { value, reason } => {
                log.info(format!("{RPCS3_AUTO} for {}: {reason} -> {value}", game.id));
                rpcs3_auto = Some(value);
            }
        }
    }

    // 6. Everything else.
    let args: Vec<String> = tokens
        .iter()
        .map(|t| match &rpcs3_auto {
            Some(auto) if t == RPCS3_AUTO => auto.clone(),
            _ => substitution.apply(t),
        })
        .collect();
    for token in &args {
        if rpcs3_auto.as_ref() == Some(token) {
            continue;
        }
        if let Some(leftover) = LEFTOVER.find(token) {
            log.warn(format!(
                "unknown placeholder {} left as-is in the {} command",
                leftover.as_str(),
                system.id
            ));
        }
    }

    let shown_args: Vec<String> = args
        .iter()
        .map(|a| {
            if a.contains(' ') {
                format!("\"{a}\"")
            } else {
                a.clone()
            }
        })
        .collect();
    log.info(format!(
        "launch {} via {}: {file} {}",
        game.id,
        command.label,
        shown_args.join(" ")
    ));
    Ok(Ok(ResolvedLaunch {
        file,
        args,
        cwd,
        run_in_background,
        hide_window,
        emulator_id,
    }))
}

fn expand_simple(token: &str, espath: &str, home: &str) -> String {
    let out = match token.strip_prefix('~') {
        Some(rest) => format!("{home}{rest}"),
        None => token.to_string(),
    };
    // PORT-NOTE: the folder goes in as it is; the TS replace() read a `$&` or `$1` in its name as a pattern.
    ESPATH.replace_all(&out, NoExpand(espath)).into_owned()
}

/// The executable of a command without %EMULATOR_X%, from its first word: an absolute path that is a file, else the
/// name searched in PlayOut's folder and on PATH. None when it is not found; every place looked in goes to
/// `searched`.
async fn find_bare_executable(
    first: &str,
    exe_dir: &Path,
    env: &HashMap<String, String>,
    searched: &mut Vec<String>,
) -> Option<String> {
    let expanded = expand_simple(
        first,
        &text_of(exe_dir),
        &text_of(known_folders().user_profile),
    );
    if !is_absolute(&expanded) {
        return search_path(
            &expanded,
            env,
            Some(&[exe_dir.to_path_buf()]),
            Some(searched),
        )
        .await
        .map(text_of);
    }
    searched.push(expanded.clone());
    if is_file(&expanded).await {
        Some(expanded)
    } else {
        None
    }
}

/// The words resolve_launch_command takes out of a command before it looks for the executable.
const NOT_AN_EXECUTABLE: [&str; 5] = [
    FLAG_RUN_IN_BACKGROUND,
    FLAG_HIDE_WINDOW,
    FLAG_ESCAPE_SPECIALS,
    FLAG_ENABLE_SHORTCUTS,
    "%FILEINJECT%",
];

/// Whether a command that names no %EMULATOR_X% can start: resolve_launch_command runs its first word, a program in
/// PlayOut's folder or on PATH (or an absolute path), so the command is available when that program is found. Never
/// for ES-DE's PLACEHOLDER commands (systems without a Windows launch command), which resolve_launch_command
/// refuses.
pub async fn bare_command_available(
    command: &str,
    exe_dir: &Path,
    env: Option<&HashMap<String, String>>,
) -> bool {
    if PLACEHOLDER.is_match(command) {
        return false;
    }
    let first = tokenize(command).into_iter().find(|t| {
        !NOT_AN_EXECUTABLE.contains(&t.to_uppercase().as_str())
            && !PRECOMMAND.is_match(t)
            && !POSTCOMMAND.is_match(t)
    });
    let Some(first) = first else {
        return false;
    };
    let own_env: HashMap<String, String>;
    let env = match env {
        Some(env) => env,
        None => {
            own_env = process_env();
            &own_env
        }
    };
    find_bare_executable(&first, exe_dir, env, &mut Vec::new())
        .await
        .is_some()
}

/// ROM root derived from the game's externalId (`<system>/<relative path>`) when settings do not know it.
fn roms_root_from_external_id(game: &Game, rom_path: &str) -> Option<String> {
    let sep = if cfg!(windows) { "\\" } else { "/" };
    let rel = game.external_id.replace('/', sep);
    let full = normalize(rom_path);
    if full
        .to_lowercase()
        .ends_with(&format!("{sep}{}", rel.to_lowercase()))
    {
        // JS `full.slice(0, full.length - rel.length - 1)`, in UTF-16 units.
        let units: Vec<u16> = full.encode_utf16().collect();
        let keep = units.len().checked_sub(js_length(&rel) + 1)?;
        return Some(String::from_utf16_lossy(&units[..keep]));
    }
    None
}

/// What %RPCS3_AUTO% stands for (the TS `{ ok: true; value; reason } | { ok: false; message }`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rpcs3Target {
    Ok { value: String, reason: String },
    Failed { message: String },
}

impl Rpcs3Target {
    /// TS `target.ok`.
    pub fn ok(&self) -> bool {
        matches!(self, Rpcs3Target::Ok { .. })
    }
}

/// %RPCS3_AUTO%: the argument RPCS3 boots for a PS3 ROM, so one command covers ES-DE's three RPCS3 commands.
/// - a folder (a disc game `Game.ps3\PS3_GAME\USRDIR\EBOOT.BIN`, a PSN game `USRDIR\EBOOT.BIN`): the folder;
/// - a `.ps3` file of at most 4 KB (ES-DE's Game Serial layout, also `Game.ps3\Game.ps3`) holding a serial
///   such as NPUB30024: `%RPCS3_GAMEID%:NPUB30024`, which RPCS3 itself understands (a game installed inside it);
///   any other content is an error, as RPCS3 cannot boot a small text file;
/// - a `.lnk` (ES-DE's old Shortcut layout: a shortcut made by RPCS3's "Create Shortcut"): the serial in its
///   arguments (`%RPCS3_GAMEID%:NPUB30024`), else the game folder or boot file it points at (its target, or a path
///   in its arguments when the target is rpcs3.exe itself), handled like that folder or file; anything else is an
///   error;
/// - any other file (an .iso, an EBOOT.BIN, a .self or .elf, a large .ps3): the file.
pub async fn rpcs3_target(
    launch_path: &str,
    is_directory: bool,
    read_shortcut: Option<ReadShortcut>,
) -> Rpcs3Target {
    rpcs3_target_boxed(
        launch_path.to_string(),
        is_directory,
        read_shortcut.unwrap_or_else(default_read_shortcut),
    )
    .await
}

/// rpcs3_target, boxed: a shortcut's target goes through it again.
fn rpcs3_target_boxed(
    launch_path: String,
    is_directory: bool,
    read_shortcut: ReadShortcut,
) -> BoxFuture<'static, Rpcs3Target> {
    async move {
        if is_directory {
            let disc = is_file(
                Path::new(&launch_path)
                    .join("PS3_GAME")
                    .join("USRDIR")
                    .join("EBOOT.BIN"),
            )
            .await;
            let psn =
                !disc && is_file(Path::new(&launch_path).join("USRDIR").join("EBOOT.BIN")).await;
            let reason = if disc {
                "disc game folder"
            } else if psn {
                "PSN game folder"
            } else {
                "game folder"
            };
            return Rpcs3Target::Ok {
                value: launch_path,
                reason: reason.to_string(),
            };
        }
        let ext = extname(&launch_path).to_lowercase();
        if ext == ".lnk" {
            return rpcs3_shortcut_target(&launch_path, read_shortcut).await;
        }
        let stat = stat_safe(&launch_path).await;
        if ext == ".ps3" && stat.is_some_and(|s| s.len() <= MAX_INJECT_BYTES) {
            // Unreadable: reported below like an empty file.
            let text = tokio::fs::read(&launch_path)
                .await
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default();
            let serial = js_trim(text.strip_prefix('\u{FEFF}').unwrap_or(&text));
            if !PS3_SERIAL.is_match(serial) {
                return Rpcs3Target::Failed {
                    message: t_main(
                        "mainEmulation.launch.noPs3Serial",
                        Some(&translate_vars! { "file" => basename(&launch_path) }),
                    ),
                };
            }
            return Rpcs3Target::Ok {
                value: format!("%RPCS3_GAMEID%:{}", serial.to_uppercase()),
                reason: "serial file".to_string(),
            };
        }
        let reason = if ext == ".iso" || ext == ".chd" {
            "disc image"
        } else {
            "game file"
        };
        Rpcs3Target::Ok {
            value: launch_path,
            reason: reason.to_string(),
        }
    }
    .boxed()
}

/// `%RPCS3_GAMEID%:<serial>` in a shortcut's arguments (RPCS3's "Create Shortcut" writes it). The TS pattern ends in
/// `(?!\d)`: checked by hand in [`rpcs3_game_id_arg`].
static RPCS3_GAMEID_ARG: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)%RPCS3_GAMEID%:([A-Z]{4}[0-9]{5})"));
/// Files RPCS3 boots directly.
static RPCS3_BOOT_FILE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)(^eboot\.bin|\.iso|\.chd|\.self|\.elf)$"));

/// The serial of the first `%RPCS3_GAMEID%:<serial>` not followed by another digit.
fn rpcs3_game_id_arg(args: &str) -> Option<String> {
    RPCS3_GAMEID_ARG.captures_iter(args).find_map(|caps| {
        let end = caps.get(0)?.end();
        let more_digits = args[end..].starts_with(|c: char| c.is_ascii_digit());
        (!more_digits).then(|| caps[1].to_string())
    })
}

/// %RPCS3_AUTO% for a .lnk ROM: see rpcs3_target.
async fn rpcs3_shortcut_target(launch_path: &str, read_shortcut: ReadShortcut) -> Rpcs3Target {
    let not_a_game = Rpcs3Target::Failed {
        message: t_main(
            "mainEmulation.launch.notRpcs3Shortcut",
            Some(&translate_vars! { "file" => basename(launch_path) }),
        ),
    };
    let Ok(link) = read_shortcut(Path::new(launch_path)).await else {
        return not_a_game;
    };
    let args = link.args.clone().unwrap_or_default();
    if let Some(serial) = rpcs3_game_id_arg(&args) {
        return Rpcs3Target::Ok {
            value: format!("%RPCS3_GAMEID%:{}", serial.to_uppercase()),
            reason: "shortcut with a serial".to_string(),
        };
    }
    // The shortcut's own target, or (when it starts rpcs3.exe) the paths in its arguments.
    let mut candidates: Vec<String> = Vec::new();
    if !link.target.is_empty() {
        candidates.push(link.target.clone());
        if basename(&link.target).to_lowercase() == "rpcs3.exe" {
            candidates.extend(
                tokenize(&args)
                    .into_iter()
                    .filter(|word| !word.is_empty() && !word.starts_with('-')),
            );
        }
    }
    let base = link
        .cwd
        .clone()
        .filter(|cwd| !cwd.is_empty())
        .unwrap_or_else(|| dirname(launch_path));
    for candidate in candidates {
        let full = if is_absolute(&candidate) {
            normalize(&candidate)
        } else {
            resolve_from(&base, &candidate)
        };
        let Some(stat) = stat_safe(&full).await else {
            continue;
        };
        let folder = stat.is_dir();
        if !folder && !(stat.is_file() && RPCS3_BOOT_FILE.is_match(&basename(&full))) {
            continue;
        }
        let inner = rpcs3_target_boxed(full, folder, read_shortcut.clone()).await;
        if let Rpcs3Target::Ok { value, reason } = inner {
            return Rpcs3Target::Ok {
                value,
                reason: format!("shortcut to a {reason}"),
            };
        }
    }
    not_a_game
}

/// Read an ES-DE %INJECT% file (`spec` with its placeholders expanded; `%ROM%` gave the ROM itself): relative names
/// are relative to the ROM's folder, and the file is used only when it is 1..4096 bytes. Lines are joined without
/// separators, as ES-DE does.
async fn read_inject_file(spec: &str, game_dir: &str, log: &Logger) -> anyhow::Result<String> {
    let file = if is_absolute(spec) {
        spec.to_string()
    } else {
        resolve_from(game_dir, spec)
    };
    let Some(stat) = stat_safe(&file).await.filter(|s| s.is_file()) else {
        log.debug(format!("inject file not present: {file}"));
        return Ok(String::new());
    };
    if stat.len() == 0 || stat.len() > MAX_INJECT_BYTES {
        if stat.len() > MAX_INJECT_BYTES {
            log.warn(format!(
                "inject file ignored (larger than {MAX_INJECT_BYTES} bytes): {file}"
            ));
        }
        return Ok(String::new());
    }
    let bytes = tokio::fs::read(&file).await?;
    let text = String::from_utf8_lossy(&bytes);
    Ok(text
        .strip_prefix('\u{FEFF}')
        .unwrap_or(&text)
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect::<String>())
}
