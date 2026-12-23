// Installed Android games as a PlayOut source. It takes the place of the Windows store scanners and the "manual"
// source (a user-added .exe): a scan lists the apps Android itself marks as games, plus any app the user added by
// hand (Add games), each launched through its own launcher activity. Records use the 'manual' source id, so every
// part of PlayOut that already handles user-added games (editing, art, hiding, removing) handles them unchanged.

use std::sync::{Arc, LazyLock};

use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::{
    ClientInfo, Game, LaunchOption, LaunchSpec, MediaKind, Platform, PlatformKind, ScannedGame,
    SourceId, TrackingSpec,
};
use regex::Regex;
use serde_json::{json, Value};
use tracing::warn;

use super::native::{call_as, NativeApp, NativeBridge, NativeError};
use super::shared::{LibraryAccess, ManualGameInput, ScanContext};
use crate::js::truthy;

pub static ANDROID_PLATFORM: LazyLock<Platform> = LazyLock::new(|| Platform {
    id: "android".to_string(),
    name: "Android".to_string(),
    short_name: None,
    kind: PlatformKind::Pc,
    icon: "android".to_string(),
    sort_order: 5,
    manufacturer: None,
    release_year: None,
});

pub const APP_URI: &str = "android-app://";

/// The package a game record starts, or `None` when it is not an Android app's record.
pub fn package_of(game: &Game) -> Option<String> {
    if game.source != SourceId::Manual {
        return None;
    }
    match &game.launch {
        LaunchSpec::Uri { uri } => uri.strip_prefix(APP_URI).map(str::to_string),
        _ => None,
    }
}

/// Emulators and front ends Android marks as games: they are tools, not games to show in the library.
static NOT_GAMES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"^com\.retroarch(\.|$)",
        r"^org\.dolphinemu\.",
        r"^org\.ppsspp\.",
        r"^com\.github\.stenzek\.duckstation$",
        r"^xyz\.aethersx2\.",
        r"^org\.citra\.",
        r"^io\.github\.lime3ds\.",
        r"^org\.azahar_emu\.",
        r"^org\.yuzu\.",
        r"^org\.es_de\.",
        r"^com\.playout\.app$",
        r"^com\.google\.android\.play\.games$",
    ]
    .iter()
    .map(|pattern| Regex::new(pattern).expect("a valid pattern"))
    .collect()
});

/// Whether an installed app belongs in the library as it is (a game), or starts out hidden (anything else).
pub fn shows_as_game(app: &NativeApp) -> bool {
    app.is_game && !NOT_GAMES.iter().any(|re| re.is_match(&app.package_name))
}

type AppList = Shared<BoxFuture<'static, Result<Vec<NativeApp>, NativeError>>>;

pub struct CreateAndroidAppsProviderOptions {
    pub native: Arc<dyn NativeBridge>,
    pub library: Arc<dyn LibraryAccess>,
    pub media_temp_dir: String,
}

/// The 'manual' provider of the Android build (`ManualProvider` of providers/types.ts, plus `invalidate` and
/// `apps`).
pub struct AndroidAppsProvider {
    native: Arc<dyn NativeBridge>,
    library: Arc<dyn LibraryAccess>,
    media_temp_dir: String,
    /// The app list being read or already read; an answer that failed stays until `invalidate`, as the cached
    /// promise did.
    cache: Mutex<Option<AppList>>,
}

pub fn create_android_apps_provider(
    deps: CreateAndroidAppsProviderOptions,
) -> Arc<AndroidAppsProvider> {
    Arc::new(AndroidAppsProvider {
        native: deps.native,
        library: deps.library,
        media_temp_dir: deps.media_temp_dir,
        cache: Mutex::new(None),
    })
}

impl AndroidAppsProvider {
    pub fn id(&self) -> SourceId {
        SourceId::Manual
    }

    pub fn name(&self) -> &'static str {
        "Android games"
    }

    pub fn platforms(&self) -> Vec<Platform> {
        vec![ANDROID_PLATFORM.clone()]
    }

    pub async fn detect_client(&self) -> ClientInfo {
        ClientInfo {
            installed: true,
            path: None,
            version: None,
        }
    }

    /// Forget the cached app list (a package was installed or removed).
    pub fn invalidate(&self) {
        *self.cache.lock() = None;
    }

    pub async fn apps(&self) -> Result<Vec<NativeApp>, NativeError> {
        let list = {
            let mut cache = self.cache.lock();
            cache
                .get_or_insert_with(|| {
                    let native = Arc::clone(&self.native);
                    async move { call_as::<Vec<NativeApp>>(&*native, "apps.list", vec![]).await }
                        .boxed()
                        .shared()
                })
                .clone()
        };
        list.await
    }

    /// The app's icon and a cover drawn from it, written as PNGs for the media cache to copy.
    async fn art_of(&self, app: &NativeApp) -> Option<IndexMap<MediaKind, String>> {
        let dir = format!("{}/{}", self.media_temp_dir, app.package_name);
        match self
            .native
            .call("apps.art", vec![json!(app.package_name), json!(dir)])
            .await
        {
            Ok(made) => {
                let text = |key: &str| made.get(key).and_then(Value::as_str);
                if !truthy(text("icon")) && !truthy(text("cover")) {
                    return None;
                }
                let mut media = IndexMap::new();
                for (key, kind) in [
                    ("icon", MediaKind::Icon),
                    ("cover", MediaKind::Cover),
                    ("hero", MediaKind::Hero),
                ] {
                    if let Some(path) = text(key) {
                        media.insert(kind, path.to_string());
                    }
                }
                Some(media)
            }
            Err(err) => {
                warn!("apps: no icon for {}: {err}", app.package_name);
                None
            }
        }
    }

    async fn scanned_of(&self, app: &NativeApp, with_art: bool) -> ScannedGame {
        ScannedGame {
            source: SourceId::Manual,
            external_id: app.package_name.clone(),
            platform_id: ANDROID_PLATFORM.id.clone(),
            title: app.label.clone(),
            install_dir: None,
            exe_path: None,
            rom_path: None,
            launch: LaunchSpec::Uri {
                uri: format!("{APP_URI}{}", app.package_name),
            },
            tracking: TrackingSpec::None,
            launch_options: None,
            launch_name: None,
            store_playtime_minutes: None,
            last_played: None,
            local_media: if with_art {
                self.art_of(app).await
            } else {
                None
            },
            metadata: None,
            extra: Some(IndexMap::from([
                ("androidPackage".to_string(), json!(app.package_name)),
                ("androidVersion".to_string(), json!(app.version_name)),
            ])),
        }
    }

    pub async fn scan_installed(&self, ctx: &ScanContext) -> anyhow::Result<Vec<ScannedGame>> {
        self.invalidate();
        let installed = self.apps().await?;
        let by_package: IndexMap<&str, &NativeApp> = installed
            .iter()
            .map(|a| (a.package_name.as_str(), a))
            .collect();
        // The games already in the library: art is made only for apps seen for the first time.
        let known: IndexMap<String, Game> = self
            .library
            .games()
            .into_iter()
            .filter(|g| g.source == SourceId::Manual)
            .map(|g| (g.external_id.clone(), g))
            .collect();
        // Games, and every other app the user installed (a streaming app, an emulator): those arrive hidden
        // (backend/mod.rs), so Show hidden games and Unhide bring the wanted ones into the library.
        let mut wanted: IndexMap<&str, &NativeApp> = IndexMap::new();
        for app in &installed {
            if app.is_game || !app.system {
                wanted.insert(app.package_name.as_str(), app);
            }
        }
        // Apps the user added stay for as long as they are installed.
        for id in known.keys() {
            if let Some(app) = by_package.get(id.as_str()) {
                wanted.insert(app.package_name.as_str(), app);
            }
        }
        let mut result: Vec<ScannedGame> = Vec::new();
        for app in wanted.values() {
            let before = known.get(&app.package_name);
            let with_art = match before {
                None => true,
                Some(before) => !truthy(before.media.cover.as_deref()),
            };
            result.push(self.scanned_of(app, with_art).await);
            (ctx.progress)(result.len() as i64, Some(&app.label));
        }
        Ok(result)
    }

    /// Add games: `exePath` is the picked app ('android-app://<package>' from the app picker, or a package name).
    pub async fn add_game(&self, input: ManualGameInput) -> anyhow::Result<ScannedGame> {
        let pkg = input.exe_path.replacen(APP_URI, "", 1).trim().to_string();
        let apps = self.apps().await?;
        let Some(app) = apps.iter().find(|a| a.package_name == pkg) else {
            anyhow::bail!("{pkg} is not an installed app.");
        };
        let mut scanned = self.scanned_of(app, true).await;
        if let Some(title) = input.title.filter(|t| !t.is_empty()) {
            scanned.title = title;
        }
        Ok(scanned)
    }

    // Windows: look for games in a folder of programs. Android apps are not files in folders.
    pub async fn scan_folder(&self, _folder: &str) -> Vec<ScannedGame> {
        Vec::new()
    }

    // Launch options: an app has no other programs to start.
    pub async fn find_programs(&self, _game: &Game) -> Vec<LaunchOption> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::native_fake::create_fake_native;
    use crate::backend::test_support::{game, TestLibrary};

    fn ctx() -> (ScanContext, Arc<Mutex<Vec<(i64, String)>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let ctx = ScanContext {
            settings: playout_shared::defaults::default_settings(),
            resources_dir: String::new(),
            progress: {
                let seen = seen.clone();
                Arc::new(move |found, message: Option<&str>| {
                    seen.lock().push((found, message.unwrap_or("").to_string()))
                })
            },
        };
        (ctx, seen)
    }

    fn app_game(package: &str) -> Game {
        let mut g = game(&format!("manual:{package}"), SourceId::Manual, "android");
        g.external_id = package.to_string();
        g.launch = LaunchSpec::Uri {
            uri: format!("{APP_URI}{package}"),
        };
        g
    }

    #[test]
    fn only_an_android_app_s_record_names_a_package() {
        assert_eq!(
            package_of(&app_game("com.mojang.minecraftpe")).as_deref(),
            Some("com.mojang.minecraftpe")
        );
        let mut web = app_game("x");
        web.launch = LaunchSpec::Uri {
            uri: "https://example.com".into(),
        };
        assert_eq!(package_of(&web), None);
        let mut rom = app_game("x");
        rom.source = SourceId::Rom;
        assert_eq!(package_of(&rom), None);
    }

    #[test]
    fn emulators_and_front_ends_are_not_games() {
        let app = |package: &str, is_game: bool| NativeApp {
            package_name: package.to_string(),
            is_game,
            ..Default::default()
        };
        assert!(shows_as_game(&app("com.mojang.minecraftpe", true)));
        assert!(!shows_as_game(&app("com.android.chrome", false)));
        assert!(!shows_as_game(&app("com.retroarch.aarch64", true)));
        assert!(!shows_as_game(&app("com.retroarch", true)));
        assert!(shows_as_game(&app("com.retroarchive.game", true)));
        assert!(!shows_as_game(&app("com.github.stenzek.duckstation", true)));
        assert!(!shows_as_game(&app("com.playout.app", true)));
    }

    #[tokio::test]
    async fn a_scan_lists_games_and_the_user_s_other_apps_but_not_system_apps() {
        let native = create_fake_native();
        let library = TestLibrary::new(vec![]);
        let provider = create_android_apps_provider(CreateAndroidAppsProviderOptions {
            native: native.clone(),
            library,
            media_temp_dir: "/cache/app-art".into(),
        });
        let (ctx, progress) = ctx();
        let scanned = provider.scan_installed(&ctx).await.unwrap();
        // Chrome is a system app and no game: left out. The emulators are apps the user installed: listed.
        assert_eq!(scanned.len(), 8);
        assert!(scanned
            .iter()
            .all(|s| s.external_id != "com.android.chrome"));
        let first = &scanned[0];
        assert_eq!(first.source, SourceId::Manual);
        assert_eq!(first.platform_id, "android");
        assert_eq!(first.title, "Brawl Stars");
        assert_eq!(
            first.launch,
            LaunchSpec::Uri {
                uri: "android-app://com.supercell.brawlstars".into()
            }
        );
        assert_eq!(first.tracking, TrackingSpec::None);
        assert_eq!(
            first.extra.as_ref().unwrap()["androidVersion"],
            json!("1.0")
        );
        // The stand-in draws no art.
        assert_eq!(first.local_media, None);
        assert_eq!(
            progress.lock().first(),
            Some(&(1, "Brawl Stars".to_string()))
        );
        assert_eq!(progress.lock().len(), 8);
        assert_eq!(
            native.calls_of("apps.art")[0],
            vec![
                json!("com.supercell.brawlstars"),
                json!("/cache/app-art/com.supercell.brawlstars")
            ]
        );
    }

    #[tokio::test]
    async fn art_is_made_only_for_apps_without_a_cover_and_an_added_app_stays() {
        let native = create_fake_native();
        native.answer_with("apps.art", |args| {
            let dir = args[1].as_str().unwrap_or("");
            Ok(json!({ "icon": format!("{dir}/icon.png"), "cover": format!("{dir}/cover.png") }))
        });
        let mut with_cover = app_game("com.mojang.minecraftpe");
        with_cover.media.cover = Some("media://cache/x/cover.png".into());
        // Chrome was added by hand: it stays although it is a system app.
        let library = TestLibrary::new(vec![with_cover, app_game("com.android.chrome")]);
        let provider = create_android_apps_provider(CreateAndroidAppsProviderOptions {
            native: native.clone(),
            library,
            media_temp_dir: "/cache/app-art".into(),
        });
        let (ctx, _) = ctx();
        let scanned = provider.scan_installed(&ctx).await.unwrap();
        assert_eq!(scanned.len(), 9);
        let of = |package: &str| scanned.iter().find(|s| s.external_id == package).unwrap();
        assert_eq!(of("com.mojang.minecraftpe").local_media, None);
        let chrome = of("com.android.chrome").local_media.clone().unwrap();
        assert_eq!(
            chrome[&MediaKind::Cover],
            "/cache/app-art/com.android.chrome/cover.png"
        );
        assert_eq!(
            chrome[&MediaKind::Icon],
            "/cache/app-art/com.android.chrome/icon.png"
        );
        assert!(native
            .calls_of("apps.art")
            .iter()
            .all(|a| a[0] != json!("com.mojang.minecraftpe")));
    }

    #[tokio::test]
    async fn add_game_takes_the_picker_s_address_or_a_package_name() {
        let native = create_fake_native();
        let provider = create_android_apps_provider(CreateAndroidAppsProviderOptions {
            native: native.clone(),
            library: TestLibrary::new(vec![]),
            media_temp_dir: "/cache/app-art".into(),
        });
        let picked = provider
            .add_game(ManualGameInput {
                exe_path: "android-app://com.android.chrome".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(picked.title, "Chrome");
        let named = provider
            .add_game(ManualGameInput {
                exe_path: " org.ppsspp.ppsspp ".into(),
                title: Some("PSP".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            (named.external_id.as_str(), named.title.as_str()),
            ("org.ppsspp.ppsspp", "PSP")
        );
        let err = provider
            .add_game(ManualGameInput {
                exe_path: "C:\\Games\\game.exe".into(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "C:\\Games\\game.exe is not an installed app."
        );
        assert!(provider.scan_folder("/x").await.is_empty());
        assert!(provider.detect_client().await.installed);
    }

    #[tokio::test]
    async fn the_app_list_is_read_once_until_it_is_invalidated() {
        let native = create_fake_native();
        let provider = create_android_apps_provider(CreateAndroidAppsProviderOptions {
            native: native.clone(),
            library: TestLibrary::new(vec![]),
            media_temp_dir: String::new(),
        });
        provider.apps().await.unwrap();
        provider.apps().await.unwrap();
        assert_eq!(native.calls_of("apps.list").len(), 1);
        provider.invalidate();
        provider.apps().await.unwrap();
        assert_eq!(native.calls_of("apps.list").len(), 2);
    }
}
