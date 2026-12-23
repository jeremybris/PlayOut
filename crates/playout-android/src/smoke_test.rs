// Smoke test on a running emulator or device (android/smoke-test.sh; CI: .github/workflows/linux-android.yml):
// install the APK, start PlayOut, check that it is still running after its first screen came up, and keep a
// screenshot and the log.
//
//   playout-android-smoke-test <folder with the .apk>
//
// PORT-NOTE: the script was bash around `adb`, `grep`, `head` and `tail`. `adb` is still the program that talks to
// the device; the text work is done here (`grep_after` writes what `grep -A` writes, group separators included).

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;

pub const PACKAGE: &str = "com.playout.app";
pub const ACTIVITY: &str = "com.playout.app/.MainActivity";
/// Where the screenshots and the log are kept, under the working folder.
pub const OUT: &str = "smoke";

static OURS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("(?i)PlayOut|chromium|AndroidRuntime|FATAL").expect("a valid pattern")
});
static FATAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("FATAL|AndroidRuntime").expect("a valid pattern"));

/// What a run of `adb` gave.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AdbOutput {
    /// The exit status was 0.
    pub success: bool,
    pub stdout: Vec<u8>,
}

/// `adb <args>`.
pub trait Adb {
    fn run(&self, args: &[&str]) -> io::Result<AdbOutput>;
}

/// The `adb` on the PATH. What it writes to the error stream goes to this program's, as in the script.
pub struct SystemAdb;

impl Adb for SystemAdb {
    fn run(&self, args: &[&str]) -> io::Result<AdbOutput> {
        let output = Command::new("adb")
            .args(args)
            .stderr(std::process::Stdio::inherit())
            .output()?;
        Ok(AdbOutput {
            success: output.status.success(),
            stdout: output.stdout,
        })
    }
}

/// `ls "$dir"/*.apk | head -1`: the first .apk of the folder, by name.
pub fn first_apk(dir: &Path) -> Option<PathBuf> {
    let mut apks: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "apk"))
        .collect();
    apks.sort();
    apks.into_iter().next()
}

/// `grep -iE "PlayOut|chromium|AndroidRuntime|FATAL" | tail -200`.
pub fn playout_lines(logcat: &str) -> Vec<&str> {
    let lines: Vec<&str> = logcat.lines().filter(|line| OURS.is_match(line)).collect();
    lines[lines.len().saturating_sub(200)..].to_vec()
}

/// `grep -A<after> <needle>`: every line that contains `needle` and the `after` lines that follow it, with "--"
/// between groups that are not next to each other.
pub fn grep_after<'a>(text: &'a str, needle: &str, after: usize) -> Vec<&'a str> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<&str> = Vec::new();
    // The index after the last line written, and how many context lines are still owed.
    let mut written_to: Option<usize> = None;
    let mut owed = 0usize;
    for (index, line) in lines.iter().enumerate() {
        let matches = line.contains(needle);
        if !matches && owed == 0 {
            continue;
        }
        if let Some(end) = written_to {
            if end != index {
                out.push("--");
            }
        }
        out.push(line);
        written_to = Some(index + 1);
        owed = if matches { after } else { owed - 1 };
    }
    out
}

/// The crash report when the log shows that PlayOut crashed (`None`: it did not).
pub fn crash_report(logcat: &str) -> Option<String> {
    let ours = playout_lines(logcat);
    let fatal = ours.iter().any(|line| line.contains("FATAL EXCEPTION"));
    let named = ours.iter().any(|line| line.contains(PACKAGE));
    if !(fatal && named) {
        return None;
    }
    // Some other app's crash with PlayOut's name elsewhere in the log is not PlayOut's.
    if !grep_after(logcat, "FATAL EXCEPTION", 3)
        .iter()
        .any(|line| line.contains(PACKAGE))
    {
        return None;
    }
    let report: Vec<&str> = grep_after(logcat, "FATAL EXCEPTION", 25)
        .into_iter()
        .take(80)
        .collect();
    Some(report.join("\n"))
}

/// The script. Returns its exit status; `say` is `echo`, `sleep` is `sleep`.
pub fn run(
    apk_dir: &Path,
    out: &Path,
    adb: &dyn Adb,
    sleep: &dyn Fn(Duration),
    say: &mut dyn FnMut(&str),
) -> io::Result<i32> {
    let apk = first_apk(apk_dir);
    std::fs::create_dir_all(out)?;
    let apk = apk
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();

    if !adb.run(&["install", "-r", &apk])?.success {
        return Ok(1);
    }
    adb.run(&["logcat", "-c"])?;
    if !adb
        .run(&["shell", "am", "start", "-W", "-n", ACTIVITY])?
        .success
    {
        return Ok(1);
    }
    sleep(Duration::from_secs(25));
    std::fs::write(
        out.join("android-home.png"),
        adb.run(&["exec-out", "screencap", "-p"])?.stdout,
    )?;

    // A second look after some input: open the Library and come back, so a crash on navigation shows too.
    adb.run(&["shell", "input", "keyevent", "KEYCODE_DPAD_DOWN"])?;
    sleep(Duration::from_secs(2));
    adb.run(&["shell", "input", "keyevent", "KEYCODE_DPAD_RIGHT"])?;
    sleep(Duration::from_secs(3));
    std::fs::write(
        out.join("android-after-input.png"),
        adb.run(&["exec-out", "screencap", "-p"])?.stdout,
    )?;

    let logcat = adb.run(&["logcat", "-d"])?.stdout;
    std::fs::write(out.join("logcat.txt"), &logcat)?;
    let logcat = String::from_utf8_lossy(&logcat).to_string();
    let mut ours = playout_lines(&logcat).join("\n");
    if !ours.is_empty() {
        ours.push('\n');
    }
    std::fs::write(out.join("logcat-playout.txt"), ours)?;

    if !adb.run(&["shell", "pidof", PACKAGE])?.success {
        say("PlayOut is not running after start");
        for line in logcat.lines().filter(|line| FATAL.is_match(line)).take(60) {
            say(line);
        }
        return Ok(1);
    }
    if let Some(report) = crash_report(&logcat) {
        say("PlayOut crashed:");
        say(&report);
        return Ok(1);
    }
    say(&format!(
        "PlayOut is running; screenshots in {}/",
        out.display()
    ));
    Ok(0)
}

/// The program: `playout-android-smoke-test <folder with the .apk>`.
pub fn main(args: &[String]) -> i32 {
    let Some(apk_dir) = args.first() else {
        eprintln!("usage: playout-android-smoke-test <folder with the .apk>");
        return 1;
    };
    match run(
        Path::new(apk_dir),
        Path::new(OUT),
        &SystemAdb,
        &std::thread::sleep,
        &mut |line| println!("{line}"),
    ) {
        Ok(status) => status,
        Err(err) => {
            eprintln!("adb could not be run: {err}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;

    struct FakeAdb {
        calls: Mutex<Vec<String>>,
        logcat: String,
        fail: Vec<&'static str>,
    }

    impl FakeAdb {
        fn new(logcat: &str, fail: &[&'static str]) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                logcat: logcat.to_string(),
                fail: fail.to_vec(),
            }
        }
    }

    impl Adb for FakeAdb {
        fn run(&self, args: &[&str]) -> io::Result<AdbOutput> {
            let line = args.join(" ");
            let stdout = match args {
                ["logcat", "-d"] => self.logcat.clone().into_bytes(),
                ["exec-out", ..] => b"\x89PNG".to_vec(),
                _ => Vec::new(),
            };
            let success = !self.fail.iter().any(|f| line.starts_with(f));
            self.calls.lock().push(line);
            Ok(AdbOutput { success, stdout })
        }
    }

    fn smoke(adb: &FakeAdb) -> (i32, Vec<String>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("b.apk"), b"").unwrap();
        std::fs::write(dir.path().join("a.apk"), b"").unwrap();
        std::fs::write(dir.path().join("a.txt"), b"").unwrap();
        let said = Mutex::new(Vec::new());
        let slept = Mutex::new(Duration::ZERO);
        let status = run(
            dir.path(),
            &dir.path().join("smoke"),
            adb,
            &|d| *slept.lock() += d,
            &mut |line| said.lock().push(line.to_string()),
        )
        .unwrap();
        if adb.fail.is_empty() {
            assert_eq!(*slept.lock(), Duration::from_secs(30));
        }
        (status, said.into_inner(), dir)
    }

    #[test]
    fn a_running_app_passes_and_leaves_screenshots_and_the_log() {
        let log = "01-01 I/PlayOut: started\n01-01 I/other: noise\n01-01 W/Chromium: slow\n";
        let adb = FakeAdb::new(log, &[]);
        let (status, said, dir) = smoke(&adb);
        assert_eq!(status, 0);
        assert!(said[0].starts_with("PlayOut is running; screenshots in "));
        let calls = adb.calls.lock().clone();
        assert!(calls[0].starts_with("install -r ") && calls[0].ends_with("a.apk"));
        assert_eq!(
            calls[1..],
            [
                "logcat -c",
                "shell am start -W -n com.playout.app/.MainActivity",
                "exec-out screencap -p",
                "shell input keyevent KEYCODE_DPAD_DOWN",
                "shell input keyevent KEYCODE_DPAD_RIGHT",
                "exec-out screencap -p",
                "logcat -d",
                "shell pidof com.playout.app",
            ]
        );
        let out = dir.path().join("smoke");
        assert_eq!(
            std::fs::read(out.join("android-home.png")).unwrap(),
            b"\x89PNG"
        );
        assert_eq!(
            std::fs::read(out.join("android-after-input.png")).unwrap(),
            b"\x89PNG"
        );
        assert_eq!(
            std::fs::read_to_string(out.join("logcat.txt")).unwrap(),
            log
        );
        assert_eq!(
            std::fs::read_to_string(out.join("logcat-playout.txt")).unwrap(),
            "01-01 I/PlayOut: started\n01-01 W/Chromium: slow\n"
        );
    }

    #[test]
    fn an_install_or_a_start_that_fails_ends_the_test() {
        let adb = FakeAdb::new("", &["install"]);
        assert_eq!(smoke(&adb).0, 1);
        assert_eq!(adb.calls.lock().len(), 1);
        let adb = FakeAdb::new("", &["shell am start"]);
        assert_eq!(smoke(&adb).0, 1);
        assert_eq!(adb.calls.lock().len(), 3);
    }

    #[test]
    fn an_app_that_is_gone_or_crashed_fails_with_the_reason() {
        let log = "E/AndroidRuntime: FATAL EXCEPTION: main\nE/AndroidRuntime: Process: com.playout.app, PID: 1\nE/AndroidRuntime: java.lang.IllegalStateException\nI/other: fine\n";
        let adb = FakeAdb::new(log, &["shell pidof"]);
        let (status, said, _dir) = smoke(&adb);
        assert_eq!(status, 1);
        assert_eq!(said[0], "PlayOut is not running after start");
        assert_eq!(said.len(), 4);

        // Still running (restarted), but the log has its crash.
        let adb = FakeAdb::new(log, &[]);
        let (status, said, _dir) = smoke(&adb);
        assert_eq!(status, 1);
        assert_eq!(said[0], "PlayOut crashed:");
        assert!(said[1].starts_with("E/AndroidRuntime: FATAL EXCEPTION: main\n"));
        assert!(said[1].ends_with("I/other: fine"));
    }

    #[test]
    fn another_app_s_crash_is_not_playout_s() {
        let mut log = String::from("E/AndroidRuntime: FATAL EXCEPTION: main\nE/AndroidRuntime: Process: com.other.app, PID: 2\n");
        log.push_str(&"I/other: noise\n".repeat(10));
        log.push_str("I/PlayOut: com.playout.app is fine\n");
        assert_eq!(crash_report(&log), None);
        assert_eq!(crash_report("I/PlayOut: fine\n"), None);
        let adb = FakeAdb::new(&log, &[]);
        assert_eq!(smoke(&adb).0, 0);
    }

    #[test]
    fn grep_after_writes_what_grep_writes() {
        let text = "a\nX 1\nb\nc\nd\nX 2\nX 3\ne\nf\ng\nh\nX 4";
        assert_eq!(
            grep_after(text, "X", 1),
            ["X 1", "b", "--", "X 2", "X 3", "e", "--", "X 4"]
        );
        assert_eq!(
            grep_after(text, "X", 0),
            ["X 1", "--", "X 2", "X 3", "--", "X 4"]
        );
        assert_eq!(
            grep_after(text, "X", 3),
            ["X 1", "b", "c", "d", "X 2", "X 3", "e", "f", "g", "--", "X 4"]
        );
        assert!(grep_after(text, "nope", 3).is_empty());
        // Only the last 200 of PlayOut's lines are kept.
        let many = "I/PlayOut: x\n".repeat(250);
        assert_eq!(playout_lines(&many).len(), 200);
        assert_eq!(first_apk(Path::new("/no/such/folder")), None);
    }
}
