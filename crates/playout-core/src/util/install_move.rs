//! Where an installed PlayOut runs from, and where it ran from before (port of `src/main/util/install-move.ts`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::paths::resolve;

/// PlayOut's own registry value naming the folder it runs from (build/installer.nsh reads the same one).
pub const INSTALL_DIR_KEY: &str = "HKCU\\Software\\PlayOut";
pub const INSTALL_DIR_VALUE: &str = "InstallDir";

/// An environment given in place of the process's (`NodeJS.ProcessEnv`). Names are matched exactly.
pub type Env = HashMap<String, String>;

/// `env[name]`: from `env` when one is given, else from the process's environment.
fn env_get(env: Option<&Env>, name: &str) -> Option<String> {
    match env {
        Some(env) => env.get(name).cloned(),
        None => std::env::var(name).ok(),
    }
}

/// The reg.exe arguments that record `exe_dir` (a value ending in a backslash would escape reg.exe's closing
/// quote).
pub fn install_dir_reg_args(exe_dir: impl AsRef<Path>) -> Vec<String> {
    let exe_dir = exe_dir.as_ref().to_string_lossy();
    vec![
        "add".to_string(),
        INSTALL_DIR_KEY.to_string(),
        "/v".to_string(),
        INSTALL_DIR_VALUE.to_string(),
        "/t".to_string(),
        "REG_SZ".to_string(),
        "/d".to_string(),
        exe_dir.trim_end_matches(['\\', '/']).to_string(),
        "/f".to_string(),
    ]
}

/// The uninstaller the installer puts beside PlayOut.exe (electron-builder's NSIS name for this product).
pub const UNINSTALLER_NAME: &str = "Uninstall PlayOut.exe";

/// Whether the folder PlayOut runs from may be recorded for the installer: an installed copy (its uninstaller beside
/// it, which a moved folder keeps), never under Program Files. A copy run from anywhere else (a build's
/// win-unpacked folder, a temporary folder an interrupted update left) must not become where updates and setup
/// install to. `env`: the process's when `None`; `exists`: the disk when `None`.
pub fn should_remember_install_dir(
    exe_dir: impl AsRef<Path>,
    env: Option<&Env>,
    exists: Option<&dyn Fn(&Path) -> bool>,
) -> bool {
    let exe_dir = exe_dir.as_ref();
    let uninstaller = exe_dir.join(UNINSTALLER_NAME);
    !under_program_files(exe_dir, env)
        && match exists {
            Some(exists) => exists(&uninstaller),
            None => uninstaller.exists(),
        }
}

/// An install for all users (under Program Files): the per-user installer must never be pointed there.
pub fn under_program_files(dir: impl AsRef<Path>, env: Option<&Env>) -> bool {
    let target = resolve(dir).to_string_lossy().to_lowercase();
    ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"]
        .iter()
        .any(|name| {
            let Some(root) = env_get(env, name).filter(|root| !root.is_empty()) else {
                return false;
            };
            let base = resolve(&root).to_string_lossy().to_lowercase();
            target == base
                || target.starts_with(&format!("{base}\\"))
                || target.starts_with(&format!("{base}/"))
        })
}

/// Record the folder an installed PlayOut runs from, for its installer: an update, or setup run by hand, goes into
/// this folder even after the user moved it (the installer's own registration still names the folder it was
/// installed to). reg.exe runs in the background; `warn` hears of a failure.
pub fn remember_install_dir(
    exe_dir: impl AsRef<Path>,
    warn: impl Fn(&str) + Send + 'static,
    env: Option<&Env>,
) {
    let exe_dir = exe_dir.as_ref();
    if !should_remember_install_dir(exe_dir, env, None) {
        return;
    }
    let args = install_dir_reg_args(exe_dir);
    let run = move || {
        let mut command = Command::new("reg.exe");
        command
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // windowsHide: CREATE_NO_WINDOW
            command.creation_flags(0x0800_0000);
        }
        let ran = command.spawn().and_then(|child| {
            super::child_job::std_child_ends_with_playout(&child);
            child.wait_with_output()
        });
        match ran {
            Ok(output) if output.status.success() => {}
            Ok(output) => warn(&format!(
                "could not record the install folder: Command failed: reg.exe {}\n{}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr)
            )),
            Err(err) => warn(&format!("could not record the install folder: {err}")),
        }
    };
    // execFile's callback: the caller never waits for reg.exe.
    if let Err(err) = std::thread::Builder::new()
        .name("install-dir".to_string())
        .spawn(run)
    {
        tracing::warn!("could not record the install folder: {err}");
    }
}

/// Where PlayOut's installer put it before 0.9.21 (the per-user default). A first install now goes to
/// `<profile>\Games\PlayOut`; an existing install stays where it is unless the user moves the folder.
pub fn old_default_install_dir(local_app_data: impl AsRef<Path>) -> PathBuf {
    local_app_data.as_ref().join("Programs").join("PlayOut")
}

fn same(a: &Path, b: &Path) -> bool {
    resolve(a).to_string_lossy().to_lowercase() == resolve(b).to_string_lossy().to_lowercase()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
struct MoveRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exe_dir: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallMove {
    /// It runs from another folder than at its last start (or this is the first start that records it).
    pub moved: bool,
    /// Folders PlayOut ran from before: paths saved inside them (emulators, their settings) are moved over.
    pub rebase_from: Vec<PathBuf>,
}

/// Where an installed PlayOut ran from before: the user moved the PlayOut folder (it is portable), or reinstalled it
/// elsewhere. The data folders beside PlayOut.exe moved with it; the absolute paths PlayOut saved inside the old
/// folder are rebased by the callers. Dev and portable runs share the same userData and are never installs: callers
/// skip this for them. The record (userData\install-dir.json) is written by [`record_install_move`].
pub fn read_install_move(
    exe_dir: impl AsRef<Path>,
    user_data: impl AsRef<Path>,
    local_app_data: impl AsRef<Path>,
) -> InstallMove {
    let exe_dir = exe_dir.as_ref();
    // Never recorded (no file, or not JSON): the first start of a version that records it. A record whose exeDir
    // is not text counts as none, whatever else it holds.
    let last: Option<PathBuf> =
        std::fs::read_to_string(user_data.as_ref().join("install-dir.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|parsed| {
                parsed
                    .get("exeDir")
                    .and_then(Value::as_str)
                    .filter(|dir| !dir.is_empty())
                    .map(PathBuf::from)
            });
    let mut candidates: Vec<PathBuf> = Vec::new();
    for dir in [last.clone(), Some(old_default_install_dir(local_app_data))]
        .into_iter()
        .flatten()
    {
        if !same(&dir, exe_dir) && !candidates.iter().any(|c| same(c, &dir)) {
            candidates.push(dir);
        }
    }
    InstallMove {
        moved: !last.is_some_and(|last| same(&last, exe_dir)),
        rebase_from: candidates,
    }
}

/// Record the folder PlayOut runs from (compared at the next start).
pub fn record_install_move(exe_dir: impl AsRef<Path>, user_data: impl AsRef<Path>) {
    let user_data = user_data.as_ref();
    let record = MoveRecord {
        exe_dir: Some(exe_dir.as_ref().to_string_lossy().into_owned()),
    };
    // A read-only profile: looked for again next start.
    let _ = std::fs::create_dir_all(user_data).and_then(|()| {
        let json = serde_json::to_string_pretty(&record).map_err(std::io::Error::other)?;
        std::fs::write(user_data.join("install-dir.json"), json)
    });
}
