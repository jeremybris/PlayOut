//! The no-driver half of a power profile: the Windows power mode (the overlay, for AC and for battery), the CPU
//! maximum state and CPU boost (on AC and on battery) of the power plan, and on ASUS PCs the firmware's thermal
//! policy. None of it needs admin.
//!
//! The first time PlayOut changes anything, what Windows had before is saved to `before.json` (in PlayOut's data
//! folder, so a crash does not lose it); 'none' puts exactly that back and forgets it. A piece whose original could
//! not be read (a timed-out read, a cold PowerShell worker) is never changed: it is left as it is, the status says
//! so, and the next apply tries to read it again (PlayOut has not touched it, so what it reads then is still the
//! original).
//!
//! The power mode is kept as the raw overlay GUIDs of both sources, so 'Better performance' (3af9b8d9) comes back as
//! itself and unplugging during a game does not mix up the two. Which sources PlayOut actually changed is kept too:
//! without PowerSetUserConfiguredAC/DCPowerMode (before Windows 11 22H2) only the current source can be set, so a
//! source changed while plugged in cannot be put back on battery. That source then stays saved (and the status says
//! so) until a later restore runs on it.
//!
//! The processor values are kept per plan, with the GUID of the plan they were read from, and written to that plan
//! only (see powercfg.rs). When the user (or an OEM tool) switches plans while a profile is on, the next apply saves
//! the new plan's own values before changing it, and 'none' puts every plan PlayOut changed back.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::anyhow;
use chrono::{DateTime, SecondsFormat, Utc};
use parking_lot::Mutex;
use playout_shared::overlay::{PowerProfileConfig, WindowsPowerMode};
use playout_shared::translate_vars;
use playout_shared::types::PowerMode;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::asus::{asus_caps, asus_mode_devid, asus_mode_value, AsusModeDevice};
use super::native::{OverlayApi, OverlaySource, OverlayValues, PerfNative};
use super::powercfg::{
    cpu_values_for_profile, normalize_guid, parse_cpu_values, write_cpu_power, CpuPowerValues,
};
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::system::power::{overlay_args, CommandRunner};

pub fn unread_message() -> String {
    t_main("mainPerformance.profiles.unread", None)
}

/// PORT-NOTE: a private `'ac' | 'dc'` union in TypeScript; here the enum native.rs gave the same union, public because
/// [`pending_overlay_message`] takes it.
pub type PowerSource = OverlaySource;

/// A source changed by `powercfg /overlaysetactive` (current source only) that this restore could not reach.
pub fn pending_overlay_message(s: PowerSource) -> String {
    match s {
        PowerSource::Dc => t_main("mainPerformance.profiles.pendingBattery", None),
        PowerSource::Ac => t_main("mainPerformance.profiles.pendingPluggedIn", None),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PlanValues {
    pub scheme: String,
    pub values: CpuPowerValues,
}

/// `BeforeState['overlayTouched']`: the overlay sources PlayOut changed.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OverlayTouched {
    pub ac: bool,
    pub dc: bool,
}

/// `BeforeState['asus']`: the thermal policy device and its value from before.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BeforeAsus {
    pub device: AsusModeDevice,
    /// None when it could not be read (restored to 0). Written as `null`, as the TypeScript did.
    pub value: Option<i64>,
}

/// PORT-NOTE: every field is always written (`null` included), exactly like `JSON.stringify` of the TypeScript
/// object, so `before.json` stays byte-compatible.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BeforeState {
    /// Always 2.
    pub version: u32,
    pub captured_at: String,
    /// Each plan PlayOut changed (or is about to), with its processor values from before; empty until read.
    pub processor: Vec<PlanValues>,
    /// The power mode overlays of AC and DC; None until they could be read. A None side is one Windows has none for.
    pub overlay: Option<OverlayValues>,
    /// The overlay sources PlayOut changed (so the ones to put back).
    pub overlay_touched: OverlayTouched,
    /// The ASUS firmware was probed (asus below is then final: None on other PCs).
    pub asus_read: bool,
    /// The ASUS thermal policy, when the PC has one; `value` None when it could not be read (restored to 0).
    pub asus: Option<BeforeAsus>,
}

static NULL: Value = Value::Null;

/// `o[key]` of a JS value: `undefined` (here null) on anything that is not an object with that key.
fn field<'a>(v: &'a Value, key: &str) -> &'a Value {
    v.get(key).unwrap_or(&NULL)
}

/// JS truthiness of an optional string (`!!x`).
fn truthy(s: &Option<String>) -> bool {
    s.as_deref().is_some_and(|s| !s.is_empty())
}

/// `v && typeof v === 'object'` (arrays included, as in JS).
fn is_js_object(v: &Value) -> bool {
    v.is_object() || v.is_array()
}

fn parse_plan(p: &Value) -> Option<PlanValues> {
    if !is_js_object(p) {
        return None;
    }
    let scheme = normalize_guid(field(p, "scheme"))?;
    let values = parse_cpu_values(field(p, "values"))?;
    Some(PlanValues { scheme, values })
}

pub fn parse_before(raw: &Value) -> Option<BeforeState> {
    if !is_js_object(raw) {
        return None;
    }
    let o = raw;
    if field(o, "version").as_f64() != Some(2.0) {
        return None;
    }
    let mut processor: Vec<PlanValues> = Vec::new();
    let single = [field(o, "processor").clone()];
    let plans: &[Value] = match field(o, "processor") {
        Value::Array(list) => list,
        _ => &single,
    };
    for p in plans {
        if let Some(plan) = parse_plan(p) {
            if !processor.iter().any(|x| x.scheme == plan.scheme) {
                processor.push(plan);
            }
        }
    }
    let mut overlay: Option<OverlayValues> = None;
    let ov = field(o, "overlay");
    if is_js_object(ov) {
        overlay = Some(OverlayValues {
            ac: normalize_guid(field(ov, "ac")),
            dc: normalize_guid(field(ov, "dc")),
        });
    }
    let has_ac = overlay.as_ref().is_some_and(|v| truthy(&v.ac));
    let has_dc = overlay.as_ref().is_some_and(|v| truthy(&v.dc));
    // Without the record (a state written before it existed), every source with a value counts as changed.
    let t = field(o, "overlayTouched");
    let touched = if is_js_object(t) {
        OverlayTouched {
            ac: field(t, "ac") == &Value::Bool(true),
            dc: field(t, "dc") == &Value::Bool(true),
        }
    } else {
        OverlayTouched {
            ac: has_ac,
            dc: has_dc,
        }
    };
    let mut asus: Option<BeforeAsus> = None;
    let a = field(o, "asus");
    let device = match field(a, "device").as_str() {
        Some("vivo") => Some(AsusModeDevice::Vivo),
        Some("rog") => Some(AsusModeDevice::Rog),
        _ => None,
    };
    if let Some(device) = device {
        let value = field(a, "value")
            .as_f64()
            .filter(|n| n.fract() == 0.0 && *n >= 0.0 && *n <= 3.0)
            .map(|n| n as i64);
        asus = Some(BeforeAsus { device, value });
    }
    Some(BeforeState {
        version: 2,
        captured_at: field(o, "capturedAt")
            .as_str()
            .map(str::to_string)
            .unwrap_or_default(),
        processor,
        overlay,
        overlay_touched: OverlayTouched {
            ac: touched.ac && has_ac,
            dc: touched.dc && has_dc,
        },
        asus_read: field(o, "asusRead") == &Value::Bool(true) || asus.is_some(),
        asus,
    })
}

pub struct ProfileDeps {
    pub native: Arc<dyn PerfNative>,
    pub run: CommandRunner,
    /// Where the "before" state is kept.
    pub state_file: PathBuf,
    pub log: Logger,
    pub now: Option<Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>>,
}

/// `err.message`.
fn error_text(err: &anyhow::Error) -> String {
    err.to_string()
}

/// The overlay GUID of a power mode (the one powercfg /overlaysetactive takes).
pub fn overlay_guid_of(mode: WindowsPowerMode) -> String {
    // WindowsPowerMode and PowerMode are the same three strings (one TS union under two names).
    let mode = match mode {
        WindowsPowerMode::Efficiency => PowerMode::Efficiency,
        WindowsPowerMode::Balanced => PowerMode::Balanced,
        WindowsPowerMode::Performance => PowerMode::Performance,
    };
    overlay_args(mode).into_iter().nth(1).unwrap_or_default()
}

/// The sources a write reaches: both with the API, else only the current one.
fn reachable(how: &OverlayApi) -> OverlayTouched {
    if how.api {
        OverlayTouched { ac: true, dc: true }
    } else {
        OverlayTouched {
            ac: !how.on_battery,
            dc: how.on_battery,
        }
    }
}

/// JS `String.prototype.trim`'s white space (WhiteSpace + LineTerminator).
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| {
        matches!(
            c,
            '\u{0009}'
                ..='\u{000D}'
                    | '\u{0020}'
                    | '\u{00A0}'
                    | '\u{1680}'
                    | '\u{2000}'
                ..='\u{200A}'
                    | '\u{2028}'
                    | '\u{2029}'
                    | '\u{202F}'
                    | '\u{205F}'
                    | '\u{3000}'
                    | '\u{FEFF}'
        )
    })
}

/// `text.trim().split(/\r?\n/)[0]`.
fn first_line(text: &str) -> &str {
    let trimmed = js_trim(text);
    let line = trimmed.split('\n').next().unwrap_or("");
    line.strip_suffix('\r').unwrap_or(line)
}

fn tmp_path(file: &Path) -> PathBuf {
    let mut name = OsString::from(file.as_os_str());
    name.push(".tmp");
    PathBuf::from(name)
}

/// What [`create_profile_applier`] makes (the TS `ProfileApplier` interface and the closures behind it).
pub struct ProfileApplier {
    deps: ProfileDeps,
    /// Outer None: not loaded yet (the TS `undefined`); inner None: nothing saved.
    cached: Mutex<Option<Option<BeforeState>>>,
}

pub fn create_profile_applier(deps: ProfileDeps) -> ProfileApplier {
    ProfileApplier {
        deps,
        cached: Mutex::new(None),
    }
}

impl ProfileApplier {
    fn now(&self) -> DateTime<Utc> {
        match &self.deps.now {
            Some(now) => now(),
            None => Utc::now(),
        }
    }

    async fn load_before(&self) -> Option<BeforeState> {
        if let Some(cached) = self.cached.lock().as_ref() {
            return cached.clone();
        }
        let loaded = match tokio::fs::read(&self.deps.state_file).await {
            // Lossy, as Node's 'utf8': a bad byte in one string must not lose the originals saved beside it.
            Ok(bytes) => serde_json::from_str::<Value>(&String::from_utf8_lossy(&bytes))
                .ok()
                .and_then(|raw| parse_before(&raw)),
            Err(_) => None,
        };
        *self.cached.lock() = Some(loaded.clone());
        loaded
    }

    async fn save_before(&self, state: Option<BeforeState>) -> anyhow::Result<()> {
        *self.cached.lock() = Some(state.clone());
        let file = &self.deps.state_file;
        let Some(state) = state else {
            return match tokio::fs::remove_file(file).await {
                Ok(()) => Ok(()),
                Err(err) if crate::util::fs::is_missing(&err) => Ok(()),
                Err(err) => Err(err.into()),
            };
        };
        if let Some(parent) = file.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let tmp = tmp_path(file);
        tokio::fs::write(&tmp, serde_json::to_string_pretty(&state)?).await?;
        tokio::fs::rename(&tmp, file).await?;
        Ok(())
    }

    async fn try_save(&self, state: &BeforeState, loaded: Option<&BeforeState>) {
        if Some(state) == loaded {
            return;
        }
        if let Err(err) = self.save_before(Some(state.clone())).await {
            *self.cached.lock() = Some(Some(state.clone()));
            self.deps.log.warn(format!(
                "performance: could not save the current settings: {}",
                error_text(&err)
            ));
        }
    }

    fn fresh(&self) -> BeforeState {
        BeforeState {
            version: 2,
            captured_at: self.now().to_rfc3339_opts(SecondsFormat::Millis, true),
            processor: Vec::new(),
            overlay: None,
            overlay_touched: OverlayTouched::default(),
            asus_read: false,
            asus: None,
        }
    }

    /// Read what Windows has now for every piece not captured yet, including the active plan when PlayOut has not
    /// changed it before. Pieces already captured keep their first value; a failed read leaves the missing pieces
    /// out (they are then not changed by this apply). Also resolves with the active plan (None when it could not be
    /// read).
    async fn fill(&self, before: Option<BeforeState>) -> (BeforeState, Option<String>) {
        let b = before.unwrap_or_else(|| self.fresh());
        let active = self.deps.native.active_scheme().await.ok().flatten();
        let known = active
            .as_ref()
            .is_some_and(|active| b.processor.iter().any(|p| &p.scheme == active));
        if known && b.overlay.is_some() && b.asus_read {
            return (b, active);
        }
        let read = match self.deps.native.read().await {
            Ok(read) => read,
            Err(err) => {
                self.deps.log.warn(format!(
                    "performance: could not read the current settings: {}",
                    error_text(&err)
                ));
                return (b, active);
            }
        };
        let mut next = b;
        if let (Some(scheme), Some(cpu)) =
            (read.scheme.as_ref().filter(|s| !s.is_empty()), &read.cpu)
        {
            if !next.processor.iter().any(|p| &p.scheme == scheme) {
                next.processor.push(PlanValues {
                    scheme: scheme.clone(),
                    values: *cpu,
                });
            }
        }
        if next.overlay.is_none() {
            if let Some(overlay) = &read.overlay {
                next.overlay = Some(overlay.clone());
            }
        }
        if !next.asus_read {
            let caps = asus_caps(read.asus.as_ref());
            next.asus = caps.mode_device.map(|device| BeforeAsus {
                device,
                value: caps.mode_value,
            });
            next.asus_read = true;
        }
        // `scheme ?? active`: the plan the read saw, else the one asked for on its own.
        (next, read.scheme.or(active))
    }

    async fn set_asus_mode(&self, device: AsusModeDevice, value: i64) -> anyhow::Result<()> {
        let r = self
            .deps
            .native
            .atk_set(asus_mode_devid(device), value)
            .await?;
        if r != 1 {
            return Err(anyhow!(t_main(
                "mainPerformance.asus.modeRefused",
                Some(&translate_vars! { "mode" => value, "answer" => r }),
            )));
        }
        Ok(())
    }

    /// The processor values into the given plan; /setactive only while that plan is still the active one.
    async fn write_processor(&self, scheme: &str, values: &CpuPowerValues) -> anyhow::Result<()> {
        let active = self.deps.native.active_scheme().await.ok().flatten();
        if active.is_none() {
            self.deps
                .log
                .warn("performance: could not read the active power plan; not re-activating it");
        }
        write_cpu_power(
            values,
            scheme,
            active.as_deref() == Some(scheme),
            &self.deps.run,
        )
        .await
    }

    /// Each source's overlay with PowerSetUserConfiguredAC/DCPowerMode; without them (before Windows 11 22H2),
    /// `powercfg /overlaysetactive`, which only changes the current source's overlay. A None side is left alone,
    /// and so is a side `how` cannot reach (the caller keeps track of it).
    async fn write_overlays(&self, want: &OverlayValues, how: &OverlayApi) -> anyhow::Result<()> {
        if how.api {
            if let Some(ac) = want.ac.as_deref().filter(|g| !g.is_empty()) {
                self.deps.native.set_overlay(PowerSource::Ac, ac).await?;
            }
            if let Some(dc) = want.dc.as_deref().filter(|g| !g.is_empty()) {
                self.deps.native.set_overlay(PowerSource::Dc, dc).await?;
            }
            return Ok(());
        }
        let guid = if how.on_battery { &want.dc } else { &want.ac };
        let Some(guid) = guid.as_deref().filter(|g| !g.is_empty()) else {
            return Ok(());
        };
        let args = ["/overlaysetactive".to_string(), guid.to_string()];
        let result = (self.deps.run)("powercfg.exe", &args, 10_000).await;
        if result.code != 0 {
            let said = if result.stderr.is_empty() {
                &result.stdout
            } else {
                &result.stderr
            };
            let detail = first_line(said);
            return Err(anyhow!(if detail.is_empty() {
                t_main(
                    "mainPerformance.profiles.modeFailed",
                    Some(&translate_vars! { "code" => result.code }),
                )
            } else {
                t_main(
                    "mainPerformance.profiles.modeFailedDetail",
                    Some(&translate_vars! { "code" => result.code, "detail" => detail }),
                )
            }));
        }
        Ok(())
    }

    /// Apply the no-driver settings of a profile; resolves with the problems (empty when every step worked).
    pub async fn apply(&self, config: &PowerProfileConfig) -> Vec<String> {
        let mut problems: Vec<String> = Vec::new();
        let loaded = self.load_before().await;
        let (state, plan) = self.fill(loaded.clone()).await;
        let mut before = state;
        let mut unread = false;

        // Which overlay sources this apply changes: recorded (and saved) before anything is written.
        let mut how: Option<OverlayApi> = None;
        let mut overlay_want: Option<OverlayValues> = None;
        if let Some(overlay) = before.overlay.clone() {
            match self.deps.native.overlay_api().await {
                Ok(api) => {
                    let reach = reachable(&api);
                    let guid = overlay_guid_of(config.power_mode);
                    let want = OverlayValues {
                        ac: (truthy(&overlay.ac) && reach.ac).then(|| guid.clone()),
                        dc: (truthy(&overlay.dc) && reach.dc).then(|| guid.clone()),
                    };
                    before.overlay_touched = OverlayTouched {
                        ac: before.overlay_touched.ac || truthy(&want.ac),
                        dc: before.overlay_touched.dc || truthy(&want.dc),
                    };
                    how = Some(api);
                    overlay_want = Some(want);
                }
                Err(err) => problems.push(error_text(&err)),
            }
        } else {
            unread = true;
        }
        self.try_save(&before, loaded.as_ref()).await;

        // The plan's values first: /setactive goes before the power mode overlay is put on top.
        match plan
            .as_deref()
            .filter(|plan| before.processor.iter().any(|p| p.scheme == *plan))
        {
            Some(plan) => {
                if let Err(err) = self
                    .write_processor(plan, &cpu_values_for_profile(config))
                    .await
                {
                    problems.push(error_text(&err));
                }
            }
            None => unread = true,
        }
        if let (Some(how), Some(want)) = (&how, &overlay_want) {
            if let Err(err) = self.write_overlays(want, how).await {
                problems.push(error_text(&err));
            }
        }
        if let Some(asus) = before.asus {
            if let Err(err) = self
                .set_asus_mode(asus.device, asus_mode_value(asus.device, config.power_mode))
                .await
            {
                problems.push(error_text(&err));
            }
        }
        if unread {
            problems.push(unread_message());
        }
        problems
    }

    /// Put back what Windows had before PlayOut's first change; nothing to do when PlayOut changed nothing.
    pub async fn restore(&self) -> Vec<String> {
        let Some(before) = self.load_before().await else {
            return Vec::new();
        };
        let mut problems: Vec<String> = Vec::new();
        for p in &before.processor {
            if let Err(err) = self.write_processor(&p.scheme, &p.values).await {
                problems.push(error_text(&err));
            }
        }
        // Sources changed but out of reach now (powercfg, other source): kept for a later restore.
        let mut pending = OverlayTouched::default();
        let touched = before.overlay_touched;
        if let Some(overlay) = before.overlay.as_ref().filter(|_| touched.ac || touched.dc) {
            let result: anyhow::Result<OverlayTouched> = async {
                let how = self.deps.native.overlay_api().await?;
                let reach = reachable(&how);
                let want = OverlayValues {
                    ac: if touched.ac && reach.ac {
                        overlay.ac.clone()
                    } else {
                        None
                    },
                    dc: if touched.dc && reach.dc {
                        overlay.dc.clone()
                    } else {
                        None
                    },
                };
                self.write_overlays(&want, &how).await?;
                Ok(OverlayTouched {
                    ac: touched.ac && !reach.ac,
                    dc: touched.dc && !reach.dc,
                })
            }
            .await;
            match result {
                Ok(left) => pending = left,
                Err(err) => problems.push(error_text(&err)),
            }
        }
        if let Some(asus) = before.asus {
            if let Err(err) = self
                .set_asus_mode(asus.device, asus.value.unwrap_or(0))
                .await
            {
                problems.push(error_text(&err));
            }
        }
        // Keep the saved state when something failed, so the next 'none' (or start) tries again.
        if !problems.is_empty() {
            return problems;
        }
        let saved = if pending.ac || pending.dc {
            // Everything else is back: only the unreached source stays saved. The rest is read afresh next time.
            let kept = BeforeState {
                overlay: before.overlay.clone(),
                overlay_touched: pending,
                ..self.fresh()
            };
            let saved = self.save_before(Some(kept)).await;
            if saved.is_ok() {
                for (s, left) in [(PowerSource::Ac, pending.ac), (PowerSource::Dc, pending.dc)] {
                    if left {
                        problems.push(pending_overlay_message(s));
                    }
                }
            }
            saved
        } else {
            self.save_before(None).await
        };
        if let Err(err) = saved {
            self.deps.log.warn(format!(
                "performance: could not update {}: {}",
                self.deps.state_file.display(),
                error_text(&err)
            ));
        }
        problems
    }

    /// True while PlayOut has changed something it can put back.
    pub async fn has_before(&self) -> bool {
        self.load_before().await.is_some()
    }
}
