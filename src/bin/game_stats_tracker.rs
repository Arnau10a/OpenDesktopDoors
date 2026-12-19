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
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_STATUS_CODE,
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
/// Local timezone offset applied when bucketing sessions into YYYY-MM-DD (CET = +1h).
const TZ_OFFSET_SECS: i64 = 3600;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct GameStat {
    name: String,
    exe_path: String,
    playtime_secs: u64,
    launches: u64,
    last_played_unix: i64,
    #[serde(default)]
    daily_secs: HashMap<String, u64>,
    #[serde(default)]
    cover_rel: Option<String>,
    #[serde(default)]
    hero_rel: Option<String>,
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
        let _ = fs::create_dir_all(stats_dir.join("covers"));

        let mut db = load_stats(&stats_dir);
        backfill_daily_and_existing_covers(&stats_dir, &mut db);
        save_all_outputs(&stats_dir, &db);

        let state = Arc::new(Mutex::new(TrackerState {
            db,
            active_pids: HashSet::new(),
            stats_dir,
        }));
        let _ = SHARED.set(Arc::clone(&state));

        // Fetch any missing covers once in the background without blocking startup.
        spawn_cover_sync(state);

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
    let needs_cover = {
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
                daily_secs: HashMap::new(),
                cover_rel: None,
                hero_rel: None,
            });
        entry.launches += 1;
        entry.last_played_unix = now;
        let nc = entry.cover_rel.is_none() || entry.hero_rel.is_none();
        save_all_outputs(&guard.stats_dir, &guard.db);
        nc
    };

    if needs_cover {
        spawn_cover_sync(Arc::clone(shared));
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
            let today = unix_to_ymd(now_unix() + TZ_OFFSET_SECS);
            if let Some(g) = guard.db.games.get_mut(&key) {
                g.playtime_secs += elapsed;
                g.last_played_unix = now_unix();
                *g.daily_secs.entry(today).or_insert(0) += elapsed;
            }
            save_all_outputs(&guard.stats_dir, &guard.db);
        }
    });
}

fn backfill_daily_and_existing_covers(stats_dir: &Path, db: &mut StatsDb) {
    let covers_dir = stats_dir.join("covers");
    let _ = fs::create_dir_all(&covers_dir);

    for g in db.games.values_mut() {
        if g.daily_secs.is_empty() && g.playtime_secs > 0 && g.last_played_unix > 0 {
            let day = unix_to_ymd(g.last_played_unix + TZ_OFFSET_SECS);
            g.daily_secs.insert(day, g.playtime_secs);
        }
        let slug = slugify(&g.name);
        if g.cover_rel.is_none() && covers_dir.join(format!("{slug}.jpg")).exists() {
            g.cover_rel = Some(format!("covers/{slug}.jpg"));
        }
        if g.hero_rel.is_none() && covers_dir.join(format!("{slug}_hero.jpg")).exists() {
            g.hero_rel = Some(format!("covers/{slug}_hero.jpg"));
        }
    }
}

fn spawn_cover_sync(shared: Arc<Mutex<TrackerState>>) {
    std::thread::spawn(move || {
        let (stats_dir, jobs): (PathBuf, Vec<(String, String, bool, bool)>) = {
            let guard = shared.lock().unwrap();
            let list = guard
                .db
                .games
                .iter()
                .filter_map(|(k, g)| {
                    let need_c = g.cover_rel.is_none();
                    let need_h = g.hero_rel.is_none();
                    if need_c || need_h {
                        Some((k.clone(), g.name.clone(), need_c, need_h))
                    } else {
                        None
                    }
                })
                .collect();
            (guard.stats_dir.clone(), list)
        };

        if jobs.is_empty() {
            return;
        }

        let covers_dir = stats_dir.join("covers");
        let _ = fs::create_dir_all(&covers_dir);
        let odd_covers = std::env::var_os("APPDATA")
            .map(|a| PathBuf::from(a).join("OpenDesktopDoors").join("covers"));

        let mut any_updated = false;
        for (key, name, need_c, need_h) in jobs {
            let slug = slugify(&name);
            let cover_dst = covers_dir.join(format!("{slug}.jpg"));
            let hero_dst = covers_dir.join(format!("{slug}_hero.jpg"));
            let icon_dst = covers_dir.join(format!("{slug}_icon.bmp"));

            let mut got_c = cover_dst.exists();
            let mut got_h = hero_dst.exists();
            let mut got_icon = icon_dst.exists();

            if (need_c && !got_c) || (need_h && !got_h) {
                if let Some(appid) = search_steam_appid(&name) {
                    let details_header = fetch_steam_header_url(&appid);

                    // Reuse existing OpenDesktopDoors cache if already downloaded
                    if need_c && !got_c {
                        if let Some(ref od) = odd_covers {
                            let src = od.join(format!("{appid}_cover.jpg"));
                            if src.exists() && fs::copy(&src, &cover_dst).is_ok() {
                                got_c = true;
                            }
                        }
                    }
                    // Try hashed header_image from Steam appdetails first (works for newer games like 5152560 / 5467120)
                    if need_c && !got_c {
                        if let Some(ref url) = details_header {
                            if let Some(bytes) = winhttp_get_url(url) {
                                if fs::write(&cover_dst, bytes).is_ok() {
                                    got_c = true;
                                }
                            }
                        }
                    }
                    if need_c && !got_c {
                        for p in [
                            format!("/store_item_assets/steam/apps/{appid}/library_600x900_2x.jpg"),
                            format!("/store_item_assets/steam/apps/{appid}/library_600x900.jpg"),
                            format!("/steam/apps/{appid}/library_600x900.jpg"),
                            format!("/steam/apps/{appid}/header.jpg"),
                        ] {
                            if let Some(bytes) = winhttp_get("shared.fastly.steamstatic.com", &p) {
                                if fs::write(&cover_dst, bytes).is_ok() {
                                    got_c = true;
                                    break;
                                }
                            }
                        }
                    }

                    if need_h && !got_h {
                        if let Some(ref od) = odd_covers {
                            let src = od.join(format!("{appid}_hero.jpg"));
                            if src.exists() && fs::copy(&src, &hero_dst).is_ok() {
                                got_h = true;
                            }
                        }
                    }
                    if need_h && !got_h {
                        if let Some(ref url) = details_header {
                            if let Some(bytes) = winhttp_get_url(url) {
                                if fs::write(&hero_dst, bytes).is_ok() {
                                    got_h = true;
                                }
                            }
                        }
                    }
                    if need_h && !got_h {
                        for p in [
                            format!("/store_item_assets/steam/apps/{appid}/library_hero.jpg"),
                            format!("/steam/apps/{appid}/library_hero.jpg"),
                            format!("/steam/apps/{appid}/header.jpg"),
                        ] {
                            if let Some(bytes) = winhttp_get("shared.fastly.steamstatic.com", &p) {
                                if fs::write(&hero_dst, bytes).is_ok() {
                                    got_h = true;
                                    break;
                                }
                            }
                        }
                    }
                }
            }

            // Fallback: extract crisp icon directly from the game's .exe when no web cover was found
            if need_c && !got_c && !got_icon {
                let exe_str = {
                    let guard = shared.lock().unwrap();
                    guard.db.games.get(&key).map(|g| g.exe_path.clone())
                };
                if let Some(exe) = exe_str {
                    if extract_exe_icon_bmp(Path::new(&exe), &icon_dst) {
                        got_icon = true;
                    }
                }
            }

            if (need_c && (got_c || got_icon)) || (need_h && got_h) {
                let mut guard = shared.lock().unwrap();
                if let Some(g) = guard.db.games.get_mut(&key) {
                    if g.cover_rel.is_none() {
                        if got_c {
                            g.cover_rel = Some(format!("covers/{slug}.jpg"));
                            any_updated = true;
                        } else if got_icon {
                            g.cover_rel = Some(format!("covers/{slug}_icon.bmp"));
                            any_updated = true;
                        }
                    }
                    if got_h && g.hero_rel.is_none() {
                        g.hero_rel = Some(format!("covers/{slug}_hero.jpg"));
                        any_updated = true;
                    }
                }
            }
        }

        if any_updated {
            let guard = shared.lock().unwrap();
            save_all_outputs(&guard.stats_dir, &guard.db);
        }
    });
}

#[derive(Deserialize)]
struct SteamSearchResp {
    items: Option<Vec<SteamSearchItem>>,
}

#[derive(Deserialize)]
struct SteamSearchItem {
    id: u64,
}

fn search_steam_appid(game_name: &str) -> Option<String> {
    let encoded = url_encode(game_name);
    if encoded.is_empty() {
        return None;
    }
    let path = format!("/api/storesearch/?term={encoded}&l=english&cc=us");
    let bytes = winhttp_get("store.steampowered.com", &path)?;
    let resp: SteamSearchResp = serde_json::from_slice(&bytes).ok()?;
    let first = resp.items?.into_iter().next()?;
    Some(first.id.to_string())
}

fn fetch_steam_header_url(appid: &str) -> Option<String> {
    let path = format!("/api/appdetails?appids={appid}");
    let bytes = winhttp_get("store.steampowered.com", &path)?;
    let val: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let entry = val.get(appid)?;
    let data = entry.get("data")?;
    data.get("header_image")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

fn winhttp_get_url(url: &str) -> Option<Vec<u8>> {
    let stripped = url.strip_prefix("https://")?;
    let slash = stripped.find('/')?;
    let host = &stripped[..slash];
    let path = &stripped[slash..];
    winhttp_get(host, path)
}

fn extract_exe_icon_bmp(exe_path: &Path, dst: &Path) -> bool {
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
    };
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::{
        IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY,
    };

    if !exe_path.exists() {
        return false;
    }

    let wide = to_wide_null(&exe_path.to_string_lossy());
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let ok = (|| -> Option<Vec<u8>> {
            let factory: IShellItemImageFactory =
                SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None).ok()?;
            let hbmp = factory
                .GetImage(
                    SIZE { cx: 256, cy: 256 },
                    SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK,
                )
                .ok()?;

            let mut bm = BITMAP::default();
            let got = GetObjectW(
                hbmp.into(),
                std::mem::size_of::<BITMAP>() as i32,
                Some(&mut bm as *mut _ as *mut _),
            );
            if got == 0 {
                let _ = DeleteObject(hbmp.into());
                return None;
            }
            let w = bm.bmWidth.max(1);
            let h = bm.bmHeight.abs().max(1);
            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: h, // bottom-up for standard BMP
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut pixels = vec![0u8; (w * h * 4) as usize];
            let hdc = CreateCompatibleDC(None);
            let lines = GetDIBits(
                hdc,
                hbmp,
                0,
                h as u32,
                Some(pixels.as_mut_ptr() as *mut _),
                &mut bmi,
                DIB_RGB_COLORS,
            );
            let _ = DeleteDC(hdc);
            let _ = DeleteObject(hbmp.into());
            if lines == 0 {
                return None;
            }

            let file_size = (54 + pixels.len()) as u32;
            let mut out = Vec::with_capacity(file_size as usize);
            out.extend_from_slice(b"BM");
            out.extend_from_slice(&file_size.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&54u32.to_le_bytes());
            out.extend_from_slice(&40u32.to_le_bytes());
            out.extend_from_slice(&w.to_le_bytes());
            out.extend_from_slice(&h.to_le_bytes());
            out.extend_from_slice(&1u16.to_le_bytes());
            out.extend_from_slice(&32u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&(pixels.len() as u32).to_le_bytes());
            out.extend_from_slice(&[0u8; 16]);
            out.extend_from_slice(&pixels);
            Some(out)
        })();
        CoUninitialize();

        if let Some(bytes) = ok {
            return fs::write(dst, bytes).is_ok();
        }
        false
    }
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => out.push(b as char),
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn slugify(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_underscore = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_underscore = false;
        } else if !prev_underscore && !out.is_empty() {
            out.push('_');
            prev_underscore = true;
        }
    }
    let trimmed = out.trim_end_matches('_');
    if trimmed.is_empty() {
        "game".to_string()
    } else {
        trimmed.to_string()
    }
}

fn winhttp_get(host: &str, path: &str) -> Option<Vec<u8>> {
    let agent_w = to_wide_null("GameStatsTracker/1.1");
    let host_w = to_wide_null(host);
    let path_w = to_wide_null(path);
    let verb_w = to_wide_null("GET");

    unsafe {
        let session = WinHttpOpen(
            PCWSTR(agent_w.as_ptr()),
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if session.is_null() {
            return None;
        }
        let connect = WinHttpConnect(session, PCWSTR(host_w.as_ptr()), 443, 0);
        if connect.is_null() {
            let _ = WinHttpCloseHandle(session);
            return None;
        }
        let request = WinHttpOpenRequest(
            connect,
            PCWSTR(verb_w.as_ptr()),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null_mut(),
            WINHTTP_OPEN_REQUEST_FLAGS(0x0080_0000),
        );
        if request.is_null() {
            let _ = WinHttpCloseHandle(connect);
            let _ = WinHttpCloseHandle(session);
            return None;
        }

        let ok = WinHttpSendRequest(request, None, None, 0, 0, 0).is_ok()
            && WinHttpReceiveResponse(request, std::ptr::null_mut()).is_ok();

        let mut body = None;
        if ok {
            let mut status: u32 = 0;
            let mut len = std::mem::size_of::<u32>() as u32;
            let _ = WinHttpQueryHeaders(
                request,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some(&mut status as *mut u32 as *mut _),
                &mut len,
                std::ptr::null_mut(),
            );
            if status == 200 {
                let mut out = Vec::new();
                loop {
                    let mut avail = 0u32;
                    if WinHttpQueryDataAvailable(request, &mut avail).is_err() || avail == 0 {
                        break;
                    }
                    let mut chunk = vec![0u8; avail as usize];
                    let mut read = 0u32;
                    if WinHttpReadData(request, chunk.as_mut_ptr() as *mut _, avail, &mut read)
                        .is_err()
                        || read == 0
                    {
                        break;
                    }
                    out.extend_from_slice(&chunk[..read as usize]);
                }
                if !out.is_empty() {
                    body = Some(out);
                }
            }
        }

        let _ = WinHttpCloseHandle(request);
        let _ = WinHttpCloseHandle(connect);
        let _ = WinHttpCloseHandle(session);
        body
    }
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
        "blender",
    ] {
        if fname.contains(ignored) {
            return None;
        }
    }

    let root_lower = GAMES_ROOT.to_ascii_lowercase();
    if lower.starts_with(&(root_lower + "\\")) {
        let rest = &full[GAMES_ROOT.len() + 1..];
        let folder = rest.split('\\').next().unwrap_or("");
        if !folder.is_empty() {
            return Some(clean_name(folder));
        }
    }

    if let Some(pos) = lower.find("\\steamapps\\common\\") {
        let after = &full[pos + "\\steamapps\\common\\".len()..];
        let folder = after.split('\\').next().unwrap_or("");
        if !folder.is_empty() {
            return Some(folder.to_string());
        }
    }

    if let Some(pos) = lower.find("\\epic games\\") {
        let after = &full[pos + "\\epic games\\".len()..];
        let folder = after.split('\\').next().unwrap_or("");
        if !folder.is_empty() && !folder.eq_ignore_ascii_case("launcher") {
            return Some(normalize_epic_folder(folder));
        }
    }

    if let Some(pos) = lower.find("\\riot games\\") {
        let after = &full[pos + "\\riot games\\".len()..];
        let folder = after.split('\\').next().unwrap_or("");
        if !folder.is_empty() && !folder.eq_ignore_ascii_case("riot client") {
            return Some(folder.to_string());
        }
    }

    None
}

fn normalize_epic_folder(folder: &str) -> String {
    match folder.to_ascii_lowercase().as_str() {
        "rocketleague" => "Rocket League".to_string(),
        _ => clean_name(folder),
    }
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

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Converts Unix timestamp (seconds) to `YYYY-MM-DD` using Howard Hinnant's civil-from-days.
fn unix_to_ymd(unix_secs: i64) -> String {
    let z = unix_secs.div_euclid(86_400) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}")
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
    --bg-card: rgba(54, 24, 30, 0.74);
    --bg-row: rgba(34, 15, 19, 0.86);
    --bg-row-hover: rgba(66, 29, 36, 0.94);
    --rim: rgba(255, 220, 220, 0.12);
    --coral: #e85454;
    --yellow: #fff1a8;
    --lavender: #8c72ff;
    --text: #faf3f3;
    --muted: rgba(226, 192, 196, 0.74);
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
  .wrap { max-width: 1080px; margin: 0 auto; display: flex; flex-direction: column; gap: 20px; }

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
  .header-actions { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
  .period-bar {
    display: flex; background: rgba(24, 10, 13, 0.72); border: 1px solid var(--rim);
    border-radius: 999px; padding: 4px; gap: 2px;
  }
  .pill-btn {
    border: 1px solid var(--rim); background: rgba(34, 15, 19, 0.78); color: var(--muted);
    padding: 7px 14px; border-radius: 999px; font-size: 12px; font-weight: 600;
    cursor: pointer; transition: 0.16s ease;
  }
  .period-bar .pill-btn { border: none; background: transparent; }
  .pill-btn:hover { background: rgba(232, 84, 84, 0.18); color: var(--text); }
  .pill-btn.active { background: var(--coral) !important; color: #fff !important; border-color: transparent; }

  .top-grid { display: grid; grid-template-columns: 310px 1fr; gap: 20px; }
  @media (max-width: 820px) { .top-grid { grid-template-columns: 1fr; } }

  .card {
    background: var(--bg-card); border: 1px solid var(--rim); border-radius: var(--radius);
    backdrop-filter: blur(18px); padding: 22px;
    box-shadow: 0 18px 40px rgba(0, 0, 0, 0.28);
  }

  /* Total Hours Ring Card */
  .ring-card { display: flex; flex-direction: column; align-items: center; justify-content: center; gap: 16px; }
  .ring-wrap { position: relative; width: 184px; height: 184px; display: grid; place-items: center; }
  .blob { position: absolute; border-radius: 50%; filter: blur(1px); opacity: 0.85; animation: spin 16s linear infinite; }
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
  .ring-mini-row { display: flex; gap: 14px; justify-content: center; width: 100%; }
  .ring-mini { display: flex; flex-direction: column; align-items: center; gap: 5px; max-width: 84px; }
  .mini-dot {
    width: 42px; height: 42px; border-radius: 50%; display: grid; place-items: center;
    font-weight: 800; font-size: 14px; color: #fff; overflow: hidden;
    border: 2px solid var(--coral); box-shadow: 0 6px 14px rgba(0,0,0,0.32);
    background: #2b1318;
  }
  .mini-dot.c1 { border-color: var(--yellow); }
  .mini-dot.c2 { border-color: var(--lavender); }
  .mini-dot img { width: 100%; height: 100%; object-fit: cover; display: block; }
  .mini-hrs { font-size: 12px; font-weight: 700; }
  .mini-name { font-size: 10px; color: var(--muted); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; max-width: 80px; }

  /* Featured #1 Hero Card with blended artwork */
  .hero {
    position: relative; overflow: hidden; display: flex; flex-direction: column; justify-content: space-between;
    background: linear-gradient(125deg, #eb5757 0%, #bd3848 52%, #591c2b 100%);
    border: 1px solid rgba(255, 220, 220, 0.22);
    min-height: 274px;
  }
  .hero-art {
    position: absolute; right: 0; top: 0; width: 62%; height: 100%;
    object-fit: cover; object-position: center;
    mask-image: linear-gradient(to left, rgba(0,0,0,0.85) 20%, transparent 100%);
    -webkit-mask-image: linear-gradient(to left, rgba(0,0,0,0.85) 20%, transparent 100%);
    opacity: 0.72; pointer-events: none;
  }
  .hero-content { position: relative; z-index: 2; display: flex; flex-direction: column; justify-content: space-between; height: 100%; }
  .hero-badges { display: flex; gap: 8px; flex-wrap: wrap; align-items: center; }
  .badge-yellow { background: var(--yellow); color: #291612; padding: 5px 12px; border-radius: 999px; font-size: 11px; font-weight: 800; }
  .badge-dark { background: rgba(24, 9, 12, 0.58); color: #fff; padding: 5px 12px; border-radius: 999px; font-size: 11px; font-weight: 700; }
  .hero-title { font-size: 36px; font-weight: 800; letter-spacing: -0.03em; margin-top: 14px; line-height: 1.08; text-shadow: 0 2px 16px rgba(0,0,0,0.35); }
  .hero-desc { font-size: 14px; color: rgba(255,240,240,0.92); margin-top: 10px; max-width: 480px; }
  .hero-bottom { display: flex; align-items: center; justify-content: space-between; gap: 12px; margin-top: 22px; flex-wrap: wrap; }
  .hero-stats { display: flex; gap: 10px; flex-wrap: wrap; }
  .hero-chip { background: #fff; color: #b93848; padding: 9px 16px; border-radius: 999px; font-size: 13px; font-weight: 800; }
  .hero-chip-ghost { background: rgba(24, 9, 12, 0.55); color: #fff; padding: 9px 16px; border-radius: 999px; font-size: 13px; font-weight: 600; }

  /* KPI Row */
  .kpi-grid { display: grid; grid-template-columns: repeat(4, 1fr); gap: 14px; }
  @media (max-width: 820px) { .kpi-grid { grid-template-columns: repeat(2, 1fr); } }
  .kpi { padding: 16px 18px; }
  .kpi-label { font-size: 11px; color: var(--muted); text-transform: uppercase; letter-spacing: 0.06em; }
  .kpi-val { font-size: 24px; font-weight: 800; margin-top: 6px; letter-spacing: -0.02em; }
  .kpi-sub { font-size: 11px; color: var(--muted); margin-top: 4px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }

  /* Activity Chart */
  .chart-head { display: flex; align-items: center; justify-content: space-between; gap: 12px; flex-wrap: wrap; margin-bottom: 18px; }
  .chart-title { font-size: 16px; font-weight: 700; }
  .chart-bars {
    display: grid; align-items: end; gap: 12px; height: 170px; padding-top: 18px;
  }
  .cbar { display: flex; flex-direction: column; align-items: center; justify-content: flex-end; height: 100%; gap: 7px; }
  .cbar-val { font-size: 11px; color: var(--text); font-weight: 700; opacity: 0.9; min-height: 15px; }
  .cbar-track { width: 100%; max-width: 56px; flex: 1; display: flex; align-items: flex-end; background: rgba(255,255,255,0.05); border-radius: 10px; overflow: hidden; }
  .cbar-fill {
    width: 100%; border-radius: 10px;
    background: linear-gradient(180deg, #f56c6c 0%, #c93b4b 65%, #7d2538 100%);
    transition: height 0.45s cubic-bezier(0.22, 1, 0.36, 1);
  }
  .cbar-fill.is-today { background: linear-gradient(180deg, #fff1a8 0%, #f28c5c 100%); }
  .cbar-lbl { font-size: 11px; color: var(--muted); }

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
    border-radius: 16px; padding: 10px 16px;
    display: grid; grid-template-columns: 92px 1.4fr 1.6fr 96px 86px 40px;
    align-items: center; gap: 14px; transition: 0.16s ease;
  }
  .row:hover { background: var(--bg-row-hover); border-color: rgba(232, 84, 84, 0.45); transform: translateY(-1px); }
  @media (max-width: 760px) {
    .row { grid-template-columns: 92px 1fr auto; }
    .bar-col, .sessions-col { display: none; }
  }
  .cover {
    width: 92px; height: 48px; border-radius: 10px; overflow: hidden;
    display: grid; place-items: center; font-weight: 800; font-size: 18px; color: #fff;
    box-shadow: 0 6px 16px rgba(0,0,0,0.35); border: 1px solid rgba(255,255,255,0.12);
    background: #2b1318;
  }
  .cover img { width: 100%; height: 100%; object-fit: cover; display: block; }
  .g-name { font-size: 15px; font-weight: 700; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .g-meta { font-size: 11px; color: var(--muted); margin-top: 3px; }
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
  footer { text-align: center; font-size: 11px; color: var(--muted); opacity: 0.72; }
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
      <div class="period-bar">
        <button class="pill-btn active" data-period="all">Todo</button>
        <button class="pill-btn" data-period="month">Este mes</button>
        <button class="pill-btn" data-period="week">7 días</button>
        <button class="pill-btn" data-period="today">Hoy</button>
      </div>
      <button class="pill-btn" id="toggleHiddenBtn">Ocultos (0)</button>
      <button class="pill-btn" onclick="location.reload()">↻</button>
    </div>
  </header>

  <section class="top-grid">
    <div class="card ring-card">
      <div class="ring-wrap">
        <div class="blob b1"></div>
        <div class="blob b2"></div>
        <div class="blob b3"></div>
        <div class="ring-center">
          <div class="ring-label" id="ringLabel">Total horas</div>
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
    <div class="chart-head">
      <div class="chart-title">Actividad por periodo</div>
      <div class="period-bar">
        <button class="pill-btn active" data-chart="days">Últimos 7 días</button>
        <button class="pill-btn" data-chart="weeks">4 semanas</button>
        <button class="pill-btn" data-chart="months">6 meses</button>
      </div>
    </div>
    <div class="chart-bars" id="activityChart"></div>
  </section>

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

  <footer>OpenDesktopDoors · Tracker nativo (~1 MB RAM, 0% CPU en reposo) · Carátulas cacheadas localmente</footer>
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
const MONTHS_ES = ["Ene","Feb","Mar","Abr","May","Jun","Jul","Ago","Sep","Oct","Nov","Dic"];
const DAYS_ES = ["Dom","Lun","Mar","Mié","Jue","Vie","Sáb"];

let periodMode = "all";
let chartMode = "days";
let sortMode = "time";
let showHidden = false;
let searchText = "";
let hiddenSet = new Set(JSON.parse(localStorage.getItem("odd_hidden_games") || "[]"));

function localDateKey(dateObj) {
  const y = dateObj.getFullYear();
  const m = String(dateObj.getMonth() + 1).padStart(2, "0");
  const d = String(dateObj.getDate()).padStart(2, "0");
  return `${y}-${m}-${d}`;
}

function todayStart() {
  const d = new Date();
  d.setHours(0, 0, 0, 0);
  return d;
}

function fmtTime(secs) {
  if (!secs) return "0 min";
  if (secs < 3600) return `${Math.max(1, Math.round(secs / 60))} min`;
  const h = secs / 3600;
  return h >= 100 ? `${Math.round(h)} h` : `${h.toFixed(1)} h`;
}

function fmtShort(secs) {
  if (!secs) return "";
  if (secs < 3600) return `${Math.max(1, Math.round(secs / 60))}m`;
  return `${(secs / 3600).toFixed(1)}h`;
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
  if (p.includes("\\epic games\\")) return "Epic Games";
  if (p.includes("\\riot games\\")) return "Riot Games";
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
  return Object.entries(RAW.games || {}).map(([key, g]) => ({ key, ...g, daily_secs: g.daily_secs || {} }));
}

function gameSecondsInPeriod(g, mode) {
  if (mode === "all") return g.playtime_secs || 0;
  const t = todayStart();
  const todayKey = localDateKey(t);
  if (mode === "today") return g.daily_secs[todayKey] || 0;

  let cutoff = new Date(t);
  if (mode === "week") {
    cutoff.setDate(cutoff.getDate() - 6);
  } else if (mode === "month") {
    cutoff.setDate(1);
  }
  const cutKey = localDateKey(cutoff);
  let sum = 0;
  for (const [k, v] of Object.entries(g.daily_secs)) {
    if (k >= cutKey && k <= todayKey) sum += v;
  }
  return sum;
}

function coverInner(g, cls, fallbackText) {
  const src = g.cover_rel;
  if (src) {
    return `<img src="${esc(src)}" alt="${esc(g.name)}" onerror="this.remove();this.parentElement.textContent='${esc(fallbackText)}'">`;
  }
  return esc(fallbackText);
}

function renderChart(visible) {
  const el = document.getElementById("activityChart");
  const today = todayStart();
  const agg = {};
  for (const g of visible) {
    for (const [k, v] of Object.entries(g.daily_secs || {})) {
      agg[k] = (agg[k] || 0) + v;
    }
  }

  const buckets = [];
  if (chartMode === "days") {
    for (let i = 6; i >= 0; i--) {
      const d = new Date(today);
      d.setDate(d.getDate() - i);
      const key = localDateKey(d);
      buckets.push({ label: i === 0 ? "Hoy" : DAYS_ES[d.getDay()], value: agg[key] || 0, isToday: i === 0 });
    }
  } else if (chartMode === "weeks") {
    for (let w = 3; w >= 0; w--) {
      const end = new Date(today);
      end.setDate(end.getDate() - w * 7);
      const start = new Date(end);
      start.setDate(start.getDate() - 6);
      const sk = localDateKey(start);
      const ek = localDateKey(end);
      let sum = 0;
      for (const [k, v] of Object.entries(agg)) {
        if (k >= sk && k <= ek) sum += v;
      }
      buckets.push({ label: w === 0 ? "Esta sem." : `Hace ${w}s`, value: sum, isToday: w === 0 });
    }
  } else {
    for (let m = 5; m >= 0; m--) {
      const d = new Date(today.getFullYear(), today.getMonth() - m, 1);
      const prefix = `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}`;
      let sum = 0;
      for (const [k, v] of Object.entries(agg)) {
        if (k.startsWith(prefix)) sum += v;
      }
      buckets.push({ label: MONTHS_ES[d.getMonth()], value: sum, isToday: m === 0 });
    }
  }

  const maxV = Math.max(1, ...buckets.map(b => b.value));
  el.style.gridTemplateColumns = `repeat(${buckets.length}, 1fr)`;
  el.innerHTML = buckets.map(b => {
    const h = b.value > 0 ? Math.max(8, Math.round((b.value / maxV) * 100)) : 2;
    return `
      <div class="cbar" title="${esc(b.label)}: ${fmtTime(b.value)}">
        <div class="cbar-val">${fmtShort(b.value)}</div>
        <div class="cbar-track">
          <div class="cbar-fill ${b.isToday ? "is-today" : ""}" style="height:${h}%"></div>
        </div>
        <div class="cbar-lbl">${esc(b.label)}</div>
      </div>
    `;
  }).join("");
}

function render() {
  const all = getAllGames();
  const hiddenCount = all.filter(g => hiddenSet.has(g.key)).length;
  const toggleBtn = document.getElementById("toggleHiddenBtn");
  toggleBtn.textContent = showHidden ? `Ocultar (${hiddenCount})` : `Ocultos (${hiddenCount})`;
  toggleBtn.classList.toggle("active", showHidden);

  const visible = all
    .filter(g => showHidden || !hiddenSet.has(g.key))
    .map(g => ({ ...g, period_secs: gameSecondsInPeriod(g, periodMode) }));

  const sortedByTime = [...visible].sort((a, b) => b.period_secs - a.period_secs);
  const totalSecs = visible.reduce((s, g) => s + g.period_secs, 0);
  const totalToday = all.filter(g => showHidden || !hiddenSet.has(g.key)).reduce((s, g) => s + gameSecondsInPeriod(g, "today"), 0);
  const totalWeek = all.filter(g => showHidden || !hiddenSet.has(g.key)).reduce((s, g) => s + gameSecondsInPeriod(g, "week"), 0);
  const totalMonth = all.filter(g => showHidden || !hiddenSet.has(g.key)).reduce((s, g) => s + gameSecondsInPeriod(g, "month"), 0);
  const totalLaunches = visible.reduce((s, g) => s + (g.launches || 0), 0);

  const periodNames = { all: "Total horas", month: "Este mes", week: "Últ. 7 días", today: "Hoy" };
  document.getElementById("ringLabel").textContent = periodNames[periodMode];
  document.getElementById("updatedAt").textContent =
    `Actualizado: ${new Date(GENERATED_UNIX * 1000).toLocaleString("es-ES")}`;
  document.getElementById("totalRing").textContent =
    totalSecs >= 3600 ? `${(totalSecs / 3600).toFixed(1)}h` : `${Math.round(totalSecs / 60)}m`;
  document.getElementById("totalRingSub").textContent = `${totalLaunches} sesiones`;

  document.getElementById("top3Row").innerHTML = sortedByTime.slice(0, 3).map((g, i) => `
    <div class="ring-mini" title="${esc(g.name)}">
      <div class="mini-dot c${i}">${coverInner(g, "mini", (g.name || "?")[0].toUpperCase())}</div>
      <div class="mini-hrs">${fmtTime(g.period_secs)}</div>
      <div class="mini-name">${esc(g.name)}</div>
    </div>
  `).join("");

  const top = sortedByTime.find(g => g.period_secs > 0) || sortedByTime[0];
  const hero = document.getElementById("heroCard");
  if (top) {
    const pct = totalSecs > 0 ? Math.round((top.period_secs / totalSecs) * 100) : 0;
    const avg = top.launches > 0 ? fmtTime(top.playtime_secs / top.launches) : "—";
    const art = top.hero_rel || top.cover_rel;
    hero.innerHTML = `
      ${art ? `<img class="hero-art" src="${esc(art)}" alt="" onerror="this.remove()">` : ""}
      <div class="hero-content">
        <div>
          <div class="hero-badges">
            <span class="badge-yellow">★ #1 ${esc(periodNames[periodMode])}</span>
            <span class="badge-dark">${esc(sourceLabel(top.exe_path))}</span>
          </div>
          <div class="hero-title">${esc(top.name)}</div>
          <div class="hero-desc">
            Representa el <strong>${pct}%</strong> en este periodo.
            Última sesión: ${fmtRelative(top.last_played_unix)}.
          </div>
        </div>
        <div class="hero-bottom">
          <div class="hero-stats">
            <span class="hero-chip">⏱ ${fmtTime(top.period_secs)}</span>
            <span class="hero-chip-ghost">${top.launches} sesiones · ~${avg}/sesión</span>
          </div>
        </div>
      </div>
    `;
  } else {
    hero.innerHTML = `<div class="empty">Todavía no hay juegos visibles registrados.</div>`;
  }

  document.getElementById("kpiGrid").innerHTML = `
    <div class="card kpi">
      <div class="kpi-label">Hoy</div>
      <div class="kpi-val">${fmtTime(totalToday)}</div>
      <div class="kpi-sub">Sesiones del día</div>
    </div>
    <div class="card kpi">
      <div class="kpi-label">Últimos 7 días</div>
      <div class="kpi-val">${fmtTime(totalWeek)}</div>
      <div class="kpi-sub">Media: ${fmtTime(totalWeek / 7)}/día</div>
    </div>
    <div class="card kpi">
      <div class="kpi-label">Este mes</div>
      <div class="kpi-val">${fmtTime(totalMonth)}</div>
      <div class="kpi-sub">${MONTHS_ES[new Date().getMonth()]} ${new Date().getFullYear()}</div>
    </div>
    <div class="card kpi">
      <div class="kpi-label">Total histórico</div>
      <div class="kpi-val">${fmtTime(all.filter(g => showHidden || !hiddenSet.has(g.key)).reduce((s,g)=>s+g.playtime_secs,0))}</div>
      <div class="kpi-sub">${totalLaunches} sesiones totales</div>
    </div>
  `;

  renderChart(visible);

  const q = searchText.trim().toLowerCase();
  let rows = visible.filter(g => !q || g.name.toLowerCase().includes(q));
  rows.sort((a, b) => {
    if (sortMode === "recent") return (b.last_played_unix || 0) - (a.last_played_unix || 0);
    if (sortMode === "launches") return (b.launches || 0) - (a.launches || 0);
    if (sortMode === "name") return a.name.localeCompare(b.name, "es");
    return b.period_secs - a.period_secs;
  });

  const maxSecs = Math.max(1, ...visible.map(g => g.period_secs));
  const listEl = document.getElementById("gameList");
  if (!rows.length) {
    listEl.innerHTML = `<div class="empty">No se encontraron juegos con ese filtro.</div>`;
    return;
  }

  listEl.innerHTML = rows.map((g, idx) => {
    const pct = g.period_secs > 0 ? Math.max(3, Math.round((g.period_secs / maxSecs) * 100)) : 0;
    const totalPct = totalSecs > 0 ? Math.round((g.period_secs / totalSecs) * 100) : 0;
    const isHidden = hiddenSet.has(g.key);
    const grad = PALETTE[idx % PALETTE.length];
    return `
      <div class="row" style="opacity:${isHidden ? 0.55 : 1}">
        <div class="cover" style="background:${grad}">${coverInner(g, "cover", (g.name || "?")[0].toUpperCase())}</div>
        <div style="min-width:0">
          <div class="g-name">${esc(g.name)}</div>
          <div class="g-meta">${esc(sourceLabel(g.exe_path))} · ${fmtRelative(g.last_played_unix)}</div>
        </div>
        <div class="bar-col">
          <div class="bar-bg"><div class="bar-fill" style="width:${pct}%;background:${grad}"></div></div>
          <div class="g-meta" style="margin-top:4px">${totalPct}% del periodo</div>
        </div>
        <div class="time-col">
          <div>${fmtTime(g.period_secs)}</div>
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
document.querySelectorAll("[data-period]").forEach(btn => {
  btn.addEventListener("click", () => {
    document.querySelectorAll("[data-period]").forEach(b => b.classList.remove("active"));
    btn.classList.add("active");
    periodMode = btn.dataset.period;
    render();
  });
});
document.querySelectorAll("[data-chart]").forEach(btn => {
  btn.addEventListener("click", () => {
    document.querySelectorAll("[data-chart]").forEach(b => b.classList.remove("active"));
    btn.classList.add("active");
    chartMode = btn.dataset.chart;
    render();
  });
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
