#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HWND, WAIT_OBJECT_0,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    CreateMutexW, OpenProcess, QueryFullProcessImageNameW, WaitForSingleObject, INFINITE,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, GetWindowThreadProcessId, EVENT_SYSTEM_FOREGROUND, MSG, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS,
};

const STATS_DIR: &str = r"C:\Users\arnau\Desktop\Games\Stats";
const GAMES_ROOT: &str = r"D:\Games";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct GameStat {
    name: String,
    exe_path: String,
    playtime_secs: u64,
    launches: u64,
    last_played_unix: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct StatsDb {
    games: HashMap<String, GameStat>,
}

struct TrackerState {
    db: StatsDb,
    active_pids: HashSet<u32>,
    stats_dir: PathBuf,
}

static SHARED: std::sync::OnceLock<Arc<Mutex<TrackerState>>> = std::sync::OnceLock::new();

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn main() {
    unsafe {
        let mutex_name = to_wide_null("Local\\OpenDesktopDoors_GameStatsTracker");
        let _mutex = CreateMutexW(None, false, PCWSTR(mutex_name.as_ptr()));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return;
        }

        let stats_dir = PathBuf::from(STATS_DIR);
        let _ = fs::create_dir_all(&stats_dir);

        let mut db = load_stats(&stats_dir);
        seed_steam_stats(&mut db);
        save_all_outputs(&stats_dir, &db);

        let state = Arc::new(Mutex::new(TrackerState {
            db,
            active_pids: HashSet::new(),
            stats_dir,
        }));
        let _ = SHARED.set(state);

        let _hinst = GetModuleHandleW(None).unwrap_or_default();
        let hook: HWINEVENTHOOK = SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(on_foreground),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {}

        if !hook.is_invalid() {
            let _ = UnhookWinEvent(hook);
        }
    }
}

unsafe extern "system" fn on_foreground(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _id_event_thread: u32,
    _time: u32,
) {
    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid == 0 {
        return;
    }

    let Some(shared) = SHARED.get() else {
        return;
    };
    {
        let guard = shared.lock().unwrap();
        if guard.active_pids.contains(&pid) {
            return;
        }
    }

    let Some(exe_path) = query_process_exe(pid) else {
        return;
    };

    let Some(game_name) = classify_game_exe(&exe_path) else {
        return;
    };

    let Ok(proc_handle) = OpenProcess(
        PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
        false,
        pid,
    ) else {
        return;
    };

    let key = exe_path.to_string_lossy().to_lowercase();
    let now = now_unix();
    {
        let mut guard = shared.lock().unwrap();
        if !guard.active_pids.insert(pid) {
            let _ = CloseHandle(proc_handle);
            return;
        }
        let entry = guard
            .db
            .games
            .entry(key.clone())
            .or_insert_with(|| GameStat {
                name: game_name.clone(),
                exe_path: exe_path.to_string_lossy().into_owned(),
                playtime_secs: 0,
                launches: 0,
                last_played_unix: 0,
            });
        entry.launches += 1;
        entry.last_played_unix = now;
        save_all_outputs(&guard.stats_dir, &guard.db);
    }

    let handle_raw = proc_handle.0 as isize;
    let state_arc = Arc::clone(shared);
    std::thread::spawn(move || {
        let started = Instant::now();
        let h = windows::Win32::Foundation::HANDLE(handle_raw as *mut _);
        let wait = WaitForSingleObject(h, INFINITE);
        let _ = CloseHandle(h);
        let elapsed = if wait == WAIT_OBJECT_0 {
            started.elapsed().as_secs()
        } else {
            0
        };

        let mut guard = state_arc.lock().unwrap();
        guard.active_pids.remove(&pid);
        if elapsed > 0 {
            if let Some(g) = guard.db.games.get_mut(&key) {
                g.playtime_secs += elapsed;
                g.last_played_unix = now_unix();
            }
            save_all_outputs(&guard.stats_dir, &guard.db);
        }
    });
}

unsafe fn query_process_exe(pid: u32) -> Option<PathBuf> {
    let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
    let mut buf = [0u16; 512];
    let mut len = buf.len() as u32;
    let ok = QueryFullProcessImageNameW(
        handle,
        PROCESS_NAME_WIN32,
        PWSTR(buf.as_mut_ptr()),
        &mut len,
    )
    .is_ok();
    let _ = CloseHandle(handle);
    if !ok || len == 0 {
        return None;
    }
    Some(PathBuf::from(String::from_utf16_lossy(
        &buf[..len as usize],
    )))
}

fn classify_game_exe(exe: &Path) -> Option<String> {
    let full = exe.to_string_lossy();
    let lower = full.to_ascii_lowercase();
    let fname = exe.file_name()?.to_string_lossy().to_ascii_lowercase();

    // Ignore crash handlers / installers / launchers
    for ignored in [
        "unins",
        "crashhandler",
        "crashreport",
        "dxwebsetup",
        "vcredist",
        "vc_redist",
        "epicgameslauncher",
        "steam.exe",
        "steamwebhelper",
        "riotclient",
    ] {
        if fname.contains(ignored) {
            return None;
        }
    }

    // 1. Inside D:\Games\<FolderName>\...
    let root_lower = GAMES_ROOT.to_ascii_lowercase();
    if lower.starts_with(&(root_lower.clone() + "\\")) {
        let rest = &full[GAMES_ROOT.len() + 1..];
        let folder = rest.split('\\').next().unwrap_or("");
        if !folder.is_empty() {
            return Some(clean_name(folder));
        }
    }

    // 2. Inside any Steam\steamapps\common\<GameFolder>\...
    if let Some(pos) = lower.find("\\steamapps\\common\\") {
        let after = &full[pos + "\\steamapps\\common\\".len()..];
        let folder = after.split('\\').next().unwrap_or("");
        if !folder.is_empty() {
            return Some(folder.to_string());
        }
    }

    None
}

fn clean_name(raw: &str) -> String {
    let mut s = raw.to_string();
    for (o, c) in [('[', ']'), ('(', ')')] {
        while let Some(start) = s.find(o) {
            if let Some(end) = s[start..].find(c) {
                s.replace_range(start..=start + end, " ");
            } else {
                break;
            }
        }
    }
    for marker in [
        "-SteamRIP.com",
        "SteamRIP.com",
        "SteamRIP",
        "_ElEnemigos",
        "ElEnemigos",
        ".Build.",
    ] {
        if let Some(idx) = s.to_ascii_lowercase().find(&marker.to_ascii_lowercase()) {
            s.truncate(idx);
        }
    }
    if let Some(idx) = s.rfind("_b") {
        if s[idx + 2..].chars().all(|c| c.is_ascii_digit()) && s.len() > idx + 2 {
            s.truncate(idx);
        }
    }
    let res = s
        .replace(['.', '_', '-'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if res.is_empty() {
        raw.to_string()
    } else {
        res
    }
}

fn seed_steam_stats(_db: &mut StatsDb) {
    // Kept lightweight: tracks sessions live from now on without heavy VDF parsing.
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn load_stats(dir: &Path) -> StatsDb {
    let p = dir.join("stats.json");
    fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_all_outputs(dir: &Path, db: &StatsDb) {
    let _ = fs::create_dir_all(dir);
    if let Ok(json) = serde_json::to_string_pretty(db) {
        let _ = fs::write(dir.join("stats.json"), json);
    }

    let mut list: Vec<&GameStat> = db.games.values().collect();
    list.sort_by(|a, b| {
        b.playtime_secs
            .cmp(&a.playtime_secs)
            .then_with(|| a.name.cmp(&b.name))
    });

    let total_secs: u64 = list.iter().map(|g| g.playtime_secs).sum();
    let total_hrs = total_secs as f64 / 3600.0;

    let mut txt = format!(
        "=== ESTADÍSTICAS DE JUEGOS ===\r\nTiempo total registrado: {:.1} h\r\nJuegos registrados: {}\r\n\r\n",
        total_hrs,
        list.len()
    );
    for g in &list {
        let t = if g.playtime_secs < 3600 {
            format!("{} min", g.playtime_secs / 60)
        } else {
            format!("{:.1} h", g.playtime_secs as f64 / 3600.0)
        };
        txt.push_str(&format!(
            "- {:<38} | {:>8} | {} sesiones\r\n",
            g.name, t, g.launches
        ));
    }
    let _ = fs::write(dir.join("Stats.txt"), txt);
}
