use std::sync::atomic::{AtomicU32, Ordering};

use super::exclusions::{
    is_packaged_app_path, process_tree, trim_exclusion, trim_scope, trim_targets, TrimContext,
    TrimReason, MAX_TRIM_PIDS,
};
use super::names::{
    normalize_image, ANTI_CHEAT_NAMES, CRITICAL_NAMES, HARD_NEVER_NAMES, SECURITY_NAMES,
    STREAMING_NAMES,
};
use super::trim_cs::{trim_c_sharp_members, TRIM_CS_MAX_PIDS};
use crate::launcher::process_monitor::ProcessInfo;
use crate::overlay::overlay_logic::ANTI_CHEAT;

const OWN: u32 = 9000;
const PARENT: u32 = 8000;
const GAME: u32 = 5000;
const WINDOWS: &str = "C:\\Windows";

static NEXT_PID: AtomicU32 = AtomicU32::new(20_000);

/// `name.replace(/\.exe$/i, '')`.
fn without_exe(name: &str) -> &str {
    let cut = name.len().saturating_sub(4);
    if name.is_char_boundary(cut) && name[cut..].eq_ignore_ascii_case(".exe") {
        &name[..cut]
    } else {
        name
    }
}

fn proc(name: &str) -> ProcessInfo {
    ProcessInfo {
        pid: NEXT_PID.fetch_add(4, Ordering::SeqCst) + 4,
        parent_pid: Some(700),
        name: name.to_string(),
        path: Some(format!(
            "C:\\Program Files\\{}\\{}",
            without_exe(name),
            name
        )),
        session_id: 1,
        created_at: None,
    }
}

fn with_pid(name: &str, pid: u32) -> ProcessInfo {
    ProcessInfo { pid, ..proc(name) }
}

fn with_path(name: &str, path: &str) -> ProcessInfo {
    ProcessInfo {
        path: Some(path.to_string()),
        ..proc(name)
    }
}

fn no_path(name: &str) -> ProcessInfo {
    ProcessInfo {
        path: None,
        ..proc(name)
    }
}

fn ctx() -> TrimContext {
    TrimContext {
        own_pid: OWN,
        own_parent_pid: PARENT,
        own_names: vec!["PlayOut.exe".to_string(), "electron".to_string()],
        game_running: false,
        game_pids: Vec::new(),
        game_dir: None,
        foreground_pid: None,
        windows_dir: WINDOWS.to_string(),
    }
}

/// The reason one process is left alone, among `others`.
fn why_among(p: &ProcessInfo, c: &TrimContext, others: &[ProcessInfo]) -> Option<TrimReason> {
    let mut list = vec![p.clone()];
    list.extend(others.iter().cloned());
    trim_exclusion(p, &trim_scope(&list, c))
}

fn why_in(p: &ProcessInfo, c: &TrimContext) -> Option<TrimReason> {
    why_among(p, c, &[])
}

fn why(p: &ProcessInfo) -> Option<TrimReason> {
    why_in(p, &ctx())
}

// trimExclusion

#[test]
fn lets_an_ordinary_background_program_through() {
    assert_eq!(why(&proc("Discord.exe")), None);
    assert_eq!(why(&no_path("chrome.exe")), None);
}

#[test]
fn never_trims_pids_up_to_4_or_a_process_without_a_name() {
    assert_eq!(
        why(&ProcessInfo {
            pid: 4,
            path: None,
            ..proc("System")
        }),
        Some(TrimReason::System)
    );
    assert_eq!(why(&with_pid("x.exe", 0)), Some(TrimReason::System));
    assert_eq!(why(&no_path("")), Some(TrimReason::System));
}

#[test]
fn never_trims_playout_its_process_its_parent_its_whole_process_tree_and_anything_with_its_name() {
    assert_eq!(
        why(&with_pid("PlayOut.exe", OWN)),
        Some(TrimReason::Playout)
    );
    assert_eq!(
        why(&ProcessInfo {
            pid: PARENT,
            ..with_path("cmd.exe", "D:\\dev\\cmd.exe")
        }),
        Some(TrimReason::Playout)
    );
    // A renderer, and a PowerShell worker under a helper process (grandchild).
    let renderer = ProcessInfo {
        parent_pid: Some(OWN),
        ..proc("whatever.exe")
    };
    let worker = ProcessInfo {
        parent_pid: Some(renderer.pid),
        ..with_path("powershell.exe", "D:\\ps\\powershell.exe")
    };
    assert_eq!(
        why_among(&worker, &ctx(), &[renderer]),
        Some(TrimReason::Playout)
    );
    // The same image started some other way (a second instance), and a development run.
    assert_eq!(why(&proc("playout.exe")), Some(TrimReason::Playout));
    assert_eq!(why(&proc("electron.exe")), Some(TrimReason::Playout));
}

#[test]
fn never_trims_the_running_game_its_process_tree_and_everything_in_its_install_folder() {
    let c = TrimContext {
        game_running: true,
        game_pids: vec![GAME],
        game_dir: Some("D:\\Games\\Halo".to_string()),
        ..ctx()
    };
    let game = ProcessInfo {
        pid: GAME,
        ..with_path("halo.exe", "D:\\Games\\Halo\\halo.exe")
    };
    let child = ProcessInfo {
        parent_pid: Some(GAME),
        ..with_path("crashreporter.exe", "C:\\Temp\\crashreporter.exe")
    };
    let sibling = with_path("server.exe", "D:\\Games\\Halo\\bin\\server.exe");
    assert_eq!(why_in(&game, &c), Some(TrimReason::Game));
    assert_eq!(
        why_among(&child, &c, &[game.clone()]),
        Some(TrimReason::Game)
    );
    assert_eq!(why_in(&sibling, &c), Some(TrimReason::Game));
    // 'D:\Games\Halo 2' is not inside 'D:\Games\Halo'.
    assert_eq!(
        why_in(&with_path("other.exe", "D:\\Games\\Halo 2\\other.exe"), &c),
        None
    );
}

#[test]
fn leaves_a_process_without_a_known_path_alone_while_the_games_folder_would_decide_about_it() {
    // PlayOut's window is in front; the game's child was started by a launcher stub that has already exited, and
    // its path could not be read (the list is read without administrator rights).
    let c = TrimContext {
        game_running: true,
        game_pids: vec![GAME],
        game_dir: Some("D:\\Games\\Halo".to_string()),
        foreground_pid: Some(OWN),
        ..ctx()
    };
    let game = ProcessInfo {
        pid: GAME,
        ..with_path("halo.exe", "D:\\Games\\Halo\\halo.exe")
    };
    let orphan = ProcessInfo {
        parent_pid: Some(31_337),
        ..no_path("halo-win64-shipping.exe")
    };
    let discord = proc("Discord.exe");
    let own = with_pid("PlayOut.exe", OWN);
    assert_eq!(
        why_among(&orphan, &c, &[game.clone()]),
        Some(TrimReason::Game)
    );
    assert_eq!(
        trim_targets(&[own, game, orphan, discord.clone()], &c).pids,
        vec![discord.pid]
    );
    // A known path outside the folder decides as before; without a game folder the path decides nothing.
    assert_eq!(
        why_in(&with_path("other.exe", "E:\\Apps\\other.exe"), &c),
        None
    );
    assert_eq!(
        why_in(
            &no_path("halo-win64-shipping.exe"),
            &TrimContext {
                game_running: true,
                ..ctx()
            }
        ),
        None
    );
    // The named reasons still win over "unknown".
    assert_eq!(
        why_in(&no_path("MsMpEng.exe"), &c),
        Some(TrimReason::Security)
    );
}

#[test]
fn leaves_the_store_clients_and_overlay_tools_alone_while_a_game_runs_not_otherwise() {
    let running = TrimContext {
        game_running: true,
        game_pids: vec![GAME],
        ..ctx()
    };
    for name in [
        "steam.exe",
        "steamwebhelper.exe",
        "EpicGamesLauncher.exe",
        "RTSS.exe",
    ] {
        let reason = why_in(&proc(name), &running);
        assert!(
            matches!(
                reason,
                Some(TrimReason::Launcher) | Some(TrimReason::Windows)
            ),
            "{name}: {reason:?}"
        );
    }
    assert_eq!(
        why_in(&proc("GalaxyClient.exe"), &running),
        Some(TrimReason::Launcher)
    );
    assert_eq!(why(&proc("GalaxyClient.exe")), None);
}

#[test]
fn never_trims_an_emulator_started_by_playout_or_not() {
    for name in [
        "retroarch.exe",
        "rpcs3.exe",
        "pcsx2-qtx64-avx2.exe",
        "Dolphin.exe",
        "Ryujinx.exe",
    ] {
        assert_eq!(why(&proc(name)), Some(TrimReason::Emulator), "{name}");
    }
}

#[test]
fn never_trims_the_program_in_front_its_window_process_its_children_and_its_other_processes() {
    let browser = proc("chrome.exe");
    let tab = proc("chrome.exe");
    let child = ProcessInfo {
        parent_pid: Some(browser.pid),
        ..proc("helper.exe")
    };
    let c = TrimContext {
        foreground_pid: Some(browser.pid),
        ..ctx()
    };
    assert_eq!(why_in(&browser, &c), Some(TrimReason::Foreground));
    assert_eq!(
        why_among(&child, &c, &[browser.clone()]),
        Some(TrimReason::Foreground)
    );
    assert_eq!(
        why_among(&tab, &c, &[browser.clone()]),
        Some(TrimReason::Foreground)
    );
    assert_eq!(why_among(&proc("Discord.exe"), &c, &[browser]), None);
}

#[test]
fn never_trims_a_store_app_while_a_store_apps_window_is_in_front_it_belongs_to_applicationframehost(
) {
    let frame = ProcessInfo {
        parent_pid: Some(800),
        ..with_path(
            "ApplicationFrameHost.exe",
            "C:\\Windows\\System32\\ApplicationFrameHost.exe",
        )
    };
    let store = ProcessInfo {
        parent_pid: Some(800),
        ..with_path(
            "Minecraft.Windows.exe",
            "C:\\Program Files\\WindowsApps\\Microsoft.MinecraftUWP_1.21_x64__8wekyb3d8bbwe\\Minecraft.Windows.exe",
        )
    };
    let other = ProcessInfo {
        parent_pid: Some(800),
        ..with_path(
            "Spotify.exe",
            "D:\\WindowsApps\\SpotifyAB.SpotifyMusic_1.2_x64__zpdnekdrzrea0\\Spotify.exe",
        )
    };
    let discord = proc("Discord.exe");
    let all = vec![frame.clone(), store.clone(), other.clone(), discord.clone()];
    let c = TrimContext {
        foreground_pid: Some(frame.pid),
        ..ctx()
    };
    // The app's own process is neither the window's process nor below it: it is known by its folder only.
    assert_eq!(why_among(&store, &c, &all), Some(TrimReason::Foreground));
    assert_eq!(why_among(&other, &c, &all), Some(TrimReason::Foreground));
    assert_eq!(why_among(&discord, &c, &all), None);
    assert_eq!(trim_targets(&all, &c).pids, vec![discord.pid]);
    // A process whose path could not be read may be the Store app in front: by its name alone it is not known.
    let unreadable = ProcessInfo {
        parent_pid: Some(800),
        ..no_path("Forza.exe")
    };
    assert_eq!(
        why_among(&unreadable, &c, &all),
        Some(TrimReason::Foreground)
    );
    let back = TrimContext {
        foreground_pid: Some(discord.pid),
        ..ctx()
    };
    assert_eq!(why_among(&unreadable, &back, &all), None);
    // With an ordinary program in front a Store app in the background is trimmed like any other.
    assert_eq!(why_among(&store, &back, &all), None);
    assert!(is_packaged_app_path(Some(
        "C:/Program Files/WindowsApps/x/y.exe"
    )));
    assert!(!is_packaged_app_path(Some(
        "C:\\Program Files\\WindowsAppsExtra\\y.exe"
    )));
    assert!(!is_packaged_app_path(None));
}

#[test]
fn never_trims_windows_critical_processes_by_name_alone() {
    for name in [
        "System",
        "Registry",
        "Memory Compression",
        "smss.exe",
        "csrss.exe",
        "wininit.exe",
        "winlogon.exe",
        "services.exe",
        "lsass.exe",
        "dwm.exe",
        "fontdrvhost.exe",
        "audiodg.exe",
        "sihost.exe",
        "ctfmon.exe",
        "svchost.exe",
    ] {
        assert_eq!(
            why(&ProcessInfo {
                session_id: 0,
                ..no_path(name)
            }),
            Some(TrimReason::System),
            "{name}"
        );
    }
}

#[test]
fn never_trims_anything_in_windows_folder_the_shells_hosts_or_what_a_session_never_closes() {
    assert_eq!(
        why(&with_path(
            "notepad.exe",
            "C:\\Windows\\System32\\notepad.exe"
        )),
        Some(TrimReason::Windows)
    );
    assert_eq!(why(&no_path("SearchHost.exe")), Some(TrimReason::Windows));
    assert_eq!(
        why(&no_path("RuntimeBroker.exe")),
        Some(TrimReason::Windows)
    );
    assert_eq!(why(&with_path("app.exe", "C:\\WindowsApps\\app.exe")), None);
}

#[test]
fn never_trims_security_software() {
    for name in [
        "MsMpEng.exe",
        "NisSrv.exe",
        "SecurityHealthService.exe",
        "MpDefenderCoreService.exe",
        "SenseNdr.exe",
        "SenseCncProxy.exe",
    ] {
        assert_eq!(why(&no_path(name)), Some(TrimReason::Security), "{name}");
    }
}

#[test]
fn never_trims_an_anti_cheat_service_every_name_of_the_overlays_anti_cheat_list() {
    assert!(ANTI_CHEAT.len() > 5);
    for name in ANTI_CHEAT.iter() {
        assert_eq!(why(&proc(name)), Some(TrimReason::AntiCheat), "{name}");
    }
    let expected: Vec<String> = ANTI_CHEAT
        .iter()
        .map(|name| normalize_image(name))
        .collect();
    assert_eq!(*ANTI_CHEAT_NAMES, expected);
}

#[test]
fn never_trims_sunshine_or_moonlight() {
    assert_eq!(why(&proc("sunshine.exe")), Some(TrimReason::Streaming));
    assert_eq!(why(&proc("Moonlight.exe")), Some(TrimReason::Streaming));
}

#[test]
fn lets_explorer_exe_through_only_while_the_running_game_is_in_front() {
    let explorer = with_path("explorer.exe", "C:\\Windows\\explorer.exe");
    let game = ProcessInfo {
        pid: GAME,
        ..with_path("halo.exe", "D:\\Games\\Halo\\halo.exe")
    };
    let game_window = ProcessInfo {
        parent_pid: Some(GAME),
        ..proc("halo-render.exe")
    };
    let running = TrimContext {
        game_running: true,
        game_pids: vec![GAME],
        ..ctx()
    };
    let front = |pid: u32| TrimContext {
        foreground_pid: Some(pid),
        ..running.clone()
    };
    let games = [game.clone()];
    // No game; a game in the background (PlayOut, the desktop or nothing known in front).
    assert_eq!(why(&explorer), Some(TrimReason::Windows));
    assert_eq!(
        why_among(&explorer, &running, &games),
        Some(TrimReason::Windows)
    );
    assert_eq!(
        why_among(&explorer, &front(OWN), &games),
        Some(TrimReason::Windows)
    );
    assert_eq!(
        why_among(&explorer, &front(explorer.pid), &games),
        Some(TrimReason::Foreground)
    );
    // The game (or a process of its tree, or one in its folder) owns the window in front.
    assert_eq!(why_among(&explorer, &front(GAME), &games), None);
    assert_eq!(
        why_among(
            &explorer,
            &front(game_window.pid),
            &[game.clone(), game_window.clone()]
        ),
        None
    );
    let in_dir = with_path("launcher.exe", "D:\\Games\\Halo\\launcher.exe");
    assert_eq!(
        why_among(
            &explorer,
            &TrimContext {
                game_pids: Vec::new(),
                game_dir: Some("D:\\Games\\Halo".to_string()),
                foreground_pid: Some(in_dir.pid),
                ..running.clone()
            },
            &[in_dir.clone()]
        ),
        None
    );
    // A game window in front without a session is just the foreground program: explorer stays.
    assert_eq!(
        why_among(
            &explorer,
            &TrimContext {
                foreground_pid: Some(GAME),
                ..ctx()
            },
            &games
        ),
        Some(TrimReason::Windows)
    );
}

// processTree

#[test]
fn follows_parent_pids_from_the_roots_and_ignores_cycles_and_pids_up_to_4() {
    let node = |name: &str, pid: u32, parent_pid: u32| ProcessInfo {
        pid,
        parent_pid: Some(parent_pid),
        ..proc(name)
    };
    let list = vec![
        node("a", 100, 4),
        node("b", 104, 100),
        node("c", 108, 104),
        node("d", 112, 112),
        node("e", 116, 120),
        node("f", 120, 116),
    ];
    let sorted = |roots: Vec<u32>| {
        let mut pids: Vec<u32> = process_tree(&list, roots).into_iter().collect();
        pids.sort_unstable();
        pids
    };
    assert_eq!(sorted(vec![100]), vec![100, 104, 108]);
    assert_eq!(sorted(vec![116]), vec![116, 120]);
    assert_eq!(process_tree(&list, [4, 0]).len(), 0);
}

// trimTargets

#[test]
fn lists_what_may_be_trimmed_and_counts_the_rest_by_reason() {
    let game = ProcessInfo {
        pid: GAME,
        ..with_path("halo.exe", "D:\\Games\\Halo\\halo.exe")
    };
    let discord = proc("Discord.exe");
    let browser = proc("chrome.exe");
    let explorer = with_path("explorer.exe", "C:\\Windows\\explorer.exe");
    let list = vec![
        ProcessInfo {
            pid: 4,
            path: None,
            ..proc("System")
        },
        with_pid("PlayOut.exe", OWN),
        game,
        proc("steam.exe"),
        no_path("MsMpEng.exe"),
        ProcessInfo {
            session_id: 0,
            ..with_path("svchost.exe", "C:\\Windows\\System32\\svchost.exe")
        },
        explorer.clone(),
        discord.clone(),
        browser.clone(),
        discord.clone(),
    ];
    let background = trim_targets(
        &list,
        &TrimContext {
            game_running: true,
            game_pids: vec![GAME],
            ..ctx()
        },
    );
    assert_eq!(background.pids, vec![discord.pid, browser.pid]);
    assert!(!background.shell);
    assert_eq!(background.skipped, 7);
    assert_eq!(background.excluded.get(&TrimReason::Playout), Some(&1));
    assert_eq!(background.excluded.get(&TrimReason::Game), Some(&1));
    assert_eq!(background.excluded.get(&TrimReason::Security), Some(&1));
    assert_eq!(background.excluded.get(&TrimReason::System), Some(&2));

    let in_front = trim_targets(
        &list,
        &TrimContext {
            game_running: true,
            game_pids: vec![GAME],
            foreground_pid: Some(GAME),
            ..ctx()
        },
    );
    assert_eq!(in_front.pids, vec![explorer.pid, discord.pid, browser.pid]);
    assert!(in_front.shell);
}

#[test]
fn never_names_more_pids_than_both_tiers_take() {
    let many: Vec<ProcessInfo> = (0..MAX_TRIM_PIDS + 30)
        .map(|i| with_pid(&format!("app{i}.exe"), 40_000 + i as u32 * 4))
        .collect();
    let t = trim_targets(&many, &ctx());
    assert_eq!(t.pids.len(), MAX_TRIM_PIDS);
    assert_eq!(t.skipped, 30);
    assert_eq!(MAX_TRIM_PIDS, TRIM_CS_MAX_PIDS as usize);
}

// the C# both tiers compile

#[test]
fn refuses_the_same_critical_security_anti_cheat_and_streaming_names_again() {
    let cs = trim_c_sharp_members().to_string();
    let names = CRITICAL_NAMES
        .iter()
        .chain(SECURITY_NAMES)
        .map(|name| name.to_string())
        .chain(ANTI_CHEAT_NAMES.iter().cloned())
        .chain(STREAMING_NAMES.iter().map(|name| name.to_string()));
    for name in names {
        assert!(HARD_NEVER_NAMES.contains(&name), "{name}");
        assert!(cs.contains(&format!("\"{name}\"")), "{name}");
    }
    assert!(cs.contains("new string[] { \"sense\" }"));
    // explorer is decided per pass (the shell flag), so it is not in the fixed list.
    assert!(!HARD_NEVER_NAMES.iter().any(|name| name == "explorer"));
    assert!(cs.contains(&format!("MaxPids = {TRIM_CS_MAX_PIDS};")));
}

#[test]
fn only_trims_working_sets_no_system_wide_or_lasting_call() {
    let cs = trim_c_sharp_members().to_string();
    assert!(cs.contains("K32EmptyWorkingSet"));
    // Every opened process is checked by its creation time before anything else is done with it.
    assert!(cs.contains("GetProcessTimes"));
    let check = cs
        .find("if (TooNew(CreatedMs(h), createdBeforeMs))")
        .expect("the creation-time check");
    assert!(check > 0);
    assert!(check < cs.find("K32EmptyWorkingSet(h)").expect("the trim call"));
    for never in [
        "SetSystemFileCacheSize",
        "NtSuspendProcess",
        "TerminateProcess",
        "SetProcessWorkingSetSize",
        "Registry",
        "ServiceController",
    ] {
        assert!(!cs.contains(never), "{never}");
    }
    // Plain ASCII: it is embedded in helper.ps1, which PowerShell 5.1 reads in the ANSI code page.
    let odd: Vec<char> = cs.chars().filter(|c| *c as u32 > 0x7e).collect();
    assert_eq!(odd, Vec::<char>::new());
    // No line may end the here-string it is compiled from.
    let ends: Vec<&str> = cs.split('\n').filter(|l| l.starts_with("'@")).collect();
    assert_eq!(ends, Vec::<&str>::new());
}
