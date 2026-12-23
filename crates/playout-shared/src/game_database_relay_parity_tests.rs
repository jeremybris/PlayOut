// PlayOut's copy of the database format against the cases the relay's copy (metadata-relay/src/database-format.ts)
// is tested with: both must pass every case in metadata-relay/test/fixtures/game-db-cases.json, so the relay accepts
// exactly the rows PlayOut makes and writes the CSV PlayOut reads. The relay's code is never used here.
//
// PORT-NOTE: the cases file is a copy (assets/fixtures/game-db-cases.json) built into the test, so the test does
// not read upstream/ at run time.

use once_cell::sync::Lazy;
use serde::Deserialize;

use crate::game_database::{
    encode_game_db_csv, fnv1a, game_db_row_problem, game_db_shard_path, parse_game_db_csv,
    GameDbRow, GAME_DB_COLUMNS, GAME_DB_MAX_ROWS_PER_REQUEST, GAME_DB_SHARDS,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Cases {
    max_rows_per_request: usize,
    shard_count: u32,
    columns: Vec<String>,
    accepted: Vec<GameDbRow>,
    refused: Vec<RefusedCase>,
    encode: Vec<EncodeCase>,
    parse: Vec<ParseCase>,
    shards: Vec<ShardCase>,
    fnv1a: Vec<HashCase>,
}

#[derive(Deserialize)]
struct RefusedCase {
    row: GameDbRow,
    error: String,
}

#[derive(Deserialize)]
struct EncodeCase {
    rows: Vec<GameDbRow>,
    csv: String,
}

#[derive(Deserialize)]
struct ParseCase {
    name: String,
    csv: String,
    rows: Vec<GameDbRow>,
}

#[derive(Deserialize)]
struct ShardCase {
    key: String,
    path: String,
}

#[derive(Deserialize)]
struct HashCase {
    text: String,
    hash: u32,
}

static CASES: Lazy<Cases> = Lazy::new(|| {
    serde_json::from_str(include_str!("../assets/fixtures/game-db-cases.json"))
        .expect("the relay's shared cases")
});

// PlayOut database format (cases shared with the relay)

#[test]
fn has_the_same_columns_and_limits() {
    let c = &*CASES;
    assert_eq!(GAME_DB_COLUMNS.to_vec(), c.columns);
    assert_eq!(GAME_DB_MAX_ROWS_PER_REQUEST, c.max_rows_per_request);
    assert_eq!(GAME_DB_SHARDS, c.shard_count);
}

#[test]
fn accepts() {
    assert!(!CASES.accepted.is_empty());
    for row in &CASES.accepted {
        assert_eq!(game_db_row_problem(row), None, "{}", row.key);
    }
}

#[test]
fn refuses_case() {
    assert!(!CASES.refused.is_empty());
    for (i, x) in CASES.refused.iter().enumerate() {
        let problem = game_db_row_problem(&x.row);
        assert!(
            problem.as_deref().is_some_and(|p| p.contains(&x.error)),
            "case {i} ({}): {problem:?}",
            x.error
        );
    }
}

#[test]
fn writes_the_same_csv() {
    assert!(!CASES.encode.is_empty());
    for x in &CASES.encode {
        assert_eq!(encode_game_db_csv(&x.rows), x.csv);
    }
}

#[test]
fn reads() {
    assert!(!CASES.parse.is_empty());
    for x in &CASES.parse {
        let rows: Vec<GameDbRow> = parse_game_db_csv(&x.csv).into_values().collect();
        assert_eq!(rows, x.rows, "{}", x.name);
    }
}

#[test]
fn reads_back_every_accepted_row_unchanged() {
    let back = parse_game_db_csv(&encode_game_db_csv(&CASES.accepted));
    for row in &CASES.accepted {
        assert_eq!(back.get(&row.key), Some(row));
    }
}

#[test]
fn puts_a_key_in_the_same_shard() {
    for x in &CASES.fnv1a {
        assert_eq!(fnv1a(&x.text), x.hash, "{:?}", x.text);
    }
    for x in &CASES.shards {
        assert_eq!(game_db_shard_path(&x.key), x.path);
    }
}
