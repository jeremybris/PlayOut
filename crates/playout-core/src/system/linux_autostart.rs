// "Start with the system" on Linux: an XDG autostart entry, ~/.config/autostart/playout.desktop, which every
// desktop environment runs at login. (The login items of `crate::host` only exist on Windows.)

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use crate::host::{host, PathName};
use crate::util::install_move::Env;

/// `env[name]`, from the process's environment when none is given; an empty value counts as absent.
fn env_value(env: Option<&Env>, name: &str) -> Option<String> {
    match env {
        Some(env) => env.get(name).cloned(),
        None => std::env::var(name).ok(),
    }
    .filter(|value| !value.is_empty())
}

/// `home` and `env` default to the user's home folder and the process's environment.
pub fn autostart_file(home: Option<&Path>, env: Option<&Env>) -> PathBuf {
    env_value(env, "XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            home.map(Path::to_path_buf)
                .unwrap_or_else(|| host().path(PathName::Home))
                .join(".config")
        })
        .join("autostart")
        .join("playout.desktop")
}

/// The program a login should start: the AppImage file itself (not its temporary mount), else this executable.
pub fn autostart_program(env: Option<&Env>) -> String {
    env_value(env, "APPIMAGE").unwrap_or_else(|| host().exe_path().to_string_lossy().into_owned())
}

/// Quote one argument for a desktop entry's Exec key (Desktop Entry Specification, "The Exec key").
pub fn quote_exec_arg(arg: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_-./:@%+=,".contains(c);
    if !arg.is_empty() && arg.chars().all(plain) {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    for c in arg.chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

pub fn autostart_entry(program: &str) -> String {
    [
        "[Desktop Entry]",
        "Type=Application",
        "Name=PlayOut",
        "Comment=Game launcher",
        &format!("Exec={} --autostart", quote_exec_arg(program)),
        "Terminal=false",
        "X-GNOME-Autostart-enabled=true",
        "",
    ]
    .join("\n")
}

static HIDDEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?im)^Hidden\s*=\s*true").expect("static regex"));

/// `file` defaults to [`autostart_file`].
pub async fn is_autostart_enabled(file: Option<&Path>) -> bool {
    let file = file.map_or_else(|| autostart_file(None, None), Path::to_path_buf);
    match tokio::fs::read(&file).await {
        Ok(text) => !HIDDEN.is_match(&String::from_utf8_lossy(&text)),
        Err(_) => false,
    }
}

/// `file` defaults to [`autostart_file`], `program` to [`autostart_program`].
pub async fn set_autostart(
    enabled: bool,
    file: Option<&Path>,
    program: Option<&str>,
) -> anyhow::Result<()> {
    let file = file.map_or_else(|| autostart_file(None, None), Path::to_path_buf);
    if !enabled {
        return match tokio::fs::remove_file(&file).await {
            Err(err) if err.kind() != ErrorKind::NotFound => Err(err.into()),
            _ => Ok(()),
        };
    }
    let program = program.map_or_else(|| autostart_program(None), str::to_string);
    if let Some(dir) = file.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    tokio::fs::write(&file, autostart_entry(&program)).await?;
    Ok(())
}
