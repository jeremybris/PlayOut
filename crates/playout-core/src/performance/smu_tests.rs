use std::collections::{HashMap, HashSet};

use super::smu::{
    parse_cpu_identifier, smu_family_for, smu_limit_messages, smu_response_text, smu_send, CpuId,
    CpuVendor, SmuCmds, SmuLimitMessage, SmuMailbox, SmuRegisters, SMU_FAMILIES, SMU_RESPONSE,
};

/// A register file that answers `answer` a few reads after the message register is written.
struct FakeSmu {
    msg: u32,
    rsp: u32,
    answer: u32,
    delay: u32,
    pending: u32,
    ops: Vec<String>,
    regs: HashMap<u32, u32>,
}

fn fake_smu(msg: u32, rsp: u32, answer: u32, delay: Option<u32>, initial: Option<u32>) -> FakeSmu {
    let mut regs = HashMap::new();
    regs.insert(rsp, initial.unwrap_or(1));
    FakeSmu {
        msg,
        rsp,
        answer,
        delay: delay.unwrap_or(2),
        pending: 0,
        ops: Vec::new(),
        regs,
    }
}

impl SmuRegisters for FakeSmu {
    fn read(&mut self, addr: u32) -> u32 {
        if addr == self.rsp && self.pending > 0 {
            self.pending -= 1;
            if self.pending == 0 {
                self.regs.insert(self.rsp, self.answer);
            }
        }
        self.ops.push(format!("R{addr:x}"));
        self.regs.get(&addr).copied().unwrap_or(0)
    }

    fn write(&mut self, addr: u32, value: u32) {
        self.ops.push(format!("W{addr:x}={value}"));
        self.regs.insert(addr, value);
        if addr == self.msg {
            self.pending = self.delay;
        }
    }
}

fn amd(family: u32, model: u32) -> CpuId {
    CpuId {
        vendor: CpuVendor::Amd,
        family,
        model,
    }
}

// --- parseCpuIdentifier ---

#[test]
fn reads_vendor_family_and_model_from_win32_processor_caption() {
    assert_eq!(
        parse_cpu_identifier(Some("AMD64 Family 25 Model 116 Stepping 1")),
        Some(CpuId {
            vendor: CpuVendor::Amd,
            family: 25,
            model: 116
        })
    );
    assert_eq!(
        parse_cpu_identifier(Some("Intel64 Family 6 Model 204 Stepping 2")),
        Some(CpuId {
            vendor: CpuVendor::Intel,
            family: 6,
            model: 204
        })
    );
    assert_eq!(
        parse_cpu_identifier(Some("x86 Family 6 Model 15 Stepping 2")).map(|id| id.vendor),
        Some(CpuVendor::Other)
    );
    assert_eq!(parse_cpu_identifier(Some("")), None);
    assert_eq!(parse_cpu_identifier(None), None);
}

// --- smuFamilyFor ---

#[test]
fn knows_the_ryzenadj_mobile_families_and_nothing_else() {
    assert_eq!(
        smu_family_for(Some(&amd(25, 116))).map(|f| f.name),
        Some("Phoenix")
    );
    assert_eq!(
        smu_family_for(Some(&amd(26, 36))).map(|f| f.name),
        Some("Strix Point")
    );
    assert_eq!(
        smu_family_for(Some(&amd(23, 145))).map(|f| f.name),
        Some("Van Gogh")
    );
    assert!(smu_family_for(Some(&amd(25, 33))).is_none()); // Vermeer (desktop)
    assert!(smu_family_for(Some(&CpuId {
        vendor: CpuVendor::Intel,
        family: 25,
        model: 116
    }))
    .is_none());
    assert!(smu_family_for(None).is_none());
}

#[test]
fn has_no_model_listed_twice_and_only_addresses_pawnio_lets_through_0x3b10xxx() {
    let keys: Vec<String> = SMU_FAMILIES
        .iter()
        .flat_map(|f| f.models.iter().map(move |m| format!("{}/{}", f.family, m)))
        .collect();
    assert_eq!(keys.iter().collect::<HashSet<_>>().len(), keys.len());
    for f in &SMU_FAMILIES {
        for a in [f.mailbox.msg, f.mailbox.rsp, f.mailbox.arg + 20] {
            assert_eq!(a & 0xffff_f000, 0x3b1_0000);
        }
    }
}

#[test]
fn uses_the_dragon_range_ids_and_mailbox_for_fire_range() {
    let f = smu_family_for(Some(&amd(26, 68))).expect("Fire Range");
    assert_eq!(
        f.cmds,
        SmuCmds {
            stapm: 0x4f,
            fast: 0x3e,
            slow: 0x5f
        }
    );
    assert_eq!(
        f.mailbox,
        SmuMailbox {
            msg: 0x3b1_0530,
            rsp: 0x3b1_057c,
            arg: 0x3b1_09c4
        }
    );
}

// --- smuSend ---

const MB: SmuMailbox = SmuMailbox {
    msg: 0x3b1_0528,
    rsp: 0x3b1_0578,
    arg: 0x3b1_0998,
};

#[test]
fn clears_rsp_writes_six_arguments_writes_the_message_then_polls_rsp() {
    let mut r = fake_smu(MB.msg, MB.rsp, SMU_RESPONSE.ok, None, None);
    assert_eq!(smu_send(&mut r, &MB, 0x14, &[15000], None), SMU_RESPONSE.ok);
    assert_eq!(
        r.ops,
        vec![
            "R3b10578", // previous message done (rsp 1)
            "W3b10578=0",
            "W3b10998=15000",
            "W3b1099c=0",
            "W3b109a0=0",
            "W3b109a4=0",
            "W3b109a8=0",
            "W3b109ac=0",
            "W3b10528=20",
            "R3b10578",
            "R3b10578"
        ]
    );
}

#[test]
fn passes_the_smu_error_code_through() {
    let mut r = fake_smu(MB.msg, MB.rsp, SMU_RESPONSE.rejected_prereq, None, None);
    assert_eq!(smu_send(&mut r, &MB, 0x15, &[1], None), 0xfd);
    assert!(smu_response_text(0xfd).contains("rejected"));
}

#[test]
fn gives_up_after_max_polls_0_no_answer_also_when_a_previous_message_never_finished() {
    let mut r = fake_smu(MB.msg, MB.rsp, 1, Some(100), Some(0));
    assert_eq!(
        smu_send(&mut r, &MB, 0x16, &[], Some(5)),
        SMU_RESPONSE.timeout
    );
    assert_eq!(r.ops.iter().filter(|o| *o == "W3b10528=22").count(), 1);
    assert!(smu_response_text(0).contains("did not answer"));
}

#[test]
fn writes_32_bit_unsigned_arguments() {
    let mut r = fake_smu(MB.msg, MB.rsp, 1, None, None);
    // TS passed -1 and smuSend wrote it `>>> 0`; the arguments are u32 here.
    smu_send(&mut r, &MB, 0x14, &[-1i32 as u32], None);
    assert_eq!(r.regs.get(&MB.arg).copied(), Some(0xffff_ffff));
}

// --- smuLimitMessages ---

#[test]
fn sends_stapm_and_slow_for_watts_fast_for_boost_in_milliwatts() {
    let phoenix = smu_family_for(Some(&amd(25, 116))).expect("Phoenix");
    assert_eq!(
        smu_limit_messages(phoenix, Some(15.0), Some(25.0)),
        vec![
            SmuLimitMessage {
                cmd: 0x14,
                arg: 15000,
                what: "STAPM"
            },
            SmuLimitMessage {
                cmd: 0x16,
                arg: 15000,
                what: "slow"
            },
            SmuLimitMessage {
                cmd: 0x15,
                arg: 25000,
                what: "fast"
            }
        ]
    );
    assert_eq!(
        smu_limit_messages(phoenix, None, Some(30.0)),
        vec![SmuLimitMessage {
            cmd: 0x15,
            arg: 30000,
            what: "fast"
        }]
    );
    assert_eq!(smu_limit_messages(phoenix, None, None), vec![]);
}
