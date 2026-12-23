// Port of src/main/system/powershell.test.ts.

use super::powershell::ps_quote;

// describe('psQuote')

#[test]
fn doubles_every_character_powershell_treats_as_a_single_quote() {
    assert_eq!(ps_quote("plain"), "'plain'");
    assert_eq!(ps_quote("it's"), "'it''s'");
    assert_eq!(
        ps_quote("a\u{2018}b\u{2019}c\u{201A}d\u{201B}e"),
        "'a\u{2018}\u{2018}b\u{2019}\u{2019}c\u{201A}\u{201A}d\u{201B}\u{201B}e'"
    );
}

/// Live only (PLAYOUT_LIVE=1): the parallel run already starves the real-machine probes in network_tests.rs and
/// status_tests.rs.
#[cfg(windows)]
#[tokio::test]
async fn round_trips_through_the_real_parser_without_running_anything_embedded() {
    use super::powershell::{run_power_shell_json, RunPowerShellJsonOptions};

    if std::env::var("PLAYOUT_LIVE").as_deref() != Ok("1") {
        return;
    }
    let values = [
        "D:\\Games\\Assassin's Creed\\game.exe",
        "D:\\Games\\Assassin\u{2019}s Creed\\game.exe",
        "a\u{2019}; Write-Output injected; \u{2019}b",
        "\u{2018}\u{2019}\u{201A}\u{201B}",
    ];
    let script = format!("@({})", values.map(ps_quote).join(", "));
    let answer = run_power_shell_json::<Vec<String>>(
        &script,
        RunPowerShellJsonOptions {
            timeout_ms: Some(30_000),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(answer, Some(values.map(str::to_string).to_vec()));
}
