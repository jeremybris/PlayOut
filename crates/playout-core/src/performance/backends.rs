//! Where watts come from on this PC, in order of preference:
//! - 'asus-wmi': the ASUS firmware's PL1/PL2 device ids (no driver, no admin), when DSTS reports both;
//! - 'intel-msr': MSR 0x610 through PawnIO's IntelMSR module, in the elevated helper;
//! - 'ryzen-smu': the SMU's MP1 mailbox through PawnIO's RyzenSMU module, in the elevated helper (listed families).

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use anyhow::anyhow;
use async_trait::async_trait;
use futures::future::BoxFuture;
use playout_shared::i18n::{create_translator, language_codes};
use playout_shared::overlay::{WattsBackendStatus, WattsBackendStatusState};
use playout_shared::translate_vars;
use serde::{Deserialize, Serialize};

use super::asus::{asus_caps, asus_mode_devid, asus_watts_writes, AsusCaps, ASUS_WATTS_RANGE};
use super::helper_client::HelperClient;
use super::install::{HelperInstallState, HelperModule};
use super::limits::cap_range;
use super::native::{CpuInfo, PerfNative};
use super::smu::smu_family_for;
use crate::i18n::t_main;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WattsMethod {
    #[serde(rename = "asus-wmi")]
    AsusWmi,
    #[serde(rename = "intel-msr")]
    IntelMsr,
    #[serde(rename = "ryzen-smu")]
    RyzenSmu,
}

impl WattsMethod {
    pub fn as_str(&self) -> &'static str {
        match self {
            WattsMethod::AsusWmi => "asus-wmi",
            WattsMethod::IntelMsr => "intel-msr",
            WattsMethod::RyzenSmu => "ryzen-smu",
        }
    }
}

impl fmt::Display for WattsMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for WattsMethod {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "asus-wmi" => Ok(WattsMethod::AsusWmi),
            "intel-msr" => Ok(WattsMethod::IntelMsr),
            "ryzen-smu" => Ok(WattsMethod::RyzenSmu),
            other => Err(anyhow!("unknown WattsMethod: {other}")),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WattsPlan {
    pub method: WattsMethod,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module: Option<HelperModule>,
}

pub fn choose_watts_method(caps: &AsusCaps, cpu: Option<&CpuInfo>) -> Option<WattsPlan> {
    if caps.watts {
        return Some(WattsPlan {
            method: WattsMethod::AsusWmi,
            module: None,
        });
    }
    let id = cpu.and_then(|cpu| cpu.id.as_ref());
    if id.is_some_and(|id| id.vendor.as_str() == "intel") {
        return Some(WattsPlan {
            method: WattsMethod::IntelMsr,
            module: "IntelMSR.bin".parse().ok(),
        });
    }
    if smu_family_for(id).is_some() {
        return Some(WattsPlan {
            method: WattsMethod::RyzenSmu,
            module: "RyzenSMU.bin".parse().ok(),
        });
    }
    None
}

pub fn helper_outdated_message() -> String {
    t_main("mainPerformance.helper.outdated", None)
}

/// Whether a watts status message is the "needs an update" one, in any language: a status read before the language
/// changed still counts.
pub fn is_helper_outdated_message(message: Option<&str>) -> bool {
    let Some(message) = message.filter(|m| !m.is_empty()) else {
        return false;
    };
    language_codes()
        .iter()
        .any(|code| create_translator(code)("mainPerformance.helper.outdated", None) == message)
}

pub fn unsupported_message() -> String {
    t_main("mainPerformance.watts.unsupported", None)
}

#[async_trait]
pub trait WattsBackend: Send + Sync {
    fn method(&self) -> WattsMethod;
    /// The PawnIO module the helper loads (helper methods only).
    fn module(&self) -> Option<HelperModule> {
        None
    }
    /// Re-reads the backend. `probe` false: the helper is not started; an installed helper is reported 'ready' from
    /// its files alone (used while watts are off in Settings). None is true.
    async fn status(&self, probe: Option<bool>) -> anyhow::Result<WattsBackendStatus>;
    /// Values already clamped to the status's range; None leaves that limit.
    async fn set(&self, watts: Option<f64>, boost_watts: Option<f64>) -> anyhow::Result<()>;
    /// Back to the firmware's limits (what was in force before PlayOut's first set).
    async fn restore(&self) -> anyhow::Result<()>;
}

/// A status with only its state, method and CPU set (the TS `{ ...base, state }`).
fn status_of(
    state: WattsBackendStatusState,
    method: Option<String>,
    cpu: Option<String>,
) -> WattsBackendStatus {
    WattsBackendStatus {
        state,
        method,
        cpu,
        min_watts: None,
        max_watts: None,
        current_watts: None,
        helper_version: None,
        message: None,
    }
}

struct AsusWattsBackend {
    native: Arc<dyn PerfNative>,
    cpu: Option<CpuInfo>,
}

/// Watts as the firmware takes them: whole numbers.
///
/// PORT-NOTE: TS passed the number through and native's atkSet refused one that is not whole with this same
/// message (after an earlier whole PL1 was already written); here it is refused before anything is written.
fn firmware_watts(watts: Option<f64>) -> anyhow::Result<Option<i64>> {
    match watts {
        None => Ok(None),
        Some(w) if w.is_finite() && w.fract() == 0.0 && w.abs() <= 9_007_199_254_740_991.0 => {
            Ok(Some(w as i64))
        }
        Some(_) => Err(anyhow!("Invalid ASUS firmware value")),
    }
}

#[async_trait]
impl WattsBackend for AsusWattsBackend {
    fn method(&self) -> WattsMethod {
        WattsMethod::AsusWmi
    }

    async fn status(&self, _probe: Option<bool>) -> anyhow::Result<WattsBackendStatus> {
        Ok(cap_range(WattsBackendStatus {
            min_watts: Some(ASUS_WATTS_RANGE.min),
            max_watts: Some(ASUS_WATTS_RANGE.max),
            ..status_of(
                WattsBackendStatusState::Ready,
                Some(WattsMethod::AsusWmi.as_str().to_string()),
                self.cpu.as_ref().map(|cpu| cpu.name.clone()),
            )
        }))
    }

    async fn set(&self, watts: Option<f64>, boost_watts: Option<f64>) -> anyhow::Result<()> {
        for w in asus_watts_writes(firmware_watts(watts)?, firmware_watts(boost_watts)?) {
            let r = self.native.atk_set(w.devid, w.value).await?;
            if r != 1 {
                return Err(anyhow!(t_main(
                    "mainPerformance.asus.wattsRefused",
                    Some(&translate_vars! { "watts" => w.value, "answer" => r }),
                )));
            }
        }
        Ok(())
    }

    async fn restore(&self) -> anyhow::Result<()> {
        // The firmware has no "default PPT" call; writing the thermal policy again reloads its own limits (G-Helper).
        let read = self.native.read().await?;
        let caps = asus_caps(read.asus.as_ref());
        if let Some(device) = caps.mode_device {
            self.native
                .atk_set(asus_mode_devid(device), caps.mode_value.unwrap_or(0))
                .await?;
        }
        Ok(())
    }
}

pub fn asus_watts_backend(
    native: Arc<dyn PerfNative>,
    cpu: Option<CpuInfo>,
) -> Arc<dyn WattsBackend> {
    Arc::new(AsusWattsBackend { native, cpu })
}

/// PORT-NOTE: `plan` was typed `WattsPlan & { method: 'intel-msr' | 'ryzen-smu'; module: HelperModule }` in TS;
/// here it is a plain WattsPlan, and the caller passes one of the two helper methods with its module.
#[derive(Clone)]
pub struct HelperBackendDeps {
    pub plan: WattsPlan,
    pub cpu: Option<CpuInfo>,
    pub install_state:
        Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<HelperInstallState>> + Send + Sync>,
    pub client: Arc<dyn Fn() -> anyhow::Result<Arc<dyn HelperClient>> + Send + Sync>,
}

struct HelperWattsBackend {
    deps: HelperBackendDeps,
}

impl HelperWattsBackend {
    /// The TS `{ ...base, state }`: the plan's method and the CPU's name.
    fn base(&self, state: WattsBackendStatusState) -> WattsBackendStatus {
        status_of(
            state,
            Some(self.deps.plan.method.as_str().to_string()),
            self.deps.cpu.as_ref().map(|cpu| cpu.name.clone()),
        )
    }

    /// What the helper says about itself (the part of `status` inside TS's try).
    async fn probe(&self) -> anyhow::Result<WattsBackendStatus> {
        let info = (self.deps.client)()?.info().await?;
        let base = self.base(WattsBackendStatusState::Ready);
        // `info.cpu || base.cpu`
        let cpu = if info.cpu.is_empty() {
            base.cpu.clone()
        } else {
            Some(info.cpu.clone())
        };
        let method = info.method.map(|m| m.as_str().to_string());
        if info.locked == Some(true) || method.is_none() {
            return Ok(WattsBackendStatus {
                state: WattsBackendStatusState::Unsupported,
                cpu,
                message: Some(info.message.unwrap_or_else(unsupported_message)),
                ..base
            });
        }
        Ok(cap_range(WattsBackendStatus {
            state: WattsBackendStatusState::Ready,
            method,
            cpu,
            min_watts: info.min_watts,
            max_watts: info.max_watts,
            current_watts: info.current_watts,
            helper_version: Some(info.version as i64),
            message: info.message,
        }))
    }
}

#[async_trait]
impl WattsBackend for HelperWattsBackend {
    fn method(&self) -> WattsMethod {
        self.deps.plan.method
    }

    fn module(&self) -> Option<HelperModule> {
        self.deps.plan.module
    }

    async fn status(&self, probe: Option<bool>) -> anyhow::Result<WattsBackendStatus> {
        let probe = probe.unwrap_or(true);
        let state = (self.deps.install_state)().await?;
        if state != HelperInstallState::Installed {
            return Ok(WattsBackendStatus {
                message: Some(if state == HelperInstallState::Outdated {
                    helper_outdated_message()
                } else {
                    t_main("mainPerformance.helper.install", None)
                }),
                ..self.base(WattsBackendStatusState::NotInstalled)
            });
        }
        if !probe {
            return Ok(self.base(WattsBackendStatusState::Ready));
        }
        match self.probe().await {
            Ok(status) => Ok(status),
            Err(err) => Ok(WattsBackendStatus {
                message: Some(err.to_string()),
                ..self.base(WattsBackendStatusState::Error)
            }),
        }
    }

    async fn set(&self, watts: Option<f64>, boost_watts: Option<f64>) -> anyhow::Result<()> {
        (self.deps.client)()?.set(watts, boost_watts).await?;
        Ok(())
    }

    async fn restore(&self) -> anyhow::Result<()> {
        (self.deps.client)()?.restore().await
    }
}

pub fn helper_watts_backend(deps: HelperBackendDeps) -> Arc<dyn WattsBackend> {
    Arc::new(HelperWattsBackend { deps })
}
