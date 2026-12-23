//! AMD Ryzen mobile power limits through the SMU's MP1 mailbox, driven register by register with PawnIO's RyzenSMU
//! module (ioctl_read_smu_register / ioctl_write_smu_register). The module's own ioctl_send_smu_command uses the PSMU
//! mailbox, which has no fast and slow limit commands, hence the hand-driven MP1 protocol (as UXTU and R7250Adj do).
//!
//! Mailbox addresses and command ids come from RyzenAdj (lib/api.c, nb_smu_ops.c) as summarised in the power
//! research; families come from RyzenAdj's lib/cpuid.c. Only these families are supported: anything else is
//! 'unsupported'. This table is the single source: helper/csharp.rs generates the helper's C# lookup from it.

use std::fmt;
use std::str::FromStr;
use std::sync::LazyLock;

use anyhow::anyhow;
use regex::Regex;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmuMailbox {
    pub msg: u32,
    pub rsp: u32,
    pub arg: u32,
}

/// MP1 message ids for the STAPM, fast (PPT fast) and slow (PPT slow) limits; arguments in milliwatts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmuCmds {
    pub stapm: u32,
    pub fast: u32,
    pub slow: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SmuFamily {
    pub name: &'static str,
    /// CPUID family (decimal, as Win32_Processor's Caption prints it: 23 = 17h, 25 = 19h, 26 = 1Ah).
    pub family: u32,
    pub models: &'static [u32],
    pub mailbox: SmuMailbox,
    /// MP1 message ids for the STAPM, fast (PPT fast) and slow (PPT slow) limits; arguments in milliwatts.
    pub cmds: SmuCmds,
    /// Highest limit offered, watts (conservative: the SMU clamps further itself).
    pub max_watts: u32,
}

const MP1_DEFAULT: SmuMailbox = SmuMailbox {
    msg: 0x3b1_0528,
    rsp: 0x3b1_0564,
    arg: 0x3b1_0998,
};
const MP1_REMBRANDT: SmuMailbox = SmuMailbox {
    msg: 0x3b1_0528,
    rsp: 0x3b1_0578,
    arg: 0x3b1_0998,
};
const MP1_STRIX: SmuMailbox = SmuMailbox {
    msg: 0x3b1_0928,
    rsp: 0x3b1_0978,
    arg: 0x3b1_0998,
};
const MP1_DRAGON: SmuMailbox = SmuMailbox {
    msg: 0x3b1_0530,
    rsp: 0x3b1_057c,
    arg: 0x3b1_09c4,
};

const STD_CMDS: SmuCmds = SmuCmds {
    stapm: 0x14,
    fast: 0x15,
    slow: 0x16,
};
const RAVEN_CMDS: SmuCmds = SmuCmds {
    stapm: 0x1a,
    fast: 0x1b,
    slow: 0x1c,
};
const DRAGON_CMDS: SmuCmds = SmuCmds {
    stapm: 0x4f,
    fast: 0x3e,
    slow: 0x5f,
};

const fn fam(
    name: &'static str,
    family: u32,
    models: &'static [u32],
    mailbox: SmuMailbox,
    cmds: SmuCmds,
    max_watts: u32,
) -> SmuFamily {
    SmuFamily {
        name,
        family,
        models,
        mailbox,
        cmds,
        max_watts,
    }
}

pub static SMU_FAMILIES: [SmuFamily; 16] = [
    fam("Raven", 23, &[17], MP1_DEFAULT, RAVEN_CMDS, 35),
    fam("Picasso", 23, &[24], MP1_DEFAULT, RAVEN_CMDS, 35),
    fam("Dali", 23, &[32], MP1_DEFAULT, RAVEN_CMDS, 25),
    fam("Renoir", 23, &[96], MP1_DEFAULT, STD_CMDS, 54),
    fam("Lucienne", 23, &[104], MP1_DEFAULT, STD_CMDS, 54),
    fam("Van Gogh", 23, &[144, 145], MP1_REMBRANDT, STD_CMDS, 30),
    fam("Mendocino", 23, &[160], MP1_REMBRANDT, STD_CMDS, 30),
    fam("Cezanne", 25, &[80], MP1_DEFAULT, STD_CMDS, 54),
    fam("Rembrandt", 25, &[64, 68], MP1_REMBRANDT, STD_CMDS, 65),
    fam("Phoenix", 25, &[116, 120], MP1_REMBRANDT, STD_CMDS, 65),
    fam("Hawk Point", 25, &[117], MP1_REMBRANDT, STD_CMDS, 65),
    fam("Dragon Range", 25, &[97], MP1_DRAGON, DRAGON_CMDS, 120),
    fam("Strix Point", 26, &[32, 36], MP1_STRIX, STD_CMDS, 65),
    fam("Krackan Point", 26, &[96], MP1_STRIX, STD_CMDS, 54),
    fam("Strix Halo", 26, &[112], MP1_STRIX, STD_CMDS, 120),
    fam("Fire Range", 26, &[68], MP1_DRAGON, DRAGON_CMDS, 120),
];

pub const SMU_MIN_WATTS: u32 = 5;

/// `CpuId.vendor`: 'intel' | 'amd' | 'other'.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CpuVendor {
    #[serde(rename = "intel")]
    Intel,
    #[serde(rename = "amd")]
    Amd,
    #[serde(rename = "other")]
    Other,
}

impl CpuVendor {
    pub fn as_str(&self) -> &'static str {
        match self {
            CpuVendor::Intel => "intel",
            CpuVendor::Amd => "amd",
            CpuVendor::Other => "other",
        }
    }
}

impl fmt::Display for CpuVendor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CpuVendor {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "intel" => Ok(CpuVendor::Intel),
            "amd" => Ok(CpuVendor::Amd),
            "other" => Ok(CpuVendor::Other),
            other => Err(anyhow!("unknown CpuVendor: {other}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuId {
    pub vendor: CpuVendor,
    pub family: u32,
    pub model: u32,
}

static CPU_IDENTIFIER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*(\S+)\s+Family\s+([0-9]+)\s+Model\s+([0-9]+)").expect("valid regex")
});

/// `Number(digits)` as far as a family or model goes: a run of digits too long for the type matches no CPU either
/// way.
fn number(digits: &str) -> u32 {
    digits.parse::<u32>().unwrap_or(u32::MAX)
}

/// Parse Win32_Processor's Caption (or the registry's CentralProcessor\0 Identifier): "AMD64 Family 25 Model 116
/// Stepping 1", "Intel64 Family 6 Model 204 Stepping 2".
pub fn parse_cpu_identifier(text: Option<&str>) -> Option<CpuId> {
    let m = CPU_IDENTIFIER.captures(text.unwrap_or(""))?;
    let arch = m.get(1)?.as_str().to_lowercase();
    let vendor = if arch.starts_with("amd64") {
        CpuVendor::Amd
    } else if arch.starts_with("intel") {
        CpuVendor::Intel
    } else {
        CpuVendor::Other
    };
    Some(CpuId {
        vendor,
        family: number(m.get(2)?.as_str()),
        model: number(m.get(3)?.as_str()),
    })
}

pub fn smu_family_for(cpu: Option<&CpuId>) -> Option<&'static SmuFamily> {
    let cpu = cpu?;
    if cpu.vendor != CpuVendor::Amd {
        return None;
    }
    SMU_FAMILIES
        .iter()
        .find(|f| f.family == cpu.family && f.models.contains(&cpu.model))
}

/// MP1 response codes (RyzenAdj's REP_MSG_*): the type of [`SMU_RESPONSE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SmuResponse {
    pub ok: u32,
    pub failed: u32,
    pub unknown_cmd: u32,
    pub rejected_prereq: u32,
    pub rejected_busy: u32,
    /// Not an SMU code: the response register stayed 0 for the whole poll.
    pub timeout: u32,
}

/// MP1 response codes (RyzenAdj's REP_MSG_*).
pub const SMU_RESPONSE: SmuResponse = SmuResponse {
    ok: 0x1,
    failed: 0xff,
    unknown_cmd: 0xfe,
    rejected_prereq: 0xfd,
    rejected_busy: 0xfc,
    timeout: 0,
};

pub fn smu_response_text(code: u32) -> String {
    match code {
        c if c == SMU_RESPONSE.ok => "ok".to_string(),
        c if c == SMU_RESPONSE.failed => "the SMU failed the command".to_string(),
        c if c == SMU_RESPONSE.unknown_cmd => "this SMU does not know the command".to_string(),
        c if c == SMU_RESPONSE.rejected_prereq => {
            "the SMU rejected the command (prerequisite)".to_string()
        }
        c if c == SMU_RESPONSE.rejected_busy => "the SMU was busy".to_string(),
        c if c == SMU_RESPONSE.timeout => "the SMU did not answer".to_string(),
        _ => format!("the SMU answered 0x{code:x}"),
    }
}

/// 32-bit SMU registers (the helper's are PawnIO calls; tests use a fake register file).
pub trait SmuRegisters {
    fn read(&mut self, addr: u32) -> u32;
    fn write(&mut self, addr: u32, value: u32);
}

/// The MP1 mailbox has six 32-bit argument registers, 4 bytes apart.
pub const SMU_ARG_COUNT: usize = 6;

/// Send one MP1 message: wait (bounded) for any previous message to finish, clear the response register, write the
/// six arguments, write the message id, then poll the response register until it is non-zero. Returns that code
/// (SMU_RESPONSE.ok = 1 is success; 0 = no answer within `max_polls`, 8192 when None).
///
/// PORT-NOTE: the arguments are `u32` here; TS took any number and wrote it as an unsigned 32-bit value
/// (`>>> 0`), which the caller now does itself (`-1i32 as u32`).
pub fn smu_send<R: SmuRegisters + ?Sized>(
    regs: &mut R,
    mailbox: &SmuMailbox,
    cmd: u32,
    args: &[u32],
    max_polls: Option<u32>,
) -> u32 {
    let max_polls = max_polls.unwrap_or(8192);
    // A message still in flight (another tool) shows rsp == 0; give it the same budget, then go ahead anyway.
    let mut waited = 0;
    while waited < max_polls && regs.read(mailbox.rsp) == 0 {
        waited += 1;
    }
    regs.write(mailbox.rsp, 0);
    for i in 0..SMU_ARG_COUNT {
        regs.write(
            mailbox.arg.wrapping_add(i as u32 * 4),
            args.get(i).copied().unwrap_or(0),
        );
    }
    regs.write(mailbox.msg, cmd);
    for _ in 0..max_polls {
        let rsp = regs.read(mailbox.rsp);
        if rsp != 0 {
            return rsp;
        }
    }
    SMU_RESPONSE.timeout
}

/// One message of [`smu_limit_messages`] (TS: the inline `{ cmd, arg, what }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SmuLimitMessage {
    pub cmd: u32,
    /// Milliwatts.
    pub arg: i64,
    pub what: &'static str,
}

/// `Math.round(watts * 1000)`: halves go up.
fn milliwatts(watts: f64) -> i64 {
    (watts * 1000.0 + 0.5).floor() as i64
}

/// The messages that set the limits, in milliwatts: `watts` sets STAPM and slow (sustained), `boost_watts` sets
/// fast (short boost). A None value sends nothing for its limits.
pub fn smu_limit_messages(
    fam: &SmuFamily,
    watts: Option<f64>,
    boost_watts: Option<f64>,
) -> Vec<SmuLimitMessage> {
    let mut out = Vec::new();
    if let Some(watts) = watts {
        out.push(SmuLimitMessage {
            cmd: fam.cmds.stapm,
            arg: milliwatts(watts),
            what: "STAPM",
        });
        out.push(SmuLimitMessage {
            cmd: fam.cmds.slow,
            arg: milliwatts(watts),
            what: "slow",
        });
    }
    if let Some(boost_watts) = boost_watts {
        out.push(SmuLimitMessage {
            cmd: fam.cmds.fast,
            arg: milliwatts(boost_watts),
            what: "fast",
        });
    }
    out
}
