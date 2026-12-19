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
        "\u{FEFF}=== ESTADÍSTICAS DE JUEGOS ===\r\nTiempo total registrado: {:.1} h\r\nJuegos registrados: {}\r\n\r\n",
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

    if let Ok(raw_json) = serde_json::to_string(db) {
        let safe_json = raw_json.replace("</", "<\\/");
        let html = build_stats_html(&safe_json, now_unix());
        let _ = fs::write(dir.join("Stats.html"), html);
    }
}

fn build_stats_html(stats_json: &str, generated_unix: i64) -> String {
    STATS_HTML_TEMPLATE
        .replace("__STATS_DATA__", stats_json)
        .replace("__GENERATED_UNIX__", &generated_unix.to_string())
}

const STATS_HTML_TEMPLATE: &str = r##"<!DOCTYPE html>
<html lang="es">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>Estadísticas de Juegos</title>
<style>
  :root {
    --bg-deep: #1a0b0e;
    --bg-main: #241014;
    --bg-card: rgba(54, 24, 30, 0.72);
    --bg-row: rgba(34, 15, 19, 0.85);
    --bg-row-hover: rgba(66, 29, 36, 0.92);
    --rim: rgba(255, 220, 220, 0.12);
    --coral: #e85454;
    --coral-dark: #9a3248;
    --yellow: #fff1a8;
    --lavender: #8c72ff;
    --text: #faf3f3;
    --muted: rgba(226, 192, 196, 0.72);
    --radius: 20px;
  }
  * { box-sizing: border-box; margin: 0; padding: 0; }
  body {
    min-height: 100vh;
    font-family: "Segoe UI Variable Text", "Segoe UI", system-ui, -apple-system, sans-serif;
    color: var(--text);
    background:
      radial-gradient(circle at 12% 10%, rgba(232, 84, 84, 0.24), transparent 38%),
      radial-gradient(circle at 88% 82%, rgba(140, 114, 255, 0.16), transparent 42%),
      linear-gradient(155deg, #1b0c0f 0%, #2b1318 52%, #1d0d11 100%);
    padding: 32px 24px 48px;
  }
  .wrap { max-width: 1040px; margin: 0 auto; display: flex; flex-direction: column; gap: 20px; }

  header {
    display: flex; align-items: center; justify-content: space-between; gap: 16px; flex-wrap: wrap;
  }
  .brand { display: flex; align-items: center; gap: 14px; }
  .logo {
    width: 44px; height: 44px; border-radius: 14px;
    background: linear-gradient(135deg, #f05f5f, #b93848);
    display: grid; place-items: center; font-size: 18px; color: #fff;
    box-shadow: 0 8px 24px rgba(232, 84, 84, 0.35);
  }
  h1 { font-size: 22px; font-weight: 700; letter-spacing: -0.02em; }
  .subtitle { font-size: 13px; color: var(--muted); margin-top: 2px; }
  .header-actions { display: flex; align-items: center; gap: 10px; }
  .pill-btn {
    border: 1px solid var(--rim); background: rgba(34, 15, 19, 0.78); color: var(--muted);
    padding: 8px 14px; border-radius: 999px; font-size: 12px; font-weight: 600;
    cursor: pointer; transition: 0.18s ease;
  }
  .pill-btn:hover { background: rgba(232, 84, 84, 0.18); color: var(--text); border-color: rgba(232,84,84,0.45); }
  .pill-btn.active { background: var(--coral); color: #fff; border-color: transparent; }

  .top-grid {
    display: grid; grid-template-columns: 310px 1fr; gap: 20px;
  }
  @media (max-width: 820px) { .top-grid { grid-template-columns: 1fr; } }

  .card {
    background: var(--bg-card); border: 1px solid var(--rim); border-radius: var(--radius);
    backdrop-filter: blur(18px); padding: 22px;
    box-shadow: 0 18px 40px rgba(0, 0, 0, 0.28);
  }

  /* Total Hours Ring Card */
  .ring-card { display: flex; flex-direction: column; align-items: center; justify-content: center; gap: 16px; }
  .ring-wrap { position: relative; width: 184px; height: 184px; display: grid; place-items: center; }
  .blob {
    position: absolute; border-radius: 50%; filter: blur(1px); opacity: 0.85;
    animation: spin 16s linear infinite;
  }
  .b1 { width: 164px; height: 164px; background: conic-gradient(from 0deg, #e85454, #ff9671, #e85454); transform: translate(-5px, -3px); }
  .b2 { width: 160px; height: 160px; background: conic-gradient(from 120deg, #fff1a8, #ffd166, #fff1a8); opacity: 0.72; transform: translate(5px, -2px); animation-direction: reverse; animation-duration: 21s; }
  .b3 { width: 162px; height: 162px; background: conic-gradient(from 240deg, #8c72ff, #5b8cff, #8c72ff); opacity: 0.72; transform: translate(0, 5px); animation-duration: 24s; }
  @keyframes spin { to { transform: rotate(360deg); } }
  .ring-center {
    position: relative; z-index: 2; width: 136px; height: 136px; border-radius: 50%;
    background: radial-gradient(circle at 30% 30%, #2d1419, #190a0d);
    border: 1px solid rgba(255,255,255,0.08);
    display: flex; flex-direction: column; align-items: center; justify-content: center;
  }
  .ring-label { font-size: 11px; color: var(--muted); text-transform: uppercase; letter-spacing: 0.08em; }
  .ring-val { font-size: 32px; font-weight: 800; letter-spacing: -0.03em; margin-top: 2px; }
  .ring-sub { font-size: 12px; color: var(--muted); }
  .ring-mini-row { display: flex; gap: 16px; justify-content: center; width: 100%; }
  .ring-mini { display: flex; flex-direction: column; align-items: center; gap: 4px; max-width: 82px; }
  .mini-dot {
    width: 38px; height: 38px; border-radius: 50%; display: grid; place-items: center;
    font-weight: 800; font-size: 14px; color: #fff; box-shadow: 0 6px 14px rgba(0,0,0,0.28);
  }
  .mini-dot.c0 { background: #e85454; }
  .mini-dot.c1 { background: #fff1a8; color: #2a1812; }
  .mini-dot.c2 { background: #7c6ae6; }
  .mini-hrs { font-size: 12px; font-weight: 700; }
  .mini-name { font-size: 10px; color: var(--muted); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; max-width: 80px; }

  /* Featured #1 Hero Card */
  .hero {
    position: relative; overflow: hidden; display: flex; flex-direction: column; justify-content: space-between;
    background: linear-gradient(125deg, #eb5757 0%, #bd3848 52%, #591c2b 100%);
    border: 1px solid rgba(255, 220, 220, 0.22);
    min-height: 270px;
  }
  .hero::after {
    content: ""; position: absolute; right: -40px; top: -40px; width: 240px; height: 240px;
    border-radius: 50%; background: radial-gradient(circle, rgba(255,241,168,0.22), transparent 68%);
    pointer-events: none;
  }
  .hero-badges { display: flex; gap: 8px; flex-wrap: wrap; align-items: center; }
  .badge-yellow {
    background: var(--yellow); color: #291612; padding: 5px 12px; border-radius: 999px;
    font-size: 11px; font-weight: 800;
  }
  .badge-dark {
    background: rgba(24, 9, 12, 0.55); color: #fff; padding: 5px 12px; border-radius: 999px;
    font-size: 11px; font-weight: 700;
  }
  .hero-title { font-size: 36px; font-weight: 800; letter-spacing: -0.03em; margin-top: 14px; line-height: 1.08; }
  .hero-desc { font-size: 14px; color: rgba(255,235,235,0.88); margin-top: 10px; max-width: 520px; }
  .hero-bottom { display: flex; align-items: center; justify-content: space-between; gap: 12px; margin-top: 22px; flex-wrap: wrap; }
  .hero-stats { display: flex; gap: 10px; flex-wrap: wrap; }
  .hero-chip {
    background: #fff; color: #b93848; padding: 9px 16px; border-radius: 999px;
    font-size: 13px; font-weight: 800;
  }
  .hero-chip-ghost {
    background: rgba(24, 9, 12, 0.48); color: #fff; padding: 9px 16px; border-radius: 999px;
    font-size: 13px; font-weight: 600;
  }

  /* KPI Row */
  .kpi-grid { display: grid; grid-template-columns: repeat(4, 1fr); gap: 14px; }
  @media (max-width: 820px) { .kpi-grid { grid-template-columns: repeat(2, 1fr); } }
  .kpi { padding: 16px 18px; }
  .kpi-label { font-size: 11px; color: var(--muted); text-transform: uppercase; letter-spacing: 0.06em; }
  .kpi-val { font-size: 24px; font-weight: 800; margin-top: 6px; letter-spacing: -0.02em; }
  .kpi-sub { font-size: 11px; color: var(--muted); margin-top: 4px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }

  /* Controls & List */
  .controls { display: flex; align-items: center; justify-content: space-between; gap: 12px; flex-wrap: wrap; margin-bottom: 14px; }
  .search {
    flex: 1; min-width: 200px; max-width: 320px;
    background: rgba(24, 10, 13, 0.85); border: 1px solid var(--rim); border-radius: 999px;
    padding: 9px 16px; color: var(--text); font-size: 13px; outline: none;
  }
  .search:focus { border-color: rgba(232, 84, 84, 0.7); }
  .sort-group { display: flex; gap: 6px; flex-wrap: wrap; }

  .game-list { display: flex; flex-direction: column; gap: 10px; }
  .row {
    background: var(--bg-row); border: 1px solid rgba(255, 220, 220, 0.07);
    border-radius: 16px; padding: 12px 16px;
    display: grid; grid-template-columns: 44px 1.4fr 1.6fr 96px 86px 40px;
    align-items: center; gap: 14px; transition: 0.16s ease;
  }
  .row:hover { background: var(--bg-row-hover); border-color: rgba(232, 84, 84, 0.42); transform: translateY(-1px); }
  @media (max-width: 760px) {
    .row { grid-template-columns: 42px 1fr auto; }
    .bar-col, .sessions-col { display: none; }
  }
  .avatar {
    width: 44px; height: 44px; border-radius: 13px; display: grid; place-items: center;
    font-weight: 800; font-size: 16px; color: #fff;
  }
  .g-name { font-size: 14px; font-weight: 700; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .g-meta { font-size: 11px; color: var(--muted); margin-top: 2px; }
  .bar-bg { width: 100%; height: 9px; border-radius: 999px; background: rgba(255,255,255,0.08); overflow: hidden; }
  .bar-fill { height: 100%; border-radius: 999px; transition: width 0.55s cubic-bezier(0.22, 1, 0.36, 1); }
  .time-col { text-align: right; font-weight: 800; font-size: 14px; }
  .time-sub { font-size: 10px; color: var(--muted); font-weight: 500; }
  .sessions-col { text-align: right; font-size: 12px; color: var(--muted); }
  .hide-btn {
    width: 32px; height: 32px; border-radius: 50%; border: 1px solid var(--rim);
    background: rgba(255,255,255,0.05); color: var(--muted); cursor: pointer; font-size: 13px;
    transition: 0.15s ease;
  }
  .hide-btn:hover { background: rgba(232,84,84,0.28); color: #fff; border-color: rgba(232,84,84,0.5); }
  .empty { text-align: center; padding: 36px; color: var(--muted); font-size: 14px; }
  footer { text-align: center; font-size: 11px; color: var(--muted); opacity: 0.7; }
</style>
</head>
<body>
<div class="wrap">
  <header>
    <div class="brand">
      <div class="logo">▶</div>
      <div>
        <h1>Tus Estadísticas de Juegos</h1>
        <div class="subtitle" id="updatedAt">Actualizado automáticamente por game_stats_tracker</div>
      </div>
    </div>
    <div class="header-actions">
      <button class="pill-btn" id="toggleHiddenBtn">Mostrar ocultos (0)</button>
      <button class="pill-btn" onclick="location.reload()">↻ Actualizar</button>
    </div>
  </header>

  <section class="top-grid">
    <div class="card ring-card">
      <div class="ring-wrap">
        <div class="blob b1"></div>
        <div class="blob b2"></div>
        <div class="blob b3"></div>
        <div class="ring-center">
          <div class="ring-label">Total horas</div>
          <div class="ring-val" id="totalRing">0h</div>
          <div class="ring-sub" id="totalRingSub">0 sesiones</div>
        </div>
      </div>
      <div class="ring-mini-row" id="top3Row"></div>
    </div>

    <div class="card hero" id="heroCard"></div>
  </section>

  <section class="kpi-grid" id="kpiGrid"></section>

  <section class="card">
    <div class="controls">
      <input class="search" id="searchInput" type="search" placeholder="Buscar juego..." />
      <div class="sort-group">
        <button class="pill-btn active" data-sort="time">Más jugados</button>
        <button class="pill-btn" data-sort="recent">Recientes</button>
        <button class="pill-btn" data-sort="launches">Sesiones</button>
        <button class="pill-btn" data-sort="name">A–Z</button>
      </div>
    </div>
    <div class="game-list" id="gameList"></div>
  </section>

  <footer id="footerInfo">OpenDesktopDoors · Tracker nativo (~1 MB RAM, 0% CPU en reposo)</footer>
</div>

<script>
const RAW = __STATS_DATA__;
const GENERATED_UNIX = __GENERATED_UNIX__;
const PALETTE = [
  "linear-gradient(135deg,#e85454,#b93848)",
  "linear-gradient(135deg,#ffd166,#e08b3e)",
  "linear-gradient(135deg,#8c72ff,#5b8cff)",
  "linear-gradient(135deg,#38bdf8,#2563eb)",
  "linear-gradient(135deg,#34d399,#059669)",
  "linear-gradient(135deg,#f472b6,#db2777)"
];

let sortMode = "time";
let showHidden = false;
let searchText = "";
let hiddenSet = new Set(JSON.parse(localStorage.getItem("odd_hidden_games") || "[]"));

function fmtTime(secs) {
  if (!secs) return "0 min";
  if (secs < 3600) return `${Math.max(1, Math.round(secs / 60))} min`;
  const h = secs / 3600;
  return h >= 100 ? `${Math.round(h)} h` : `${h.toFixed(1)} h`;
}

function fmtRelative(unix) {
  if (!unix) return "Sin datos";
  const diff = Math.max(0, Math.floor(Date.now() / 1000) - unix);
  if (diff < 120) return "Ahora mismo";
  if (diff < 3600) return `Hace ${Math.floor(diff / 60)} min`;
  if (diff < 86400) return "Hoy";
  if (diff < 172800) return "Ayer";
  const d = Math.floor(diff / 86400);
  if (d < 30) return `Hace ${d} d`;
  return new Date(unix * 1000).toLocaleDateString("es-ES");
}

function sourceLabel(path) {
  const p = (path || "").toLowerCase();
  if (p.includes("\\steamapps\\common\\")) return "Steam";
  if (p.startsWith("d:\\games\\")) return "D:\\Games";
  return "PC";
}

function esc(s) {
  return String(s).replace(/[&<>"']/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
}

function saveHidden() {
  localStorage.setItem("odd_hidden_games", JSON.stringify([...hiddenSet]));
}

function getAllGames() {
  return Object.entries(RAW.games || {}).map(([key, g]) => ({ key, ...g }));
}

function render() {
  const all = getAllGames();
  const hiddenCount = all.filter(g => hiddenSet.has(g.key)).length;
  const toggleBtn = document.getElementById("toggleHiddenBtn");
  toggleBtn.textContent = showHidden ? `Ocultar descartados (${hiddenCount})` : `Mostrar ocultos (${hiddenCount})`;
  toggleBtn.classList.toggle("active", showHidden);

  const visible = all.filter(g => showHidden || !hiddenSet.has(g.key));
  const sortedByTime = [...visible].sort((a, b) => b.playtime_secs - a.playtime_secs);

  const totalSecs = visible.reduce((s, g) => s + (g.playtime_secs || 0), 0);
  const totalLaunches = visible.reduce((s, g) => s + (g.launches || 0), 0);
  const mostRecent = [...visible].sort((a, b) => (b.last_played_unix || 0) - (a.last_played_unix || 0))[0];

  document.getElementById("updatedAt").textContent =
    `Actualizado: ${new Date(GENERATED_UNIX * 1000).toLocaleString("es-ES")}`;
  document.getElementById("totalRing").textContent =
    totalSecs >= 3600 ? `${(totalSecs / 3600).toFixed(1)}h` : `${Math.round(totalSecs / 60)}m`;
  document.getElementById("totalRingSub").textContent = `${totalLaunches} sesiones`;

  // Top 3 mini badges
  document.getElementById("top3Row").innerHTML = sortedByTime.slice(0, 3).map((g, i) => `
    <div class="ring-mini" title="${esc(g.name)}">
      <div class="mini-dot c${i}">${esc((g.name || "?")[0].toUpperCase())}</div>
      <div class="mini-hrs">${fmtTime(g.playtime_secs)}</div>
      <div class="mini-name">${esc(g.name)}</div>
    </div>
  `).join("");

  // Hero #1
  const top = sortedByTime[0];
  const hero = document.getElementById("heroCard");
  if (top) {
    const pct = totalSecs > 0 ? Math.round((top.playtime_secs / totalSecs) * 100) : 100;
    const avg = top.launches > 0 ? fmtTime(top.playtime_secs / top.launches) : "—";
    hero.innerHTML = `
      <div>
        <div class="hero-badges">
          <span class="badge-yellow">★ #1 Más jugado</span>
          <span class="badge-dark">${esc(sourceLabel(top.exe_path))}</span>
        </div>
        <div class="hero-title">${esc(top.name)}</div>
        <div class="hero-desc">
          Representa el <strong>${pct}%</strong> de tu tiempo total registrado.
          Última sesión: ${fmtRelative(top.last_played_unix)}.
        </div>
      </div>
      <div class="hero-bottom">
        <div class="hero-stats">
          <span class="hero-chip">⏱ ${fmtTime(top.playtime_secs)}</span>
          <span class="hero-chip-ghost">${top.launches} sesiones · ~${avg}/sesión</span>
        </div>
      </div>
    `;
  } else {
    hero.innerHTML = `<div class="empty">Todavía no hay juegos visibles registrados.</div>`;
  }

  // KPIs
  const avgSession = totalLaunches > 0 ? fmtTime(totalSecs / totalLaunches) : "0 min";
  document.getElementById("kpiGrid").innerHTML = `
    <div class="card kpi">
      <div class="kpi-label">Tiempo total</div>
      <div class="kpi-val">${fmtTime(totalSecs)}</div>
      <div class="kpi-sub">${visible.length} juegos visibles</div>
    </div>
    <div class="card kpi">
      <div class="kpi-label">Sesiones totales</div>
      <div class="kpi-val">${totalLaunches}</div>
      <div class="kpi-sub">Media: ${avgSession} / sesión</div>
    </div>
    <div class="card kpi">
      <div class="kpi-label">Último jugado</div>
      <div class="kpi-val" style="font-size:18px;margin-top:9px">${mostRecent ? esc(mostRecent.name) : "—"}</div>
      <div class="kpi-sub">${mostRecent ? fmtRelative(mostRecent.last_played_unix) : "Sin datos"}</div>
    </div>
    <div class="card kpi">
      <div class="kpi-label">Origen principal</div>
      <div class="kpi-val">${top ? esc(sourceLabel(top.exe_path)) : "—"}</div>
      <div class="kpi-sub">${all.length} detectados en total</div>
    </div>
  `;

  // Filter & sort list
  const q = searchText.trim().toLowerCase();
  let rows = visible.filter(g => !q || g.name.toLowerCase().includes(q));
  rows.sort((a, b) => {
    if (sortMode === "recent") return (b.last_played_unix || 0) - (a.last_played_unix || 0);
    if (sortMode === "launches") return (b.launches || 0) - (a.launches || 0);
    if (sortMode === "name") return a.name.localeCompare(b.name, "es");
    return (b.playtime_secs || 0) - (a.playtime_secs || 0);
  });

  const maxSecs = Math.max(1, ...visible.map(g => g.playtime_secs || 0));
  const listEl = document.getElementById("gameList");
  if (!rows.length) {
    listEl.innerHTML = `<div class="empty">No se encontraron juegos con ese filtro.</div>`;
    return;
  }

  listEl.innerHTML = rows.map((g, idx) => {
    const pct = Math.max(3, Math.round(((g.playtime_secs || 0) / maxSecs) * 100));
    const totalPct = totalSecs > 0 ? Math.round(((g.playtime_secs || 0) / totalSecs) * 100) : 0;
    const isHidden = hiddenSet.has(g.key);
    const grad = PALETTE[idx % PALETTE.length];
    return `
      <div class="row" style="opacity:${isHidden ? 0.55 : 1}">
        <div class="avatar" style="background:${grad}">${esc((g.name || "?")[0].toUpperCase())}</div>
        <div style="min-width:0">
          <div class="g-name">${esc(g.name)}</div>
          <div class="g-meta">${esc(sourceLabel(g.exe_path))} · ${fmtRelative(g.last_played_unix)}</div>
        </div>
        <div class="bar-col">
          <div class="bar-bg"><div class="bar-fill" style="width:${pct}%;background:${grad}"></div></div>
          <div class="g-meta" style="margin-top:4px">${totalPct}% del total</div>
        </div>
        <div class="time-col">
          <div>${fmtTime(g.playtime_secs)}</div>
          <div class="time-sub">${g.launches > 0 ? "~" + fmtTime(g.playtime_secs / g.launches) + "/ses" : "—"}</div>
        </div>
        <div class="sessions-col">${g.launches} ${g.launches === 1 ? "sesión" : "sesiones"}</div>
        <button class="hide-btn" data-key="${esc(g.key)}" title="${isHidden ? "Mostrar de nuevo" : "Ocultar de las estadísticas"}">${isHidden ? "👁" : "×"}</button>
      </div>
    `;
  }).join("");

  listEl.querySelectorAll(".hide-btn").forEach(btn => {
    btn.addEventListener("click", () => {
      const k = btn.dataset.key;
      if (hiddenSet.has(k)) hiddenSet.delete(k); else hiddenSet.add(k);
      saveHidden();
      render();
    });
  });
}

document.getElementById("searchInput").addEventListener("input", e => {
  searchText = e.target.value;
  render();
});

document.getElementById("toggleHiddenBtn").addEventListener("click", () => {
  showHidden = !showHidden;
  render();
});

document.querySelectorAll("[data-sort]").forEach(btn => {
  btn.addEventListener("click", () => {
    document.querySelectorAll("[data-sort]").forEach(b => b.classList.remove("active"));
    btn.classList.add("active");
    sortMode = btn.dataset.sort;
    render();
  });
});

render();
</script>
</body>
</html>
"##;
