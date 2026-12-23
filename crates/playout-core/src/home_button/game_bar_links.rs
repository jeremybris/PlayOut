//! Xbox Game Bar's links (ms-gamebar:, ms-gamingoverlay:): Windows, Win+G and other programs open Game Bar through
//! them, among them launchers that read the Guide button themselves (Winhanced opens Game Bar this way). While the
//! home button keeps Game Bar off, each link is pointed at a program that does nothing (systray.exe, which exits at
//! once), in the user's own HKCU\Software\Classes (no admin). What was there before is recorded and put back.

use std::future::Future;
use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};

use super::io::{reg_delete_value, reg_query, CommandResult, RegData, RunCommand};

pub const GAME_BAR_LINKS: [&str; 2] = ["ms-gamebar", "ms-gamingoverlay"];

/// A field that may be left out but, when there, must hold a value (zod's `.optional()` refuses null).
pub(crate) fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// A field that must be there and may hold null (zod's `.nullable()`).
pub(crate) fn nullable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

/// A field that may be left out, and may hold null (zod's `.nullable().optional()`): None = left out,
/// Some(None) = null.
pub(crate) fn nullable_present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// What one link's key held before PlayOut changed it. The optional fields were added later: a record without them
/// (written by 0.1.88's first build) is treated as "it was there", so a restore never removes what it cannot prove
/// PlayOut added.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GameBarLinkRecord {
    /// The link's HKCU key existed.
    pub key_existed: bool,
    /// Its shell subkey existed.
    pub shell_existed: bool,
    /// Its shell\open subkey existed.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub open_existed: Option<bool>,
    /// Its shell\open\command subkey existed.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub command_key_existed: Option<bool>,
    /// The open command (shell\open\command's default value) before; None when there was none.
    #[serde(deserialize_with = "nullable")]
    pub command: Option<String>,
    /// That command's value type (REG_SZ or REG_EXPAND_SZ). None: not recorded; Some(None): recorded as none.
    #[serde(
        default,
        deserialize_with = "nullable_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub command_type: Option<Option<String>>,
    /// The link's key had a default value of its own.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub key_default: Option<bool>,
    /// Its "URL Protocol" value before. None: not recorded; Some(None): there was none.
    #[serde(
        default,
        deserialize_with = "nullable_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub url_protocol: Option<Option<String>>,
    /// The NoOpenWith value existed.
    pub no_open_with: bool,
}

pub fn link_key(link: &str) -> String {
    format!("HKCU\\Software\\Classes\\{link}")
}

/// The command that opens nothing. `system_root`: None = %SystemRoot%, else C:\Windows.
pub fn no_op_command(system_root: Option<&str>) -> String {
    let system_root = match system_root {
        Some(root) => root.to_string(),
        None => std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string()),
    };
    format!("\"{system_root}\\System32\\systray.exe\"")
}

/// JavaScript's String.prototype.trim().
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || c == '\u{FEFF}')
}

/// What a failed command said: its error output, else its output.
fn failure_text(r: &CommandResult) -> &str {
    js_trim(if r.stderr.is_empty() {
        &r.stdout
    } else {
        &r.stderr
    })
}

fn done(r: &CommandResult, what: &str) -> anyhow::Result<()> {
    if r.code != Some(0) {
        anyhow::bail!("{what} failed: {}", failure_text(r));
    }
    Ok(())
}

fn lines_of(stdout: &str) -> Vec<String> {
    stdout
        .replace('\r', "")
        .split('\n')
        .map(str::to_string)
        .collect()
}

/// Whether a reg.exe query found nothing (exit 1). Any other failure (a timeout, access denied) is an error, so a
/// reading that failed is never taken for "absent" and recorded as an original.
fn absent(r: &CommandResult) -> anyhow::Result<bool> {
    match r.code {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        code => {
            let text = failure_text(r);
            if text.is_empty() {
                match code {
                    Some(code) => anyhow::bail!("reg query failed: exit {code}"),
                    None => anyhow::bail!("reg query failed: exit null"),
                }
            }
            anyhow::bail!("reg query failed: {text}")
        }
    }
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}

pub async fn reg_key_exists(run: &RunCommand, key: &str) -> anyhow::Result<bool> {
    Ok(!absent(
        &run("reg.exe", &strings(&["query", key]), None).await,
    )?)
}

/// A key's default value with its type ([`reg_default_value`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegDefaultValue {
    pub r#type: String,
    pub data: String,
}

// JavaScript's \s also has the byte order mark, and its `.` stops at every line end.
static HAS_TYPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\s\x{FEFF}]REG_[A-Z_]+").expect("a constant pattern"));
static TYPE_AND_DATA: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\s\x{FEFF}](REG_[A-Z_]+)(?:[ \t]+([^\n\r\x{2028}\x{2029}]*))?$")
        .expect("a constant pattern")
});

/// A key's default value with its type; None when it has none (or the key does not exist).
pub async fn reg_default_value(
    run: &RunCommand,
    key: &str,
) -> anyhow::Result<Option<RegDefaultValue>> {
    let r = run("reg.exe", &strings(&["query", key, "/ve"]), None).await;
    if absent(&r)? {
        return Ok(None);
    }
    // `    (Default)    REG_SZ    value` (the name is translated on other languages: the type marks the line).
    let lines = lines_of(&r.stdout);
    let Some(line) = lines.iter().find(|l| HAS_TYPE.is_match(l)) else {
        return Ok(None);
    };
    let Some(m) = TYPE_AND_DATA.captures(line) else {
        return Ok(None);
    };
    let r#type = &m[1];
    if r#type == "REG_NONE" {
        return Ok(None);
    }
    // reg.exe answers an unset default with placeholder text ("(value not set)", translated on other languages). An
    // unset default is left out of the key's own listing, so the value is real only when that listing has the line.
    let all = run("reg.exe", &strings(&["query", key]), None).await;
    if absent(&all)? || !lines_of(&all.stdout).contains(line) {
        return Ok(None);
    }
    Ok(Some(RegDefaultValue {
        r#type: r#type.to_string(),
        data: js_trim(m.get(2).map_or("", |g| g.as_str())).to_string(),
    }))
}

/// A key's default value as text; None when it has none (or the key does not exist).
pub async fn reg_default(run: &RunCommand, key: &str) -> anyhow::Result<Option<String>> {
    Ok(reg_default_value(run, key).await?.map(|v| v.data))
}

async fn set_default(
    run: &RunCommand,
    key: &str,
    data: &str,
    r#type: Option<&str>,
) -> anyhow::Result<()> {
    let r#type = r#type.unwrap_or("REG_SZ");
    done(
        &run(
            "reg.exe",
            &strings(&["add", key, "/ve", "/t", r#type, "/d", data, "/f"]),
            None,
        )
        .await,
        "reg add",
    )
}

async fn set_string(run: &RunCommand, key: &str, name: &str, data: &str) -> anyhow::Result<()> {
    done(
        &run(
            "reg.exe",
            &strings(&["add", key, "/v", name, "/t", "REG_SZ", "/d", data, "/f"]),
            None,
        )
        .await,
        "reg add",
    )
}

/// Delete a key; one already gone is fine.
async fn delete_key(run: &RunCommand, key: &str) -> anyhow::Result<()> {
    let r = run("reg.exe", &strings(&["delete", key, "/f"]), None).await;
    if r.code != Some(0) && r.code != Some(1) {
        done(&r, "reg delete")?;
    }
    Ok(())
}

/// Delete a key's default value; one already gone is fine.
async fn delete_default(run: &RunCommand, key: &str) -> anyhow::Result<()> {
    let r = run("reg.exe", &strings(&["delete", key, "/ve", "/f"]), None).await;
    if r.code != Some(0) && r.code != Some(1) {
        done(&r, "reg delete")?;
    }
    Ok(())
}

/// Whether every link already opens nothing. `command`: None = [`no_op_command`].
pub async fn links_off(run: &RunCommand, command: Option<&str>) -> anyhow::Result<bool> {
    let command = command.map_or_else(|| no_op_command(None), str::to_string);
    for link in GAME_BAR_LINKS {
        let now = reg_default(run, &format!("{}\\shell\\open\\command", link_key(link))).await?;
        if now.as_deref() != Some(command.as_str()) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Point every link that still opens Game Bar at the no-op command. `record` is called with each link's previous
/// state before it is changed (and not for a link already off), so a crash in between never loses an original.
pub async fn turn_links_off<F, Fut>(
    run: &RunCommand,
    mut record: F,
    command: Option<&str>,
) -> anyhow::Result<Vec<String>>
where
    F: FnMut(String, GameBarLinkRecord) -> Fut + Send,
    Fut: Future<Output = anyhow::Result<()>> + Send,
{
    let command = command.map_or_else(|| no_op_command(None), str::to_string);
    let mut changed: Vec<String> = Vec::new();
    for link in GAME_BAR_LINKS {
        let key = link_key(link);
        let command_key = format!("{key}\\shell\\open\\command");
        let current = reg_default_value(run, &command_key).await?;
        if current.as_ref().map(|c| c.data.as_str()) == Some(command.as_str()) {
            continue;
        }
        let key_default = reg_default_value(run, &key).await?.is_some();
        let before =
            GameBarLinkRecord {
                key_existed: reg_key_exists(run, &key).await?,
                shell_existed: reg_key_exists(run, &format!("{key}\\shell")).await?,
                open_existed: Some(reg_key_exists(run, &format!("{key}\\shell\\open")).await?),
                command_key_existed: Some(reg_key_exists(run, &command_key).await?),
                command: current.as_ref().map(|c| c.data.clone()),
                command_type: Some(current.as_ref().map(|c| c.r#type.clone())),
                key_default: Some(key_default),
                url_protocol: Some(reg_query(run, &key, "URL Protocol").await?.map(
                    |v| match v.data {
                        RegData::Number(n) => n.to_string(),
                        RegData::Text(text) => text,
                    },
                )),
                no_open_with: reg_query(run, &key, "NoOpenWith").await?.is_some(),
            };
        record(link.to_string(), before).await?;
        if !key_default {
            set_default(run, &key, &format!("URL:{link}"), None).await?;
        }
        set_string(run, &key, "URL Protocol", "").await?;
        set_string(run, &key, "NoOpenWith", "").await?;
        // The command last: until it is written, the link still opens Game Bar and a restore still recognises it.
        set_default(run, &command_key, &command, None).await?;
        changed.push(link.to_string());
    }
    Ok(changed)
}

/// Put each recorded link back as it was, where it still opens nothing or still has its original command (an apply
/// that stopped part way). A link changed since, by Windows or the user, is left alone.
pub async fn restore_links(
    run: &RunCommand,
    records: &IndexMap<String, GameBarLinkRecord>,
    command: Option<&str>,
) -> anyhow::Result<()> {
    let command = command.map_or_else(|| no_op_command(None), str::to_string);
    for (link, before) in records {
        if !GAME_BAR_LINKS.contains(&link.as_str()) {
            continue;
        }
        let key = link_key(link);
        let command_key = format!("{key}\\shell\\open\\command");
        let now = reg_default(run, &command_key).await?;
        if now.as_deref() != Some(command.as_str()) && now != before.command {
            continue;
        }
        if !before.key_existed {
            delete_key(run, &key).await?;
            continue;
        }
        // The values first and the command last: a restore that stops part way still finds the no-op and tries again.
        if !before.no_open_with {
            reg_delete_value(run, &key, "NoOpenWith").await?;
        }
        match &before.url_protocol {
            Some(None) => reg_delete_value(run, &key, "URL Protocol").await?,
            Some(Some(value)) if !value.is_empty() => {
                set_string(run, &key, "URL Protocol", value).await?
            }
            _ => {}
        }
        if before.key_default == Some(false) {
            delete_default(run, &key).await?;
        }
        if !before.shell_existed {
            delete_key(run, &format!("{key}\\shell")).await?;
        } else if before.open_existed == Some(false) {
            delete_key(run, &format!("{key}\\shell\\open")).await?;
        } else if let Some(original) = &before.command {
            let r#type = before.command_type.clone().flatten();
            set_default(run, &command_key, original, r#type.as_deref()).await?;
        } else if before.command_key_existed == Some(false) {
            delete_key(run, &command_key).await?;
        } else {
            delete_default(run, &command_key).await?;
        }
    }
    Ok(())
}
