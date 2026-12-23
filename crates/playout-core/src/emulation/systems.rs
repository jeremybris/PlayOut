use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

use anyhow::anyhow;
use playout_shared::emulators::with_display_label;
use playout_shared::platform_icons::system_icon_slug;
use playout_shared::platforms::SYSTEM_SORT_BASE;
use playout_shared::types::{EmulatorCommand, Platform, PlatformKind, SystemDefinition};
use regex::Regex;
use serde_json::Value;

pub use playout_shared::platform_icons::{FALLBACK_ICON, MANUFACTURER_ICONS, SYSTEM_ICONS};

/// The few zod checks the bundled JSON files are validated with (systems.json here, mame-assets.json in
/// rom_scanner), reporting what zod 4 reports: the path of each issue and its English message.
///
/// PORT-NOTE: zod has no Rust counterpart; these helpers reproduce the schemas' checks, the order of their issues
/// and zod 4's messages for them, so the errors PlayOut logs read the same.
pub(crate) mod zod {
    use serde_json::Value;

    #[derive(Debug, Clone, PartialEq)]
    pub struct Issue {
        pub path: Vec<String>,
        pub message: String,
        /// zod's `continue !== true`: a wrong type (as opposed to a failed check such as a minimum length).
        pub aborts: bool,
    }

    /// zod's name of a value's type in "received ...".
    pub fn received(value: Option<&Value>) -> &'static str {
        match value {
            None => "undefined",
            Some(Value::Null) => "null",
            Some(Value::Bool(_)) => "boolean",
            Some(Value::Number(_)) => "number",
            Some(Value::String(_)) => "string",
            Some(Value::Array(_)) => "array",
            Some(Value::Object(_)) => "object",
        }
    }

    pub fn child(path: &[String], key: impl ToString) -> Vec<String> {
        let mut out = path.to_vec();
        out.push(key.to_string());
        out
    }

    pub fn invalid_type(
        issues: &mut Vec<Issue>,
        path: &[String],
        expected: &str,
        value: Option<&Value>,
    ) {
        issues.push(Issue {
            path: path.to_vec(),
            message: format!(
                "Invalid input: expected {expected}, received {}",
                received(value)
            ),
            aborts: true,
        });
    }

    pub fn check_failed(issues: &mut Vec<Issue>, path: &[String], message: String) {
        issues.push(Issue {
            path: path.to_vec(),
            message,
            aborts: false,
        });
    }

    /// `z.string().min(1)`.
    pub fn string_min1(
        issues: &mut Vec<Issue>,
        path: &[String],
        value: Option<&Value>,
    ) -> Option<String> {
        match value {
            Some(Value::String(text)) => {
                if text.is_empty() {
                    check_failed(
                        issues,
                        path,
                        "Too small: expected string to have >=1 characters".to_string(),
                    );
                }
                Some(text.clone())
            }
            other => {
                invalid_type(issues, path, "string", other);
                None
            }
        }
    }

    /// `z.string().min(1).optional()`.
    pub fn optional_string_min1(
        issues: &mut Vec<Issue>,
        path: &[String],
        value: Option<&Value>,
    ) -> Option<String> {
        value.and_then(|v| string_min1(issues, path, Some(v)))
    }

    /// `z.string().optional()`.
    pub fn optional_string(issues: &mut Vec<Issue>, path: &[String], value: Option<&Value>) {
        match value {
            None | Some(Value::String(_)) => {}
            other => invalid_type(issues, path, "string", other),
        }
    }

    /// `z.array(z.string().min(1))`, with `.min(1)` on the array itself when `non_empty`.
    pub fn string_array(
        issues: &mut Vec<Issue>,
        path: &[String],
        value: Option<&Value>,
        non_empty: bool,
    ) -> Option<Vec<String>> {
        let Some(Value::Array(items)) = value else {
            invalid_type(issues, path, "array", value);
            return None;
        };
        let before = issues.len();
        let mut out = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            if let Some(text) = string_min1(issues, &child(path, index), Some(item)) {
                out.push(text);
            }
        }
        // A check does not run once a wrong type was found in the value.
        if non_empty && items.is_empty() && !aborted(&issues[before..]) {
            check_failed(
                issues,
                path,
                "Too small: expected array to have >=1 items".to_string(),
            );
        }
        Some(out)
    }

    /// `z.array(z.string().min(1)).optional()`.
    pub fn optional_string_array(
        issues: &mut Vec<Issue>,
        path: &[String],
        value: Option<&Value>,
    ) -> Option<Vec<String>> {
        value.and_then(|v| string_array(issues, path, Some(v), false))
    }

    /// zod's `aborted`: one of the issues is not a mere failed check.
    pub fn aborted(issues: &[Issue]) -> bool {
        issues.iter().any(|issue| issue.aborts)
    }

    /// The first five issues, as `path: message` joined by '; ' (the root's path reads `<root>`).
    pub fn format_issues(issues: &[Issue]) -> String {
        issues
            .iter()
            .take(5)
            .map(|issue| {
                let path = issue.path.join(".");
                format!(
                    "{}: {}",
                    if path.is_empty() { "<root>" } else { &path },
                    issue.message
                )
            })
            .collect::<Vec<_>>()
            .join("; ")
    }
}

use zod::Issue;

/// `emulatorCommandSchema`.
fn parse_emulator_command(
    issues: &mut Vec<Issue>,
    path: &[String],
    value: &Value,
) -> Option<EmulatorCommand> {
    let Value::Object(object) = value else {
        zod::invalid_type(issues, path, "object", Some(value));
        return None;
    };
    let id = zod::string_min1(issues, &zod::child(path, "id"), object.get("id"));
    let label = zod::string_min1(issues, &zod::child(path, "label"), object.get("label"));
    let command = zod::string_min1(issues, &zod::child(path, "command"), object.get("command"));
    let aliases =
        zod::optional_string_array(issues, &zod::child(path, "aliases"), object.get("aliases"));
    // z.literal(true).optional()
    let no_archives = match object.get("noArchives") {
        None => None,
        Some(Value::Bool(true)) => Some(true),
        Some(_) => {
            issues.push(Issue {
                path: zod::child(path, "noArchives"),
                message: "Invalid input: expected true".to_string(),
                aborts: true,
            });
            None
        }
    };
    Some(EmulatorCommand {
        id: id?,
        label: label?,
        esde_label: None,
        command: command?,
        aliases,
        no_archives,
    })
}

/// `z.number().int().min(1950).max(2100).optional()`.
fn parse_release_year(
    issues: &mut Vec<Issue>,
    path: &[String],
    value: Option<&Value>,
) -> Option<i64> {
    let value = value?;
    let Some(number) = value.as_f64().filter(|_| value.is_number()) else {
        zod::invalid_type(issues, path, "number", Some(value));
        return None;
    };
    if number.fract() != 0.0 {
        issues.push(Issue {
            path: path.to_vec(),
            message: "Invalid input: expected int, received number".to_string(),
            aborts: true,
        });
        return None;
    }
    if number < 1950.0 {
        zod::check_failed(
            issues,
            path,
            "Too small: expected number to be >=1950".to_string(),
        );
    }
    if number > 2100.0 {
        zod::check_failed(
            issues,
            path,
            "Too big: expected number to be <=2100".to_string(),
        );
    }
    Some(number as i64)
}

/// `systemSchema`.
fn parse_system(
    issues: &mut Vec<Issue>,
    path: &[String],
    value: &Value,
) -> Option<SystemDefinition> {
    let Value::Object(object) = value else {
        zod::invalid_type(issues, path, "object", Some(value));
        return None;
    };
    let id = zod::string_min1(issues, &zod::child(path, "id"), object.get("id"));
    let name = zod::string_min1(issues, &zod::child(path, "name"), object.get("name"));
    let aliases =
        zod::optional_string_array(issues, &zod::child(path, "aliases"), object.get("aliases"));
    let extensions = zod::string_array(
        issues,
        &zod::child(path, "extensions"),
        object.get("extensions"),
        true,
    );
    let platform_key = zod::string_min1(
        issues,
        &zod::child(path, "platformKey"),
        object.get("platformKey"),
    );
    let manufacturer = zod::optional_string_min1(
        issues,
        &zod::child(path, "manufacturer"),
        object.get("manufacturer"),
    );
    let release_year = parse_release_year(
        issues,
        &zod::child(path, "releaseYear"),
        object.get("releaseYear"),
    );
    let emulators_path = zod::child(path, "emulators");
    let emulators = match object.get("emulators") {
        Some(Value::Array(items)) => {
            let before = issues.len();
            let mut out = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                if let Some(command) =
                    parse_emulator_command(issues, &zod::child(&emulators_path, index), item)
                {
                    out.push(command);
                }
            }
            if items.is_empty() && !zod::aborted(&issues[before..]) {
                zod::check_failed(
                    issues,
                    &emulators_path,
                    "Too small: expected array to have >=1 items".to_string(),
                );
            }
            Some(out)
        }
        other => {
            zod::invalid_type(issues, &emulators_path, "array", other);
            None
        }
    };
    let dir_extensions = zod::optional_string_array(
        issues,
        &zod::child(path, "dirExtensions"),
        object.get("dirExtensions"),
    );
    Some(SystemDefinition {
        id: id?,
        name: name?,
        aliases,
        extensions: extensions?,
        platform_key: platform_key?,
        manufacturer,
        release_year,
        emulators: emulators?,
        dir_extensions,
    })
}

/// `z.array(systemSchema)`.
fn parse_system_array(
    issues: &mut Vec<Issue>,
    path: &[String],
    items: &[Value],
) -> Vec<SystemDefinition> {
    let mut out = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        if let Some(system) = parse_system(issues, &zod::child(path, index), item) {
            out.push(system);
        }
    }
    out
}

/// systems.json is either a bare SystemDefinition[] or { _license, systems: SystemDefinition[] }
/// (`systemsFileSchema`, a zod union). The issues are those of the one arm whose type the value has, when they are
/// all failed checks; any wrong type inside makes the whole union "Invalid input", as zod reports it.
fn parse_systems_file(raw: &Value) -> Result<Vec<SystemDefinition>, Vec<Issue>> {
    let mut issues = Vec::new();
    let systems = match raw {
        Value::Array(items) => parse_system_array(&mut issues, &[], items),
        Value::Object(object) => {
            zod::optional_string(
                &mut issues,
                &["_license".to_string()],
                object.get("_license"),
            );
            let path = ["systems".to_string()];
            match object.get("systems") {
                Some(Value::Array(items)) => parse_system_array(&mut issues, &path, items),
                other => {
                    zod::invalid_type(&mut issues, &path, "array", other);
                    Vec::new()
                }
            }
        }
        _ => {
            zod::invalid_type(&mut issues, &[], "array", Some(raw));
            Vec::new()
        }
    };
    if issues.is_empty() {
        return Ok(systems);
    }
    if zod::aborted(&issues) {
        return Err(vec![Issue {
            path: Vec::new(),
            message: "Invalid input".to_string(),
            aborts: true,
        }]);
    }
    Err(issues)
}

/// Short display names for the row headers / badges of well-known systems.
const SHORT_NAMES: &[(&str, &str)] = &[
    ("3do", "3DO"),
    ("amiga", "Amiga"),
    ("amstradcpc", "CPC"),
    ("apple2", "Apple II"),
    ("arcade", "Arcade"),
    ("atari2600", "Atari 2600"),
    ("atari5200", "Atari 5200"),
    ("atari7800", "Atari 7800"),
    ("atarijaguar", "Jaguar"),
    ("atarilynx", "Lynx"),
    ("atarist", "Atari ST"),
    ("c64", "C64"),
    ("colecovision", "ColecoVision"),
    ("dos", "DOS"),
    ("dreamcast", "Dreamcast"),
    ("famicom", "Famicom"),
    ("fbneo", "FinalBurn Neo"),
    ("fds", "Famicom Disk"),
    ("gamegear", "Game Gear"),
    ("gb", "Game Boy"),
    ("gba", "GBA"),
    ("gbc", "GBC"),
    ("gc", "GameCube"),
    ("genesis", "Genesis"),
    ("intellivision", "Intellivision"),
    ("mame", "MAME"),
    ("mastersystem", "Master System"),
    ("megacd", "Mega-CD"),
    ("megadrive", "Mega Drive"),
    ("msx", "MSX"),
    ("n3ds", "3DS"),
    ("n64", "N64"),
    ("nds", "DS"),
    ("neogeo", "Neo Geo"),
    ("neogeocd", "Neo Geo CD"),
    ("nes", "NES"),
    ("ngp", "Neo Geo Pocket"),
    ("ngpc", "NGP Color"),
    ("pc", "PC"),
    ("pcengine", "PC Engine"),
    ("pcenginecd", "PC Engine CD"),
    ("pcfx", "PC-FX"),
    ("ps2", "PS2"),
    ("ps3", "PS3"),
    ("ps4", "PS4"),
    ("ps5", "PS5"),
    ("psp", "PSP"),
    ("psvita", "PS Vita"),
    ("psx", "PS1"),
    ("saturn", "Saturn"),
    ("scummvm", "ScummVM"),
    ("sega32x", "32X"),
    ("segacd", "Sega CD"),
    ("sfc", "Super Famicom"),
    ("snes", "SNES"),
    ("switch", "Switch"),
    ("switch2", "Switch 2"),
    ("tg16", "TurboGrafx-16"),
    ("tg-cd", "TurboGrafx-CD"),
    ("vectrex", "Vectrex"),
    ("virtualboy", "Virtual Boy"),
    ("wii", "Wii"),
    ("wiiu", "Wii U"),
    ("wonderswan", "WonderSwan"),
    ("wonderswancolor", "WonderSwan Color"),
    ("x68000", "X68000"),
    ("xbox", "Xbox"),
    ("xbox360", "Xbox 360"),
    ("zxspectrum", "ZX Spectrum"),
];

fn short_name_of(system_id: &str) -> Option<&'static str> {
    SHORT_NAMES
        .iter()
        .find(|(id, _)| *id == system_id)
        .map(|(_, name)| *name)
}

/// The system definitions of systems.json and their lookups (TS: an object of closures over the same maps).
#[derive(Debug, Clone)]
pub struct SystemCatalog {
    pub systems: Vec<SystemDefinition>,
    /// Index into `systems` by exact id.
    by_id: HashMap<String, usize>,
    /// By lower-cased id.
    by_lower_id: HashMap<String, usize>,
    /// By lower-cased id, then lower-cased alias.
    by_folder: HashMap<String, usize>,
}

impl SystemCatalog {
    /// Exact id, then case-insensitive id.
    pub fn find_system(&self, id: &str) -> Option<&SystemDefinition> {
        self.by_id
            .get(id)
            .or_else(|| self.by_lower_id.get(&id.to_lowercase()))
            .map(|index| &self.systems[*index])
    }

    /// Match a ROM-root subfolder name to a system by id or alias, case-insensitively.
    pub fn find_system_for_folder(&self, folder_name: &str) -> Option<&SystemDefinition> {
        self.by_folder
            .get(&js_trim(folder_name).to_lowercase())
            .map(|index| &self.systems[*index])
    }

    /// Platform rows (kind 'system') for the given system ids, in catalog order; unknown ids are ignored.
    pub fn platforms_for_systems(&self, system_ids: &[String]) -> Vec<Platform> {
        let wanted: HashSet<&str> = system_ids.iter().map(String::as_str).collect();
        self.systems
            .iter()
            .filter(|s| wanted.contains(s.id.as_str()))
            .map(|s| platform_for_system(s, self.by_id.get(&s.id).copied().unwrap_or(0)))
            .collect()
    }

    /// %EMULATOR_X% names referenced by the system's commands, in order of first use.
    pub fn emulator_ids_for(&self, system: &SystemDefinition) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        for e in &system.emulators {
            for id in emulator_ids_in_command(&e.command) {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        ids
    }
}

/// JS `String.prototype.trim` (WhiteSpace and LineTerminator: Rust's `trim` plus U+FEFF, minus U+0085).
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c == '\u{FEFF}' || (c.is_whitespace() && c != '\u{0085}'))
}

static EMULATOR_PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"%EMULATOR_([^%]+)%").expect("static regex"));

/// Distinct %EMULATOR_X% names used by a command template.
pub fn emulator_ids_in_command(command: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for m in EMULATOR_PLACEHOLDER.captures_iter(command) {
        let id = &m[1];
        if !ids.iter().any(|known| known == id) {
            ids.push(id.to_string());
        }
    }
    ids
}

pub fn platform_icon_for(system: &SystemDefinition) -> String {
    system_icon_slug(&system.id, system.manufacturer.as_deref())
}

pub fn platform_for_system(system: &SystemDefinition, index: usize) -> Platform {
    Platform {
        id: system.id.clone(),
        name: system.name.clone(),
        short_name: short_name_of(&system.id).map(str::to_string),
        kind: PlatformKind::System,
        icon: platform_icon_for(system),
        sort_order: SYSTEM_SORT_BASE + index as i64,
        manufacturer: system.manufacturer.clone().filter(|m| !m.is_empty()),
        release_year: system.release_year.filter(|year| *year != 0),
    }
}

pub fn create_system_catalog(systems: Vec<SystemDefinition>) -> SystemCatalog {
    let mut by_id: HashMap<String, usize> = HashMap::new();
    let mut by_folder: HashMap<String, usize> = HashMap::new();
    for (index, system) in systems.iter().enumerate() {
        by_id.insert(system.id.clone(), index);
        by_folder.insert(system.id.to_lowercase(), index);
    }
    // Aliases never shadow a real system id.
    for (index, system) in systems.iter().enumerate() {
        for alias in system.aliases.as_deref().unwrap_or_default() {
            by_folder.entry(alias.to_lowercase()).or_insert(index);
        }
    }
    // Built from the ids in the order they were first set, the last one of a lower-cased id winning (TS: a Map of
    // the first map's entries). by_id holds the last index of a repeated id, as the TS Map holds its last system.
    let mut by_lower_id: HashMap<String, usize> = HashMap::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for system in &systems {
        if seen.insert(system.id.as_str()) {
            if let Some(index) = by_id.get(&system.id) {
                by_lower_id.insert(system.id.to_lowercase(), *index);
            }
        }
    }
    SystemCatalog {
        systems,
        by_id,
        by_lower_id,
        by_folder,
    }
}

/// Validate the JSON text of systems.json and build the catalog. Fails with an error that names the problem.
/// `source` (default 'systems.json') names the file in the error.
pub fn parse_system_catalog(text: &str, source: Option<&str>) -> anyhow::Result<SystemCatalog> {
    let source = source.unwrap_or("systems.json");
    let raw: Value = serde_json::from_str(text.strip_prefix('\u{FEFF}').unwrap_or(text))
        .map_err(|err| anyhow!("{source} is not valid JSON: {err}"))?;
    let parsed = parse_systems_file(&raw)
        .map_err(|issues| anyhow!("{source} is malformed: {}", zod::format_issues(&issues)))?;
    let systems: Vec<SystemDefinition> = parsed
        .into_iter()
        .map(|mut s| {
            s.emulators = s.emulators.iter().map(with_display_label).collect();
            s
        })
        .collect();
    if systems.is_empty() {
        return Err(anyhow!("{source} contains no systems"));
    }

    let mut seen: HashMap<String, String> = HashMap::new();
    let mut claim = |name: &str, owner: &str, kind: &str| -> anyhow::Result<()> {
        let key = name.to_lowercase();
        if let Some(existing) = seen.get(&key) {
            return Err(anyhow!(
                "{source} is malformed: {kind} '{name}' of system {owner} collides with {existing}"
            ));
        }
        seen.insert(key, format!("{kind} of {owner}"));
        Ok(())
    };
    for s in &systems {
        claim(&s.id, &s.id, "id")?;
    }
    for s in &systems {
        for alias in s.aliases.as_deref().unwrap_or_default() {
            claim(alias, &s.id, "alias")?;
        }
    }
    for s in &systems {
        let mut ids: HashSet<&str> = HashSet::new();
        for e in &s.emulators {
            if !ids.insert(e.id.as_str()) {
                return Err(anyhow!(
                    "{source} is malformed: duplicate command id '{}' in system {}",
                    e.id,
                    s.id
                ));
            }
        }
    }
    Ok(create_system_catalog(systems))
}

/// Read and validate resources/systems/systems.json once (synchronously, at service creation).
pub fn load_system_catalog(file: impl AsRef<Path>) -> anyhow::Result<SystemCatalog> {
    let file = file.as_ref();
    let bytes = std::fs::read(file).map_err(|err| {
        anyhow!(
            "Cannot read the system definitions at {}: {err}",
            file.display()
        )
    })?;
    // readFileSync(file, 'utf8'): bytes that are not UTF-8 become U+FFFD.
    let text = String::from_utf8_lossy(&bytes);
    parse_system_catalog(&text, Some(&file.to_string_lossy()))
}
