//! `cargo xtask build-ingame-helper`, `build-xbox-helper` and `build-ps5pkg-helper` (the ports of
//! scripts/build-ingame-helper.mjs, scripts/build-xbox-helper.mjs, scripts/build-ps5pkg-helper.mjs and
//! ps5pkg-helper/build.mjs).
//!
//! The three helpers PlayOut starts as child processes were a C++ project (MSVC, CMake, Ninja) and two C# ones
//! (.NET SDK); they are Rust crates of this workspace now, so each command is a `cargo build --release` of its
//! crate followed by what the original did with the result: the programs are copied into resources/<name>
//! (which `cargo xtask dist` ships), with the licence texts of everything inside them and a version file. The
//! output stays committed, so building PlayOut itself does not rebuild the helpers.
//!
//!   resources/ingame   PlayOutIngame64.exe, PlayOutOverlay64.dll, LICENSES.txt, playout-ingame-version.txt
//!   resources/xbox     PlayOutXbox.exe, LICENSES.txt, playout-xbox-version.txt
//!   resources/ps5pkg   PlayOutPs5Pkg.exe, LICENSE, LICENSES-THIRD-PARTY.txt, playout-ps5pkg-version.txt
//!
//! PORT-NOTE: the licence texts are those of the Rust crates linked into each program (read from `cargo
//! metadata` and the crates' own folders, as the originals read NuGet's project.assets.json), after the texts of
//! the upstream projects each helper was ported from (crates/xtask/assets/<helper>/UPSTREAM-LICENSES.txt, taken
//! from the files the originals wrote). The .NET runtime's texts and VendoredFlac.dll (an LGPL codec the C#
//! helper loaded from beside itself) are gone with the C# builds.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{anyhow, bail, Context, Result};
use regex::Regex;
use serde_json::Value;

use crate::dist::{cargo, release_dir, run_command};

/// The target the helpers are built for: they are 64-bit Windows programs.
pub const HELPER_TARGET: &str = "x86_64-pc-windows-msvc";

/// `'='.repeat(100)`, a title, the rule again and the trimmed text.
pub fn section(title: &str, text: &str) -> String {
    let rule = "=".repeat(100);
    format!("{rule}\n{title}\n{rule}\n\n{}\n\n", text.trim())
}

/// The MIT licence for a package that names it without carrying its text (ps5pkg-helper/build.mjs `mit`).
pub fn mit(holder: &str) -> String {
    format!(
        "MIT License

{holder}

Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated
documentation files (the \"Software\"), to deal in the Software without restriction, including without limitation the
rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit
persons to whom the Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or substantial portions of the
Software.

THE SOFTWARE IS PROVIDED \"AS IS\", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE
WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR
COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
"
    )
}

/// A crate linked into a helper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedPackage {
    pub name: String,
    pub version: String,
    /// The `license` expression of its manifest.
    pub license: Option<String>,
    pub authors: Vec<String>,
    /// The folder of its manifest.
    pub folder: PathBuf,
}

/// The third-party crates linked into the workspace package `package`, from `cargo metadata`'s output: every
/// crate reached through normal dependencies (build and dev dependencies and procedural macros put nothing in
/// the program), without the workspace's own crates, sorted by name and version.
pub fn linked_packages(metadata: &Value, package: &str) -> Result<Vec<LinkedPackage>> {
    let packages: BTreeMap<&str, &Value> = metadata["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| Some((p.get("id")?.as_str()?, p)))
        .collect();
    let nodes: BTreeMap<&str, &Value> = metadata["resolve"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| Some((n.get("id")?.as_str()?, n)))
        .collect();
    let workspace: BTreeSet<&str> = metadata["workspace_members"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let root = packages
        .iter()
        .find(|(id, p)| workspace.contains(*id) && p["name"].as_str() == Some(package))
        .map(|(id, _)| *id)
        .ok_or_else(|| anyhow!("{package} is not a package of the workspace"))?;
    // A procedural macro runs in the compiler: nothing of it (or of what it depends on) is in the program.
    let is_proc_macro = |id: &str| {
        packages.get(id).is_some_and(|p| {
            p["targets"].as_array().into_iter().flatten().any(|t| {
                t["kind"]
                    .as_array()
                    .is_some_and(|kinds| kinds.iter().any(|k| k == "proc-macro"))
            })
        })
    };
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut queue = vec![root];
    while let Some(id) = queue.pop() {
        if !seen.insert(id) {
            continue;
        }
        let deps = nodes
            .get(id)
            .and_then(|n| n["deps"].as_array())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for dep in deps {
            let Some(pkg) = dep["pkg"].as_str() else {
                continue;
            };
            let kinds = dep["dep_kinds"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            // No `dep_kinds` (an old cargo): every dependency counts.
            let normal = kinds.is_empty() || kinds.iter().any(|k| k["kind"].is_null());
            if normal && !is_proc_macro(pkg) {
                queue.push(pkg);
            }
        }
    }
    let mut out: Vec<LinkedPackage> = seen
        .into_iter()
        .filter(|id| !workspace.contains(id))
        .filter_map(|id| packages.get(id))
        .map(|p| LinkedPackage {
            name: p["name"].as_str().unwrap_or("").to_string(),
            version: p["version"].as_str().unwrap_or("").to_string(),
            license: p["license"].as_str().map(str::to_string),
            authors: p["authors"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
            folder: Path::new(p["manifest_path"].as_str().unwrap_or(""))
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default(),
        })
        .collect();
    out.sort_by(|a, b| {
        (a.name.as_str(), a.version.as_str()).cmp(&(b.name.as_str(), b.version.as_str()))
    });
    Ok(out)
}

/// The licence and notice files a crate's folder carries (their names, sorted).
pub fn licence_files(folder: &Path) -> Vec<String> {
    let Ok(pattern) = Regex::new(
        r"(?i)^(license|licence|copying|copyright|notice|unlicense|third-party-notices)[^/\\]*$",
    ) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| pattern.is_match(name))
        .collect();
    names.sort();
    names
}

/// The short licences whose whole text is a copyright line and fixed wording: what is shipped for a crate that
/// names one of them without carrying the file. In the order they are preferred when a crate offers several.
const TEMPLATES: [(&str, &str); 4] = [
    ("MIT", ""),
    (
        "BSD-3-Clause",
        "Redistribution and use in source and binary forms, with or without modification, are permitted provided that the
following conditions are met:

1. Redistributions of source code must retain the above copyright notice, this list of conditions and the following
   disclaimer.

2. Redistributions in binary form must reproduce the above copyright notice, this list of conditions and the following
   disclaimer in the documentation and/or other materials provided with the distribution.

3. Neither the name of the copyright holder nor the names of its contributors may be used to endorse or promote
   products derived from this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS \"AS IS\" AND ANY EXPRESS OR IMPLIED WARRANTIES,
INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY,
WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
",
    ),
    (
        "BSD-2-Clause",
        "Redistribution and use in source and binary forms, with or without modification, are permitted provided that the
following conditions are met:

1. Redistributions of source code must retain the above copyright notice, this list of conditions and the following
   disclaimer.

2. Redistributions in binary form must reproduce the above copyright notice, this list of conditions and the following
   disclaimer in the documentation and/or other materials provided with the distribution.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS \"AS IS\" AND ANY EXPRESS OR IMPLIED WARRANTIES,
INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY,
WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
",
    ),
    (
        "ISC",
        "Permission to use, copy, modify, and/or distribute this software for any purpose with or without fee is hereby
granted, provided that the above copyright notice and this permission notice appear in all copies.

THE SOFTWARE IS PROVIDED \"AS IS\" AND THE AUTHOR DISCLAIMS ALL WARRANTIES WITH REGARD TO THIS SOFTWARE INCLUDING ALL
IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR ANY SPECIAL, DIRECT,
INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN
AN ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF OR IN CONNECTION WITH THE USE OR
PERFORMANCE OF THIS SOFTWARE.
",
    ),
];

/// The text shipped for a crate that names the short licence `id` without carrying its file.
pub fn template(id: &str, holder: &str) -> Option<String> {
    let (_, body) = TEMPLATES.iter().find(|(name, _)| *name == id)?;
    Some(if id == "MIT" {
        mit(holder)
    } else {
        format!("{id} License\n\n{holder}\n\n{body}")
    })
}

/// The licence sections of `packages`: each crate's own licence files, or for a crate that carries none the text
/// of the first short licence it names (MIT, BSD-3-Clause, BSD-2-Clause, ISC: a copyright line and fixed
/// wording). A crate with neither stops the build (there is no text to ship).
///
/// PORT-NOTE: the originals knew the MIT text only (every NuGet package without a file was MIT); the BSD and ISC
/// texts are here because crates.io packages under them come without their file often enough.
pub fn licence_sections(packages: &[LinkedPackage]) -> Result<String> {
    let mut out = String::new();
    for package in packages {
        let key = format!("{} {}", package.name, package.version);
        let files = licence_files(&package.folder);
        for file in &files {
            let text = std::fs::read_to_string(package.folder.join(file))
                .with_context(|| format!("cannot read {key}'s {file}"))?;
            out.push_str(&section(&format!("{key} - {file}"), &text));
        }
        if files.is_empty() {
            let expression = package
                .license
                .as_deref()
                .ok_or_else(|| anyhow!("no licence found for {key}"))?;
            // The identifiers of the expression ("MIT OR Apache-2.0", the older "MIT/Apache-2.0").
            let named: Vec<&str> = expression
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '.'))
                .filter(|part| !part.is_empty())
                .collect();
            let Some((id, _)) = TEMPLATES.iter().find(|(id, _)| named.contains(id)) else {
                bail!("{key}: licence {expression} has no text to ship");
            };
            let authors = package.authors.join(", ");
            let holder = format!(
                "Copyright (c) {}",
                if authors.is_empty() {
                    "its authors"
                } else {
                    &authors
                }
            );
            let text = template(id, &holder).ok_or_else(|| anyhow!("{key}: no text for {id}"))?;
            out.push_str(&section(
                &format!("{key} - {id} licence (package licence: {expression})"),
                &text,
            ));
        }
    }
    Ok(out)
}

/// The licence files of the Rust toolchain's standard library (linked into every program), when the toolchain
/// carries them: `<sysroot>/share/doc/rust/{COPYRIGHT,LICENSE-MIT,LICENSE-APACHE}` or `.../licenses/*`.
pub fn toolchain_sections(sysroot: &Path, rustc_version: &str) -> String {
    let doc = sysroot.join("share").join("doc").join("rust");
    let mut out = String::new();
    for folder in [doc.clone(), doc.join("licenses")] {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        let mut names: Vec<String> = entries
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| {
                !n.to_lowercase().ends_with(".html") && !n.eq_ignore_ascii_case("README.md")
            })
            .collect();
        names.sort();
        for name in names {
            if let Ok(text) = std::fs::read_to_string(folder.join(&name)) {
                out.push_str(&section(
                    &format!("Rust standard library ({rustc_version}) - {name}"),
                    &text,
                ));
            }
        }
    }
    out
}

fn output_of(command: &mut Command) -> Result<String> {
    let shown = format!("{command:?}");
    let output = command
        .output()
        .with_context(|| format!("cannot run {shown}"))?;
    if !output.status.success() {
        bail!(
            "{shown} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// `cargo metadata` of the workspace at `root`, for the helpers' target.
pub fn cargo_metadata(root: &Path) -> Result<Value> {
    cargo_metadata_for(root, HELPER_TARGET)
}

fn cargo_metadata_for(root: &Path, target: &str) -> Result<Value> {
    let text = output_of(cargo().current_dir(root).args([
        "metadata",
        "--format-version",
        "1",
        "--filter-platform",
        target,
    ]))?;
    serde_json::from_str(&text).context("cargo metadata did not print JSON")
}

/// The licence text of everything linked into `package`, after `intro`: the crates' sections, then the standard
/// library's.
fn third_party_text(root: &Path, package: &str) -> Result<(String, String)> {
    third_party_text_for(root, package, HELPER_TARGET)
}

fn third_party_text_for(root: &Path, package: &str, target: &str) -> Result<(String, String)> {
    let packages = linked_packages(&cargo_metadata_for(root, target)?, package)?;
    let rustc_version = output_of(Command::new("rustc").current_dir(root).arg("--version"))?;
    let sysroot = PathBuf::from(output_of(
        Command::new("rustc")
            .current_dir(root)
            .args(["--print", "sysroot"]),
    )?);
    let mut text = licence_sections(&packages)?;
    text.push_str(&toolchain_sections(&sysroot, &rustc_version));
    Ok((text, rustc_version))
}

/// LICENSES-THIRD-PARTY.txt of the PlayOut package: the notices of docs/LICENSES.md (data, icons and ported code),
/// then the licence of every crate linked into the program (electron-builder shipped Electron's own list).
pub fn program_licences(root: &Path, target: &str) -> Result<String> {
    let notices = std::fs::read_to_string(root.join("docs").join("LICENSES.md"))
        .context("cannot read docs/LICENSES.md")?;
    let (crates, rustc_version) = third_party_text_for(root, "playout", target)?;
    Ok(format!(
        "Third-party licences of PlayOut\n\nPlayOut itself is under the licence in the file LICENSE. The helper programs in resources carry their own lists.\nThis program was built with {rustc_version}.\n\n{}{crates}",
        section(
            "Data, pictures and code PlayOut is derived from (written for the Electron version: the npm packages it names are not in this program)",
            &notices
        )
    ))
}

/// The `version = "..."` of a crate's own manifest (`[package]` table), or `None` when it takes the workspace's.
pub fn manifest_version(manifest: &str) -> Option<String> {
    let mut in_package = false;
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        if in_package {
            if let Some(rest) = line.strip_prefix("version") {
                let rest = rest.trim_start();
                let value = rest.strip_prefix('=')?.trim();
                return value
                    .strip_prefix('"')?
                    .split('"')
                    .next()
                    .map(str::to_string);
            }
        }
    }
    None
}

fn crate_version(root: &Path, name: &str) -> Result<String> {
    let manifest = root.join("crates").join(name).join("Cargo.toml");
    let text = std::fs::read_to_string(&manifest)
        .with_context(|| format!("cannot read {}", manifest.display()))?;
    Ok(manifest_version(&text).unwrap_or_else(|| crate::workspace_version().to_string()))
}

fn build(root: &Path, packages: &[&str]) -> Result<PathBuf> {
    if !cfg!(windows) {
        bail!("the helpers are Windows programs: build them on Windows");
    }
    let mut command = cargo();
    command.current_dir(root).args(["build", "--release"]);
    for package in packages {
        command.args(["-p", package]);
    }
    run_command(&mut command)?;
    Ok(release_dir(root, None))
}

/// Empty `target` and copy the `shipped` files of `built` into it.
fn ship(built: &Path, target: &Path, shipped: &[&str]) -> Result<()> {
    for name in shipped {
        if !built.join(name).is_file() {
            bail!("the build produced no {name}");
        }
    }
    if target.exists() {
        std::fs::remove_dir_all(target)
            .with_context(|| format!("cannot empty {}", target.display()))?;
    }
    std::fs::create_dir_all(target)?;
    for name in shipped {
        std::fs::copy(built.join(name), target.join(name))
            .with_context(|| format!("cannot copy {name}"))?;
    }
    Ok(())
}

fn write_lf(file: &Path, text: &str) -> Result<()> {
    std::fs::write(file, text.replace("\r\n", "\n"))
        .with_context(|| format!("cannot write {}", file.display()))
}

// ---- the in-game overlay -----------------------------------------------------------------------------------------

/// The anti-cheat name lists (anticheat_names.json).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AntiCheatLists {
    pub drivers: Vec<String>,
    pub modules: Vec<String>,
    pub processes: Vec<String>,
}

impl AntiCheatLists {
    /// The lists of anticheat_names.json's text.
    pub fn from_json(text: &str) -> Result<Self> {
        let value: Value =
            serde_json::from_str(text).context("anticheat_names.json is not JSON")?;
        let list = |key: &str| -> Result<Vec<String>> {
            value[key]
                .as_array()
                .ok_or_else(|| anyhow!("anticheat_names.json: {key} is not a list"))?
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| anyhow!("anticheat_names.json: bad name {v}"))
                })
                .collect()
        };
        Ok(Self {
            drivers: list("drivers")?,
            modules: list("modules")?,
            processes: list("processes")?,
        })
    }

    /// The lists of a Rust module written by [`anti_cheat_module`] (or by hand in the same shape):
    /// `pub const DRIVERS: &[&str] = &[ "...", ];` and its two siblings.
    pub fn from_module(source: &str) -> Result<Self> {
        let list = |name: &str| -> Result<Vec<String>> {
            let start = source
                .find(&format!("pub const {name}: &[&str] = &["))
                .ok_or_else(|| anyhow!("the anti-cheat module has no {name}"))?;
            let body = &source[start..];
            let end = body
                .find("];")
                .ok_or_else(|| anyhow!("the anti-cheat module's {name} does not end"))?;
            Ok(body[..end]
                .lines()
                .filter_map(|line| {
                    line.trim()
                        .strip_prefix('"')?
                        .split('"')
                        .next()
                        .map(str::to_string)
                })
                .collect())
        };
        Ok(Self {
            drivers: list("DRIVERS")?,
            modules: list("MODULES")?,
            processes: list("PROCESSES")?,
        })
    }
}

/// The JSON the lists are kept in (the original's ingame-helper/common/anticheat_names.json).
pub fn anti_cheat_json(root: &Path) -> PathBuf {
    crate::assets_dir(root)
        .join("ingame-helper")
        .join("common")
        .join("anticheat_names.json")
}

/// The Rust module the in-game crates compile (the original's generated common/anticheat_names.h).
pub fn anti_cheat_module_file(root: &Path) -> PathBuf {
    root.join("crates")
        .join("playout-ingame-common")
        .join("src")
        .join("anticheat_names.rs")
}

/// The text of the Rust module for the lists in anticheat_names.json (the original's `antiCheatHeader`, which
/// wrote a C++ header).
pub fn anti_cheat_module(lists: &AntiCheatLists) -> Result<String> {
    let name_ok = Regex::new(r"^[a-z0-9 ._-]+\*?$")?;
    let array = |name: &str, items: &[String]| -> Result<String> {
        for item in items {
            if !name_ok.is_match(item) {
                bail!("anticheat_names.json: bad name {item}");
            }
        }
        let lines: Vec<String> = items.iter().map(|i| format!("    \"{i}\",")).collect();
        Ok(format!(
            "pub const {name}: &[&str] = &[\n{}\n];\n",
            lines.join("\n")
        ))
    };
    Ok(format!(
        "//! Generated by `cargo xtask build-ingame-helper` from crates/xtask/assets/ingame-helper/common/anticheat_names.json;
//! edit the JSON, not this file.
//! Lower-case base names, matched case-insensitively; a name ending in * matches every base name starting with the rest.

/// Kernel drivers: any of these loaded on the system means never inject.
{}
/// Modules (DLLs, or the game's own exe) loaded in the target process.
{}
/// Anti-cheat services and programs running on the system.
{}",
        array("DRIVERS", &lists.drivers)?,
        array("MODULES", &lists.modules)?,
        array("PROCESSES", &lists.processes)?
    ))
}

/// Bring the Rust module in step with anticheat_names.json; returns whether it was rewritten.
///
/// PORT-NOTE: the original rewrote its header on every build; the module here is another crate's source file, so
/// it is only rewritten when its lists differ from the JSON's.
pub fn sync_anti_cheat_module(root: &Path) -> Result<bool> {
    let json = anti_cheat_json(root);
    let lists = AntiCheatLists::from_json(
        &std::fs::read_to_string(&json)
            .with_context(|| format!("cannot read {}", json.display()))?,
    )?;
    let generated = anti_cheat_module(&lists)?;
    let file = anti_cheat_module_file(root);
    let current = std::fs::read_to_string(&file)
        .ok()
        .and_then(|text| AntiCheatLists::from_module(&text).ok());
    if current.as_ref() == Some(&lists) {
        return Ok(false);
    }
    std::fs::write(&file, generated).with_context(|| format!("cannot write {}", file.display()))?;
    Ok(true)
}

/// `PLAYOUT_INGAME_VERSION` of crates/playout-ingame-common (the original read CMakeLists.txt's
/// `project(PlayOutIngame VERSION ...)`).
pub fn ingame_version(lib_rs: &str) -> Option<String> {
    let re = Regex::new(r#"pub const PLAYOUT_INGAME_VERSION: &str = "([0-9.]+)""#).ok()?;
    Some(re.captures(lib_rs)?.get(1)?.as_str().to_string())
}

/// The text of resources/ingame/LICENSES.txt: PlayOut's own licence, then `third_party` (the sections of the
/// crates inside the two files; empty when there are none).
pub fn ingame_licences(version: &str, licence: &str, third_party: &str) -> String {
    let rule = "=".repeat(100);
    let contents = if third_party.is_empty() {
        "Part of PlayOut. Both files are PlayOut's own code; they contain no third-party code (the hooks are plain vtable and\nimport-table patches, no detour library)."
    } else {
        "Part of PlayOut. Both files are PlayOut's own code (the hooks are plain vtable and import-table patches, no detour\nlibrary) on the Rust crates whose licence texts follow PlayOut's own."
    };
    format!(
        "PlayOut in-game overlay (PlayOutIngame64.exe, PlayOutOverlay64.dll) {version}\n{contents}\n\n{rule}\nPlayOut - LICENSE\n{rule}\n\n{}\n{}",
        licence.trim(),
        if third_party.is_empty() { String::new() } else { format!("\n{third_party}") }
    )
}

/// `cargo xtask build-ingame-helper`.
pub fn run_ingame(root: &Path, _args: &[String]) -> Result<bool> {
    const SHIPPED: [&str; 2] = ["PlayOutIngame64.exe", "PlayOutOverlay64.dll"];
    if sync_anti_cheat_module(root)? {
        println!(
            "build-ingame-helper: {} rewritten from the JSON",
            anti_cheat_module_file(root).display()
        );
    }
    // The test game is built too (cargo xtask ingame-harness runs it from target/release); it is not shipped.
    let built = build(
        root,
        &[
            "playout-ingame-helper",
            "playout-ingame-hook",
            "playout-ingame-testapp",
        ],
    )?;
    let lib = root
        .join("crates")
        .join("playout-ingame-common")
        .join("src")
        .join("lib.rs");
    let version = ingame_version(
        &std::fs::read_to_string(&lib).with_context(|| format!("cannot read {}", lib.display()))?,
    )
    .ok_or_else(|| anyhow!("{} has no PLAYOUT_INGAME_VERSION", lib.display()))?;
    let licence = std::fs::read_to_string(root.join("LICENSE")).context("cannot read LICENSE")?;
    let metadata = cargo_metadata(root)?;
    let mut packages = linked_packages(&metadata, "playout-ingame-helper")?;
    for package in linked_packages(&metadata, "playout-ingame-hook")? {
        if !packages.contains(&package) {
            packages.push(package);
        }
    }
    packages.sort_by(|a, b| {
        (a.name.as_str(), a.version.as_str()).cmp(&(b.name.as_str(), b.version.as_str()))
    });
    let rustc_version = output_of(Command::new("rustc").current_dir(root).arg("--version"))?;
    let sysroot = PathBuf::from(output_of(
        Command::new("rustc")
            .current_dir(root)
            .args(["--print", "sysroot"]),
    )?);
    let third_party = format!(
        "{}{}",
        licence_sections(&packages)?,
        toolchain_sections(&sysroot, &rustc_version)
    );
    let target = root.join("resources").join("ingame");
    ship(&built, &target, &SHIPPED)?;
    write_lf(
        &target.join("LICENSES.txt"),
        &ingame_licences(&version, &licence, &third_party),
    )?;
    std::fs::write(
        target.join("playout-ingame-version.txt"),
        format!(
            "{version} {}\n",
            crate::build_screenshot_manifest::now_iso()
        ),
    )?;
    println!(
        "build-ingame-helper: {} (PlayOut in-game overlay {version})",
        target.display()
    );
    Ok(true)
}

// ---- the Xbox image helper ---------------------------------------------------------------------------------------

/// The head of resources/xbox/LICENSES.txt.
pub fn xbox_licences_intro(rustc_version: &str) -> String {
    format!(
        "PlayOutXbox - PlayOut's Xbox / Xbox 360 disc image helper
Part of PlayOut (PlayOut License, Copyright (c) 2026 Jeremy Bristol; see PlayOut's LICENSE).

PlayOutXbox.exe is a Rust program ({rustc_version}). It was ported from PlayOut's C# helper, which was built on the
libraries below (MIT, by PureLogicCode.com / Peterson Fernandes - the engine of XISO Studio,
https://github.com/purelogiccode/XISOStudio); their licence and notice texts follow, unmodified, and after them
those of the Rust crates inside the program. CHDSharp: original developers Peterson Fernandes (@purelogiccode) and
Gordon Jefferyes (@gjefferyes).

This product includes software developed by in <in@fishtank.com> (extract-xiso, through XISOSharp).

"
    )
}

/// `cargo xtask build-xbox-helper`.
pub fn run_xbox(root: &Path, _args: &[String]) -> Result<bool> {
    const SHIPPED: [&str; 1] = ["PlayOutXbox.exe"];
    let built = build(root, &["playout-xbox-helper"])?;
    let (third_party, rustc_version) = third_party_text(root, "playout-xbox-helper")?;
    let upstream = crate::assets_dir(root)
        .join("xbox-helper")
        .join("UPSTREAM-LICENSES.txt");
    let upstream_text = std::fs::read_to_string(&upstream)
        .with_context(|| format!("cannot read {}", upstream.display()))?;
    let version = crate_version(root, "playout-xbox-helper")?;
    let target = root.join("resources").join("xbox");
    ship(&built, &target, &SHIPPED)?;
    write_lf(
        &target.join("LICENSES.txt"),
        &format!(
            "{}{}\n\n{third_party}",
            xbox_licences_intro(&rustc_version),
            upstream_text.trim()
        ),
    )?;
    std::fs::write(
        target.join("playout-xbox-version.txt"),
        format!(
            "{version} {}\n",
            crate::build_screenshot_manifest::now_iso()
        ),
    )?;
    println!(
        "build-xbox-helper: {} (PlayOutXbox {version}, {rustc_version})",
        target.display()
    );
    Ok(true)
}

// ---- the PS5 package helper --------------------------------------------------------------------------------------

/// This helper's own source (GPL-3.0).
pub const PS5PKG_SOURCE_URL: &str = "https://github.com/jeremybris/PlayOut-PS5PKG";
/// The upstream commits the helper's extraction was ported from (ps5pkg-helper/build.mjs).
pub const PS5PKGTOOL_REPO: &str = "https://github.com/pearlxcore/PS5PKGTool.git";
pub const PS5PKGTOOL_COMMIT: &str = "40832abcc6f4444e4e4c54f5080a92b2547e87ac";
pub const PROSPEROPKGTOOL_REPO: &str = "https://github.com/pearlxcore/ProsperoPkgTool.git";
pub const PROSPEROPKGTOOL_COMMIT: &str = "035c0e285e01d5596ec57991235c868423ff476d";

/// Files that never ship (matched against a file's name, case ignored).
pub const FORBIDDEN_FILES: [&str; 5] = [
    "oo2core",
    "libScePubTools",
    "LibProsperoPkg",
    "right.sprx",
    ".bin",
];
/// Embedded resources that never ship (matched against a file's bytes: the package-building keys and module
/// ProsperoPkgTool embeds, which are used only to build packages, never to unpack them).
pub const FORBIDDEN_RESOURCES: [&str; 4] = [
    "ProsperoPkgTool.Resources.right.sprx",
    "ProsperoPkgTool.Keys.passcode.bin",
    "ProsperoPkgTool.Keys.mount_image.bin",
    "ProsperoPkgTool.Keys.metadata_modulus.bin",
];

/// Why a file must never ship, or `None`: its name (relative path) or its bytes name something forbidden.
pub fn forbidden(name: &str, bytes: &[u8]) -> Option<String> {
    let lower = name.to_lowercase();
    for bad in FORBIDDEN_FILES {
        if lower.contains(&bad.to_lowercase()) {
            return Some(format!("{name} must never ship"));
        }
    }
    for bad in FORBIDDEN_RESOURCES {
        let needle = bad.as_bytes();
        if bytes.windows(needle.len()).any(|window| window == needle) {
            return Some(format!("{name} embeds {bad}: it must never ship"));
        }
    }
    None
}

/// The head of resources/ps5pkg/LICENSES-THIRD-PARTY.txt.
pub fn ps5pkg_licences_intro(version: &str) -> String {
    format!(
        "PlayOutPs5Pkg - PlayOut's PS5 package helper (GPL-3.0-or-later; LICENSE).
Source: {PS5PKG_SOURCE_URL} (each release also carries PlayOutPs5Pkg-{version}-source.zip with the exact source).
A Rust port of the extraction of PS5PKGTool {PS5PKGTOOL_REPO} at {PS5PKGTOOL_COMMIT}
and ProsperoPkgTool {PROSPEROPKGTOOL_REPO} at {PROSPEROPKGTOOL_COMMIT} (without its embedded Keys\\*.bin and
Resources\\right.sprx). The licence and notice texts of those projects and of everything inside PlayOutPs5Pkg.exe
follow, unmodified.

"
    )
}

/// The text of playout-ps5pkg-version.txt.
pub fn ps5pkg_version_text(version: &str, rustc_version: &str, built: &str) -> String {
    format!(
        "PlayOutPs5Pkg {version}\nSource {PS5PKG_SOURCE_URL}\nPS5PKGTool {PS5PKGTOOL_COMMIT}\nProsperoPkgTool {PROSPEROPKGTOOL_COMMIT}\n{rustc_version}\nbuilt {built}\n"
    )
}

/// Write the helper's complete corresponding source to `archive` (a zip with one top folder, ps5pkg-helper):
/// the crate, the workspace's Cargo.lock and toolchain file, and SOURCE.txt saying how they build. Source only:
/// a binary of any kind in the crate's folder stops the build.
pub fn write_ps5pkg_source(root: &Path, version: &str, archive: &Path) -> Result<()> {
    use std::io::Write;
    let krate = root.join("crates").join("playout-ps5pkg-helper");
    let binary = Regex::new(r"(?i)\.(dll|exe|bin|sprx|pdb|so|dylib|nupkg|zip|7z)$")?;
    let named = Regex::new(r"(?i)oo2core|libscepubtools")?;
    let files: Vec<String> = crate::dist::files_under(&krate)?
        .into_iter()
        .filter(|path| !path.starts_with("target/"))
        .collect();
    for path in &files {
        if binary.is_match(path) || named.is_match(path) {
            bail!("{path} must not be in the source archive");
        }
    }
    if let Some(dir) = archive.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let out = std::fs::File::create(archive)
        .with_context(|| format!("cannot create {}", archive.display()))?;
    let mut zip = zip::ZipWriter::new(out);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for path in &files {
        zip.start_file(format!("ps5pkg-helper/{path}"), options)?;
        zip.write_all(&std::fs::read(krate.join(path))?)?;
    }
    for name in ["Cargo.lock", "rust-toolchain.toml"] {
        if let Ok(bytes) = std::fs::read(root.join(name)) {
            zip.start_file(format!("ps5pkg-helper/workspace/{name}"), options)?;
            zip.write_all(&bytes)?;
        }
    }
    zip.start_file("ps5pkg-helper/SOURCE.txt", options)?;
    zip.write_all(
        format!(
            "The source of PlayOutPs5Pkg {version} (only what is built; no binaries).\n\
             A Rust port of the extraction of PS5PKGTool {PS5PKGTOOL_REPO} at {PS5PKGTOOL_COMMIT}\n\
             and ProsperoPkgTool {PROSPEROPKGTOOL_REPO} at {PROSPEROPKGTOOL_COMMIT}; ProsperoPkgTool's embedded\n\
             Keys\\*.bin and Resources\\right.sprx are not part of it.\n\
             Build: this folder is the crate playout-ps5pkg-helper of PlayOut's cargo workspace. Its dependencies are\n\
             the crates.io packages its Cargo.toml names, at the versions workspace/Cargo.lock pins, built with the\n\
             toolchain workspace/rust-toolchain.toml names: `cargo build --release` (replace each `.workspace = true`\n\
             in Cargo.toml with the version from Cargo.lock when building outside the workspace).\n"
        )
        .as_bytes(),
    )?;
    zip.finish()?.flush()?;
    Ok(())
}

/// `cargo xtask build-ps5pkg-helper`.
pub fn run_ps5pkg(root: &Path, _args: &[String]) -> Result<bool> {
    const SHIPPED: [&str; 1] = ["PlayOutPs5Pkg.exe"];
    let krate = root.join("crates").join("playout-ps5pkg-helper");
    // Nothing that must never ship may sit in the helper's source or end up inside the program.
    for path in crate::dist::files_under(&krate)? {
        if let Some(why) = forbidden(&path, &[]) {
            bail!("{why}");
        }
    }
    let built = build(root, &["playout-ps5pkg-helper"])?;
    let program = built.join(SHIPPED[0]);
    if let Some(why) = forbidden(
        SHIPPED[0],
        &std::fs::read(&program).with_context(|| format!("cannot read {}", program.display()))?,
    ) {
        bail!("{why}");
    }
    let version = crate_version(root, "playout-ps5pkg-helper")?;
    let (third_party, rustc_version) = third_party_text(root, "playout-ps5pkg-helper")?;
    let assets = crate::assets_dir(root).join("ps5pkg-helper");
    let read = |name: &str| {
        std::fs::read_to_string(assets.join(name))
            .with_context(|| format!("cannot read {}", assets.join(name).display()))
    };
    let licence = read("LICENSE")?;
    let upstream = read("UPSTREAM-LICENSES.txt")?;
    let target = root.join("resources").join("ps5pkg");
    ship(&built, &target, &SHIPPED)?;
    std::fs::write(target.join("LICENSE"), licence)?;
    write_lf(
        &target.join("LICENSES-THIRD-PARTY.txt"),
        &format!(
            "{}{}\n\n{third_party}",
            ps5pkg_licences_intro(&version),
            upstream.trim()
        ),
    )?;
    std::fs::write(
        target.join("playout-ps5pkg-version.txt"),
        ps5pkg_version_text(
            &version,
            &rustc_version,
            &crate::build_screenshot_manifest::now_iso(),
        ),
    )?;
    let archive = release_dir(root, None).join(format!("PlayOutPs5Pkg-{version}-source.zip"));
    write_ps5pkg_source(root, &version, &archive)?;
    let mut names: Vec<String> = std::fs::read_dir(&target)?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    println!("resources/ps5pkg: {}", names.join(", "));
    println!(
        "PlayOutPs5Pkg {version} built in {}; source archive {}",
        target.display(),
        archive.display()
    );
    Ok(true)
}

#[cfg(test)]
#[path = "build_helpers_tests.rs"]
mod build_helpers_tests;
