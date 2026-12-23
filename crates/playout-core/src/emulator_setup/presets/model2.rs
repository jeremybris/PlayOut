//! Model 2 Emulator 1.1a (closed source; the archive ships a complete `EMULATOR.INI`, which is only merged into). The
//! file is ANSI, so it is read and written as 'latin1' (byte for byte).
//!
//! Fullscreen: `[Renderer] AutoFull=1` (Video > Auto switch to fullscreen: fullscreen as soon as the game has loaded;
//! there is no command-line flag). The emulator saves its menu options on exit, so it is set only the first time.
//! FullScreenWidth/Height stay at the shipped 640x480.
//!
//! Controller: `[Input] XInput=1` (support for Xbox 360 compatible pads, shipped 0), set only while it is still the
//! shipped 0. The emulator crashes at start with XInput on and no xinput1_3.dll (the DirectX 9 runtime the setup
//! installs), so while that DLL is missing it stays off and the presets end with a PresetDeferredError: they run again
//! at the next launch, and turn XInput on then if it is still 0 and the DLL is there. Button maps are per game
//! (`CFG\<romset>.input`, made by Game > Config Controls); none are written.

use std::path::{Path, PathBuf};

use indexmap::IndexMap;

use super::keys::ini_value;
use super::types::{PresetContext, PresetDeferredError};
use crate::emulator_setup::ini::{
    read_ini_section, set_ini_values, IniStyle, ReadIniSectionOptions, SetIniValuesOptions,
    TextEncoding,
};
use crate::util::text::js_trim;

#[cfg(test)]
thread_local! {
    /// Tests: stands in for the `SystemRoot` environment variable (the TypeScript tests set `process.env.SystemRoot`;
    /// the process environment is shared by tests running at the same time, so each test thread has its own here).
    pub(crate) static SYSTEM_ROOT_FOR_TESTS: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

fn system_root() -> PathBuf {
    #[cfg(test)]
    if let Some(root) = SYSTEM_ROOT_FOR_TESTS.with(|r| r.borrow().clone()) {
        return root;
    }
    std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("C:\\Windows"))
}

/// The 32-bit xinput1_3.dll of the DirectX 9 June 2010 runtime (EMULATOR.EXE is 32-bit).
pub fn xinput_dll() -> PathBuf {
    system_root().join("SysWOW64").join("xinput1_3.dll")
}

async fn exists(path: &Path) -> bool {
    tokio::fs::metadata(path).await.is_ok()
}

const ANSI: TextEncoding = TextEncoding::Latin1;

fn one(key: &str, value: &str) -> IndexMap<String, String> {
    let mut values = IndexMap::new();
    values.insert(key.to_string(), value.to_string());
    values
}

pub async fn apply_presets(ctx: &PresetContext) -> anyhow::Result<()> {
    let ini = ctx.emu_dir.join("EMULATOR.INI");
    let tight_ansi = Some(SetIniValuesOptions {
        style: Some(IniStyle::Tight),
        encoding: Some(ANSI),
    });
    if !exists(&ini).await {
        if ctx.first_time {
            ctx.log.warn(format!(
                "Model 2: {} is missing; leaving it alone (the archive ships the full file)",
                ini.to_string_lossy()
            ));
        }
        return Ok(());
    }
    if ctx.first_time {
        set_ini_values(&ini, "Renderer", &one("AutoFull", "1"), tight_ansi).await?;
    }

    // The shipped line is 'XInput=0\t\t\t;Enable support for Xbox360 compatible devices'. A missing key is only
    // added the first time; later runs turn on nothing but the shipped 0.
    let input = read_ini_section(
        &ini,
        "Input",
        Some(ReadIniSectionOptions {
            encoding: Some(ANSI),
        }),
    )
    .await?;
    let xinput = ini_value(input.as_deref(), "XInput")
        .map(|v| js_trim(v.split(';').next().unwrap_or_default()).to_string());
    let leave = match &xinput {
        None => !ctx.first_time,
        Some(value) => value != "0",
    };
    if leave {
        return Ok(());
    }
    if !exists(&xinput_dll()).await {
        ctx.log.warn(
            "Model 2: xinput1_3.dll (DirectX 9 runtime) is missing; leaving XInput off until it is installed",
        );
        return Err(PresetDeferredError::new(
            "Model 2: xinput1_3.dll is missing; XInput is turned on at a later launch",
        )
        .into());
    }
    set_ini_values(&ini, "Input", &one("XInput", "1"), tight_ansi).await?;
    Ok(())
}
