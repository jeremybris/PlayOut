//! The processor settings a profile changes in a power plan, through powercfg as the signed-in user (no admin):
//! `/setacvalueindex` and `/setdcvalueindex` on the plan's own GUID (the plan that was active when PlayOut first read
//! it, never scheme_current: the active plan may have changed since), then `/setactive <that GUID>` only while that
//! plan is still the active one, so the values take effect without ever switching plans. GUIDs rather than aliases:
//! PERFBOOSTMODE is a hidden setting (`powercfg /q` does not list it), and GUIDs work whatever the setting's
//! visibility. Reading is done with PowerReadACValueIndex (native.rs), which is locale-independent and sees hidden
//! settings.

use std::sync::LazyLock;

use anyhow::{bail, Result};
use playout_shared::overlay::PowerProfileConfig;
use playout_shared::translate_vars;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::i18n::t_main;
use crate::system::power::CommandRunner;

pub const SUB_PROCESSOR: &str = "54533251-82be-4824-96c1-47b60b740d00";
/// Maximum processor state, % (0-100).
pub const PROCTHROTTLEMAX: &str = "bc5038f7-23e0-4960-96da-33abaf5935ec";
/// Processor performance boost mode: 0 disabled, 1 enabled, 2 aggressive, 3 efficient enabled, 4 efficient aggressive…
pub const PERFBOOSTMODE: &str = "be337238-0d82-4146-a960-4f3749d470c7";

pub const BOOST_DISABLED: i64 = 0;
pub const BOOST_AGGRESSIVE: i64 = 2;

/// The four values, on AC and on battery (DC).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CpuPowerValues {
    pub max_ac: i64,
    pub max_dc: i64,
    pub boost_ac: i64,
    pub boost_dc: i64,
}

impl CpuPowerValues {
    /// [`valid_cpu_values`] for values that are already typed: 0..100 for the state, 0..6 for boost.
    pub fn is_valid(&self) -> bool {
        let int = |x: i64, max: i64| (0..=max).contains(&x);
        int(self.max_ac, 100)
            && int(self.max_dc, 100)
            && int(self.boost_ac, 6)
            && int(self.boost_dc, 6)
    }
}

pub fn cpu_values_for_profile(config: &PowerProfileConfig) -> CpuPowerValues {
    // PORT-NOTE: a NaN percentage stayed NaN in TypeScript (and the write then refused it); the settings never hold
    // one (they are normalized on load), and here it becomes the lowest state, 5 %.
    let rounded = (config.cpu_max_percent + 0.5).floor();
    let max = if rounded.is_nan() {
        5
    } else {
        rounded.clamp(5.0, 100.0) as i64
    };
    let boost = if config.cpu_boost {
        BOOST_AGGRESSIVE
    } else {
        BOOST_DISABLED
    };
    CpuPowerValues {
        max_ac: max,
        max_dc: max,
        boost_ac: boost,
        boost_dc: boost,
    }
}

/// `typeof x === 'number' && Number.isInteger(x) && x >= 0 && x <= max`, as the whole number.
fn int_in(x: Option<&Value>, max: i64) -> Option<i64> {
    let n = x?.as_f64()?;
    (n.fract() == 0.0 && n >= 0.0 && n <= max as f64).then_some(n as i64)
}

/// The values of `v` when [`valid_cpu_values`] accepts it.
// PORT-NOTE: added. The TS type guard narrowed an `unknown` in place; this is the typed result of the same check.
pub fn parse_cpu_values(v: &Value) -> Option<CpuPowerValues> {
    let o = v.as_object()?;
    Some(CpuPowerValues {
        max_ac: int_in(o.get("maxAc"), 100)?,
        max_dc: int_in(o.get("maxDc"), 100)?,
        boost_ac: int_in(o.get("boostAc"), 6)?,
        boost_dc: int_in(o.get("boostDc"), 6)?,
    })
}

/// Valid values only: integers 0..100 for the state, 0..6 for boost (Windows defines 0-6).
pub fn valid_cpu_values(v: &Value) -> bool {
    parse_cpu_values(v).is_some()
}

static GUID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$")
        .expect("valid regex")
});

/// What [`normalize_guid`] takes (TS `unknown`): text, or a JSON value that may be text.
// PORT-NOTE: added, so callers with a string and callers with untyped JSON share the one function.
pub trait GuidSource {
    /// The text, when it is a string.
    fn guid_text(&self) -> Option<&str>;
}

impl GuidSource for str {
    fn guid_text(&self) -> Option<&str> {
        Some(self)
    }
}

impl GuidSource for String {
    fn guid_text(&self) -> Option<&str> {
        Some(self)
    }
}

impl GuidSource for Value {
    fn guid_text(&self) -> Option<&str> {
        self.as_str()
    }
}

impl<T: GuidSource + ?Sized> GuidSource for &T {
    fn guid_text(&self) -> Option<&str> {
        (**self).guid_text()
    }
}

impl<T: GuidSource> GuidSource for Option<T> {
    fn guid_text(&self) -> Option<&str> {
        self.as_ref().and_then(GuidSource::guid_text)
    }
}

/// A GUID as Windows writes it (lower case, dashes, no braces), or None when `v` is not one.
pub fn normalize_guid<T: GuidSource + ?Sized>(v: &T) -> Option<String> {
    let text = v.guid_text()?.trim();
    // `.replace(/^\{|\}$/g, '')`: one opening brace at the start, one closing brace at the end.
    let text = text.strip_prefix('{').unwrap_or(text);
    let text = text.strip_suffix('}').unwrap_or(text);
    let g = text.to_lowercase();
    GUID.is_match(&g).then_some(g)
}

/// The powercfg calls, in order, on plan `scheme`. With `activate` (that plan is still the active one) the last call
/// re-activates it so the new values take effect; otherwise they wait in that plan for its next activation.
pub fn cpu_power_commands(v: &CpuPowerValues, scheme: &str, activate: bool) -> Vec<Vec<String>> {
    let set = |flag: &str, setting: &str, value: i64| -> Vec<String> {
        vec![
            flag.to_string(),
            scheme.to_string(),
            SUB_PROCESSOR.to_string(),
            setting.to_string(),
            value.to_string(),
        ]
    };
    let mut commands = vec![
        set("/setacvalueindex", PROCTHROTTLEMAX, v.max_ac),
        set("/setdcvalueindex", PROCTHROTTLEMAX, v.max_dc),
        set("/setacvalueindex", PERFBOOSTMODE, v.boost_ac),
        set("/setdcvalueindex", PERFBOOSTMODE, v.boost_dc),
    ];
    if activate {
        commands.push(vec!["/setactive".to_string(), scheme.to_string()]);
    }
    commands
}

static LINE_BREAK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\r?\n").expect("valid regex"));

pub async fn write_cpu_power(
    v: &CpuPowerValues,
    scheme: &str,
    activate: bool,
    run: &CommandRunner,
) -> Result<()> {
    if !v.is_valid() {
        bail!("Invalid processor power values");
    }
    let Some(guid) = normalize_guid(scheme) else {
        bail!("Invalid power plan");
    };
    for args in cpu_power_commands(v, &guid, activate) {
        let result = run("powercfg.exe", &args, 10_000).await;
        if result.code != 0 {
            let said = if result.stderr.is_empty() {
                result.stdout.as_str()
            } else {
                result.stderr.as_str()
            };
            let detail = LINE_BREAK.split(said.trim()).next().unwrap_or("");
            let command = args[0].as_str();
            let message = if detail.is_empty() {
                t_main(
                    "mainPerformance.cpu.failed",
                    Some(&translate_vars! { "command" => command, "code" => result.code }),
                )
            } else {
                t_main(
                    "mainPerformance.cpu.failedDetail",
                    Some(&translate_vars! {
                        "command" => command,
                        "code" => result.code,
                        "detail" => detail,
                    }),
                )
            };
            bail!(message);
        }
    }
    Ok(())
}
