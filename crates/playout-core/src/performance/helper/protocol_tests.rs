use playout_shared::memory::{MemoryPassSteps, MemoryStep, MemoryStepState};
use serde_json::{json, Value};

use super::protocol::{
    clean_pids, encode_request, helper_pipe_name, helper_pipe_path, is_rtss_fps, mem_trim_request,
    parse_fps, parse_info, parse_mem_result, parse_mem_start, parse_mem_steps, parse_response,
    parse_rtss_limit, parse_rtss_self, rtss_limit_request, rtss_self_request, FpsReading,
    HelperInfo, HelperMemoryBusyError, HelperMethod, HelperRequest, HelperResponse, LineDecoder,
    MemStart, MemoryTrimOptions, RtssLimitResult, RtssSelfResult, HELPER_FPS_VERSION,
    HELPER_MEMORY_BUSY, HELPER_MEMORY_VERSION, HELPER_PROTOCOL_VERSION, HELPER_RTSS_VERSION,
    MAX_LINE, MAX_PURGE_BELOW_MB, MAX_TRIM_PIDS,
};
use crate::performance::memory::trim_cs::{parse_elapsed_ms, MAX_ELAPSED_MS};

const SID: &str = "S-1-5-21-3656239912-250964603-1012508381-1001";

/// An answer as the helper sent it (the TS tests pass the object literal).
fn res(value: Value) -> HelperResponse {
    HelperResponse::from_value(value).expect("an answer with a boolean ok")
}

fn error_text<T: std::fmt::Debug>(result: anyhow::Result<T>) -> String {
    result.expect_err("an error").to_string()
}

fn step(state: MemoryStepState, detail: Option<&str>, ms: Option<i64>) -> MemoryStep {
    MemoryStep {
        state,
        detail: detail.map(str::to_string),
        ms,
    }
}

fn done() -> MemoryStep {
    step(MemoryStepState::Done, None, None)
}

// pipe name

#[test]
fn is_per_user() {
    assert_eq!(
        helper_pipe_name(SID).unwrap(),
        format!("PlayOutPower-{SID}")
    );
    assert_eq!(
        helper_pipe_path(SID).unwrap(),
        format!("\\\\.\\pipe\\PlayOutPower-{SID}")
    );
}

#[test]
fn refuses_anything_that_is_not_a_sid() {
    assert!(helper_pipe_name("..\\evil").is_err());
    assert!(helper_pipe_name("S-1-5-21-1-2-3-1001\\x").is_err());
}

// framing

#[test]
fn sends_one_json_object_per_line() {
    assert_eq!(
        encode_request(&HelperRequest::Set {
            watts: Some(15.0),
            boost_watts: None
        }),
        "{\"op\":\"set\",\"watts\":15,\"boostWatts\":null}\n"
    );
}

#[test]
fn splits_lines_across_chunks_crlf_or_lf_and_skips_blank_lines() {
    let mut d = LineDecoder::new();
    assert_eq!(d.push_str("{\"ok\":tr").unwrap(), Vec::<String>::new());
    assert_eq!(
        d.push_str("ue}\r\n\n{\"ok\":false,").unwrap(),
        vec!["{\"ok\":true}"]
    );
    assert_eq!(
        d.push_str("\"error\":\"x\"}\n").unwrap(),
        vec!["{\"ok\":false,\"error\":\"x\"}"]
    );
}

#[test]
fn decodes_utf_8_split_inside_a_character() {
    let mut d = LineDecoder::new();
    let bytes = "{\"cpu\":\"Ryzen™\"}\n".as_bytes();
    let cut = bytes.iter().position(|b| *b == 0xe2).unwrap() + 1;
    assert_eq!(d.push(&bytes[..cut]).unwrap(), Vec::<String>::new());
    assert_eq!(d.push(&bytes[cut..]).unwrap(), vec!["{\"cpu\":\"Ryzen™\"}"]);
}

#[test]
fn throws_on_a_line_longer_than_the_limit() {
    let mut d = LineDecoder::new();
    assert!(error_text(d.push_str(&"x".repeat(MAX_LINE + 1))).contains("too long"));
}

// answers

#[test]
fn parses_ok_and_error_answers() {
    assert_eq!(
        parse_response("{\"ok\":true,\"watts\":15}")
            .unwrap()
            .to_value(),
        json!({ "ok": true, "watts": 15 })
    );
    assert_eq!(
        parse_response("{\"ok\":false,\"error\":\"locked\"}").unwrap(),
        HelperResponse::Error {
            error: "locked".to_string()
        }
    );
    assert_eq!(
        parse_response("{\"ok\":false}").unwrap(),
        HelperResponse::Error {
            error: "The power helper failed".to_string()
        }
    );
    assert!(error_text(parse_response("nope")).contains("JSON"));
    assert!(error_text(parse_response("[1]")).contains("unexpected"));
    assert!(error_text(parse_response("{\"watts\":1}")).contains("unexpected"));
}

#[test]
fn reads_an_info_answer_dropping_wrong_types() {
    assert_eq!(
        parse_info(&res(json!({
            "ok": true,
            "method": "intel-msr",
            "cpu": "Intel(R) Core(TM) Ultra X9 388H",
            "minWatts": 5,
            "maxWatts": "lots",
            "currentWatts": 7.3,
            "locked": true,
            "message": "locked",
            "version": 1
        })))
        .unwrap(),
        HelperInfo {
            ok: true,
            method: Some(HelperMethod::IntelMsr),
            cpu: "Intel(R) Core(TM) Ultra X9 388H".to_string(),
            min_watts: Some(5.0),
            max_watts: None,
            current_watts: Some(7.3),
            watts: None,
            boost_watts: None,
            locked: Some(true),
            message: Some("locked".to_string()),
            version: 1
        }
    );
    assert_eq!(
        parse_info(&res(json!({ "ok": true, "method": "ryzenadj" })))
            .unwrap()
            .method,
        None
    );
    assert_eq!(HELPER_PROTOCOL_VERSION, 4);
    assert_eq!(HELPER_FPS_VERSION, 2);
    assert_eq!(HELPER_RTSS_VERSION, 3);
    assert_eq!(HELPER_MEMORY_VERSION, 4);
    // Every gate is a version this helper speaks.
    for gate in [
        HELPER_FPS_VERSION,
        HELPER_RTSS_VERSION,
        HELPER_MEMORY_VERSION,
    ] {
        assert!(gate <= HELPER_PROTOCOL_VERSION);
    }
    assert!(error_text(parse_info(&res(
        json!({ "ok": false, "error": "PawnIO is not installed" })
    )))
    .contains("PawnIO"));
}

// frame rates (protocol 2)

#[test]
fn parses_a_reading_no_frames_and_a_stopped_presentmon() {
    let none = |running: bool| FpsReading {
        fps: None,
        frame_time_ms: None,
        pid: None,
        frames: None,
        running,
    };
    assert_eq!(
        parse_fps(&res(json!({
            "ok": true, "fps": 59.9, "frameTimeMs": 16.7, "pid": 12, "frames": 90, "running": true
        })))
        .unwrap(),
        FpsReading {
            fps: Some(59.9),
            frame_time_ms: Some(16.7),
            pid: Some(12),
            frames: Some(90.0),
            running: true
        }
    );
    assert_eq!(
        parse_fps(&res(json!({ "ok": true, "fps": null, "running": true }))).unwrap(),
        none(true)
    );
    assert_eq!(
        parse_fps(&res(json!({ "ok": true, "fps": null, "running": false }))).unwrap(),
        none(false)
    );
    assert_eq!(
        parse_fps(&res(json!({ "ok": true, "fps": 0 }))).unwrap(),
        none(true)
    );
    assert_eq!(
        parse_fps(&res(json!({ "ok": true, "fps": "x", "pid": 1.5 }))).unwrap(),
        none(true)
    );
    assert!(error_text(parse_fps(&res(
        json!({ "ok": false, "error": "PresentMon is missing" })
    )))
    .contains("PresentMon"));
}

#[test]
fn keeps_only_whole_pids_above_4_once_each_at_most_64() {
    // The TS list also holds 6.5 and NaN: a pid is a whole number by type here.
    assert_eq!(
        clean_pids(&[0i64, 4, 5, 5, -1, 1 << 33, 77]),
        vec![5i64, 77]
    );
    let many: Vec<u32> = (0..100).map(|i| i + 10).collect();
    assert_eq!(clean_pids(&many).len(), 64);
}

// RivaTuner profiles (protocol 3)

#[test]
fn builds_requests_only_for_bare_program_names_and_whole_limits_from_0_to_1000() {
    assert_eq!(
        rtss_limit_request("JWE3.exe", 60).unwrap(),
        HelperRequest::RtssLimit {
            exe: "JWE3.exe".to_string(),
            fps: 60
        }
    );
    assert_eq!(
        rtss_limit_request("JWE3.exe", 0).unwrap(),
        HelperRequest::RtssLimit {
            exe: "JWE3.exe".to_string(),
            fps: 0
        }
    );
    assert_eq!(
        encode_request(&rtss_self_request("PlayOut.exe").unwrap()),
        "{\"op\":\"rtssSelf\",\"exe\":\"PlayOut.exe\"}\n"
    );
    assert!(error_text(rtss_limit_request("Global", 60)).contains("Not a program name"));
    assert!(error_text(rtss_limit_request("..\\x.exe", 60)).contains("Not a program name"));
    assert!(error_text(rtss_limit_request("x.exe", -1)).contains("Not a frame rate limit"));
    assert!(error_text(rtss_limit_request("x.exe", 1001)).contains("Not a frame rate limit"));
    // The TS also refuses 59.94: a limit is a whole number by type here (is_rtss_fps below refuses 1.5).
    assert!(error_text(rtss_self_request("C:\\PlayOut.exe")).contains("Not a program name"));
    assert!([json!(0), json!(1), json!(1000)].iter().all(is_rtss_fps));
    assert!(
        ![json!("60"), json!(null), json!(1.5), json!(1001), json!(-1)]
            .iter()
            .any(is_rtss_fps)
    );
}

#[test]
fn parses_the_answers_and_throws_the_helper_errors() {
    assert_eq!(
        parse_rtss_limit(
            &res(json!({ "ok": true, "exe": "JWE3.exe", "fps": 60, "created": true })),
            "JWE3.exe",
            60
        )
        .unwrap(),
        RtssLimitResult {
            exe: "JWE3.exe".to_string(),
            fps: 60,
            created: true
        }
    );
    assert_eq!(
        parse_rtss_limit(&res(json!({ "ok": true })), "A.exe", 30).unwrap(),
        RtssLimitResult {
            exe: "A.exe".to_string(),
            fps: 30,
            created: false
        }
    );
    assert_eq!(
        parse_rtss_self(&res(json!({ "ok": true, "changed": true }))).unwrap(),
        RtssSelfResult { changed: true }
    );
    assert_eq!(
        parse_rtss_self(&res(json!({ "ok": true }))).unwrap(),
        RtssSelfResult { changed: false }
    );
    assert!(error_text(parse_rtss_limit(
        &res(json!({ "ok": false, "error": "RivaTuner Statistics Server is not installed" })),
        "A.exe",
        30
    ))
    .contains("not installed"));
    assert!(error_text(parse_rtss_self(&res(
        json!({ "ok": false, "error": "Unknown request." })
    )))
    .contains("Unknown request"));
}

// memory cleanup (protocol 4)

#[test]
fn builds_a_request_only_from_whole_pids_above_4_at_most_the_cap_and_a_whole_amount() {
    let created_before: i64 = 1_700_000_000_000;
    assert_eq!(
        mem_trim_request(
            &[1234i64, 5678, 1234],
            &MemoryTrimOptions {
                shell: false,
                purge_below_mb: 2048.0,
                created_before
            }
        )
        .unwrap(),
        HelperRequest::MemTrim {
            pids: vec![1234, 5678],
            shell: false,
            purge_below_mb: 2048,
            created_before
        }
    );
    assert_eq!(
        encode_request(
            &mem_trim_request(
                &[] as &[i64],
                &MemoryTrimOptions {
                    shell: true,
                    purge_below_mb: 0.0,
                    created_before
                }
            )
            .unwrap()
        ),
        "{\"op\":\"memTrim\",\"pids\":[],\"shell\":true,\"purgeBelowMb\":0,\"createdBefore\":1700000000000}\n"
    );
    let opts = MemoryTrimOptions {
        shell: false,
        purge_below_mb: 0.0,
        created_before,
    };
    // The time the process list was read is required: without it a reused process id could be trimmed.
    // (The TS list also holds 1.5, NaN, Infinity and undefined: a time is a whole number by type here.)
    for bad in [0i64, -1, i64::MAX] {
        assert!(
            error_text(mem_trim_request(
                &[1234i64],
                &MemoryTrimOptions {
                    created_before: bad,
                    ..opts
                }
            ))
            .contains("Not a time"),
            "{bad}"
        );
    }
    // Unlike fpsStart nothing is dropped quietly: a list with one bad entry is not sent at all.
    // (The TS list also holds 12.5, NaN and '1234', and 'all' in place of the list: not expressible here.)
    for bad in [4i64, 0, -8, 1 << 31] {
        assert!(
            error_text(mem_trim_request(&[bad], &opts)).contains("Not a process id"),
            "{bad}"
        );
    }
    let many: Vec<i64> = (0..MAX_TRIM_PIDS as i64 + 1).map(|i| 8 + i * 4).collect();
    assert!(error_text(mem_trim_request(&many, &opts)).contains("Too many"));
    assert!(matches!(
        mem_trim_request(&many[1..], &opts).unwrap(),
        HelperRequest::MemTrim { .. }
    ));
    for purge_below_mb in [-1.0, 1.5, f64::NAN, MAX_PURGE_BELOW_MB as f64 + 1.0] {
        assert!(error_text(mem_trim_request(
            &[1234i64],
            &MemoryTrimOptions {
                purge_below_mb,
                ..opts
            }
        ))
        .contains("Not a memory amount"));
    }
    // A u32 pid list (what the process list holds) is taken as it is.
    assert_eq!(
        mem_trim_request(&[1234u32], &opts).unwrap(),
        HelperRequest::MemTrim {
            pids: vec![1234],
            shell: false,
            purge_below_mb: 0,
            created_before
        }
    );
}

#[test]
fn reads_the_start_answer_and_throws_the_helper_error() {
    assert_eq!(
        parse_mem_start(&res(json!({ "ok": true, "id": 7 }))).unwrap(),
        MemStart { id: 7 }
    );
    assert!(error_text(parse_mem_start(&res(json!({ "ok": true })))).contains("did not start"));
    assert!(
        error_text(parse_mem_start(&res(json!({ "ok": true, "id": 0 })))).contains("did not start")
    );
    // Busy is told apart from a refusal: a cleanup is running in the helper, so nobody else may trim.
    let busy = parse_mem_start(&res(json!({ "ok": false, "error": HELPER_MEMORY_BUSY })))
        .expect_err("busy");
    assert!(busy.to_string().contains("already running"));
    assert!(busy.downcast_ref::<HelperMemoryBusyError>().is_some());
    let refused =
        parse_mem_start(&res(json!({ "ok": false, "error": "Not a time." }))).expect_err("refused");
    assert_eq!(refused.to_string(), "Not a time.");
    assert!(refused.downcast_ref::<HelperMemoryBusyError>().is_none());
}

#[test]
fn reads_a_running_cleanup_and_a_finished_one_step_by_step() {
    let running = parse_mem_result(&res(json!({ "ok": true, "id": 7, "running": true }))).unwrap();
    assert_eq!((running.id, running.running), (7, true));
    assert!(running.result.is_none());
    // No cleanup ever ran.
    let never = parse_mem_result(&res(json!({ "ok": true, "id": 0, "running": false }))).unwrap();
    assert_eq!((never.id, never.running), (0, false));
    assert!(never.result.is_none());
    let done_state = parse_mem_result(&res(json!({
        "ok": true,
        "id": 7,
        "running": false,
        "steps": {
            "workingSets": { "state": "done", "trimmed": 41, "denied": 3, "skipped": 2, "gone": 1 },
            "modifiedList": { "state": "done" },
            "lowPriorityStandby": { "state": "failed", "detail": "the privilege is not held" },
            "standby": { "state": "skipped", "detail": "enough memory is free" },
            "combine": { "state": "done", "pages": 1234 }
        }
    })))
    .unwrap();
    assert_eq!((done_state.id, done_state.running), (7, false));
    let result = done_state.result.expect("a result");
    assert_eq!(result.counts.trimmed, 41);
    assert_eq!(result.counts.denied, 3);
    assert_eq!(result.counts.skipped, 2);
    assert_eq!(result.counts.gone, 1);
    assert_eq!(result.total_ms, None);
    assert_eq!(
        result.steps,
        MemoryPassSteps {
            working_sets: done(),
            modified_list: Some(done()),
            low_priority_standby: Some(step(
                MemoryStepState::Failed,
                Some("the privilege is not held"),
                None
            )),
            standby: Some(step(
                MemoryStepState::Skipped,
                Some("enough memory is free"),
                None
            )),
            combine: Some(done())
        }
    );
    assert!(error_text(parse_mem_result(&res(
        json!({ "ok": false, "error": "Unknown request." })
    )))
    .contains("Unknown request"));
}

#[test]
fn reads_how_long_each_step_and_the_whole_cleanup_took() {
    let result = parse_mem_steps(&json!({
        "workingSets": { "state": "done", "trimmed": 131, "denied": 2, "skipped": 0, "gone": 0, "ms": 412 },
        "modifiedList": { "state": "done", "ms": 1830 },
        "lowPriorityStandby": { "state": "failed", "detail": "access denied", "ms": 0 },
        // A skipped step took no time, whatever it says.
        "standby": { "state": "skipped", "detail": "enough memory is free", "ms": 5 },
        "combine": { "state": "done", "pages": 9, "ms": 2210.4 },
        "totalMs": 4547
    }));
    assert_eq!(
        result.steps,
        MemoryPassSteps {
            working_sets: step(MemoryStepState::Done, None, Some(412)),
            modified_list: Some(step(MemoryStepState::Done, None, Some(1830))),
            low_priority_standby: Some(step(
                MemoryStepState::Failed,
                Some("access denied"),
                Some(0)
            )),
            standby: Some(step(
                MemoryStepState::Skipped,
                Some("enough memory is free"),
                None
            )),
            combine: Some(step(MemoryStepState::Done, None, Some(2210)))
        }
    );
    assert_eq!(result.counts.trimmed, 131);
    assert_eq!(result.counts.denied, 2);
    assert_eq!(result.counts.skipped, 0);
    assert_eq!(result.counts.gone, 0);
    assert_eq!(result.total_ms, Some(4547));
}

#[test]
fn takes_a_result_without_times_or_with_times_that_are_not_times_as_it_is_an_older_helper() {
    let old = parse_mem_steps(&json!({
        "workingSets": { "state": "done", "trimmed": 41, "denied": 3, "skipped": 2, "gone": 1 },
        "modifiedList": { "state": "done" },
        "lowPriorityStandby": { "state": "done" },
        "standby": { "state": "skipped", "detail": "not asked for" },
        "combine": { "state": "done" }
    }));
    assert_eq!(old.total_ms, None);
    assert_eq!(old.steps.working_sets, done());
    assert_eq!(old.counts.trimmed, 41);
    assert_eq!(old.counts.denied, 3);
    assert_eq!(old.counts.skipped, 2);
    assert_eq!(old.counts.gone, 1);
    // (The TS list also holds NaN and Infinity, which JSON cannot carry.)
    for bad in [
        json!(-1),
        json!("412"),
        json!(null),
        json!(true),
        json!({}),
        json!([5]),
    ] {
        let r = parse_mem_steps(&json!({
            "workingSets": { "state": "done", "trimmed": 1, "ms": bad },
            "modifiedList": { "state": "failed", "detail": "x", "ms": bad },
            "totalMs": bad
        }));
        assert_eq!(r.steps.working_sets, done(), "{bad}");
        assert_eq!(
            r.steps.modified_list,
            Some(step(MemoryStepState::Failed, Some("x"), None)),
            "{bad}"
        );
        assert_eq!(r.total_ms, None, "{bad}");
        assert_eq!(r.counts.trimmed, 1);
    }
    // A number nobody would believe is cut, not passed on.
    let huge = parse_mem_steps(&json!({
        "workingSets": { "state": "done", "ms": 1e15 },
        "totalMs": 1e300
    }));
    assert_eq!(huge.steps.working_sets.ms, Some(MAX_ELAPSED_MS as i64));
    assert_eq!(huge.total_ms, Some(MAX_ELAPSED_MS as i64));
    assert_eq!(parse_elapsed_ms(&json!(0)), Some(0));
    assert_eq!(parse_elapsed_ms(&Value::Null), None);
}

#[test]
fn never_takes_a_step_the_helper_did_not_report_as_done() {
    let result = parse_mem_steps(&json!({
        "workingSets": { "state": "finished", "trimmed": -1, "denied": "3" },
        "modifiedList": "done",
        "standby": { "state": "done", "detail": 7 }
    }));
    let missing = step(
        MemoryStepState::Failed,
        Some("not reported by the power helper"),
        None,
    );
    assert_eq!(
        result.steps,
        MemoryPassSteps {
            working_sets: missing.clone(),
            modified_list: Some(missing.clone()),
            low_priority_standby: Some(missing.clone()),
            standby: Some(done()),
            combine: Some(missing.clone())
        }
    );
    assert_eq!(result.counts.trimmed, 0);
    assert_eq!(result.counts.denied, 0);
    assert_eq!(result.counts.skipped, 0);
    assert_eq!(result.counts.gone, 0);
    assert_eq!(parse_mem_steps(&Value::Null).steps.working_sets, missing);
}
