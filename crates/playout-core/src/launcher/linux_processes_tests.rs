use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use indexmap::IndexMap;
use regex::Regex;

use super::linux_processes::{
    create_linux_process_io, list_linux_processes, parse_proc_stat, wine_path_to_linux,
    LinuxProcSource, ProcStat,
};
use super::process_monitor::{
    find_under_dir, parse_cim_rows, parse_tasklist_csv, ProcessMonitorIo,
};

#[derive(Clone, Default)]
struct FakeProc {
    stat: String,
    comm: String,
    exe: Option<String>,
    cmdline: Option<String>,
}

struct FakeSource {
    procs: IndexMap<i64, FakeProc>,
}

static PROC_FILE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/proc/(\d+)/(stat|comm|cmdline)$").expect("static regex"));
static PROC_EXE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/proc/(\d+)/exe$").expect("static regex"));

#[async_trait]
impl LinuxProcSource for FakeSource {
    async fn read_dir(&self, path: &str) -> Vec<String> {
        if path != "/proc" {
            return Vec::new();
        }
        let mut names: Vec<String> = self.procs.keys().map(|pid| pid.to_string()).collect();
        names.push("cpuinfo".to_string());
        names.push("self".to_string());
        names
    }

    async fn read_text(&self, path: &str) -> Option<String> {
        if path == "/proc/stat" {
            return Some("cpu 1 2 3\nbtime 1700000000\n".to_string());
        }
        let m = PROC_FILE.captures(path)?;
        let p = self.procs.get(&m[1].parse::<i64>().ok()?)?;
        Some(match &m[2] {
            "stat" => p.stat.clone(),
            "comm" => p.comm.clone(),
            _ => p.cmdline.clone().unwrap_or_default(),
        })
    }

    async fn read_link(&self, path: &str) -> Option<String> {
        let m = PROC_EXE.captures(path)?;
        self.procs.get(&m[1].parse::<i64>().ok()?)?.exe.clone()
    }
}

fn source(procs: IndexMap<i64, FakeProc>) -> Arc<dyn LinuxProcSource> {
    Arc::new(FakeSource { procs })
}

/// A stat line: pid (comm) state ppid … with starttime as the 22nd field.
fn stat(pid: i64, comm: &str, ppid: i64, start: i64) -> String {
    format!(
        "{pid} ({comm}) S {ppid} {} {start} 0 0",
        ["0"; 17].join(" ")
    )
}

fn procs() -> IndexMap<i64, FakeProc> {
    let mut procs = IndexMap::new();
    procs.insert(
        100,
        FakeProc {
            stat: stat(100, "retroarch", 1, 500),
            comm: "retroarch".to_string(),
            exe: Some("/usr/bin/retroarch".to_string()),
            cmdline: None,
        },
    );
    procs.insert(
        200,
        FakeProc {
            stat: stat(200, "Foo.exe", 150, 600),
            comm: "Foo.exe".to_string(),
            exe: Some(
                "/home/me/.steam/steam/steamapps/common/Proton 9.0/files/bin/wine64-preloader"
                    .to_string(),
            ),
            cmdline: Some("Z:\\home\\me\\Games\\Foo\\bin\\Foo.exe\0-fullscreen\0".to_string()),
        },
    );
    procs.insert(
        300,
        FakeProc {
            stat: stat(300, "kworker/0:1", 2, 5),
            comm: "kworker/0:1".to_string(),
            exe: None,
            cmdline: None,
        },
    );
    procs
}

// parseProcStat

#[test]
fn reads_the_parent_and_start_time_past_a_name_with_spaces_and_parentheses() {
    assert_eq!(
        parse_proc_stat(&stat(42, "Web Content (x)", 7, 12345)),
        Some(ProcStat {
            ppid: 7,
            start_ticks: 12345.0
        })
    );
    assert_eq!(parse_proc_stat("garbage"), None);
}

// winePathToLinux

#[test]
fn maps_drive_z_to_the_root_and_nothing_else() {
    assert_eq!(
        wine_path_to_linux("Z:\\home\\me\\Games\\Foo\\Foo.exe").as_deref(),
        Some("/home/me/Games/Foo/Foo.exe")
    );
    assert_eq!(
        wine_path_to_linux("C:\\windows\\system32\\services.exe"),
        None
    );
}

// listLinuxProcesses

#[tokio::test]
async fn names_a_wine_process_after_its_program_and_maps_its_path_back_to_linux() {
    let rows = parse_cim_rows(&list_linux_processes(Some(source(procs()))).await);
    let game = rows
        .iter()
        .find(|r| r.pid == 200)
        .expect("the game's process");
    assert_eq!(game.name, "Foo.exe");
    assert_eq!(game.path.as_deref(), Some("/home/me/Games/Foo/bin/Foo.exe"));
    assert_eq!(game.parent_pid, Some(150));
    assert_eq!(game.created_at, Some(1_700_000_000_000 + 6000));
    // "Is a process running from the install folder" therefore works for Proton games.
    assert_eq!(
        find_under_dir(&rows, "/home/me/Games/Foo")
            .iter()
            .map(|p| p.pid)
            .collect::<Vec<_>>(),
        vec![200]
    );
}

#[tokio::test]
async fn keeps_native_processes_as_they_are_and_kernel_threads_without_a_path() {
    let rows = parse_cim_rows(&list_linux_processes(Some(source(procs()))).await);
    let native = rows
        .iter()
        .find(|r| r.pid == 100)
        .expect("the native process");
    assert_eq!(native.name, "retroarch");
    assert_eq!(native.path.as_deref(), Some("/usr/bin/retroarch"));
    assert_eq!(native.session_id, 1);
    let kernel = rows
        .iter()
        .find(|r| r.pid == 300)
        .expect("the kernel thread");
    assert_eq!(kernel.name, "kworker/0:1");
    assert_eq!(kernel.path, None);
}

#[tokio::test]
async fn answers_the_names_only_fallback_in_the_format_its_parser_reads() {
    let text = create_linux_process_io(Some(source(procs())))
        .run_tasklist()
        .await
        .expect("the names-only list");
    let mut names: Vec<String> = parse_tasklist_csv(&text)
        .into_iter()
        .map(|p| p.name)
        .collect();
    names.sort();
    assert_eq!(names, vec!["Foo.exe", "kworker/0:1", "retroarch"]);
}
