use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use chrono::DateTime;
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{json, Value};
use tempfile::TempDir;

use playout_shared::types::{
    AchievementsInfo, AchievementsInfoListItem, AchievementsInfoPoints, AchievementsProvider, Game,
};

use super::meta_toml::parse_achievements_toml;
use super::testing::{
    build_xdbf, build_xex, build_xiso, fake_image, BuildXdbfOptions, BuildXexOptions,
    FakeAchievement,
};
use super::unlock_file::Unlocks;
use super::xdbf::XdbfAchievement;
use super::{
    achievements_info, create_recomp_achievements, expand_achievements_folder, fsx,
    is_safe_user_root, RecompAchievementSource, RecompAchievements, RecompAchievementsDeps,
    RecompAchievementsReader,
};
use crate::logger::Logger;
use crate::recomp::saves::SaveContext;
use crate::util::paths::KnownFolders;

const TID: &str = "4D5307E6";
const RECOMP: &str = "github:someone/game-recomp";

fn ft(iso: &str) -> i128 {
    let ms = DateTime::parse_from_rfc3339(iso)
        .expect("an ISO time")
        .timestamp_millis() as i128;
    (ms + 11_644_473_600_000) * 10_000
}

fn achievements() -> Vec<FakeAchievement> {
    vec![
        FakeAchievement {
            id: 1,
            name: "First Blood".into(),
            description: "Win a race.".into(),
            gamerscore: 10,
            ..Default::default()
        },
        FakeAchievement {
            id: 7,
            name: "Secret Road".into(),
            description: "Find the hidden road.".into(),
            unachieved: Some("Keep exploring.".into()),
            gamerscore: 25,
            flags: Some(0x2),
        },
        FakeAchievement {
            id: 12,
            name: "Champion".into(),
            description: "Win every cup.".into(),
            gamerscore: 50,
            ..Default::default()
        },
    ]
}

/// A game's executable holding `xdbf` (or anything else in its place), named `title_id`.
fn xex_of(xdbf: &[u8], title_id: &str, compression: u8) -> Vec<u8> {
    build_xex(BuildXexOptions {
        image: fake_image(xdbf),
        title_id: title_id.to_string(),
        compression,
        ..Default::default()
    })
}

/// The executable of the game with ACHIEVEMENTS.
fn game_xex(title_id: &str, compression: u8) -> Vec<u8> {
    xex_of(&build_xdbf(&achievements(), None), title_id, compression)
}

fn put(path: impl AsRef<Path>, data: impl AsRef<[u8]>) -> PathBuf {
    let path = path.as_ref();
    std::fs::create_dir_all(path.parent().expect("a parent folder")).unwrap();
    std::fs::write(path, data).unwrap();
    path.to_path_buf()
}

/// `fs.utimes(path, new Date('2026-01-01'), new Date('2026-01-02'))`.
fn touch(path: &Path) {
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_767_312_000))
        .unwrap();
}

fn game(over: Value) -> Game {
    let mut game = json!({
        "id": "rom:xbox360:abc",
        "source": "manual",
        "externalId": "abc",
        "platformId": "xbox360",
        "title": "Game",
        "sortTitle": "game",
        "installed": true,
        "launch": { "kind": "exec", "file": "game.exe", "args": [] },
        "tracking": { "mode": "spawned" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {}
    });
    if let (Some(game), Value::Object(over)) = (game.as_object_mut(), over) {
        for (key, value) in over {
            game.insert(key, value);
        }
    }
    serde_json::from_value(game).expect("a game")
}

struct Fixture {
    _tmp: TempDir,
    dir: PathBuf,
    install: PathBuf,
    ctx: SaveContext,
    language: Arc<Mutex<String>>,
}

struct Reader {
    r: RecompAchievements,
    /// The ids `source` was asked for.
    source_calls: Arc<Mutex<Vec<String>>>,
}

impl Fixture {
    fn new() -> Self {
        fsx::take_calls();
        let tmp = tempfile::Builder::new()
            .prefix("playout-recomp-ach-")
            .tempdir()
            .expect("a temp dir");
        let dir = tmp.path().to_path_buf();
        let install = dir.join("Recompilations").join("game");
        std::fs::create_dir_all(&install).unwrap();
        let profile = dir.join("profile");
        let ctx = SaveContext {
            install: install.clone(),
            folders: KnownFolders {
                user_profile: profile.clone(),
                app_data: profile.join("AppData").join("Roaming"),
                local_app_data: profile.join("AppData").join("Local"),
                program_data: dir.join("ProgramData"),
                program_files: dir.join("Program Files"),
                program_files_x86: dir.join("Program Files (x86)"),
                public_dir: dir.join("Public"),
                system_drive: dir.to_string_lossy().into_owned(),
            },
            documents: Some(profile.join("Documents")),
        };
        Fixture {
            _tmp: tmp,
            dir,
            install,
            ctx,
            language: Arc::new(Mutex::new("en".to_string())),
        }
    }

    fn documents(&self) -> PathBuf {
        self.ctx.folders.user_profile.join("Documents")
    }

    fn reader(&self, over: impl FnOnce(&mut RecompAchievementSource)) -> Reader {
        let mut source = RecompAchievementSource {
            recomp_id: RECOMP.to_string(),
            title_id: Some(TID.to_string()),
            folder: Some("{game}\\userdata".to_string()),
            install: self.install.clone(),
            ctx: self.ctx.clone(),
            save_templates: Vec::new(),
            game_files: Vec::new(),
        };
        over(&mut source);
        let source_calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let calls = source_calls.clone();
        let language = self.language.clone();
        let r = create_recomp_achievements(RecompAchievementsDeps {
            dir: self.dir.join("cache"),
            source: Arc::new(move |id: &str| {
                calls.lock().push(id.to_string());
                let answer = (id == RECOMP).then(|| source.clone());
                async move { answer }.boxed()
            }),
            log: Logger::silent(),
            language: Some(Arc::new(move || language.lock().clone())),
        });
        Reader { r, source_calls }
    }

    fn unlock_path(&self) -> PathBuf {
        self.install
            .join("userdata")
            .join("achievements")
            .join(format!("{TID}.toml"))
    }
}

impl Reader {
    async fn read(&self, game: &Game, recomp_id: &str) -> Option<AchievementsInfo> {
        self.r.read(game, recomp_id).await.expect("a read")
    }
}

fn unlock_file() -> String {
    [
        "# Achievement unlock state managed by the ReXGlue runtime".to_string(),
        "".to_string(),
        "[unlocked.1]".to_string(),
        format!("filetime = {}", ft("2026-11-01T10:00:00Z")),
        "".to_string(),
        "[unlocked.12]".to_string(),
        format!("filetime = {}", ft("2026-11-03T12:00:00Z")),
        "".to_string(),
    ]
    .join("\n")
}

fn names(info: &Option<AchievementsInfo>) -> Vec<String> {
    info.as_ref()
        .map(|info| info.list.iter().map(|a| a.name.clone()).collect())
        .unwrap_or_default()
}

/// `toMatchObject({ total, unlocked })`.
fn counts(info: &Option<AchievementsInfo>) -> Option<(i64, i64)> {
    info.as_ref().map(|info| (info.total, info.unlocked))
}

fn toml_achievement(id: i64, name: &str, description: &str, unachieved: &str) -> XdbfAchievement {
    XdbfAchievement {
        id,
        name: name.to_string(),
        description: description.to_string(),
        unachieved: unachieved.to_string(),
        gamerscore: 0,
        flags: 0,
    }
}

// expandAchievementsFolder

#[test]
fn expands_game_as_the_install_folder_and_the_usual_variables() {
    let f = Fixture::new();
    assert_eq!(
        expand_achievements_folder("{game}\\userdata", &f.ctx),
        Some(f.install.join("userdata"))
    );
    assert_eq!(
        expand_achievements_folder("%LOCALAPPDATA%\\Game\\user", &f.ctx),
        Some(f.ctx.folders.local_app_data.join("Game").join("user"))
    );
    assert_eq!(
        expand_achievements_folder("%DOCUMENTS%\\game", &f.ctx),
        Some(f.documents().join("game"))
    );
    assert_eq!(expand_achievements_folder("{nope}\\x", &f.ctx), None);
}

// parseAchievementsToml

#[test]
fn reads_achievements_tables() {
    let list = parse_achievements_toml(
        &[
            "# metadata",
            "[[achievements]]",
            "id = 3",
            "label = \"Quoted \\\"name\\\"\"",
            "description = 'Literal text'",
            "gamerscore = 20",
            "flags = 0x8",
            "",
            "[[achievements]]",
            "id = 0",
            "label = \"Refused: id 0\"",
            "[[achievements]]",
            "id = 4",
            "label = \"Four\"",
            "unachieved_description = \"Hidden until done\"",
        ]
        .join("\n"),
    );
    assert_eq!(
        list,
        Some(vec![
            XdbfAchievement {
                gamerscore: 20,
                flags: 8,
                ..toml_achievement(3, "Quoted \"name\"", "Literal text", "")
            },
            toml_achievement(4, "Four", "", "Hidden until done"),
        ])
    );
    assert_eq!(parse_achievements_toml("title = \"nothing\""), None);
}

#[test]
fn reads_multi_line_strings_basic_and_literal() {
    let list = parse_achievements_toml(
        &[
            "[[achievements]]",
            "id = 9",
            "label = \"\"\"One line\"\"\"",
            "description = \"\"\"",
            "First line",
            "second \\\"quoted\\\" line\"\"\"",
            "unachieved_description = '''",
            "Raw \\n text",
            "kept as is'''",
            "gamerscore = 30",
            "flags = 8",
            "[[achievements]]",
            "id = 10",
            "description = \"\"\"Joined \\",
            "    here\"\"\"",
        ]
        .join("\r\n"),
    );
    assert_eq!(
        list,
        Some(vec![
            XdbfAchievement {
                gamerscore: 30,
                flags: 8,
                ..toml_achievement(
                    9,
                    "One line",
                    "First line\nsecond \"quoted\" line",
                    "Raw \\n text\nkept as is"
                )
            },
            toml_achievement(10, "", "Joined here", ""),
        ])
    );
}

// Not in the TypeScript's tests: its strings are UTF-16, so the two halves make one character.
#[test]
fn reads_an_escaped_surrogate_pair_as_one_character() {
    let list = parse_achievements_toml(
        "[[achievements]]\nid = 1\nlabel = \"\\uD83D\\uDE00 \\u00e9\\U0001F600\\t\\\"\"",
    );
    assert_eq!(
        list,
        Some(vec![toml_achievement(
            1,
            "\u{1F600} é\u{1F600}\t\"",
            "",
            ""
        )])
    );
}

// achievementsInfo

#[test]
fn counts_only_the_unlocks_when_the_list_cannot_be_read() {
    let one: Unlocks = IndexMap::from([(3, None)]);
    assert_eq!(
        achievements_info(None, Some(&one)),
        Some(AchievementsInfo {
            provider: Some(AchievementsProvider::Recomp),
            total: 0,
            unlocked: 1,
            points: None,
            url: None,
            list: Vec::new(),
        })
    );
    assert_eq!(achievements_info(None, Some(&Unlocks::new())), None);
    assert_eq!(achievements_info(None, None), None);
}

// createRecompAchievements

#[tokio::test]
async fn reads_the_games_own_list_from_its_executable_and_the_unlocks_from_the_unlock_file() {
    let f = Fixture::new();
    put(f.install.join("game").join("default.xex"), game_xex(TID, 1));
    put(f.unlock_path(), unlock_file());
    let reader = f.reader(|_| {});
    let info = reader.read(&game(json!({})), RECOMP).await;
    let item = |id: &str, name: &str, description: &str, points: i64| AchievementsInfoListItem {
        id: id.to_string(),
        name: name.to_string(),
        description: Some(description.to_string()),
        unlocked: false,
        unlocked_at: None,
        icon: None,
        hidden: None,
        points: Some(points),
        hardcore: None,
    };
    assert_eq!(
        info,
        Some(AchievementsInfo {
            provider: Some(AchievementsProvider::Recomp),
            total: 3,
            unlocked: 2,
            points: Some(AchievementsInfoPoints {
                earned: 60,
                total: 85
            }),
            url: None,
            list: vec![
                AchievementsInfoListItem {
                    unlocked: true,
                    unlocked_at: Some("2026-11-01T10:00:00.000Z".to_string()),
                    ..item("1", "First Blood", "Win a race.", 10)
                },
                AchievementsInfoListItem {
                    hidden: Some(true),
                    ..item("7", "Secret Road", "Keep exploring.", 25)
                },
                AchievementsInfoListItem {
                    unlocked: true,
                    unlocked_at: Some("2026-11-03T12:00:00.000Z".to_string()),
                    ..item("12", "Champion", "Win every cup.", 50)
                },
            ],
        })
    );
    // The list is kept: without the executable, the next read still has it.
    std::fs::remove_dir_all(f.install.join("game")).unwrap();
    assert_eq!(
        reader
            .read(&game(json!({})), RECOMP)
            .await
            .map(|info| info.list.len()),
        Some(3)
    );
    let name = std::fs::read_dir(f.dir.join("cache"))
        .unwrap()
        .next()
        .expect("a kept file")
        .unwrap()
        .path();
    let kept: Value = serde_json::from_str(&std::fs::read_to_string(name).unwrap()).unwrap();
    assert_eq!(kept["version"], json!(2));
    assert_eq!(kept["recompId"], json!(RECOMP));
    assert_eq!(kept["titleId"], json!(TID));
    assert_eq!(kept["lists"]["en"].as_array().map(Vec::len), Some(3));
}

#[tokio::test]
async fn takes_the_executable_from_the_players_disc_image_and_the_title_id_from_it_when_the_catalog_has_none(
) {
    let f = Fixture::new();
    let xex = game_xex(TID, 2);
    let iso = put(
        f.dir.join("images").join("Game.iso"),
        build_xiso(&IndexMap::from([("default.xex".to_string(), xex)])),
    );
    put(
        f.install
            .join("user")
            .join("achievements")
            .join(format!("{TID}.toml")),
        unlock_file(),
    );
    let files = vec![iso.clone()];
    let reader = f.reader(|s| {
        s.title_id = None;
        s.folder = None;
        s.game_files = files;
    });
    let info = reader.read(&game(json!({})), RECOMP).await;
    assert_eq!(counts(&info), Some((3, 2)));
    // The card's own disc image works too.
    let r2 = f.reader(|s| {
        s.title_id = None;
        s.folder = None;
    });
    let with_rom = game(json!({ "romPath": iso.to_string_lossy() }));
    assert_eq!(counts(&r2.read(&with_rom, RECOMP).await), Some((3, 2)));
}

#[tokio::test]
async fn lays_the_recompilations_metadata_achievements_toml_over_the_games_list_as_the_runtime_does(
) {
    let f = Fixture::new();
    put(f.install.join("game").join("default.xex"), game_xex(TID, 0));
    put(
        f.install
            .join("game")
            .join("metadata")
            .join("achievements.toml"),
        [
            "[[achievements]]\nid = 1\nlabel = \"Own name\"\ndescription = \"Own text\"\ngamerscore = 5\nflags = 8\n",
            "[[achievements]]\nid = 40\nlabel = \"Extra\"\ndescription = \"Added by the recompilation\"\ngamerscore = 15\nflags = 8\n",
        ]
        .join("\n"),
    );
    put(f.unlock_path(), unlock_file());
    let reader = f.reader(|_| {});
    let info = reader
        .read(&game(json!({})), RECOMP)
        .await
        .expect("the achievements");
    // The game's three, the first replaced, plus the recompilation's own one; unlocks of every id count.
    assert_eq!(info.total, 4);
    assert_eq!(info.unlocked, 2);
    assert_eq!(
        info.points,
        Some(AchievementsInfoPoints {
            earned: 55,
            total: 95
        })
    );
    let pairs: Vec<(&str, &str)> = info
        .list
        .iter()
        .map(|a| (a.id.as_str(), a.name.as_str()))
        .collect();
    assert_eq!(
        pairs,
        vec![
            ("1", "Own name"),
            ("7", "Secret Road"),
            ("12", "Champion"),
            ("40", "Extra")
        ]
    );
    assert_eq!(
        info.list[0].unlocked_at.as_deref(),
        Some("2026-11-01T10:00:00.000Z")
    );
}

#[tokio::test]
async fn takes_the_achievements_toml_alone_when_the_game_has_no_list_and_finds_it_where_the_runtime_looks(
) {
    let f = Fixture::new();
    let toml = "[[achievements]]\nid = 3\nlabel = \"Only\"\ngamerscore = 10\nflags = 8\n";
    // Beside the install folder (the recompilations' shared folder): not this game's.
    put(
        f.dir
            .join("Recompilations")
            .join("metadata")
            .join("achievements.toml"),
        toml,
    );
    let reader = f.reader(|_| {});
    assert_eq!(reader.read(&game(json!({})), RECOMP).await, None);
    // In the install folder itself, without a metadata folder.
    put(f.install.join("achievements.toml"), toml);
    assert_eq!(
        names(&reader.read(&game(json!({})), RECOMP).await),
        ["Only"]
    );
    // Beside the game files picked outside the install folder: <folder>\metadata, then its parent's.
    let files = f.dir.join("picked").join("Game");
    std::fs::create_dir_all(&files).unwrap();
    put(
        f.dir
            .join("picked")
            .join("metadata")
            .join("achievements.toml"),
        toml.replace("Only", "Parent"),
    );
    let picked = vec![files.clone()];
    let r2 = f.reader(|s| s.game_files = picked);
    assert_eq!(names(&r2.read(&game(json!({})), RECOMP).await), ["Parent"]);
    put(
        files.join("metadata").join("achievements.toml"),
        toml.replace("Only", "Own"),
    );
    assert_eq!(names(&r2.read(&game(json!({})), RECOMP).await), ["Own"]);
}

#[tokio::test]
async fn skips_another_games_executable_and_shows_every_achievement_locked_before_the_first_unlock()
{
    let f = Fixture::new();
    let xex = put(f.install.join("default.xex"), game_xex("11112222", 1));
    let reader = f.reader(|_| {});
    assert_eq!(reader.read(&game(json!({})), RECOMP).await, None);
    put(&xex, game_xex(TID, 1));
    // The kept "none" is tried again because the file changed.
    touch(&xex);
    let info = reader.read(&game(json!({})), RECOMP).await;
    assert_eq!(counts(&info), Some((3, 0)));
    assert!(info
        .expect("the achievements")
        .list
        .iter()
        .all(|a| !a.unlocked));
}

#[tokio::test]
async fn counts_the_unlocks_when_the_list_cannot_be_read_and_reads_them_fresh_each_time() {
    let f = Fixture::new();
    let file = put(
        f.ctx
            .folders
            .app_data
            .join("Studio")
            .join("Game")
            .join("achievements")
            .join(format!("{TID}.toml")),
        unlock_file(),
    );
    let reader = f.reader(|s| s.folder = None);
    assert_eq!(
        reader.read(&game(json!({})), RECOMP).await,
        Some(AchievementsInfo {
            provider: Some(AchievementsProvider::Recomp),
            total: 0,
            unlocked: 2,
            points: None,
            url: None,
            list: Vec::new(),
        })
    );
    let mut append = std::fs::File::options().append(true).open(&file).unwrap();
    write!(
        append,
        "[unlocked.7]\nfiletime = {}\n",
        ft("2026-11-05T00:00:00Z")
    )
    .unwrap();
    drop(append);
    assert_eq!(
        reader
            .read(&game(json!({})), RECOMP)
            .await
            .map(|info| info.unlocked),
        Some(3)
    );
}

#[tokio::test]
async fn returns_null_for_a_recompilation_it_cannot_read_achievements_of() {
    let f = Fixture::new();
    let reader = f.reader(|_| {});
    assert_eq!(
        reader.read(&game(json!({})), "github:other/recomp").await,
        None
    );
    assert!(reader
        .source_calls
        .lock()
        .contains(&"github:other/recomp".to_string()));
    assert_eq!(reader.read(&game(json!({})), RECOMP).await, None);
}

// the catalog folder

#[test]
fn is_refused_when_it_names_a_network_share_another_drive_or_a_system_folder() {
    let f = Fixture::new();
    let ctx = &f.ctx;
    assert_eq!(
        expand_achievements_folder("\\\\attacker.example\\share\\game", ctx),
        None
    );
    assert_eq!(
        expand_achievements_folder("//attacker.example/share/game", ctx),
        None
    );
    assert_eq!(expand_achievements_folder("\\\\.\\C:\\game", ctx), None);
    assert!(!is_safe_user_root("\\\\?\\C:\\game", ctx));
    assert_eq!(
        expand_achievements_folder("C:\\Windows\\System32", ctx),
        None
    );
    assert_eq!(expand_achievements_folder("D:\\Games\\user", ctx), None);
    // Climbing out of AppData to the profile itself, or above it.
    assert_eq!(expand_achievements_folder("%APPDATA%\\..\\..", ctx), None);
    assert_eq!(
        expand_achievements_folder("%APPDATA%\\..\\..\\..\\other", ctx),
        None
    );
    assert!(!is_safe_user_root(&ctx.folders.user_profile, ctx));
}

#[test]
fn is_kept_inside_the_install_folder_the_save_places_and_below_the_profile() {
    let f = Fixture::new();
    let ctx = &f.ctx;
    let profile = &ctx.folders.user_profile;
    assert_eq!(
        expand_achievements_folder("{game}", ctx),
        Some(f.install.clone())
    );
    assert_eq!(
        expand_achievements_folder("%USERPROFILE%\\Saved Games\\Studio\\content", ctx),
        Some(profile.join("Saved Games").join("Studio").join("content"))
    );
    assert_eq!(
        expand_achievements_folder("%USERPROFILE%\\.local\\share\\game", ctx),
        Some(profile.join(".local").join("share").join("game"))
    );
}

#[tokio::test]
async fn is_never_looked_in_when_it_names_a_network_share() {
    let f = Fixture::new();
    fsx::take_calls();
    let share = "\\\\127.0.0.1\\nonexistent-share\\game";
    let reader = f.reader(|s| {
        s.folder = Some(share.to_string());
        s.save_templates = vec![share.to_string()];
    });
    assert_eq!(reader.read(&game(json!({})), RECOMP).await, None);
    let no_id = f.reader(|s| {
        s.title_id = None;
        s.folder = Some(share.to_string());
    });
    assert_eq!(no_id.read(&game(json!({})), RECOMP).await, None);
    let touched: Vec<String> = fsx::take_calls()
        .into_iter()
        .filter(|(op, _)| *op == "stat" || *op == "readdir")
        .map(|(_, path)| path)
        .collect();
    assert!(!touched.is_empty());
    let remote: Vec<&String> = touched
        .iter()
        .filter(|p| {
            let mut chars = p.chars();
            matches!(
                (chars.next(), chars.next()),
                (Some('\\' | '/'), Some('\\' | '/'))
            )
        })
        .collect();
    assert_eq!(remote, Vec::<&String>::new());
}

// what is kept between reads

/// How many times a default.xex was read since the fixture was made.
fn xex_reads() -> usize {
    fsx::calls()
        .iter()
        .filter(|(op, path)| *op == "readFile" && path.to_lowercase().ends_with("default.xex"))
        .count()
}

#[tokio::test]
async fn reads_an_executable_with_no_achievement_table_once_until_it_changes() {
    let f = Fixture::new();
    let no_table = b"XDBX not an achievement table at all.....";
    let xex = put(f.install.join("default.xex"), xex_of(no_table, TID, 2));
    let reader = f.reader(|_| {});
    for _ in 0..3 {
        assert_eq!(reader.read(&game(json!({})), RECOMP).await, None);
    }
    assert_eq!(xex_reads(), 1);
    // Kept on disk too: a new session does not read it again.
    let next = f.reader(|_| {});
    assert_eq!(next.read(&game(json!({})), RECOMP).await, None);
    assert_eq!(xex_reads(), 1);
    // A changed executable is read again.
    put(&xex, game_xex(TID, 2));
    touch(&xex);
    assert_eq!(
        next.read(&game(json!({})), RECOMP)
            .await
            .map(|info| info.total),
        Some(3)
    );
    assert_eq!(xex_reads(), 2);
}

#[tokio::test]
async fn keeps_the_list_of_a_recompilation_the_catalog_gives_no_title_id_for_under_the_executables()
{
    let f = Fixture::new();
    put(f.install.join("default.xex"), game_xex(TID, 1));
    put(f.unlock_path(), unlock_file());
    let reader = f.reader(|s| s.title_id = None);
    assert_eq!(
        counts(&reader.read(&game(json!({})), RECOMP).await),
        Some((3, 2))
    );
    assert_eq!(
        counts(&reader.read(&game(json!({})), RECOMP).await),
        Some((3, 2))
    );
    let next = f.reader(|s| s.title_id = None);
    assert_eq!(
        counts(&next.read(&game(json!({})), RECOMP).await),
        Some((3, 2))
    );
    assert_eq!(xex_reads(), 1);
}

#[tokio::test]
async fn looks_for_a_missing_unlock_file_again_only_after_the_recompilation_is_played() {
    let f = Fixture::new();
    let reader = f.reader(|s| s.folder = None);
    assert_eq!(reader.read(&game(json!({})), RECOMP).await, None);
    put(
        f.ctx
            .folders
            .local_app_data
            .join("Game")
            .join("achievements")
            .join(format!("{TID}.toml")),
        unlock_file(),
    );
    assert_eq!(reader.read(&game(json!({})), RECOMP).await, None);
    reader.r.played(RECOMP);
    assert_eq!(
        reader
            .read(&game(json!({})), RECOMP)
            .await
            .map(|info| info.unlocked),
        Some(2)
    );
}

#[tokio::test]
async fn does_not_read_an_unlock_file_too_big_to_be_one() {
    let f = Fixture::new();
    let big = format!("{}\n{}\n", unlock_file(), "#".repeat(2 * 1024 * 1024));
    put(f.unlock_path(), big);
    let reader = f.reader(|_| {});
    assert_eq!(reader.read(&game(json!({})), RECOMP).await, None);
}

// languages

#[tokio::test]
async fn shows_the_games_texts_in_the_ui_language_when_it_has_them() {
    fn spanish(s: &str) -> String {
        if s.is_empty() {
            String::new()
        } else {
            format!("ES {s}")
        }
    }
    let f = Fixture::new();
    let xdbf = build_xdbf(
        &achievements(),
        Some(BuildXdbfOptions {
            other: BTreeMap::from([(5, spanish as fn(&str) -> String)]),
            ..Default::default()
        }),
    );
    put(f.install.join("default.xex"), xex_of(&xdbf, TID, 1));
    let reader = f.reader(|_| {});
    let first =
        |info: Option<AchievementsInfo>| info.and_then(|i| i.list.first().map(|a| a.name.clone()));
    assert_eq!(
        first(reader.read(&game(json!({})), RECOMP).await).as_deref(),
        Some("First Blood")
    );
    *f.language.lock() = "es".to_string();
    assert_eq!(
        first(reader.read(&game(json!({})), RECOMP).await).as_deref(),
        Some("ES First Blood")
    );
}
