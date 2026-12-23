// A bridge that answers the shell's file and network methods in Rust (files.rs, http.rs) and hands every other
// method to the shell. No TypeScript counterpart: there, every `fs.*` and `http.fetch` call crossed into Java because
// a WebView page has no file system and no unrestricted network of its own. A Rust backend runs in the app's process
// and has both, so these calls need no trip through JNI and no JSON in between.
//
// The answers are the shell's, value for value and error code for error code (PlayOutBridge.java dispatch()).

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use super::{files, http};
use crate::backend::native::{
    NativeBridge, NativeError, NativeHttpRequest, NativeListener, Unsubscribe,
};

/// The methods answered here; every other one goes to the shell.
pub const LOCAL_METHODS: [&str; 10] = [
    "fs.stat",
    "fs.readdir",
    "fs.readFile",
    "fs.writeFile",
    "fs.mkdir",
    "fs.rm",
    "fs.rename",
    "fs.copyFile",
    "fs.utimes",
    "http.fetch",
];

pub struct LocalNative {
    shell: Arc<dyn NativeBridge>,
    client: reqwest::Client,
}

/// `shell` answers what needs the Android framework (on a device: `create_real_native(JniBridge)`).
pub fn create_local_native(shell: Arc<dyn NativeBridge>) -> Arc<LocalNative> {
    Arc::new(LocalNative {
        shell,
        // The shell followed redirects itself (httpFetch), and so does http.rs.
        client: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default(),
    })
}

fn invalid(message: String) -> NativeError {
    // JSONArray.getString / getLong of a missing or wrong value throws JSONException: the shell's EFAIL.
    NativeError::new("EFAIL", message)
}

/// `a.getString(i)`: a value that is no string is its JSON text (JSON `null` is "null", as org.json has it).
fn string(args: &[Value], index: usize) -> Result<String, NativeError> {
    match args.get(index) {
        Some(Value::String(text)) => Ok(text.clone()),
        Some(other) => Ok(other.to_string()),
        None => Err(invalid(format!(
            "Index {index} out of range [0..{})",
            args.len()
        ))),
    }
}

/// `a.optString(i, fallback)`: the fallback only for a value that is not there.
fn opt_string(args: &[Value], index: usize, fallback: &str) -> String {
    match args.get(index) {
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
        None => fallback.to_string(),
    }
}

/// `a.optBoolean(i, false)`.
fn opt_boolean(args: &[Value], index: usize) -> bool {
    match args.get(index) {
        Some(Value::Bool(value)) => *value,
        Some(Value::String(text)) => text.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

/// `a.isNull(i) ? -1 : a.getLong(i)`.
fn opt_long(args: &[Value], index: usize) -> Result<i64, NativeError> {
    match args.get(index) {
        Some(Value::Null) | None => Ok(-1),
        Some(value) => long(value, index),
    }
}

/// `a.getLong(i)`.
fn long(value: &Value, index: usize) -> Result<i64, NativeError> {
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|f| f as i64))
        .or_else(|| {
            value
                .as_str()
                .and_then(|s| s.trim().parse::<f64>().ok())
                .map(|f| f as i64)
        })
        .ok_or_else(|| {
            invalid(format!(
                "Value {value} at {index} cannot be converted to long"
            ))
        })
}

impl LocalNative {
    /// The file methods. `None`: not one of them.
    fn run_fs(method: &str, args: &[Value]) -> Option<Result<Value, NativeError>> {
        let answer = || -> Result<Value, NativeError> {
            Ok(match method {
                "fs.stat" => json!(files::stat(&string(args, 0)?)?),
                "fs.readdir" => json!(files::readdir(&string(args, 0)?)?),
                "fs.readFile" => json!(files::read_file(
                    &string(args, 0)?,
                    &opt_string(args, 1, "utf8"),
                    opt_long(args, 2)?,
                    opt_long(args, 3)?,
                )?),
                "fs.writeFile" => {
                    files::write_file(
                        &string(args, 0)?,
                        &string(args, 1)?,
                        &opt_string(args, 2, "utf8"),
                        opt_boolean(args, 3),
                    )?;
                    Value::Null
                }
                "fs.mkdir" => {
                    files::mkdir(&string(args, 0)?)?;
                    Value::Null
                }
                "fs.rm" => {
                    files::rm(&string(args, 0)?);
                    Value::Null
                }
                "fs.rename" => {
                    files::rename(&string(args, 0)?, &string(args, 1)?)?;
                    Value::Null
                }
                "fs.copyFile" => {
                    files::copy_file(&string(args, 0)?, &string(args, 1)?)?;
                    Value::Null
                }
                "fs.utimes" => {
                    let path = string(args, 0)?;
                    let mtime = long(args.get(1).unwrap_or(&Value::Null), 1)?;
                    files::utimes(&path, mtime);
                    Value::Null
                }
                _ => unreachable!("checked by the caller"),
            })
        };
        (method != "http.fetch" && LOCAL_METHODS.contains(&method)).then(answer)
    }
}

#[async_trait]
impl NativeBridge for LocalNative {
    async fn call(&self, method: &str, args: Vec<Value>) -> Result<Value, NativeError> {
        if method == "http.fetch" {
            let req: NativeHttpRequest =
                serde_json::from_value(args.into_iter().next().unwrap_or(Value::Null))
                    .map_err(|err| invalid(err.to_string()))?;
            let res = http::http_fetch(&self.client, &req).await?;
            return serde_json::to_value(res).map_err(|err| invalid(err.to_string()));
        }
        if LOCAL_METHODS.contains(&method) {
            // File work blocks: it ran on one of the shell's six worker threads, and runs on Tokio's here.
            let method = method.to_string();
            return tokio::task::spawn_blocking(move || {
                LocalNative::run_fs(&method, &args)
                    .unwrap_or_else(|| Err(invalid(format!("{method} is not a file method"))))
            })
            .await
            .unwrap_or_else(|err| Err(invalid(err.to_string())));
        }
        self.shell.call(method, args).await
    }

    fn call_sync(&self, method: &str, args: Vec<Value>) -> Result<Value, NativeError> {
        match LocalNative::run_fs(method, &args) {
            Some(answer) => answer,
            // http.fetch has no synchronous form here; the shell's own blocks its caller, as it did.
            None => self.shell.call_sync(method, args),
        }
    }

    fn on(&self, event: &str, listener: NativeListener) -> Unsubscribe {
        self.shell.on(event, listener)
    }

    fn real(&self) -> bool {
        self.shell.real()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::native::{
        call_as, call_sync_as, NativeDirEntry, NativeFileType, NativeInfo, NativeStat,
    };
    use crate::backend::native_fake::create_fake_native;

    #[tokio::test]
    async fn files_are_the_device_s_own_and_everything_else_is_the_shell_s() {
        let shell = create_fake_native();
        let native = create_local_native(shell.clone());
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_string_lossy().replace('\\', "/");

        native
            .call("fs.mkdir", vec![json!(format!("{root}/a/b"))])
            .await
            .unwrap();
        native
            .call(
                "fs.writeFile",
                vec![
                    json!(format!("{root}/a/b/hello.txt")),
                    json!("héllo"),
                    json!("utf8"),
                ],
            )
            .await
            .unwrap();
        native
            .call(
                "fs.writeFile",
                vec![
                    json!(format!("{root}/a/b/hello.txt")),
                    json!(" you"),
                    json!("utf8"),
                    json!(true),
                ],
            )
            .await
            .unwrap();
        let text: String = call_as(
            &*native,
            "fs.readFile",
            vec![json!(format!("{root}/a/b/hello.txt")), json!("utf8")],
        )
        .await
        .unwrap();
        assert_eq!(text, "héllo you");
        // A part of the file, as bytes and as text.
        let hello = format!("{root}/a/b/hello.txt");
        let part: String = call_sync_as(
            &*native,
            "fs.readFile",
            vec![json!(hello), json!("base64"), json!(0), json!(1)],
        )
        .unwrap();
        assert_eq!(part, "aA==");
        let part: String = call_sync_as(
            &*native,
            "fs.readFile",
            vec![json!(hello), json!("utf8"), json!(6), json!(null)],
        )
        .unwrap();
        assert_eq!(part, " you");
        // No encoding given: text.
        let whole: String = call_sync_as(&*native, "fs.readFile", vec![json!(hello)]).unwrap();
        assert_eq!(whole, "héllo you");
        let stat: NativeStat = call_sync_as(
            &*native,
            "fs.stat",
            vec![json!(format!("{root}/a/b/hello.txt"))],
        )
        .unwrap();
        assert_eq!((stat.type_, stat.size), (NativeFileType::File, 10));
        native
            .call(
                "fs.copyFile",
                vec![
                    json!(format!("{root}/a/b/hello.txt")),
                    json!(format!("{root}/a/copy.txt")),
                ],
            )
            .await
            .unwrap();
        native
            .call(
                "fs.rename",
                vec![
                    json!(format!("{root}/a/copy.txt")),
                    json!(format!("{root}/a/moved.txt")),
                ],
            )
            .await
            .unwrap();
        native
            .call(
                "fs.utimes",
                vec![
                    json!(format!("{root}/a/moved.txt")),
                    json!(1_700_000_000_000i64),
                ],
            )
            .await
            .unwrap();
        let moved: NativeStat = call_as(
            &*native,
            "fs.stat",
            vec![json!(format!("{root}/a/moved.txt"))],
        )
        .await
        .unwrap();
        assert_eq!(moved.mtime_ms, 1_700_000_000_000);
        let mut names: Vec<NativeDirEntry> =
            call_as(&*native, "fs.readdir", vec![json!(format!("{root}/a"))])
                .await
                .unwrap();
        names.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(
            names
                .iter()
                .map(|n| (n.name.as_str(), n.type_))
                .collect::<Vec<_>>(),
            [
                ("b", NativeFileType::Dir),
                ("moved.txt", NativeFileType::File)
            ]
        );
        native
            .call("fs.rm", vec![json!(format!("{root}/a"))])
            .await
            .unwrap();
        let err = native
            .call("fs.stat", vec![json!(format!("{root}/a"))])
            .await
            .unwrap_err();
        assert_eq!(err.code, "ENOENT");
        assert_eq!(
            native.call_sync("fs.stat", vec![]).unwrap_err().code,
            "EFAIL"
        );

        // None of it reached the shell; what is not a file method does.
        assert!(shell.calls().is_empty());
        let info: NativeInfo = call_sync_as(&*native, "sys.info", vec![]).unwrap();
        assert_eq!(info.external_dir, "/storage/emulated/0");
        let uri: String = call_as(
            &*native,
            "fs.providerUri",
            vec![json!("/storage/emulated/0/ROMs/a.sfc")],
        )
        .await
        .unwrap();
        assert!(uri.starts_with("content://"));
        assert_eq!(shell.calls().len(), 2);
        assert!(!native.real());
    }

    #[tokio::test]
    async fn the_shell_s_events_pass_through() {
        let shell = create_fake_native();
        let native = create_local_native(shell.clone());
        let heard = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let stop = native.on("resume", {
            let heard = heard.clone();
            Arc::new(move |payload: &Value| heard.lock().push(payload.clone()))
        });
        shell.emit("resume", json!({ "n": 1 }));
        stop();
        shell.emit("resume", json!({ "n": 2 }));
        assert_eq!(*heard.lock(), [json!({ "n": 1 })]);
    }
}
