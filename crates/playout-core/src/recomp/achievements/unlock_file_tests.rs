use std::path::{Path, PathBuf};

use chrono::DateTime;
use tempfile::TempDir;

use super::unlock_file::{
    filetime_to_iso, locate_unlock_file, parse_unlock_file, read_unlock_file, UnlockLookup,
};

/// FILETIME of an ISO time (100 ns intervals since 1601).
fn ft(iso: &str) -> i128 {
    let ms = DateTime::parse_from_rfc3339(iso)
        .expect("an ISO time")
        .timestamp_millis() as i128;
    (ms + 11_644_473_600_000) * 10_000
}

fn entries(text: &str) -> Vec<(i64, Option<String>)> {
    parse_unlock_file(text).into_iter().collect()
}

fn keys(text: &str) -> Vec<i64> {
    parse_unlock_file(text).into_keys().collect()
}

// filetimeToIso

#[test]
fn turns_a_filetime_into_the_time_it_names() {
    assert_eq!(
        filetime_to_iso(ft("2026-11-20T18:30:05.000Z")).as_deref(),
        Some("2026-11-20T18:30:05.000Z")
    );
    // 1601 + 0 and before 1970 or after the year 3000 are not real unlock times.
    assert_eq!(filetime_to_iso(0), None);
    assert_eq!(filetime_to_iso(5), None);
    assert_eq!(filetime_to_iso(ft("3100-01-01T00:00:00Z")), None);
}

// parseUnlockFile

#[test]
fn reads_unlocked_id_tables_with_decimal_ids_and_their_times_as_the_runtime_writes_them() {
    let text = [
        "# Achievement unlock state managed by the ReXGlue runtime".to_string(),
        "".to_string(),
        "[unlocked.3]".to_string(),
        format!("filetime = {}", ft("2026-11-01T10:00:00Z")),
        "".to_string(),
        "[unlocked.12]".to_string(),
        format!("filetime = {} # comment", ft("2026-11-02T11:00:00Z")),
        "".to_string(),
        "[unlocked.7]".to_string(),
        "filetime = 0".to_string(),
    ]
    .join("\r\n");
    assert_eq!(
        entries(&text),
        vec![
            (3, Some("2026-11-01T10:00:00.000Z".to_string())),
            (12, Some("2026-11-02T11:00:00.000Z".to_string())),
            (7, None),
        ]
    );
}

#[test]
fn reads_the_older_unlocked_ids_list_on_one_line_or_several() {
    assert_eq!(keys("unlocked = [1, 0x2, 3]"), vec![1, 2, 3]);
    assert_eq!(
        entries("unlocked = [\n  4,\n  5, # five\n]\n"),
        vec![(4, None), (5, None)]
    );
}

#[test]
fn takes_only_decimal_unlocked_id_ids_the_only_ones_the_runtime_writes_and_reads() {
    let text = [
        "[unlocked.0x0C]".to_string(),
        "filetime = 1".to_string(),
        "[unlocked.\"8\"]".to_string(),
        "filetime = 2".to_string(),
        "[unlocked]".to_string(),
        format!("9 = {{ filetime = {} }}", ft("2026-01-01T00:00:00Z")),
        "[unlocked.10]".to_string(),
    ]
    .join("\n");
    assert_eq!(keys(&text), vec![10]);
    // The older list is a top-level key only.
    assert_eq!(parse_unlock_file("[other]\nunlocked = [1, 2]").len(), 0);
}

#[test]
fn skips_what_it_cannot_read_in_a_damaged_file_and_keeps_the_rest() {
    let text = [
        "[unlocked.0]",
        "filetime = 1",
        "[unlocked.abc]",
        "filetime = 2",
        "[unlocked.99999999999]",
        "[unlocked.4",
        "garbage line",
        "[unlocked.5]",
        "filetime = \"not a number\"",
        "[other.6]",
        "filetime = 3",
        "\u{0}\u{1}binary",
    ]
    .join("\n");
    assert_eq!(entries(&text), vec![(5, None)]);
    assert_eq!(parse_unlock_file("").len(), 0);
}

// locateUnlockFile

struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        Fixture {
            dir: tempfile::Builder::new()
                .prefix("playout-unlock-")
                .tempdir()
                .expect("a temp dir"),
        }
    }

    /// `join(dir, path)`, the path's parts separated by `\`.
    fn at(&self, path: &str) -> PathBuf {
        path.split('\\')
            .fold(self.dir.path().to_path_buf(), |p, part| p.join(part))
    }

    fn put(&self, path: &str) -> PathBuf {
        self.put_text(path, "[unlocked.1]\nfiletime = 0\n")
    }

    fn put_text(&self, path: &str, text: &str) -> PathBuf {
        let full = self.at(path);
        std::fs::create_dir_all(full.parent().unwrap_or(Path::new(""))).unwrap();
        std::fs::write(&full, text).unwrap();
        full
    }

    fn lookup(&self) -> UnlockLookup {
        UnlockLookup {
            title_id: Some("4D5307E6".to_string()),
            catalog_folder: None,
            save_folders: Vec::new(),
            install: self.at("install"),
            roots: vec![self.at("appdata")],
        }
    }
}

#[tokio::test]
async fn takes_the_catalog_folder_first_as_the_runtimes_user_root_the_file_in_its_achievements_folder(
) {
    let f = Fixture::new();
    f.put("user\\4D5307E6.toml");
    let installed = f.put("install\\userdata\\achievements\\4D5307E6.toml");
    // A file directly in the folder is not where the runtime keeps it.
    let lookup = UnlockLookup {
        catalog_folder: Some(f.at("user")),
        ..f.lookup()
    };
    assert_eq!(locate_unlock_file(&lookup).await, Some(installed));
    let in_sub = f.put("user\\achievements\\4D5307E6.toml");
    assert_eq!(locate_unlock_file(&lookup).await, Some(in_sub));
}

#[tokio::test]
async fn looks_in_the_save_folders_then_the_install_folder_then_the_user_folders() {
    let f = Fixture::new();
    let roaming = f.put("appdata\\Studio\\Game\\achievements\\4D5307E6.toml");
    assert_eq!(locate_unlock_file(&f.lookup()).await, Some(roaming));
    let installed = f.put("install\\game\\user\\achievements\\4D5307E6.toml");
    assert_eq!(locate_unlock_file(&f.lookup()).await, Some(installed));
    let saves = f.put("saves\\achievements\\4D5307E6.toml");
    let lookup = UnlockLookup {
        save_folders: vec![f.at("saves")],
        ..f.lookup()
    };
    assert_eq!(locate_unlock_file(&lookup).await, Some(saves));
}

#[tokio::test]
async fn takes_only_the_file_named_after_the_games_title_id() {
    let f = Fixture::new();
    f.put("install\\achievements\\11111111.toml");
    f.put("appdata\\Other\\achievements\\22222222.toml");
    assert_eq!(locate_unlock_file(&f.lookup()).await, None);
    // Too deep under a user folder.
    f.put("appdata\\a\\b\\c\\achievements\\4D5307E6.toml");
    assert_eq!(locate_unlock_file(&f.lookup()).await, None);
}

#[tokio::test]
async fn without_a_title_id_takes_a_lone_unlock_file_in_the_catalog_folder_only() {
    let f = Fixture::new();
    let lone = f.put("user\\achievements\\4D5307E6.toml");
    f.put("install\\achievements\\33333333.toml");
    let no_id = UnlockLookup {
        title_id: None,
        catalog_folder: Some(f.at("user")),
        ..f.lookup()
    };
    assert_eq!(locate_unlock_file(&no_id).await, Some(lone));
    f.put("user\\achievements\\44444444.toml");
    assert_eq!(locate_unlock_file(&no_id).await, None);
    let nothing = UnlockLookup {
        title_id: None,
        ..f.lookup()
    };
    assert_eq!(locate_unlock_file(&nothing).await, None);
}

#[tokio::test]
async fn reads_the_file_it_found() {
    let f = Fixture::new();
    let path = f.put_text(
        "x\\4D5307E6.toml",
        &format!("[unlocked.2]\nfiletime = {}\n", ft("2026-05-05T05:05:05Z")),
    );
    let unlocks: Vec<(i64, Option<String>)> = read_unlock_file(&path)
        .await
        .expect("the file's unlocks")
        .into_iter()
        .collect();
    assert_eq!(
        unlocks,
        vec![(2, Some("2026-05-05T05:05:05.000Z".to_string()))]
    );
    assert!(read_unlock_file(f.at("missing.toml")).await.is_none());
}
