//! Game controller detection through an emulator's own SDL2.dll (Ryujinx binds each controller by an id computed from
//! the SDL joystick GUID, so the id must come from the same SDL build and hints the emulator uses). A 64-bit
//! PowerShell compiles a small P/Invoke class against the absolute DLL path, enumerates the game controllers and
//! prints JSON; nothing is installed and no window is shown.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::emulator_setup::run::encoded_power_shell_args;
use crate::emulator_setup::types::{Runner, RunnerOptions};
use crate::logger::Logger;

/// One SDL game controller, in SDL's device index order.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SdlPad {
    /// The 16 raw SDL_JoystickGUID bytes as 32 lower-case hex characters (memory order).
    pub guid: String,
    /// SDL_GameControllerNameForIndex (may be empty).
    pub name: String,
}

/// The SDL hints Ryujinx 1.3.3 sets before SDL_Init (Ryujinx.SDL2.Common/SDL2Driver.cs); they decide the GUID.
pub const RYUJINX_SDL_HINTS: [(&str, &str); 6] = [
    ("SDL_JOYSTICK_HIDAPI_PS4_RUMBLE", "1"),
    ("SDL_JOYSTICK_HIDAPI_PS5_RUMBLE", "1"),
    ("SDL_JOYSTICK_ALLOW_BACKGROUND_EVENTS", "1"),
    ("SDL_JOYSTICK_HIDAPI_SWITCH_HOME_LED", "0"),
    ("SDL_JOYSTICK_HIDAPI_JOY_CONS", "1"),
    ("SDL_JOYSTICK_HIDAPI_COMBINE_JOY_CONS", "0"),
];

/// PowerShell single-quoted string literal.
fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// C# verbatim string literal.
fn cs_verbatim(s: &str) -> String {
    format!("@\"{}\"", s.replace('"', "\"\""))
}

/// The PowerShell script that loads `dll_path` (an absolute SDL2.dll path), applies `hints`, initialises SDL's
/// events + game controller + joystick subsystems, pumps events for about 500 ms (RawInput/WGI/HIDAPI devices arrive
/// asynchronously), lists the game controllers and prints `{"pads":[{"guid":"<32 hex>","name":"..."}]}` as UTF-8.
/// Exits 1 with the message on stderr when the DLL cannot be loaded or SDL_Init fails.
pub fn sdl_pads_script(dll_path: impl AsRef<Path>, hints: &[(&str, &str)]) -> String {
    let dll = cs_verbatim(&dll_path.as_ref().to_string_lossy());
    let imp = format!("[DllImport({dll}, CallingConvention = CallingConvention.Cdecl)]");
    let hint_calls = hints
        .iter()
        .map(|(k, v)| {
            format!(
                "[PlayOutSdlPads]::SDL_SetHint({}, {}) | Out-Null",
                ps_quote(k),
                ps_quote(v)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    // The C# source goes in a single-quoted here-string, so PowerShell expands nothing inside it.
    let lines: Vec<String> = vec![
        "$ErrorActionPreference = 'Stop'".to_string(),
        "$ProgressPreference = 'SilentlyContinue'".to_string(),
        "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8".to_string(),
        "try {".to_string(),
        "Add-Type -TypeDefinition @'".to_string(),
        "using System;".to_string(),
        "using System.Collections.Generic;".to_string(),
        "using System.Runtime.InteropServices;".to_string(),
        "using System.Text;".to_string(),
        "public static class PlayOutSdlPads {".to_string(),
        format!("  {imp} public static extern int SDL_SetHint([MarshalAs(UnmanagedType.LPStr)] string name, [MarshalAs(UnmanagedType.LPStr)] string value);"),
        format!("  {imp} public static extern int SDL_Init(uint flags);"),
        format!("  {imp} public static extern void SDL_Quit();"),
        format!("  {imp} public static extern void SDL_PumpEvents();"),
        format!("  {imp} public static extern int SDL_NumJoysticks();"),
        format!("  {imp} public static extern int SDL_IsGameController(int index);"),
        format!("  {imp} public static extern Guid SDL_JoystickGetDeviceGUID(int index);"),
        format!("  {imp} public static extern IntPtr SDL_GameControllerNameForIndex(int index);"),
        format!("  {imp} public static extern IntPtr SDL_GetError();"),
        "  public static string Utf8(IntPtr p) {".to_string(),
        "    if (p == IntPtr.Zero) return \"\";".to_string(),
        "    var bytes = new List<byte>();".to_string(),
        "    for (int i = 0; ; i++) { byte b = Marshal.ReadByte(p, i); if (b == 0) break; bytes.Add(b); }".to_string(),
        "    return Encoding.UTF8.GetString(bytes.ToArray());".to_string(),
        "  }".to_string(),
        "  public static void Pump() {".to_string(),
        "    for (int i = 0; i < 10; i++) { SDL_PumpEvents(); System.Threading.Thread.Sleep(50); }".to_string(),
        "    SDL_PumpEvents();".to_string(),
        "  }".to_string(),
        "  public static string Hex(Guid g) {".to_string(),
        "    return BitConverter.ToString(g.ToByteArray()).Replace(\"-\", \"\").ToLowerInvariant();".to_string(),
        "  }".to_string(),
        "}".to_string(),
        "'@".to_string(),
        hint_calls,
        // SDL_INIT_EVENTS | SDL_INIT_GAMECONTROLLER | SDL_INIT_JOYSTICK
        "if ([PlayOutSdlPads]::SDL_Init(0x6200) -ne 0) { throw (\"SDL_Init failed: \" + [PlayOutSdlPads]::Utf8([PlayOutSdlPads]::SDL_GetError())) }".to_string(),
        "try {".to_string(),
        "  [PlayOutSdlPads]::Pump()".to_string(),
        "  $pads = @()".to_string(),
        "  $count = [PlayOutSdlPads]::SDL_NumJoysticks()".to_string(),
        "  for ($i = 0; $i -lt $count; $i++) {".to_string(),
        "    if ([PlayOutSdlPads]::SDL_IsGameController($i) -eq 0) { continue }".to_string(),
        "    $guid = [PlayOutSdlPads]::Hex([PlayOutSdlPads]::SDL_JoystickGetDeviceGUID($i))".to_string(),
        "    $name = [PlayOutSdlPads]::Utf8([PlayOutSdlPads]::SDL_GameControllerNameForIndex($i))".to_string(),
        "    $pads += New-Object PSObject -Property @{ guid = $guid; name = $name }".to_string(),
        "  }".to_string(),
        "  ConvertTo-Json -InputObject @{ pads = @($pads) } -Compress -Depth 3".to_string(),
        "} finally {".to_string(),
        "  [PlayOutSdlPads]::SDL_Quit()".to_string(),
        "}".to_string(),
        "} catch {".to_string(),
        "  [Console]::Error.WriteLine($_.Exception.Message)".to_string(),
        "  exit 1".to_string(),
        "}".to_string(),
    ];
    lines.join("\n")
}

fn is_guid(text: &str) -> bool {
    text.len() == 32
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Parse the script's output; `None` when it is not the expected JSON.
pub fn parse_sdl_pads(stdout: &str) -> Option<Vec<SdlPad>> {
    let start = stdout.find('{')?;
    let data: Value = serde_json::from_str(stdout[start..].trim()).ok()?;
    let pads = data.get("pads")?.as_array()?;
    let mut out = Vec::new();
    for p in pads {
        let guid = p
            .get("guid")
            .and_then(Value::as_str)
            .map(str::to_lowercase)
            .unwrap_or_default();
        if !is_guid(&guid) {
            continue;
        }
        out.push(SdlPad {
            guid,
            name: p
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        });
    }
    Some(out)
}

/// `text.slice(0, units)` (UTF-16 code units, as JavaScript counts).
fn utf16_prefix(text: &str, units: usize) -> String {
    let all: Vec<u16> = text.encode_utf16().collect();
    String::from_utf16_lossy(&all[..all.len().min(units)])
}

/// List the game controllers SDL sees through `dll_path` with the given hints. `None` when PowerShell, the DLL or SDL
/// failed (logged); an empty list when it worked and no controller is connected.
pub async fn detect_sdl_pads(
    run: &Runner,
    log: &Logger,
    dll_path: impl AsRef<Path>,
    hints: &[(&str, &str)],
) -> anyhow::Result<Option<Vec<SdlPad>>> {
    let result = run(
        "powershell.exe",
        &encoded_power_shell_args(&sdl_pads_script(dll_path, hints)),
        Some(RunnerOptions {
            cwd: None,
            timeout_ms: Some(60_000),
        }),
    )
    .await?;
    if result.code != Some(0) {
        log.warn(format!(
            "SDL controller detection failed ({}): {}",
            match result.code {
                // Unsigned, as Node reads a Windows exit code.
                Some(code) => (code as u32).to_string(),
                None => "null".to_string(),
            },
            result.stderr.trim()
        ));
        return Ok(None);
    }
    let pads = parse_sdl_pads(&result.stdout);
    if pads.is_none() {
        log.warn(format!(
            "SDL controller detection printed unexpected output: {}",
            utf16_prefix(&result.stdout, 200)
        ));
    }
    Ok(pads)
}
