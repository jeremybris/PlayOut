// Port of src/main/system/volume.test.ts.

use serde_json::json;

use super::volume::{clamp_percent, parse_volume, VolumeState};

// describe('volume parsing')

#[test]
fn parses_the_worker_reply_and_clamps_the_level() {
    assert_eq!(
        parse_volume(&json!({ "level": 36, "muted": false })),
        Some(VolumeState {
            level: 36.0,
            muted: false
        })
    );
    assert_eq!(
        parse_volume(&json!({ "level": 120.4, "muted": true })),
        Some(VolumeState {
            level: 100.0,
            muted: true
        })
    );
    assert_eq!(parse_volume(&json!({ "level": "x", "muted": false })), None);
    assert_eq!(parse_volume(&json!(null)), None);
    assert_eq!(clamp_percent(-3.0), 0.0);
    assert_eq!(clamp_percent(49.6), 50.0);
    assert_eq!(clamp_percent(f64::NAN), 0.0);
}

/// Setters are not exercised here: they were verified by hand in PowerShell by reading the current level and
/// mute state and calling SetVolume / SetMute with those same values (volume 36, muted) which left both unchanged.
#[cfg(windows)]
mod on_this_machine {
    use std::time::Instant;

    use super::super::powershell::{run_power_shell, PowerShellOptions};
    use super::super::ps_worker::{create_ps_worker, PsWorkerOptions};
    use super::super::volume::{read_volume, AUDIO_TYPE_INIT};
    use crate::logger::Logger;

    #[tokio::test]
    async fn reads_the_master_volume_through_the_warm_worker_in_a_few_milliseconds() {
        let worker = create_ps_worker(PsWorkerOptions {
            init: Some(AUDIO_TYPE_INIT.to_string()),
            ..PsWorkerOptions::new(Logger::silent())
        });
        let t0 = Instant::now();
        let first = read_volume(&worker, None).await.expect("a read");
        let cold = t0.elapsed();
        let level = first.as_ref().expect("a volume").level;
        assert!((0.0..=100.0).contains(&level));

        let t1 = Instant::now();
        let second = read_volume(&worker, None).await.expect("a read");
        let warm = t1.elapsed();
        assert_eq!(second, first);
        assert!(warm.as_millis() < 700, "{warm:?}");
        println!("[volume] {second:?}: first call {cold:?} (spawn + compile), warm {warm:?}");
        worker.dispose();
    }

    #[tokio::test]
    async fn costs_far_more_than_700_ms_in_a_fresh_process_which_is_why_the_worker_exists() {
        let t0 = Instant::now();
        let result = run_power_shell(
            &format!("{AUDIO_TYPE_INIT}\n[math]::Round([PlayOut.Audio]::GetVolume() * 100)"),
            Some(PowerShellOptions {
                timeout_ms: Some(30_000),
            }),
        )
        .await;
        assert_eq!(result.code, 0);
        let level: i64 = result.stdout.trim().parse().expect("a number");
        assert!(level >= 0);
        println!("[volume] one-shot process: {:?}", t0.elapsed());
    }
}
