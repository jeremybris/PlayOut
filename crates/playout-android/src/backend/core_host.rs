// The host of PlayOut's shared services on Android (android/web/shims/electron.ts): what `playout-core` asks of the
// system outside its own files goes to the Android shell. Dialogs become Android's pickers, `open_external` an
// intent, the named folders the app's private and shared storage.
//
// `playout_core::host::Host` is where playout-core meets Electron's `app`, `shell`, `clipboard` and `dialog`; the
// shim put the same things in the place of the `electron` module. There is no window to hand out (the activity is
// the shell's), so `WindowHost` keeps its headless defaults, as the shim's BrowserWindow was an empty stand-in.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use playout_core::accounts::token_store::TokenCrypto;
use playout_core::host::{
    AppHost, HostState, IdleState, LoginItemSettings, OpenDialogOptions, OpenDialogProperty,
    OpenDialogReturnValue, PathName, ShellHost, WindowHost, WindowId,
};
use serde_json::{json, Value};
use tokio::runtime::Handle;
use tracing::{error, warn};

use super::fire;
use super::native::{call_as, call_sync_as, NativeBridge, NativeError, NativeInfo, NativeStatus};

/// Where PlayOut keeps settings.json, library.json, sessions.json and the media cache (`userDataDir()`).
pub fn user_data_dir_of(info: &NativeInfo) -> String {
    format!("{}/userdata", info.files_dir)
}

pub struct AndroidHost {
    native: Arc<dyn NativeBridge>,
    info: NativeInfo,
    state: HostState,
    /// Where calls nobody waits for run (playout-core may call from any thread).
    runtime: Handle,
}

impl AndroidHost {
    /// Asks the shell for `sys.info` once, as the shim's `nativeInfo()` did. Must be called on the Tokio runtime the
    /// backend runs on.
    pub fn new(native: Arc<dyn NativeBridge>) -> Result<Arc<Self>, NativeError> {
        let info: NativeInfo = call_sync_as(&*native, "sys.info", vec![])?;
        Ok(Arc::new(Self {
            native,
            info,
            state: HostState::new(),
            runtime: Handle::current(),
        }))
    }

    pub fn info(&self) -> &NativeInfo {
        &self.info
    }
}

/// A path as the shell takes it.
fn text_of(path: &Path) -> Value {
    json!(path.to_string_lossy())
}

/// The folder an item is in: the text before the last '/', or the path itself when there is none.
fn folder_of(path: &str) -> &str {
    match path.rfind('/') {
        Some(at) if at > 0 => &path[..at],
        _ => path,
    }
}

impl AppHost for AndroidHost {
    fn state(&self) -> &HostState {
        &self.state
    }

    /// versionName of the APK.
    fn version(&self) -> String {
        self.info.version.clone()
    }

    fn is_packaged(&self) -> bool {
        true
    }

    fn is_ready(&self) -> bool {
        true
    }

    fn path(&self, name: PathName) -> PathBuf {
        if let Some(path) = self.state.path_override(name) {
            return path;
        }
        let info = &self.info;
        let shared = |folder: &str| format!("{}/{folder}", info.external_dir);
        PathBuf::from(match name {
            PathName::UserData | PathName::Logs => user_data_dir_of(info),
            PathName::Temp => info.cache_dir.clone(),
            PathName::Documents => shared("Documents"),
            PathName::Downloads => shared("Download"),
            PathName::Pictures => shared("Pictures"),
            PathName::Music => shared("Music"),
            PathName::Videos => shared("Movies"),
            PathName::Home | PathName::Desktop => info.external_dir.clone(),
            PathName::AppData | PathName::Exe => info.files_dir.clone(),
        })
    }

    /// The app's private files: `start()` (mod.rs) writes the bundled `resources/systems` below it.
    fn app_path(&self) -> PathBuf {
        PathBuf::from(&self.info.files_dir)
    }

    /// An activity is started without arguments.
    fn command_line(&self) -> Vec<String> {
        Vec::new()
    }

    /// Android keeps one process of the app by itself (the activity is `singleTask`).
    fn request_single_instance_lock(&self) -> bool {
        true
    }

    fn quit(&self) {
        self.exit(0);
    }

    /// Closes the activity; Android ends the process when it wants to.
    fn exit(&self, _code: i32) {
        fire(&self.runtime, &self.native, "sys.exit", vec![]);
    }

    // PORT-NOTE: the shim reloaded the WebView's page (`window.location.reload()`), which was the whole program there.
    // The backend is not a page here, and nothing Android runs asks for it: it is logged and PlayOut stays open.
    fn relaunch(&self, _args: Option<Vec<String>>) {
        warn!("android: PlayOut cannot restart itself; close it and open it again");
    }

    /// Android starts no app when the user signs in: accepted and without effect, as in the shim.
    fn set_login_item_settings(&self, _settings: &LoginItemSettings) -> anyhow::Result<()> {
        Ok(())
    }

    fn get_login_item_settings(
        &self,
        options: &LoginItemSettings,
    ) -> anyhow::Result<LoginItemSettings> {
        Ok(LoginItemSettings {
            open_at_login: false,
            path: options.path.clone(),
            args: options.args.clone(),
        })
    }

    fn preferred_system_languages(&self) -> Vec<String> {
        vec![if self.info.locale.is_empty() {
            "en-US".to_string()
        } else {
            self.info.locale.clone()
        }]
    }

    /// PlayOut only runs on Android while it is in front.
    fn system_idle_state(&self, _idle_threshold_secs: u32) -> IdleState {
        IdleState::Active
    }

    fn system_idle_time(&self) -> u32 {
        0
    }
}

#[async_trait]
impl ShellHost for AndroidHost {
    async fn open_external(&self, url: &str) -> anyhow::Result<()> {
        self.native.call("sys.openUrl", vec![json!(url)]).await?;
        Ok(())
    }

    /// Folders cannot be shown by another app reliably on Android; files are offered to the apps that open them.
    async fn open_path(&self, path: &Path) -> anyhow::Result<()> {
        self.native
            .call("sys.openPath", vec![text_of(path)])
            .await?;
        Ok(())
    }

    fn show_item_in_folder(&self, path: &Path) {
        let path = path.to_string_lossy().into_owned();
        fire(
            &self.runtime,
            &self.native,
            "sys.openPath",
            vec![json!(folder_of(&path))],
        );
    }

    /// There is no Recycle Bin: the file is deleted.
    async fn trash_item(&self, path: &Path) -> anyhow::Result<()> {
        self.native.call("fs.rm", vec![text_of(path)]).await?;
        Ok(())
    }

    fn clipboard_read_text(&self) -> String {
        call_sync_as(&*self.native, "sys.clipboard", vec![]).unwrap_or_default()
    }

    /// The shell has no method that writes the clipboard: nothing, as in the shim.
    fn clipboard_write_text(&self, _text: &str) {}

    // PORT-NOTE: `navigator.onLine` of the page; the shell's network state says the same. Unknown counts as online,
    // as in a browser.
    fn is_online(&self) -> bool {
        call_sync_as::<NativeStatus>(&*self.native, "sys.status", vec![])
            .map(|status| status.network.connected)
            .unwrap_or(true)
    }

    fn show_error_box(&self, title: &str, content: &str) {
        error!("{title} {content}");
    }

    /// A folder: Android's folder picker (the tree it returns is mapped to its path). A file: the file picker.
    async fn show_open_dialog(
        &self,
        _owner: Option<WindowId>,
        options: OpenDialogOptions,
    ) -> anyhow::Result<OpenDialogReturnValue> {
        let title = json!(options.title.as_deref().unwrap_or(""));
        let extensions: Vec<&str> = options
            .filters
            .iter()
            .flat_map(|filter| filter.extensions.iter().map(String::as_str))
            .collect();
        let (method, args) = if options.has(OpenDialogProperty::OpenDirectory) {
            ("dialog.pickFolder", vec![title])
        } else if extensions.contains(&"exe") {
            // A Windows program (.exe) is what "Add a game" asks for: on Android that is an installed app.
            ("dialog.pickApp", vec![title])
        } else {
            ("dialog.pickFile", vec![title, json!(extensions)])
        };
        let picked: Option<String> = call_as(&*self.native, method, args).await?;
        Ok(match picked.filter(|path| !path.is_empty()) {
            Some(path) => OpenDialogReturnValue {
                canceled: false,
                file_paths: vec![PathBuf::from(path)],
            },
            None => OpenDialogReturnValue::canceled(),
        })
    }
}

impl WindowHost for AndroidHost {}

/// The shim's `safeStorage`: tokens are kept as they are, since the app's private storage is not readable by other
/// apps (the key file of the desktop's `SafeStorage` would lie beside them there).
pub struct PlainStorage;

impl TokenCrypto for PlainStorage {
    fn is_encryption_available(&self) -> bool {
        false
    }

    fn encrypt_string(&self, plain_text: &str) -> anyhow::Result<Vec<u8>> {
        Ok(plain_text.as_bytes().to_vec())
    }

    fn decrypt_string(&self, encrypted: &[u8]) -> anyhow::Result<String> {
        Ok(String::from_utf8_lossy(encrypted).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::native_fake::{create_fake_native, FakeNative, EXTERNAL, FILES};
    use playout_core::host::{FileFilter, Host};

    fn host() -> (Arc<FakeNative>, Arc<AndroidHost>) {
        let native = create_fake_native();
        let host = AndroidHost::new(native.clone()).unwrap();
        (native, host)
    }

    fn path(text: &str) -> PathBuf {
        PathBuf::from(text)
    }

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn the_named_folders_are_the_app_s_private_and_the_shared_storage() {
        let (_, host) = host();
        assert_eq!(host.user_data_dir(), path(&format!("{FILES}/userdata")));
        assert_eq!(
            host.path(PathName::Logs),
            path(&format!("{FILES}/userdata"))
        );
        assert_eq!(host.path(PathName::Temp), path(&host.info().cache_dir));
        for (name, folder) in [
            (PathName::Documents, "Documents"),
            (PathName::Downloads, "Download"),
            (PathName::Pictures, "Pictures"),
            (PathName::Music, "Music"),
            (PathName::Videos, "Movies"),
        ] {
            assert_eq!(host.path(name), path(&format!("{EXTERNAL}/{folder}")));
        }
        assert_eq!(host.path(PathName::Home), path(EXTERNAL));
        assert_eq!(host.path(PathName::Desktop), path(EXTERNAL));
        assert_eq!(host.path(PathName::AppData), path(FILES));
        // The bundled data files are where start() (mod.rs) writes them.
        assert_eq!(
            host.resources_dir().join("systems"),
            path(FILES).join("resources").join("systems")
        );
        // A path set by a run of its own still wins, as on the desktop.
        host.set_path(PathName::UserData, Path::new("/elsewhere"));
        assert_eq!(host.user_data_dir(), path("/elsewhere"));
    }

    #[tokio::test]
    async fn the_app_is_the_installed_apk() {
        let (native, host) = host();
        assert_eq!(host.version(), host.info().version);
        assert!(host.is_packaged() && host.is_ready());
        assert!(host.request_single_instance_lock());
        assert!(host.command_line().is_empty());
        assert_eq!(host.preferred_system_languages(), ["en-US"]);
        assert_eq!(host.locale(), "en-US");
        assert_eq!(host.system_idle_state(1), IdleState::Active);
        // Starting at login does not exist: accepted, and never on.
        let wanted = LoginItemSettings {
            open_at_login: true,
            path: None,
            args: vec!["--autostart".to_string()],
        };
        host.set_login_item_settings(&wanted).unwrap();
        let answered = host.get_login_item_settings(&wanted).unwrap();
        assert!(!answered.open_at_login);
        assert_eq!(answered.args, wanted.args);

        host.quit();
        settle().await;
        assert_eq!(native.calls_of("sys.exit").len(), 1);
    }

    #[tokio::test]
    async fn a_file_dialog_is_one_of_android_s_pickers() {
        let (native, host) = host();
        // As playout-core holds it.
        let host: Arc<dyn Host> = host;
        let ask = |properties: Vec<OpenDialogProperty>, extensions: &[&str]| OpenDialogOptions {
            title: Some("Choose".to_string()),
            filters: if extensions.is_empty() {
                Vec::new()
            } else {
                vec![FileFilter {
                    name: "Files".to_string(),
                    extensions: extensions.iter().map(|e| e.to_string()).collect(),
                }]
            },
            properties,
            ..Default::default()
        };

        let folder = host
            .show_open_dialog(None, ask(vec![OpenDialogProperty::OpenDirectory], &[]))
            .await
            .unwrap();
        assert!(!folder.canceled);
        assert_eq!(folder.file_paths, [path(&format!("{EXTERNAL}/ROMs"))]);
        assert_eq!(native.calls_of("dialog.pickFolder"), [[json!("Choose")]]);

        let program = host
            .show_open_dialog(None, ask(vec![OpenDialogProperty::OpenFile], &["exe"]))
            .await
            .unwrap();
        assert_eq!(
            program.file_paths,
            [path("android-app://com.android.chrome")]
        );

        // The stand-in's file picker is closed without a choice.
        let file = host
            .show_open_dialog(
                None,
                ask(vec![OpenDialogProperty::OpenFile], &["png", "jpg"]),
            )
            .await
            .unwrap();
        assert_eq!(file, OpenDialogReturnValue::canceled());
        assert_eq!(
            native.calls_of("dialog.pickFile"),
            [[json!("Choose"), json!(["png", "jpg"])]]
        );
        native.answer_with("dialog.pickFile", |_| Ok(json!("/storage/a.png")));
        let file = host
            .show_open_dialog(None, ask(vec![OpenDialogProperty::OpenFile], &["png"]))
            .await
            .unwrap();
        assert_eq!(file.file_paths, [path("/storage/a.png")]);
    }

    #[tokio::test]
    async fn the_shell_opens_and_deletes_and_its_errors_come_back() {
        let (native, host) = host();
        host.open_external("https://example.com/").await.unwrap();
        assert_eq!(
            native.calls_of("sys.openUrl"),
            [[json!("https://example.com/")]]
        );

        native.answer_with("sys.openPath", |_| {
            Err(NativeError::new("ENOENT", "nothing opens this"))
        });
        let refused = host.open_path(Path::new("/storage/a.pdf")).await;
        assert_eq!(refused.unwrap_err().to_string(), "nothing opens this");

        native.answer_with("sys.openPath", |_| Ok(Value::Null));
        host.show_item_in_folder(Path::new("/storage/dir/a.pdf"));
        settle().await;
        assert_eq!(
            native.calls_of("sys.openPath").last(),
            Some(&vec![json!("/storage/dir")])
        );
        assert_eq!(folder_of("a.pdf"), "a.pdf");
        assert_eq!(folder_of("/a.pdf"), "/a.pdf");

        host.trash_item(Path::new("/storage/dir/a.pdf"))
            .await
            .unwrap();
        assert_eq!(native.calls_of("fs.rm"), [[json!("/storage/dir/a.pdf")]]);
    }

    #[tokio::test]
    async fn the_clipboard_and_the_network_are_the_shell_s() {
        let (native, host) = host();
        native.answer_with("sys.clipboard", |_| Ok(json!("copied")));
        assert_eq!(host.clipboard_read_text(), "copied");
        native.answer_with("sys.clipboard", |_| Err(NativeError::new("EFAIL", "no")));
        assert_eq!(host.clipboard_read_text(), "");

        assert!(host.is_online());
        let mut offline = native.call_sync("sys.status", vec![]).unwrap();
        offline["network"] = json!({ "connected": false, "kind": "none" });
        native.answer_with("sys.status", move |_| Ok(offline.clone()));
        assert!(!host.is_online());
        native.answer_with("sys.status", |_| Err(NativeError::new("EFAIL", "no")));
        assert!(host.is_online());
    }

    #[test]
    fn tokens_are_kept_as_they_are() {
        assert!(!PlainStorage.is_encryption_available());
        let kept = PlainStorage.encrypt_string("tök").unwrap();
        assert_eq!(kept, "tök".as_bytes());
        assert_eq!(PlainStorage.decrypt_string(&kept).unwrap(), "tök");
    }
}
