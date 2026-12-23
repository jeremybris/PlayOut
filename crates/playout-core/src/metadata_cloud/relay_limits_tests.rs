// The suggestion relay's limits are written down in three places that cannot import one another (the deployed
// wrangler.toml, the relay's defaults, the number PlayOut tells its user): they have to say the same.
//
// PORT-NOTE: the TS test read the relay's defaults out of its source text (src/ratelimit.ts, src/index.ts). The
// relay is a crate of this workspace now (crates/playout-relay), so its defaults are read as the constants they are;
// only wrangler.toml is still read as text.
use playout_relay::index::DEFAULT_MAX_OPEN_SUGGESTIONS;
use playout_relay::ratelimit::DEFAULT_RATE_LIMITS;
use playout_shared::metadata_cloud::RELAY_SUGGESTIONS_PER_HOUR;
use regex::Regex;

fn read(path: &str) -> String {
    let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../playout-relay")
        .join(path);
    std::fs::read_to_string(&file).unwrap_or_else(|err| panic!("{}: {err}", file.display()))
}

/// A number a source file states as `name: 12`, `name = 12` or `name = "12"`.
fn stated(text: &str, name: &str) -> i64 {
    let re = Regex::new(&format!(
        r#"(?m)^\s*(?:export const )?{}\s*[:=]\s*"?(\d+)"?"#,
        regex::escape(name)
    ))
    .unwrap();
    let m = re
        .captures(text)
        .unwrap_or_else(|| panic!("{name} not found"));
    m[1].parse().unwrap()
}

#[test]
fn the_relay_defaults_to_the_limits_it_is_deployed_with() {
    let deployed = read("wrangler.toml");
    assert_eq!(
        (
            DEFAULT_RATE_LIMITS.ip_per_hour as i64,
            DEFAULT_RATE_LIMITS.ip48_per_hour as i64,
            DEFAULT_RATE_LIMITS.client_per_hour as i64,
            DEFAULT_RATE_LIMITS.global_per_hour as i64,
            DEFAULT_MAX_OPEN_SUGGESTIONS,
        ),
        (
            stated(&deployed, "RATE_IP_PER_HOUR"),
            stated(&deployed, "RATE_IP48_PER_HOUR"),
            stated(&deployed, "RATE_CLIENT_PER_HOUR"),
            stated(&deployed, "RATE_GLOBAL_PER_HOUR"),
            stated(&deployed, "MAX_OPEN_SUGGESTIONS"),
        )
    );
    // The defaults are whole numbers (the casts above lose nothing).
    for limit in [
        DEFAULT_RATE_LIMITS.ip_per_hour,
        DEFAULT_RATE_LIMITS.ip48_per_hour,
        DEFAULT_RATE_LIMITS.client_per_hour,
        DEFAULT_RATE_LIMITS.global_per_hour,
    ] {
        assert_eq!(limit.fract(), 0.0);
    }
}

#[test]
fn playout_tells_its_user_the_per_install_limit_the_relay_enforces() {
    let deployed = read("wrangler.toml");
    assert_eq!(
        RELAY_SUGGESTIONS_PER_HOUR as i64,
        stated(&deployed, "RATE_CLIENT_PER_HOUR")
    );
}
