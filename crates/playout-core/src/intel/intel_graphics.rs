//! Intel graphics driver settings through the Intel Graphics Control Library (IGCL): Endurance Gaming, the driver's
//! battery saver for games (it caps and paces the frame rate while the PC runs on battery). Global setting only.
//!
//! Probed on an Arc B390 (driver 32.0.101.9150, ControlLib.dll 1.3.306): control Off/Auto listed (On not), modes
//! Better performance / Balanced / Maximum battery, GET and a same-value SET both succeed. The XeSS Frame Generation
//! override (3D feature 17) is listed by that driver with an empty value mask, so it is not offered.

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use playout_shared::translate_vars;

use crate::accounts::api::js_string;
use crate::i18n::t_main;
use crate::intel::intel_cs::INTEL_INIT;
use crate::logger::Logger;
use crate::system::ps_worker::{
    create_ps_worker, PsRunOptions, PsRunner, PsWorker, PsWorkerOptions,
};

pub use playout_shared::overlay_extras::{
    IntelFeatureStatus, IntelFeatureStatusOption, IntelGraphicsStatus,
};

/// A driver setting [`IntelGraphics::set`] can be asked to change.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IntelFeature {
    #[serde(rename = "enduranceGaming")]
    EnduranceGaming,
    #[serde(rename = "frameGenOverride")]
    FrameGenOverride,
}

impl IntelFeature {
    pub fn as_str(&self) -> &'static str {
        match self {
            IntelFeature::EnduranceGaming => "enduranceGaming",
            IntelFeature::FrameGenOverride => "frameGenOverride",
        }
    }
}

impl fmt::Display for IntelFeature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for IntelFeature {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "enduranceGaming" => Ok(IntelFeature::EnduranceGaming),
            "frameGenOverride" => Ok(IntelFeature::FrameGenOverride),
            other => Err(anyhow!("Unknown Intel feature \"{other}\"")),
        }
    }
}

#[async_trait]
pub trait IntelGraphics: Send + Sync {
    async fn status(&self) -> Result<IntelGraphicsStatus>;
    /// Applies one of the feature's option keys, then answers with the status read back from the driver.
    async fn set(&self, feature: IntelFeature, value: &str) -> Result<IntelGraphicsStatus>;
    fn dispose(&self);
}

/// The shape of [`EG_CONTROL`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EgControlValues {
    pub off: i32,
    pub on: i32,
    pub auto: i32,
}

/// The shape of [`EG_MODE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EgModeValues {
    pub performance: i32,
    pub balanced: i32,
    pub battery: i32,
}

/// ctl_3d_endurance_gaming_control_t
pub const EG_CONTROL: EgControlValues = EgControlValues {
    off: 0,
    on: 1,
    auto: 2,
};
/// ctl_3d_endurance_gaming_mode_t
pub const EG_MODE: EgModeValues = EgModeValues {
    performance: 0,
    balanced: 1,
    battery: 2,
};

/// A key of [`EG_CONTROL`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EgControl {
    #[serde(rename = "off")]
    Off,
    #[serde(rename = "on")]
    On,
    #[serde(rename = "auto")]
    Auto,
}

impl EgControl {
    pub fn as_str(&self) -> &'static str {
        match self {
            EgControl::Off => "off",
            EgControl::On => "on",
            EgControl::Auto => "auto",
        }
    }

    /// The driver's number for this control (`EG_CONTROL[key]`).
    pub fn value(&self) -> i32 {
        match self {
            EgControl::Off => EG_CONTROL.off,
            EgControl::On => EG_CONTROL.on,
            EgControl::Auto => EG_CONTROL.auto,
        }
    }
}

impl FromStr for EgControl {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "off" => Ok(EgControl::Off),
            "on" => Ok(EgControl::On),
            "auto" => Ok(EgControl::Auto),
            other => Err(anyhow!("Unknown Endurance Gaming control \"{other}\"")),
        }
    }
}

/// A key of [`EG_MODE`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EgMode {
    #[serde(rename = "performance")]
    Performance,
    #[serde(rename = "balanced")]
    Balanced,
    #[serde(rename = "battery")]
    Battery,
}

impl EgMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            EgMode::Performance => "performance",
            EgMode::Balanced => "balanced",
            EgMode::Battery => "battery",
        }
    }

    /// The driver's number for this mode (`EG_MODE[key]`).
    pub fn value(&self) -> i32 {
        match self {
            EgMode::Performance => EG_MODE.performance,
            EgMode::Balanced => EG_MODE.balanced,
            EgMode::Battery => EG_MODE.battery,
        }
    }
}

impl FromStr for EgMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "performance" => Ok(EgMode::Performance),
            "balanced" => Ok(EgMode::Balanced),
            "battery" => Ok(EgMode::Battery),
            other => Err(anyhow!("Unknown Endurance Gaming mode \"{other}\"")),
        }
    }
}

const CONTROL_NAMES: [EgControl; 3] = [EgControl::Off, EgControl::On, EgControl::Auto];
const MODE_NAMES: [EgMode; 3] = [EgMode::Performance, EgMode::Balanced, EgMode::Battery];

/// An On / Auto choice in words, read in PlayOut's language when the options are listed.
fn endurance_label(control: EgControl, mode: EgMode) -> String {
    match (control, mode) {
        (EgControl::On, EgMode::Performance) => t_main("mainOverlay.intel.onPerformance", None),
        (EgControl::On, EgMode::Balanced) => t_main("mainOverlay.intel.onBalanced", None),
        (EgControl::On, EgMode::Battery) => t_main("mainOverlay.intel.onBattery", None),
        (EgControl::Auto, EgMode::Performance) => t_main("mainOverlay.intel.autoPerformance", None),
        (EgControl::Auto, EgMode::Balanced) => t_main("mainOverlay.intel.autoBalanced", None),
        _ => t_main("mainOverlay.intel.autoBattery", None),
    }
}

/// The `eg` part of an [`IgclReport`]. Numbers stay `f64` as in the TS (the masks are 64-bit in the driver).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct IgclReportEg {
    pub listed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caps_code: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_mask: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_default: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode_mask: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode_default: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub get_code: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set_code: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<f64>,
}

/// The JSON answered by PlayOut.Igcl (intel_cs.rs).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct IgclReport {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eg: Option<IgclReportEg>,
}

/// A finite JSON number, else nothing.
fn num(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|n| n.is_finite())
}

/// Parses the worker's answer (a JSON string, or the object itself); `None` when it is not a report.
pub fn parse_igcl_report(raw: &Value) -> Option<IgclReport> {
    let parsed;
    let value = match raw {
        Value::String(text) => {
            parsed = serde_json::from_str::<Value>(text).ok()?;
            &parsed
        }
        other => other,
    };
    // JS `typeof value === 'object'` is true of an array too: it then has no `ok` and is refused below.
    let o = value.as_object()?;
    let ok = o.get("ok")?.as_bool()?;
    let mut report = IgclReport {
        ok,
        ..IgclReport::default()
    };
    if let Some(Value::String(stage)) = o.get("stage") {
        report.stage = Some(stage.clone());
    }
    if let Some(code) = num(o.get("code")) {
        report.code = Some(code);
    }
    if let Some(Value::String(message)) = o.get("message") {
        report.message = Some(message.clone());
    }
    if let Some(Value::String(device)) = o.get("device") {
        report.device = Some(device.clone());
    }
    match o.get("eg") {
        Some(Value::Object(e)) => {
            let mut eg = IgclReportEg {
                listed: e.get("listed") == Some(&Value::Bool(true)),
                ..IgclReportEg::default()
            };
            if e.get("layout") == Some(&Value::Bool(false)) {
                eg.layout = Some(false);
            }
            eg.caps_code = num(e.get("capsCode"));
            eg.control_mask = num(e.get("controlMask"));
            eg.control_default = num(e.get("controlDefault"));
            eg.mode_mask = num(e.get("modeMask"));
            eg.mode_default = num(e.get("modeDefault"));
            eg.get_code = num(e.get("getCode"));
            eg.set_code = num(e.get("setCode"));
            eg.control = num(e.get("control"));
            eg.mode = num(e.get("mode"));
            report.eg = Some(eg);
        }
        // An array is an object to JS: none of the named fields exist on it, so it reads as "not listed".
        Some(Value::Array(_)) => report.eg = Some(IgclReportEg::default()),
        _ => {}
    }
    Some(report)
}

/// IGCL result codes worth naming; others are shown in hex.
fn result_name(code: u32) -> Option<&'static str> {
    match code {
        0x4000_0006 => Some("insufficient permissions"),
        0x4000_0009 => Some("unsupported version"),
        0x4000_000a => Some("unsupported feature"),
        0x4000_000b => Some("invalid argument"),
        0x4000_0003 => Some("device lost"),
        0x4000_0017 => Some("driver call failed"),
        _ => None,
    }
}

/// JS `code >>> 0` (ToUint32): truncate, then wrap modulo 2^32; NaN and the infinities give 0.
fn to_uint32(code: f64) -> u32 {
    if !code.is_finite() {
        return 0;
    }
    code.trunc().rem_euclid(4_294_967_296.0) as u32
}

pub fn result_text(code: f64) -> String {
    let code = to_uint32(code);
    let hex = format!("0x{code:08X}");
    match result_name(code) {
        Some(name) => format!("{name} ({hex})"),
        None => hex,
    }
}

/// Bit `index` of a mask kept as a double (the masks are 64-bit: no 32-bit operators, as in the TS).
fn bit(mask: f64, index: i32) -> bool {
    (mask / 2f64.powi(index)).floor() % 2.0 == 1.0
}

/// JS array indexing with a number: only a non-negative integer inside the array names an element.
fn index_of(value: f64, len: usize) -> Option<usize> {
    if value.is_finite() && value >= 0.0 && value.fract() == 0.0 && value < len as f64 {
        Some(value as usize)
    } else {
        None
    }
}

/// Option key of a control/mode pair: 'off', or '<control>:<mode>' such as 'auto:balanced'.
pub fn endurance_key(control: f64, mode: f64) -> Option<String> {
    let c = CONTROL_NAMES[index_of(control, CONTROL_NAMES.len())?];
    if c == EgControl::Off {
        return Some("off".to_string());
    }
    let m = MODE_NAMES[index_of(mode, MODE_NAMES.len())?];
    Some(format!("{}:{}", c.as_str(), m.as_str()))
}

/// What [`parse_endurance_key`] answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedEnduranceKey {
    pub control: i32,
    pub mode: i32,
}

/// The control/mode pair of an option key; mode -1 (keep the stored mode) for 'off'.
pub fn parse_endurance_key(key: &str) -> Option<ParsedEnduranceKey> {
    if key == "off" {
        return Some(ParsedEnduranceKey {
            control: EG_CONTROL.off,
            mode: -1,
        });
    }
    let mut parts = key.split(':');
    let c = parts.next()?;
    let m = parts.next();
    let extra = parts.next();
    if extra.is_some() || c == "off" {
        return None;
    }
    // Only the names themselves count (the TS used Object.hasOwn so that 'toString' is not a control).
    let control = c.parse::<EgControl>().ok()?;
    let mode = m?.parse::<EgMode>().ok()?;
    Some(ParsedEnduranceKey {
        control: control.value(),
        mode: mode.value(),
    })
}

/// Off first, then every listed control (On, Auto) with every listed mode, from the driver's capability masks.
pub fn endurance_options(control_mask: f64, mode_mask: f64) -> Vec<IntelFeatureStatusOption> {
    let mut options = Vec::new();
    if bit(control_mask, EG_CONTROL.off) {
        options.push(IntelFeatureStatusOption {
            key: "off".to_string(),
            label: t_main("mainOverlay.intel.off", None),
        });
    }
    for c in [EgControl::On, EgControl::Auto] {
        if !bit(control_mask, c.value()) {
            continue;
        }
        for m in MODE_NAMES {
            if !bit(mode_mask, m.value()) {
                continue;
            }
            options.push(IntelFeatureStatusOption {
                key: format!("{}:{}", c.as_str(), m.as_str()),
                label: endurance_label(c, m),
            });
        }
    }
    options
}

fn unsupported(reason: String, absent: bool) -> IntelFeatureStatus {
    IntelFeatureStatus {
        supported: false,
        value: None,
        options: Vec::new(),
        reason: Some(reason),
        absent: if absent { Some(true) } else { None },
    }
}

/// JS truthiness of an optional result code: set and not zero.
fn truthy(code: Option<f64>) -> Option<f64> {
    code.filter(|c| *c != 0.0 && !c.is_nan())
}

/// The Endurance Gaming status of one report.
pub fn endurance_status(report: Option<&IgclReport>) -> IntelFeatureStatus {
    let Some(report) = report else {
        return unsupported(t_main("mainOverlay.intel.noAnswer", None), false);
    };
    if !report.ok {
        return match report.stage.as_deref() {
            Some("dll") => unsupported(t_main("mainOverlay.intel.noDriver", None), true),
            Some("device") => unsupported(t_main("mainOverlay.intel.noAdapter", None), true),
            Some("bitness") => unsupported(t_main("mainOverlay.intel.needs64", None), true),
            Some("init") => unsupported(
                t_main(
                    "mainOverlay.intel.initFailed",
                    Some(&translate_vars! { "result" => result_text(report.code.unwrap_or(0.0)) }),
                ),
                false,
            ),
            Some("enumerate") => unsupported(
                t_main(
                    "mainOverlay.intel.enumerateFailed",
                    Some(&translate_vars! { "result" => result_text(report.code.unwrap_or(0.0)) }),
                ),
                false,
            ),
            _ => unsupported(
                match report.message.as_deref().filter(|m| !m.is_empty()) {
                    Some(message) => t_main(
                        "mainOverlay.intel.driverErrorWhy",
                        Some(&translate_vars! { "error" => message.to_string() }),
                    ),
                    None => t_main("mainOverlay.intel.driverError", None),
                },
                false,
            ),
        };
    }
    let eg = match report.eg.as_ref() {
        Some(eg) if eg.listed => eg,
        other => {
            return unsupported(
                match other.and_then(|eg| truthy(eg.caps_code)) {
                    Some(caps_code) => t_main(
                        "mainOverlay.intel.no3dFeatures",
                        Some(&translate_vars! { "result" => result_text(caps_code) }),
                    ),
                    None => t_main("mainOverlay.intel.noEndurance", None),
                },
                false,
            );
        }
    };
    if eg.layout == Some(false) {
        return unsupported(t_main("mainOverlay.intel.unknownFormat", None), false);
    }
    if let Some(caps_code) = truthy(eg.caps_code) {
        return unsupported(
            t_main(
                "mainOverlay.intel.capabilities",
                Some(&translate_vars! { "result" => result_text(caps_code) }),
            ),
            false,
        );
    }
    let options = endurance_options(eg.control_mask.unwrap_or(0.0), eg.mode_mask.unwrap_or(0.0));
    if options.len() < 2 {
        return unsupported(t_main("mainOverlay.intel.noChoices", None), false);
    }
    if let Some(get_code) = truthy(eg.get_code) {
        return IntelFeatureStatus {
            supported: false,
            value: None,
            options: Vec::new(),
            reason: Some(t_main(
                "mainOverlay.intel.unreadable",
                Some(&translate_vars! { "result" => result_text(get_code) }),
            )),
            absent: None,
        };
    }
    let key = match (eg.control, eg.mode) {
        (Some(control), Some(mode)) => endurance_key(control, mode),
        _ => None,
    };
    let value = key.filter(|key| options.iter().any(|o| &o.key == key));
    let mut status = IntelFeatureStatus {
        supported: true,
        value,
        options,
        reason: None,
        absent: None,
    };
    if let Some(set_code) = truthy(eg.set_code) {
        status.reason = Some(t_main(
            "mainOverlay.intel.refused",
            Some(&translate_vars! { "result" => result_text(set_code) }),
        ));
    }
    status
}

/// Turns a report into the status the overlay shows.
pub fn intel_status(report: Option<&IgclReport>) -> IntelGraphicsStatus {
    IntelGraphicsStatus {
        endurance_gaming: Some(endurance_status(report)),
        frame_gen_override: None,
    }
}

const STATUS_TIMEOUT_MS: u64 = 15_000;

/// What [`create_intel_graphics`] takes.
pub struct CreateIntelGraphicsOptions {
    pub log: Logger,
    /// Tests: the PowerShell runner to ask (default: a worker of its own, started on the first call).
    pub runner: Option<Arc<dyn PsRunner>>,
}

struct IntelState {
    worker: Option<Arc<PsWorker>>,
    runner: Option<Arc<dyn PsRunner>>,
    disposed: bool,
    /// Set once the driver is known to be absent (no ControlLib.dll or no Intel adapter): later calls answer at once.
    absent: Option<IntelGraphicsStatus>,
    last: Option<IntelGraphicsStatus>,
}

/// The [`IntelGraphics`] of [`create_intel_graphics`]: IGCL through a PowerShell worker.
pub struct IntelGraphicsService {
    log: Logger,
    injected_runner: Option<Arc<dyn PsRunner>>,
    state: Mutex<IntelState>,
}

/// JS `String(raw).slice(0, 200)` for the log line of an answer that is not a report.
fn raw_preview(raw: &Value) -> String {
    // slice() counts UTF-16 units.
    let units: Vec<u16> = js_string(raw).encode_utf16().take(200).collect();
    String::from_utf16_lossy(&units)
}

impl IntelGraphicsService {
    fn get_runner(&self) -> Result<Arc<dyn PsRunner>> {
        let mut state = self.state.lock();
        if let Some(runner) = state.runner.as_ref() {
            return Ok(runner.clone());
        }
        // PORT-NOTE: in JS nothing can run between the disposed check of status() and this line. Here dispose() may
        // come from another thread in between, and a worker started now would have no one left to end it.
        if state.disposed {
            return Err(anyhow!("Intel graphics disposed"));
        }
        // Asked only when the tile shows or a profile changes: the host closes after 2 minutes unused.
        let worker = Arc::new(create_ps_worker(PsWorkerOptions {
            log: self.log.clone(),
            init: Some(INTEL_INIT.to_string()),
            exe: None,
            idle_ms: Some(2 * 60_000),
            keep_warm: None,
        }));
        let runner: Arc<dyn PsRunner> = worker.clone();
        state.worker = Some(worker);
        state.runner = Some(runner.clone());
        Ok(runner)
    }

    async fn call(&self, script: &str) -> Result<Option<IgclReport>> {
        let runner = self.get_runner()?;
        let raw: Value = runner
            .run(
                script,
                Some(PsRunOptions {
                    timeout_ms: Some(STATUS_TIMEOUT_MS),
                }),
            )
            .await?;
        let report = parse_igcl_report(&raw);
        if report.is_none() {
            self.log.warn(format!(
                "intel: unexpected IGCL answer {}",
                raw_preview(&raw)
            ));
        }
        Ok(report)
    }

    fn remember(&self, report: Option<&IgclReport>) -> IntelGraphicsStatus {
        let status = intel_status(report);
        let gone = report.is_some_and(|r| {
            !r.ok && matches!(r.stage.as_deref(), Some("dll" | "device" | "bitness"))
        });
        let worker = {
            let mut state = self.state.lock();
            let mut worker = None;
            if gone {
                state.absent = Some(status.clone());
                worker = state.worker.take();
                if worker.is_some() {
                    state.runner = self.injected_runner.clone();
                }
            }
            state.last = Some(status.clone());
            worker
        };
        if let Some(worker) = worker {
            worker.dispose();
        }
        status
    }

    fn failure(&self, err: &anyhow::Error) -> IntelGraphicsStatus {
        let message = err.to_string();
        self.log.warn(format!("intel: IGCL call failed: {message}"));
        let value = self
            .state
            .lock()
            .last
            .as_ref()
            .and_then(|last| last.endurance_gaming.as_ref())
            .and_then(|eg| eg.value.clone());
        IntelGraphicsStatus {
            endurance_gaming: Some(IntelFeatureStatus {
                supported: false,
                value,
                options: Vec::new(),
                reason: Some(t_main(
                    "mainOverlay.intel.noReply",
                    Some(&translate_vars! { "error" => message }),
                )),
                absent: None,
            }),
            frame_gen_override: None,
        }
    }

    fn check_disposed(&self) -> Result<()> {
        if self.state.lock().disposed {
            return Err(anyhow!("Intel graphics disposed"));
        }
        Ok(())
    }
}

#[async_trait]
impl IntelGraphics for IntelGraphicsService {
    async fn status(&self) -> Result<IntelGraphicsStatus> {
        self.check_disposed()?;
        let absent = self.state.lock().absent.clone();
        if let Some(absent) = absent {
            return Ok(absent);
        }
        Ok(match self.call("[PlayOut.Igcl]::Status()").await {
            Ok(report) => self.remember(report.as_ref()),
            Err(err) => self.failure(&err),
        })
    }

    async fn set(&self, feature: IntelFeature, value: &str) -> Result<IntelGraphicsStatus> {
        self.check_disposed()?;
        if feature != IntelFeature::EnduranceGaming {
            return Err(anyhow!(t_main("mainOverlay.intel.noFrameGen", None)));
        }
        let Some(parsed) = parse_endurance_key(value) else {
            return Err(anyhow!("Unknown Endurance Gaming choice \"{value}\""));
        };
        let absent = self.state.lock().absent.clone();
        let current = match absent {
            Some(absent) => absent,
            None => self.status().await?,
        };
        let eg = match current.endurance_gaming.as_ref() {
            Some(eg) if eg.supported => eg,
            other => {
                return Err(anyhow!(other
                    .and_then(|eg| eg.reason.clone())
                    .unwrap_or_else(|| t_main("mainOverlay.intel.notAvailable", None))));
            }
        };
        if !eg.options.iter().any(|o| o.key == value) {
            return Err(anyhow!(t_main(
                "mainOverlay.intel.notOffered",
                Some(&translate_vars! { "choice" => value.to_string() }),
            )));
        }
        if eg.value.as_deref() == Some(value) {
            return Ok(current);
        }
        self.log.info(format!(
            "intel: Endurance Gaming {} -> {}",
            eg.value.as_deref().unwrap_or("unknown"),
            value
        ));
        let script = format!(
            "[PlayOut.Igcl]::SetEndurance({}, {})",
            parsed.control, parsed.mode
        );
        Ok(match self.call(&script).await {
            Ok(report) => {
                let mut status = self.remember(report.as_ref());
                if let Some(after) = status.endurance_gaming.as_mut() {
                    let no_reason = after.reason.as_deref().is_none_or(str::is_empty);
                    if after.supported && after.value.as_deref() != Some(value) && no_reason {
                        after.reason = Some(t_main("mainOverlay.intel.keptPrevious", None));
                    }
                }
                status
            }
            Err(err) => self.failure(&err),
        })
    }

    fn dispose(&self) {
        let worker = {
            let mut state = self.state.lock();
            if state.disposed {
                return;
            }
            state.disposed = true;
            state.worker.take()
        };
        if let Some(worker) = worker {
            worker.dispose();
        }
    }
}

pub fn create_intel_graphics(deps: CreateIntelGraphicsOptions) -> IntelGraphicsService {
    let CreateIntelGraphicsOptions { log, runner } = deps;
    IntelGraphicsService {
        log,
        injected_runner: runner.clone(),
        state: Mutex::new(IntelState {
            worker: None,
            runner,
            disposed: false,
            absent: None,
            last: None,
        }),
    }
}
