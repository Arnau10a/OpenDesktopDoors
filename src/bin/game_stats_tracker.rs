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

const STATS_DIR: &str = r"C:\Users\arnau\Desktop\Games\Stats\Sistema";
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
<html lang="es" data-theme="dark">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>Stats · Biblioteca de Juegos</title>
<style>
  :root {
    --bg: #09090b;
    --surface: #111114;
    --surface-2: #18181c;
    --surface-hover: #1e1e23;
    --border: rgba(255, 255, 255, 0.075);
    --border-strong: rgba(255, 255, 255, 0.14);
    --text: #f4f4f5;
    --text-2: #a1a1aa;
    --text-3: #71717a;
    --accent: #f43f5e;
    --accent-soft: rgba(244, 63, 94, 0.14);
    --heat-0: rgba(255, 255, 255, 0.045);
    --heat-1: rgba(244, 63, 94, 0.24);
    --heat-2: rgba(244, 63, 94, 0.45);
    --heat-3: rgba(244, 63, 94, 0.72);
    --heat-4: #fb7185;
    --radius: 14px;
    --radius-sm: 10px;
  }
  [data-theme="light"] {
    --bg: #fafafa;
    --surface: #ffffff;
    --surface-2: #f4f4f5;
    --surface-hover: #f1f1f4;
    --border: rgba(9, 9, 11, 0.08);
    --border-strong: rgba(9, 9, 11, 0.16);
    --text: #09090b;
    --text-2: #52525b;
    --text-3: #71717a;
    --accent: #e11d48;
    --accent-soft: rgba(225, 29, 72, 0.10);
    --heat-0: rgba(9, 9, 11, 0.055);
    --heat-1: rgba(225, 29, 72, 0.20);
    --heat-2: rgba(225, 29, 72, 0.40);
    --heat-3: rgba(225, 29, 72, 0.68);
    --heat-4: #e11d48;
  }

  * { box-sizing: border-box; margin: 0; padding: 0; }
  html { color-scheme: dark; }
  [data-theme="light"] { color-scheme: light; }
  body {
    min-height: 100vh;
    font-family: "Inter", "Segoe UI Variable Text", "Segoe UI", system-ui, -apple-system, sans-serif;
    background: var(--bg);
    color: var(--text);
    font-feature-settings: "cv02", "cv03", "cv04", "cv11";
    -webkit-font-smoothing: antialiased;
    padding: 36px 24px 64px;
    transition: background 0.2s ease, color 0.2s ease;
  }
  .tnum { font-variant-numeric: tabular-nums; }
  .wrap { max-width: 1120px; margin: 0 auto; display: flex; flex-direction: column; gap: 18px; }

  /* Header */
  header {
    display: flex; align-items: center; justify-content: space-between;
    gap: 16px; flex-wrap: wrap; padding-bottom: 6px;
  }
  .brand { display: flex; align-items: center; gap: 12px; }
  .mark {
    width: 34px; height: 34px; border-radius: 10px;
    background: var(--surface); border: 1px solid var(--border-strong);
    display: grid; place-items: center; color: var(--accent);
  }
  h1 { font-size: 18px; font-weight: 600; letter-spacing: -0.02em; }
  .subtitle { font-size: 12px; color: var(--text-3); margin-top: 1px; }

  .toolbar { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
  .seg {
    display: inline-flex; align-items: center;
    background: var(--surface); border: 1px solid var(--border);
    border-radius: 10px; padding: 3px; gap: 2px;
  }
  .seg button, .icon-btn, .chip-btn {
    border: 1px solid transparent; background: transparent; color: var(--text-2);
    font-family: inherit; font-size: 12px; font-weight: 500;
    padding: 5px 11px; border-radius: 7px; cursor: pointer;
    transition: color 0.14s ease, background 0.14s ease, border-color 0.14s ease;
  }
  .seg button:hover, .icon-btn:hover, .chip-btn:hover { color: var(--text); }
  .seg button.active {
    background: var(--surface-2); color: var(--text);
    border-color: var(--border-strong);
    box-shadow: 0 1px 2px rgba(0, 0, 0, 0.18);
  }
  .icon-btn, .chip-btn {
    background: var(--surface); border-color: var(--border);
    border-radius: 10px; padding: 7px 10px; display: inline-flex; align-items: center; gap: 6px;
  }
  .chip-btn.active { background: var(--accent-soft); border-color: var(--accent); color: var(--accent); }

  /* Card base */
  .card {
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: var(--radius);
    padding: 20px;
  }
  .card-head {
    display: flex; align-items: center; justify-content: space-between;
    gap: 12px; flex-wrap: wrap; margin-bottom: 16px;
  }
  .card-title { font-size: 13px; font-weight: 600; color: var(--text); letter-spacing: -0.01em; }
  .card-sub { font-size: 12px; color: var(--text-3); margin-top: 2px; }

  /* KPI strip */
  .kpi-strip {
    display: grid; grid-template-columns: repeat(5, 1fr);
    background: var(--surface); border: 1px solid var(--border);
    border-radius: var(--radius); overflow: hidden;
  }
  .kpi {
    padding: 18px 20px;
    border-right: 1px solid var(--border);
    display: flex; flex-direction: column; gap: 6px; min-width: 0;
  }
  .kpi:last-child { border-right: none; }
  .kpi-label { font-size: 11px; font-weight: 500; color: var(--text-3); text-transform: uppercase; letter-spacing: 0.05em; }
  .kpi-val { font-size: 24px; font-weight: 650; letter-spacing: -0.03em; line-height: 1.1; }
  .kpi-meta { font-size: 11.5px; color: var(--text-2); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  @media (max-width: 900px) {
    .kpi-strip { grid-template-columns: repeat(2, 1fr); }
    .kpi { border-bottom: 1px solid var(--border); }
    .kpi:nth-child(2n) { border-right: none; }
    .kpi:last-child { grid-column: span 2; border-right: none; border-bottom: none; }
  }

  /* Main charts grid */
  .grid-main { display: grid; grid-template-columns: 1.65fr 1fr; gap: 18px; }
  .grid-mid { display: grid; grid-template-columns: 1.65fr 1fr; gap: 18px; }
  @media (max-width: 880px) {
    .grid-main, .grid-mid { grid-template-columns: 1fr; }
  }

  /* Activity SVG Chart */
  .chart-box { position: relative; width: 100%; height: 224px; }
  .chart-box svg { width: 100%; height: 100%; display: block; overflow: visible; }
  .axis-lbl { font-size: 10.5px; fill: var(--text-3); font-variant-numeric: tabular-nums; }
  .grid-line { stroke: var(--border); stroke-width: 1; }
  .avg-line { stroke: var(--text-3); stroke-width: 1; stroke-dasharray: 4 4; opacity: 0.6; }
  .svg-bar { transition: opacity 0.14s ease, filter 0.14s ease; cursor: pointer; }
  .svg-bar:hover { filter: brightness(1.14); }
  .area-dot { cursor: pointer; transition: r 0.14s ease; }

  /* Tooltip */
  .tooltip {
    position: fixed; z-index: 999; pointer-events: none;
    background: var(--surface-2); color: var(--text);
    border: 1px solid var(--border-strong);
    border-radius: 9px; padding: 7px 11px;
    font-size: 12px; line-height: 1.35;
    box-shadow: 0 10px 28px rgba(0, 0, 0, 0.36);
    opacity: 0; transform: translate(-50%, -115%);
    transition: opacity 0.1s ease;
    white-space: nowrap;
  }
  .tooltip.show { opacity: 1; }
  .tooltip .tt-t { font-weight: 600; }
  .tooltip .tt-s { color: var(--text-2); font-size: 11px; }

  /* Donut */
  .donut-layout { display: flex; align-items: center; gap: 20px; }
  @media (max-width: 520px) { .donut-layout { flex-direction: column; } }
  .donut-wrap { position: relative; width: 168px; height: 168px; flex-shrink: 0; }
  .donut-wrap svg { width: 100%; height: 100%; transform: rotate(-90deg); }
  .donut-seg { fill: none; stroke-width: 18; cursor: pointer; transition: opacity 0.15s ease, stroke-width 0.15s ease; }
  .donut-center {
    position: absolute; inset: 0; display: flex; flex-direction: column;
    align-items: center; justify-content: center; pointer-events: none; text-align: center;
    padding: 0 18px;
  }
  .dc-val { font-size: 20px; font-weight: 650; letter-spacing: -0.02em; }
  .dc-lbl { font-size: 11px; color: var(--text-3); max-width: 100%; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; margin-top: 2px; }
  .legend { flex: 1; display: flex; flex-direction: column; gap: 9px; min-width: 0; width: 100%; }
  .leg-row {
    display: flex; align-items: center; gap: 9px; font-size: 12.5px;
    padding: 4px 6px; border-radius: 7px; cursor: pointer; transition: background 0.12s ease;
  }
  .leg-row:hover { background: var(--surface-2); }
  .leg-dot { width: 8px; height: 8px; border-radius: 50%; flex-shrink: 0; }
  .leg-name { flex: 1; min-width: 0; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; color: var(--text); }
  .leg-val { color: var(--text-2); font-size: 12px; font-variant-numeric: tabular-nums; }
  .leg-pct { color: var(--text-3); font-size: 11px; width: 34px; text-align: right; font-variant-numeric: tabular-nums; }

  /* Heatmap */
  .hm-scroll { overflow-x: auto; padding-bottom: 4px; }
  .hm-grid { display: inline-grid; grid-auto-flow: column; grid-template-rows: repeat(7, 13px); gap: 4px; }
  .hm-cell {
    width: 13px; height: 13px; border-radius: 3px;
    background: var(--heat-0); cursor: pointer;
    transition: transform 0.1s ease;
  }
  .hm-cell:hover { transform: scale(1.22); outline: 1px solid var(--border-strong); }
  .hm-cell.l1 { background: var(--heat-1); }
  .hm-cell.l2 { background: var(--heat-2); }
  .hm-cell.l3 { background: var(--heat-3); }
  .hm-cell.l4 { background: var(--heat-4); }
  .hm-cell.future { opacity: 0.25; cursor: default; }
  .hm-foot {
    display: flex; align-items: center; justify-content: space-between;
    margin-top: 12px; font-size: 11px; color: var(--text-3); gap: 12px; flex-wrap: wrap;
  }
  .hm-scale { display: inline-flex; align-items: center; gap: 4px; }
  .hm-scale i { width: 10px; height: 10px; border-radius: 2.5px; display: inline-block; background: var(--heat-0); }
  .hm-scale i.l1 { background: var(--heat-1); }
  .hm-scale i.l2 { background: var(--heat-2); }
  .hm-scale i.l3 { background: var(--heat-3); }
  .hm-scale i.l4 { background: var(--heat-4); }

  /* Weekday curve */
  .wd-chart { position: relative; width: 100%; height: 156px; }
  .wd-chart svg { width: 100%; height: 100%; display: block; overflow: visible; }
  .wd-meta { display: flex; justify-content: space-between; align-items: center; margin-top: 8px; font-size: 11px; color: var(--text-3); }

  /* Featured #1 Spotlight + Insights */
  .spotlight-grid { display: grid; grid-template-columns: 1.45fr 1fr; gap: 18px; }
  @media (max-width: 880px) { .spotlight-grid { grid-template-columns: 1fr; } }
  .hero {
    position: relative; overflow: hidden; display: flex; flex-direction: column;
    justify-content: space-between; min-height: 158px; padding: 22px 24px;
  }
  .hero-art {
    position: absolute; right: 0; top: 0; width: 56%; height: 100%;
    object-fit: cover; object-position: center; opacity: 0.42; pointer-events: none;
    mask-image: linear-gradient(to left, rgba(0,0,0,0.9) 10%, transparent 100%);
    -webkit-mask-image: linear-gradient(to left, rgba(0,0,0,0.9) 10%, transparent 100%);
  }
  [data-theme="light"] .hero-art { opacity: 0.24; }
  .hero-body { position: relative; z-index: 2; }
  .eyebrow {
    font-size: 11px; font-weight: 600; color: var(--accent);
    text-transform: uppercase; letter-spacing: 0.06em;
    display: inline-flex; align-items: center; gap: 6px;
  }
  .hero-title { font-size: 28px; font-weight: 650; letter-spacing: -0.03em; margin-top: 8px; line-height: 1.1; }
  .hero-meta { display: flex; gap: 18px; flex-wrap: wrap; margin-top: 18px; position: relative; z-index: 2; }
  .hm-item { display: flex; flex-direction: column; gap: 2px; }
  .hm-k { font-size: 10.5px; color: var(--text-3); text-transform: uppercase; letter-spacing: 0.05em; }
  .hm-v { font-size: 14px; font-weight: 600; font-variant-numeric: tabular-nums; }

  .insights {
    display: grid; grid-template-columns: 1fr 1fr; gap: 12px;
  }
  .insight-box {
    background: var(--surface-2); border: 1px solid var(--border);
    border-radius: var(--radius-sm); padding: 13px 15px;
    display: flex; flex-direction: column; gap: 3px; min-width: 0;
  }
  .ins-k { font-size: 11px; color: var(--text-3); }
  .ins-v { font-size: 16px; font-weight: 650; letter-spacing: -0.02em; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .ins-s { font-size: 11px; color: var(--text-2); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }

  /* Game table */
  .controls { display: flex; align-items: center; justify-content: space-between; gap: 10px; flex-wrap: wrap; margin-bottom: 14px; }
  .search {
    width: 240px; max-width: 100%;
    background: var(--bg); border: 1px solid var(--border);
    border-radius: 9px; padding: 7px 12px; color: var(--text);
    font-family: inherit; font-size: 12.5px; outline: none;
    transition: border-color 0.14s ease;
  }
  .search::placeholder { color: var(--text-3); }
  .search:focus { border-color: var(--border-strong); }

  .table-head, .row {
    display: grid;
    grid-template-columns: 80px 1.6fr 110px 1.1fr 84px 72px 76px 32px;
    align-items: center; gap: 14px;
  }
  .table-head {
    padding: 0 12px 10px; font-size: 11px; font-weight: 500;
    color: var(--text-3); border-bottom: 1px solid var(--border);
    text-transform: uppercase; letter-spacing: 0.04em;
  }
  .table-head .r { text-align: right; }
  .game-list { display: flex; flex-direction: column; }
  .row {
    padding: 11px 12px; border-bottom: 1px solid var(--border);
    transition: background 0.12s ease; border-radius: 8px;
  }
  .row:last-child { border-bottom: none; }
  .row:hover { background: var(--surface-hover); }
  @media (max-width: 860px) {
    .table-head { display: none; }
    .row { grid-template-columns: 76px 1fr auto 32px; }
    .col-spark, .col-bar, .col-avg, .col-ses { display: none; }
  }
  .cover {
    width: 80px; height: 42px; border-radius: 7px; overflow: hidden;
    display: grid; place-items: center; font-weight: 600; font-size: 14px;
    color: #fff; background: var(--surface-2); border: 1px solid var(--border);
  }
  .cover img { width: 100%; height: 100%; object-fit: cover; display: block; }
  .g-name { font-size: 13.5px; font-weight: 600; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .g-sub { display: flex; align-items: center; gap: 6px; margin-top: 3px; font-size: 11.5px; color: var(--text-3); }
  .src-pill {
    font-size: 10px; font-weight: 500; padding: 1px 6px; border-radius: 5px;
    background: var(--surface-2); border: 1px solid var(--border); color: var(--text-2);
  }
  .spark { width: 104px; height: 24px; display: block; }
  .bar-bg { width: 100%; height: 6px; border-radius: 999px; background: var(--heat-0); overflow: hidden; }
  .bar-fill { height: 100%; border-radius: 999px; transition: width 0.4s ease; }
  .bar-lbl { font-size: 11px; color: var(--text-3); margin-top: 4px; font-variant-numeric: tabular-nums; }
  .num-r { text-align: right; font-variant-numeric: tabular-nums; font-size: 13px; }
  .num-r.bold { font-weight: 600; color: var(--text); }
  .num-r.muted { color: var(--text-2); font-size: 12px; }
  .hide-btn {
    width: 28px; height: 28px; border-radius: 7px; border: 1px solid transparent;
    background: transparent; color: var(--text-3); cursor: pointer;
    display: grid; place-items: center; font-size: 14px; transition: 0.12s ease;
  }
  .hide-btn:hover { background: var(--accent-soft); color: var(--accent); border-color: var(--border); }
  .empty { text-align: center; padding: 32px; color: var(--text-3); font-size: 13px; }

  footer {
    text-align: center; font-size: 11px; color: var(--text-3);
    padding-top: 6px;
  }
</style>
</head>
<body>
<div class="tooltip" id="tooltip"></div>
<div class="wrap">
  <header>
    <div class="brand">
      <div class="mark">
        <svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="6" y1="12" x2="10" y2="12"/><line x1="8" y1="10" x2="8" y2="14"/><line x1="15" y1="13" x2="15.01" y2="13"/><line x1="18" y1="11" x2="18.01" y2="11"/><rect x="2" y="6" width="20" height="12" rx="4"/></svg>
      </div>
      <div>
        <h1>Estadísticas de juego</h1>
        <div class="subtitle" id="updatedAt">Actualizado automáticamente</div>
      </div>
    </div>
    <div class="toolbar">
      <div class="seg" id="periodSeg">
        <button class="active" data-period="all">Todo</button>
        <button data-period="month">Mes</button>
        <button data-period="week">7 días</button>
        <button data-period="today">Hoy</button>
      </div>
      <button class="chip-btn" id="toggleHiddenBtn">Ocultos (0)</button>
      <button class="icon-btn" id="themeBtn" title="Cambiar tema">
        <svg id="themeIcon" width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 12.79A9 9 0 1 1 11.21 3 7 7 0 0 0 21 12.79z"/></svg>
      </button>
      <button class="icon-btn" onclick="location.reload()" title="Recargar">
        <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 12a9 9 0 1 0 3-6.7L3 8"/><path d="M3 3v5h5"/></svg>
      </button>
    </div>
  </header>

  <section class="kpi-strip" id="kpiStrip"></section>

  <section class="grid-main">
    <div class="card">
      <div class="card-head">
        <div>
          <div class="card-title">Actividad</div>
          <div class="card-sub" id="chartSub">Horas jugadas por día</div>
        </div>
        <div class="toolbar">
          <div class="seg" id="chartTypeSeg">
            <button class="active" data-ctype="bar">Barras</button>
            <button data-ctype="area">Área</button>
          </div>
          <div class="seg" id="chartRangeSeg">
            <button class="active" data-chart="days">7d</button>
            <button data-chart="weeks">4s</button>
            <button data-chart="months">6m</button>
          </div>
        </div>
      </div>
      <div class="chart-box" id="activityChart"></div>
    </div>

    <div class="card">
      <div class="card-head">
        <div>
          <div class="card-title">Distribución</div>
          <div class="card-sub" id="donutSub">Cuota por juego</div>
        </div>
      </div>
      <div class="donut-layout" id="donutPanel"></div>
    </div>
  </section>

  <section class="grid-mid">
    <div class="card">
      <div class="card-head">
        <div>
          <div class="card-title">Constancia</div>
          <div class="card-sub">Mapa de actividad de las últimas 16 semanas</div>
        </div>
        <div class="subtitle tnum" id="hmSummary"></div>
      </div>
      <div class="hm-scroll"><div class="hm-grid" id="heatmap"></div></div>
      <div class="hm-foot">
        <span id="hmRange"></span>
        <span class="hm-scale">Menos <i></i><i class="l1"></i><i class="l2"></i><i class="l3"></i><i class="l4"></i> Más</span>
      </div>
    </div>

    <div class="card">
      <div class="card-head">
        <div>
          <div class="card-title">Por día de la semana</div>
          <div class="card-sub" id="wdSub">Todo el periodo</div>
        </div>
      </div>
      <div class="wd-chart" id="weekdayList"></div>
      <div class="wd-meta" id="wdMeta"></div>
    </div>
  </section>

  <section class="spotlight-grid">
    <div class="card hero" id="heroCard"></div>
    <div class="card">
      <div class="card-head" style="margin-bottom:12px">
        <div class="card-title">Resumen rápido</div>
      </div>
      <div class="insights" id="insightsGrid"></div>
    </div>
  </section>

  <section class="card">
    <div class="controls">
      <div class="toolbar">
        <input class="search" id="searchInput" type="search" placeholder="Filtrar juegos..." />
        <div id="sourceFilters" class="toolbar"></div>
      </div>
      <div class="seg" id="sortSeg">
        <button class="active" data-sort="time">Tiempo</button>
        <button data-sort="recent">Recientes</button>
        <button data-sort="launches">Sesiones</button>
        <button data-sort="avg">Media</button>
        <button data-sort="name">A–Z</button>
      </div>
    </div>
    <div class="table-head">
      <div></div>
      <div>Juego</div>
      <div>Últ. 7d</div>
      <div>Cuota</div>
      <div class="r">Tiempo</div>
      <div class="r">Media</div>
      <div class="r">Sesiones</div>
      <div></div>
    </div>
    <div class="game-list" id="gameList"></div>
  </section>

  <footer>OpenDesktopDoors · game_stats_tracker (~1 MB RAM, 0% CPU en reposo) · 100% local y sin conexión</footer>
</div>

<script>
const RAW = __STATS_DATA__;
const GENERATED_UNIX = __GENERATED_UNIX__;
const COLORS = ["#f43f5e","#60a5fa","#a78bfa","#fbbf24","#34d399","#f472b6","#38bdf8","#fb923c"];
const MONTHS_ES = ["Ene","Feb","Mar","Abr","May","Jun","Jul","Ago","Sep","Oct","Nov","Dic"];
const DAYS_SHORT = ["Dom","Lun","Mar","Mié","Jue","Vie","Sáb"];
const DAYS_LONG = ["Domingo","Lunes","Martes","Miércoles","Jueves","Viernes","Sábado"];
const WD_ORDER = [1,2,3,4,5,6,0]; // Lun -> Dom

let periodMode = "all";
let chartMode = "days";
let chartType = "bar";
let sortMode = "time";
let sourceFilter = "all";
let showHidden = false;
let searchText = "";
let hiddenSet = new Set(JSON.parse(localStorage.getItem("odd_hidden_games") || "[]"));

const savedTheme = localStorage.getItem("odd_stats_theme") || "dark";
applyTheme(savedTheme);

function applyTheme(t) {
  document.documentElement.setAttribute("data-theme", t);
  localStorage.setItem("odd_stats_theme", t);
  const icon = document.getElementById("themeIcon");
  if (!icon) return;
  icon.innerHTML = t === "light"
    ? '<circle cx="12" cy="12" r="4"/><path d="M12 2v2M12 20v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2 12h2M20 12h2M6.34 17.66l-1.41 1.41M19.07 4.93l1.41 1.41"/>'
    : '<path d="M21 12.79A9 9 0 1 1 11.21 3 7 7 0 0 0 21 12.79z"/>';
}

const tooltipEl = document.getElementById("tooltip");
function showTip(ev, title, sub) {
  tooltipEl.innerHTML = `<div class="tt-t">${esc(title)}</div>${sub ? `<div class="tt-s">${esc(sub)}</div>` : ""}`;
  tooltipEl.classList.add("show");
  moveTip(ev);
}
function moveTip(ev) {
  const x = Math.min(window.innerWidth - 90, Math.max(90, ev.clientX));
  const y = Math.max(52, ev.clientY);
  tooltipEl.style.left = x + "px";
  tooltipEl.style.top = y + "px";
}
function hideTip() { tooltipEl.classList.remove("show"); }
function bindTooltips(root) {
  root.querySelectorAll("[data-tt]").forEach(el => {
    el.addEventListener("mouseenter", e => showTip(e, el.dataset.tt, el.dataset.ts || ""));
    el.addEventListener("mousemove", moveTip);
    el.addEventListener("mouseleave", hideTip);
  });
}

function localDateKey(d) {
  return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`;
}
function parseDateKey(k) {
  const [y, m, d] = k.split("-").map(Number);
  return new Date(y, (m || 1) - 1, d || 1);
}
function todayStart() {
  const d = new Date();
  d.setHours(0, 0, 0, 0);
  return d;
}
function fmtTime(secs) {
  if (!secs || secs <= 0) return "0m";
  if (secs < 60) return `${Math.round(secs)}s`;
  if (secs < 3600) return `${Math.round(secs / 60)}m`;
  const h = secs / 3600;
  return h >= 100 ? `${Math.round(h)} h` : `${h.toFixed(1)} h`;
}
function fmtAxis(secs) {
  if (!secs) return "0";
  if (secs < 3600) return `${Math.round(secs / 60)}m`;
  return `${(secs / 3600).toFixed(secs >= 36000 ? 0 : 1)}h`;
}
function fmtRelative(unix) {
  if (!unix) return "Sin datos";
  const diff = Math.max(0, Math.floor(Date.now() / 1000) - unix);
  if (diff < 120) return "Ahora";
  if (diff < 3600) return `Hace ${Math.floor(diff / 60)}m`;
  if (diff < 86400) return "Hoy";
  if (diff < 172800) return "Ayer";
  const d = Math.floor(diff / 86400);
  if (d < 30) return `Hace ${d}d`;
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
function saveHidden() { localStorage.setItem("odd_hidden_games", JSON.stringify([...hiddenSet])); }
function getAllGames() {
  return Object.entries(RAW.games || {}).map(([key, g]) => ({ key, ...g, daily_secs: g.daily_secs || {} }));
}
function gameSecondsInPeriod(g, mode) {
  if (mode === "all") return g.playtime_secs || 0;
  const t = todayStart();
  const todayKey = localDateKey(t);
  if (mode === "today") return g.daily_secs[todayKey] || 0;
  const cutoff = new Date(t);
  if (mode === "week") cutoff.setDate(cutoff.getDate() - 6);
  else if (mode === "month") cutoff.setDate(1);
  const cutKey = localDateKey(cutoff);
  let sum = 0;
  for (const [k, v] of Object.entries(g.daily_secs)) {
    if (k >= cutKey && k <= todayKey) sum += v;
  }
  return sum;
}
function aggregateDaily(games) {
  const agg = {};
  for (const g of games) {
    for (const [k, v] of Object.entries(g.daily_secs || {})) {
      if (v > 0) agg[k] = (agg[k] || 0) + v;
    }
  }
  return agg;
}
function filterDailyByPeriod(agg, mode) {
  if (mode === "all") return agg;
  const t = todayStart();
  const todayKey = localDateKey(t);
  const out = {};
  if (mode === "today") {
    if (agg[todayKey]) out[todayKey] = agg[todayKey];
    return out;
  }
  const cutoff = new Date(t);
  if (mode === "week") cutoff.setDate(cutoff.getDate() - 6);
  else if (mode === "month") cutoff.setDate(1);
  const cutKey = localDateKey(cutoff);
  for (const [k, v] of Object.entries(agg)) {
    if (k >= cutKey && k <= todayKey && v > 0) out[k] = v;
  }
  return out;
}
function smoothMonotonePath(pts, baseY) {
  if (pts.length < 2) return "";
  let d = `M${pts[0].x},${pts[0].y}`;
  for (let i = 1; i < pts.length; i++) {
    const p0 = pts[i - 1], p1 = pts[i];
    const dx = (p1.x - p0.x) * 0.45;
    const cy0 = Math.min(baseY, p0.y);
    const cy1 = Math.min(baseY, p1.y);
    d += ` C${p0.x + dx},${cy0} ${p1.x - dx},${cy1} ${p1.x},${cy1}`;
  }
  return d;
}
function computeStreaks(agg) {
  const keys = Object.keys(agg).filter(k => agg[k] > 0).sort();
  if (!keys.length) return { current: 0, best: 0, activeDays: 0 };
  const activeSet = new Set(keys);
  let current = 0;
  const cursor = todayStart();
  if (!activeSet.has(localDateKey(cursor))) cursor.setDate(cursor.getDate() - 1);
  while (activeSet.has(localDateKey(cursor))) {
    current++;
    cursor.setDate(cursor.getDate() - 1);
  }
  let best = 1, run = 1;
  for (let i = 1; i < keys.length; i++) {
    const prev = parseDateKey(keys[i - 1]);
    const curr = parseDateKey(keys[i]);
    const diff = Math.round((curr - prev) / 86400000);
    if (diff === 1) { run++; if (run > best) best = run; }
    else if (diff > 1) { run = 1; }
  }
  return { current, best, activeDays: keys.length };
}
function coverInner(g) {
  const fallback = esc((g.name || "?")[0].toUpperCase());
  if (g.cover_rel) {
    return `<img src="${esc(g.cover_rel)}" alt="${esc(g.name)}" onerror="this.remove();this.parentElement.textContent='${fallback}'">`;
  }
  return fallback;
}
function miniSparkline(g, color) {
  const t = todayStart();
  const vals = [];
  for (let i = 6; i >= 0; i--) {
    const d = new Date(t); d.setDate(d.getDate() - i);
    vals.push(g.daily_secs[localDateKey(d)] || 0);
  }
  const maxV = Math.max(1, ...vals);
  const w = 104, h = 24, pad = 2;
  const step = (w - pad * 2) / (vals.length - 1);
  const pts = vals.map((v, i) => [pad + i * step, h - pad - (v / maxV) * (h - pad * 2)]);
  if (!vals.some(v => v > 0)) {
    return `<svg class="spark" viewBox="0 0 ${w} ${h}"><line x1="2" y1="${h-4}" x2="${w-2}" y2="${h-4}" stroke="var(--border)" stroke-width="1.5" stroke-dasharray="2 3"/></svg>`;
  }
  const path = pts.map((p, i) => (i === 0 ? `M${p[0]},${p[1]}` : `L${p[0]},${p[1]}`)).join(" ");
  return `<svg class="spark" viewBox="0 0 ${w} ${h}"><path d="${path}" fill="none" stroke="${color}" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"/></svg>`;
}

function renderActivityChart(agg) {
  const el = document.getElementById("activityChart");
  const sub = document.getElementById("chartSub");
  const today = todayStart();
  const buckets = [];
  if (chartMode === "days") {
    sub.textContent = "Horas jugadas en los últimos 7 días";
    for (let i = 6; i >= 0; i--) {
      const d = new Date(today); d.setDate(d.getDate() - i);
      const k = localDateKey(d);
      buckets.push({
        label: i === 0 ? "Hoy" : DAYS_SHORT[d.getDay()],
        full: `${DAYS_LONG[d.getDay()]} ${d.getDate()} ${MONTHS_ES[d.getMonth()]}`,
        value: agg[k] || 0, isToday: i === 0
      });
    }
  } else if (chartMode === "weeks") {
    sub.textContent = "Horas jugadas en las últimas 4 semanas";
    for (let w = 3; w >= 0; w--) {
      const end = new Date(today); end.setDate(end.getDate() - w * 7);
      const start = new Date(end); start.setDate(start.getDate() - 6);
      const sk = localDateKey(start), ek = localDateKey(end);
      let sum = 0;
      for (const [k, v] of Object.entries(agg)) if (k >= sk && k <= ek) sum += v;
      buckets.push({
        label: w === 0 ? "Esta sem." : `−${w}s`,
        full: `${start.getDate()} ${MONTHS_ES[start.getMonth()]} – ${end.getDate()} ${MONTHS_ES[end.getMonth()]}`,
        value: sum, isToday: w === 0
      });
    }
  } else {
    sub.textContent = "Horas jugadas en los últimos 6 meses";
    for (let m = 5; m >= 0; m--) {
      const d = new Date(today.getFullYear(), today.getMonth() - m, 1);
      const prefix = `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}`;
      let sum = 0;
      for (const [k, v] of Object.entries(agg)) if (k.startsWith(prefix)) sum += v;
      buckets.push({
        label: MONTHS_ES[d.getMonth()],
        full: `${MONTHS_ES[d.getMonth()]} ${d.getFullYear()}`,
        value: sum, isToday: m === 0
      });
    }
  }

  const W = 640, H = 224, padL = 42, padR = 14, padT = 16, padB = 30;
  const cw = W - padL - padR, ch = H - padT - padB;
  const rawMax = Math.max(1800, ...buckets.map(b => b.value));
  const maxV = Math.ceil(rawMax / 1800) * 1800;
  const avg = buckets.reduce((s, b) => s + b.value, 0) / buckets.length;

  let grid = "";
  for (let i = 0; i <= 4; i++) {
    const y = padT + (ch * i) / 4;
    const v = maxV * (1 - i / 4);
    grid += `<line class="grid-line" x1="${padL}" y1="${y}" x2="${W - padR}" y2="${y}"/>`;
    grid += `<text class="axis-lbl" x="${padL - 8}" y="${y + 3.5}" text-anchor="end">${fmtAxis(v)}</text>`;
  }

  const avgY = padT + ch - (avg / maxV) * ch;
  const avgLine = avg > 0
    ? `<line class="avg-line" x1="${padL}" y1="${avgY}" x2="${W - padR}" y2="${avgY}"/>`
    : "";

  let body = "";
  if (chartType === "bar") {
    const slot = cw / buckets.length;
    const bw = Math.min(48, slot * 0.56);
    body = buckets.map((b, i) => {
      const cx = padL + slot * i + slot / 2;
      const x = cx - bw / 2;
      const bh = b.value > 0 ? Math.max(4, (b.value / maxV) * ch) : 2;
      const y = padT + ch - bh;
      const fill = b.value > 0 ? (b.isToday ? "var(--accent)" : "rgba(244,63,94,0.48)") : "var(--heat-0)";
      const valLbl = b.value > 0
        ? `<text class="axis-lbl" x="${cx}" y="${y - 6}" text-anchor="middle">${fmtAxis(b.value)}</text>`
        : "";
      return `
        <g data-tt="${esc(b.full)}" data-ts="${fmtTime(b.value)}">
          <rect x="${cx - slot/2}" y="${padT}" width="${slot}" height="${ch}" fill="transparent"/>
          <rect class="svg-bar" x="${x}" y="${y}" width="${bw}" height="${bh}" rx="6" fill="${fill}"/>
          ${valLbl}
          <text class="axis-lbl" x="${cx}" y="${H - 10}" text-anchor="middle" style="fill:${b.isToday ? 'var(--text)' : 'var(--text-3)'}">${esc(b.label)}</text>
        </g>`;
    }).join("");
  } else {
    const step = buckets.length > 1 ? cw / (buckets.length - 1) : cw;
    const pts = buckets.map((b, i) => ({ x: padL + i * step, y: padT + ch - (b.value / maxV) * ch, ...b }));
    const baseY = padT + ch;
    const linePath = smoothMonotonePath(pts, baseY);
    const areaPath = `${linePath} L${pts[pts.length - 1].x},${baseY} L${pts[0].x},${baseY} Z`;
    const dots = pts.map(p => `
      <g data-tt="${esc(p.full)}" data-ts="${fmtTime(p.value)}">
        <circle cx="${p.x}" cy="${p.y}" r="14" fill="transparent"/>
        <circle class="area-dot" cx="${p.x}" cy="${p.y}" r="${p.isToday ? 4.5 : 3.5}" fill="${p.value > 0 ? 'var(--accent)' : 'var(--surface-2)'}" stroke="${p.value > 0 ? 'var(--surface)' : 'var(--accent)'}" stroke-width="2"/>
        <text class="axis-lbl" x="${p.x}" y="${H - 10}" text-anchor="middle" style="fill:${p.isToday ? 'var(--text)' : 'var(--text-3)'}">${esc(p.label)}</text>
      </g>`).join("");
    body = `
      <defs>
        <linearGradient id="areaGrad" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stop-color="#f43f5e" stop-opacity="0.28"/>
          <stop offset="100%" stop-color="#f43f5e" stop-opacity="0"/>
        </linearGradient>
      </defs>
      <path d="${areaPath}" fill="url(#areaGrad)"/>
      <path d="${linePath}" fill="none" stroke="var(--accent)" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"/>
      ${dots}`;
  }

  el.innerHTML = `<svg viewBox="0 0 ${W} ${H}" preserveAspectRatio="xMidYMid meet">${grid}${avgLine}${body}</svg>`;
  bindTooltips(el);
}

function renderDonut(sorted, totalSecs) {
  const el = document.getElementById("donutPanel");
  const active = sorted.filter(g => g.period_secs > 0);
  if (!active.length || totalSecs <= 0) {
    el.innerHTML = `<div class="empty" style="width:100%">Sin tiempo registrado en este periodo.</div>`;
    return;
  }
  const top = active.slice(0, 5);
  const rest = active.slice(5).reduce((s, g) => s + g.period_secs, 0);
  const items = top.map((g, i) => ({ name: g.name, secs: g.period_secs, color: COLORS[i % COLORS.length] }));
  if (rest > 0) items.push({ name: "Otros", secs: rest, color: "#52525b" });

  const r = 64, c = 2 * Math.PI * r;
  let offset = 0;
  const segs = items.map((it, i) => {
    const len = (it.secs / totalSecs) * c;
    const gap = items.length > 1 ? 2.2 : 0;
    const dash = Math.max(0.5, len - gap);
    const pct = Math.round((it.secs / totalSecs) * 100);
    const s = `<circle class="donut-seg" cx="84" cy="84" r="${r}" stroke="${it.color}" stroke-dasharray="${dash} ${c - dash}" stroke-dashoffset="${-offset}" data-idx="${i}" data-tt="${esc(it.name)}" data-ts="${fmtTime(it.secs)} · ${pct}%"/>`;
    offset += len;
    return s;
  }).join("");

  const legend = items.map((it, i) => {
    const pct = Math.round((it.secs / totalSecs) * 100);
    return `
      <div class="leg-row" data-idx="${i}">
        <span class="leg-dot" style="background:${it.color}"></span>
        <span class="leg-name">${esc(it.name)}</span>
        <span class="leg-val">${fmtTime(it.secs)}</span>
        <span class="leg-pct">${pct}%</span>
      </div>`;
  }).join("");

  el.innerHTML = `
    <div class="donut-wrap">
      <svg viewBox="0 0 168 168">${segs}</svg>
      <div class="donut-center">
        <div class="dc-val tnum" id="dcVal">${fmtTime(totalSecs)}</div>
        <div class="dc-lbl" id="dcLbl">Total</div>
      </div>
    </div>
    <div class="legend">${legend}</div>`;

  const dcVal = el.querySelector("#dcVal");
  const dcLbl = el.querySelector("#dcLbl");
  const allSegs = el.querySelectorAll(".donut-seg");
  const highlight = idx => {
    const it = items[idx];
    dcVal.textContent = fmtTime(it.secs);
    dcLbl.textContent = it.name;
    allSegs.forEach(s => { s.style.opacity = s.dataset.idx == idx ? "1" : "0.28"; });
  };
  const reset = () => {
    dcVal.textContent = fmtTime(totalSecs);
    dcLbl.textContent = "Total";
    allSegs.forEach(s => { s.style.opacity = "1"; });
  };
  el.querySelectorAll("[data-idx]").forEach(node => {
    node.addEventListener("mouseenter", () => highlight(node.dataset.idx));
    node.addEventListener("mouseleave", reset);
  });
  bindTooltips(el);
}

function renderHeatmap(agg) {
  const el = document.getElementById("heatmap");
  const today = todayStart();
  const day = (today.getDay() + 6) % 7;
  const start = new Date(today);
  start.setDate(start.getDate() - day - 15 * 7);
  const totalCells = 16 * 7;

  const maxV = Math.max(1800, ...Object.values(agg));
  let activeInRange = 0, cells = "";
  for (let i = 0; i < totalCells; i++) {
    const d = new Date(start); d.setDate(start.getDate() + i);
    const k = localDateKey(d);
    const isFuture = d > today;
    const v = agg[k] || 0;
    if (!isFuture && v > 0) activeInRange++;
    let cls = "hm-cell";
    if (isFuture) cls += " future";
    else if (v > 0) {
      const r = v / maxV;
      cls += r > 0.75 ? " l4" : r > 0.5 ? " l3" : r > 0.25 ? " l2" : " l1";
    }
    const label = `${d.getDate()} ${MONTHS_ES[d.getMonth()]} ${d.getFullYear()}`;
    cells += `<div class="${cls}" ${isFuture ? "" : `data-tt="${esc(label)}" data-ts="${v > 0 ? fmtTime(v) : "Sin actividad"}"`}></div>`;
  }
  el.innerHTML = cells;
  document.getElementById("hmSummary").textContent = `${activeInRange} días activos`;
  document.getElementById("hmRange").textContent =
    `${start.getDate()} ${MONTHS_ES[start.getMonth()]} – ${today.getDate()} ${MONTHS_ES[today.getMonth()]}`;
  bindTooltips(el);
}

function renderWeekdays(periodAgg, mode) {
  const now = new Date();
  const subNames = {
    all: "Todo el registro diario",
    month: `Este mes (${MONTHS_ES[now.getMonth()]})`,
    week: "Últimos 7 días",
    today: "Solo hoy"
  };
  document.getElementById("wdSub").textContent = subNames[mode] || subNames.all;

  const totals = [0,0,0,0,0,0,0];
  for (const [k, v] of Object.entries(periodAgg)) totals[parseDateKey(k).getDay()] += v;
  const maxV = Math.max(1800, ...totals);
  const realMax = Math.max(0, ...totals);
  const peakIdx = totals.indexOf(realMax);
  const totalSum = totals.reduce((a, b) => a + b, 0);

  const W = 380, H = 156, padL = 22, padR = 22, padT = 22, padB = 28;
  const cw = W - padL - padR, ch = H - padT - padB;
  const baseY = padT + ch;
  const step = cw / 6;

  const pts = WD_ORDER.map((wd, i) => {
    const v = totals[wd];
    return {
      wd,
      label: DAYS_SHORT[wd],
      full: DAYS_LONG[wd],
      value: v,
      x: padL + i * step,
      y: baseY - (v / maxV) * ch,
      isPeak: realMax > 0 && wd === peakIdx
    };
  });

  const linePath = smoothMonotonePath(pts, baseY);
  const areaPath = `${linePath} L${pts[pts.length - 1].x},${baseY} L${pts[0].x},${baseY} Z`;

  let grid = "";
  for (let i = 0; i <= 2; i++) {
    const y = padT + (ch * i) / 2;
    grid += `<line class="grid-line" x1="${padL}" y1="${y}" x2="${W - padR}" y2="${y}"/>`;
  }

  const guides = pts.map(p =>
    `<line x1="${p.x}" y1="${padT}" x2="${p.x}" y2="${baseY}" stroke="var(--border)" stroke-width="1" stroke-dasharray="2 4" opacity="0.55"/>`
  ).join("");

  const dots = pts.map(p => {
    const valTxt = p.value > 0
      ? `<text class="axis-lbl" x="${p.x}" y="${Math.max(11, p.y - 9)}" text-anchor="middle" style="fill:${p.isPeak ? 'var(--text)' : 'var(--text-2)'}">${fmtAxis(p.value)}</text>`
      : "";
    return `
      <g data-tt="${esc(p.full)}" data-ts="${p.value > 0 ? fmtTime(p.value) : "Sin sesiones"}">
        <rect x="${p.x - step/2}" y="${padT}" width="${step}" height="${ch + 20}" fill="transparent"/>
        <circle cx="${p.x}" cy="${p.y}" r="${p.isPeak ? 5 : 3.5}" fill="${p.value > 0 ? 'var(--accent)' : 'var(--surface-2)'}" stroke="${p.value > 0 ? 'var(--surface)' : 'var(--text-3)'}" stroke-width="1.8"/>
        ${valTxt}
        <text class="axis-lbl" x="${p.x}" y="${H - 8}" text-anchor="middle" style="fill:${p.isPeak ? 'var(--text)' : 'var(--text-3)'};font-weight:${p.isPeak ? '600' : '400'}">${p.label}</text>
      </g>`;
  }).join("");

  const el = document.getElementById("weekdayList");
  el.innerHTML = `
    <svg viewBox="0 0 ${W} ${H}" preserveAspectRatio="xMidYMid meet">
      <defs>
        <linearGradient id="wdGrad" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stop-color="#f43f5e" stop-opacity="0.30"/>
          <stop offset="100%" stop-color="#f43f5e" stop-opacity="0.02"/>
        </linearGradient>
      </defs>
      ${grid}${guides}
      <line x1="${padL}" y1="${baseY}" x2="${W - padR}" y2="${baseY}" stroke="var(--border-strong)" stroke-width="1.2"/>
      <path d="${areaPath}" fill="url(#wdGrad)"/>
      <path d="${linePath}" fill="none" stroke="var(--accent)" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"/>
      ${dots}
    </svg>`;
  bindTooltips(el);

  const metaEl = document.getElementById("wdMeta");
  metaEl.innerHTML = totalSum > 0
    ? `<span>Total: <strong class="tnum" style="color:var(--text)">${fmtTime(totalSum)}</strong></span><span>Pico: <strong style="color:var(--text)">${DAYS_LONG[peakIdx]}</strong></span>`
    : `<span>Sin sesiones diarias registradas en este periodo</span>`;

  return { totals, peakIdx };
}

function render() {
  const all = getAllGames();
  const hiddenCount = all.filter(g => hiddenSet.has(g.key)).length;
  const toggleBtn = document.getElementById("toggleHiddenBtn");
  toggleBtn.textContent = showHidden ? `Ocultar (${hiddenCount})` : `Ocultos (${hiddenCount})`;
  toggleBtn.classList.toggle("active", showHidden);

  const visibleAll = all.filter(g => showHidden || !hiddenSet.has(g.key));
  const visible = visibleAll.map(g => ({ ...g, period_secs: gameSecondsInPeriod(g, periodMode) }));
  const agg = aggregateDaily(visibleAll);
  const periodAgg = filterDailyByPeriod(agg, periodMode);
  const streaks = computeStreaks(agg);

  const sortedByTime = [...visible].sort((a, b) => b.period_secs - a.period_secs);
  const totalSecs = visible.reduce((s, g) => s + g.period_secs, 0);
  const totalHist = visibleAll.reduce((s, g) => s + (g.playtime_secs || 0), 0);
  const totalToday = visibleAll.reduce((s, g) => s + gameSecondsInPeriod(g, "today"), 0);
  const totalWeek = visibleAll.reduce((s, g) => s + gameSecondsInPeriod(g, "week"), 0);
  const totalMonth = visibleAll.reduce((s, g) => s + gameSecondsInPeriod(g, "month"), 0);
  const totalLaunches = visibleAll.reduce((s, g) => s + (g.launches || 0), 0);
  const avgSession = totalLaunches > 0 ? totalHist / totalLaunches : 0;

  const now = new Date();
  const monthPrefix = `${now.getFullYear()}-${String(now.getMonth() + 1).padStart(2, "0")}`;
  const monthActiveDays = Object.keys(agg).filter(k => k.startsWith(monthPrefix) && agg[k] > 0).length;

  document.getElementById("updatedAt").textContent =
    `Actualizado ${new Date(GENERATED_UNIX * 1000).toLocaleString("es-ES", { dateStyle: "medium", timeStyle: "short" })} · ${visibleAll.length} juegos`;

  document.getElementById("kpiStrip").innerHTML = `
    <div class="kpi">
      <div class="kpi-label">Hoy</div>
      <div class="kpi-val tnum">${fmtTime(totalToday)}</div>
      <div class="kpi-meta">${totalToday > 0 ? "Activo hoy" : "Sin sesiones hoy"}</div>
    </div>
    <div class="kpi">
      <div class="kpi-label">7 días</div>
      <div class="kpi-val tnum">${fmtTime(totalWeek)}</div>
      <div class="kpi-meta">Media ${fmtTime(totalWeek / 7)}/día</div>
    </div>
    <div class="kpi">
      <div class="kpi-label">Este mes</div>
      <div class="kpi-val tnum">${fmtTime(totalMonth)}</div>
      <div class="kpi-meta">${monthActiveDays} ${monthActiveDays === 1 ? "día activo" : "días activos"}</div>
    </div>
    <div class="kpi">
      <div class="kpi-label">Racha actual</div>
      <div class="kpi-val tnum">${streaks.current} ${streaks.current === 1 ? "día" : "días"}</div>
      <div class="kpi-meta">Mejor: ${streaks.best} ${streaks.best === 1 ? "día" : "días"}</div>
    </div>
    <div class="kpi">
      <div class="kpi-label">Sesión media</div>
      <div class="kpi-val tnum">${fmtTime(avgSession)}</div>
      <div class="kpi-meta">${totalLaunches} sesiones · ${fmtTime(totalHist)} total</div>
    </div>
  `;

  renderActivityChart(agg);
  renderDonut(sortedByTime, totalSecs);
  renderHeatmap(agg);
  const { totals: wdTotals, peakIdx } = renderWeekdays(periodAgg, periodMode);

  let peakDayKey = null, peakDayVal = 0;
  for (const [k, v] of Object.entries(periodAgg)) {
    if (v > peakDayVal) { peakDayVal = v; peakDayKey = k; }
  }
  const periodActiveDays = Object.keys(periodAgg).filter(k => periodAgg[k] > 0).length;
  const peakDaySub = peakDayKey
    ? (() => { const d = parseDateKey(peakDayKey); return `${d.getDate()} ${MONTHS_ES[d.getMonth()]} ${d.getFullYear()}`; })()
    : "Sin datos";

  const bySrc = {};
  for (const g of visibleAll) {
    const s = sourceLabel(g.exe_path);
    bySrc[s] = (bySrc[s] || 0) + (g.playtime_secs || 0);
  }
  const topSrc = Object.entries(bySrc).sort((a, b) => b[1] - a[1])[0];
  const topSrcPct = topSrc && totalHist > 0 ? Math.round((topSrc[1] / totalHist) * 100) : 0;

  const periodNames = { all: "Total histórico", month: "Este mes", week: "Últimos 7 días", today: "Hoy" };
  const top = sortedByTime.find(g => g.period_secs > 0) || sortedByTime[0];
  const hero = document.getElementById("heroCard");
  if (top) {
    const pct = totalSecs > 0 ? Math.round((top.period_secs / totalSecs) * 100) : 0;
    const avg = top.launches > 0 ? fmtTime(top.playtime_secs / top.launches) : "—";
    const art = top.hero_rel || top.cover_rel;
    hero.innerHTML = `
      ${art ? `<img class="hero-art" src="${esc(art)}" alt="" onerror="this.remove()">` : ""}
      <div class="hero-body">
        <div class="eyebrow">● Más jugado · ${esc(periodNames[periodMode])}</div>
        <div class="hero-title">${esc(top.name)}</div>
      </div>
      <div class="hero-meta">
        <div class="hm-item"><span class="hm-k">Tiempo</span><span class="hm-v">${fmtTime(top.period_secs)}</span></div>
        <div class="hm-item"><span class="hm-k">Cuota</span><span class="hm-v">${pct}%</span></div>
        <div class="hm-item"><span class="hm-k">Sesiones</span><span class="hm-v">${top.launches}</span></div>
        <div class="hm-item"><span class="hm-k">Media</span><span class="hm-v">${avg}</span></div>
        <div class="hm-item"><span class="hm-k">Última vez</span><span class="hm-v">${fmtRelative(top.last_played_unix)}</span></div>
      </div>
    `;
  } else {
    hero.innerHTML = `<div class="empty">Todavía no hay juegos registrados.</div>`;
  }

  document.getElementById("insightsGrid").innerHTML = `
    <div class="insight-box">
      <div class="ins-k">Día más activo</div>
      <div class="ins-v">${wdTotals[peakIdx] > 0 ? DAYS_LONG[peakIdx] : "—"}</div>
      <div class="ins-s">${wdTotals[peakIdx] > 0 ? fmtTime(wdTotals[peakIdx]) + " acumulados" : "Sin datos"}</div>
    </div>
    <div class="insight-box">
      <div class="ins-k">Pico diario</div>
      <div class="ins-v tnum">${peakDayVal > 0 ? fmtTime(peakDayVal) : "—"}</div>
      <div class="ins-s">${esc(peakDaySub)}</div>
    </div>
    <div class="insight-box">
      <div class="ins-k">Días con actividad</div>
      <div class="ins-v tnum">${periodActiveDays}</div>
      <div class="ins-s">${esc(periodNames[periodMode])}</div>
    </div>
    <div class="insight-box">
      <div class="ins-k">Origen principal</div>
      <div class="ins-v">${topSrc ? esc(topSrc[0]) : "—"}</div>
      <div class="ins-s">${topSrc ? topSrcPct + "% del total" : "Sin datos"}</div>
    </div>
  `;

  const sources = [...new Set(visibleAll.map(g => sourceLabel(g.exe_path)))].sort();
  const srcBox = document.getElementById("sourceFilters");
  if (sources.length > 1) {
    srcBox.innerHTML = ["all", ...sources].map(s =>
      `<button class="chip-btn ${sourceFilter === s ? "active" : ""}" data-src="${esc(s)}">${s === "all" ? "Todos" : esc(s)}</button>`
    ).join("");
    srcBox.querySelectorAll("[data-src]").forEach(btn => {
      btn.addEventListener("click", () => { sourceFilter = btn.dataset.src; render(); });
    });
  } else {
    srcBox.innerHTML = "";
    sourceFilter = "all";
  }

  const q = searchText.trim().toLowerCase();
  let rows = visible.filter(g =>
    (!q || g.name.toLowerCase().includes(q)) &&
    (sourceFilter === "all" || sourceLabel(g.exe_path) === sourceFilter)
  );
  rows.sort((a, b) => {
    if (sortMode === "recent") return (b.last_played_unix || 0) - (a.last_played_unix || 0);
    if (sortMode === "launches") return (b.launches || 0) - (a.launches || 0);
    if (sortMode === "avg") return ((b.launches ? b.playtime_secs / b.launches : 0) - (a.launches ? a.playtime_secs / a.launches : 0));
    if (sortMode === "name") return a.name.localeCompare(b.name, "es");
    return b.period_secs - a.period_secs;
  });

  const maxSecs = Math.max(1, ...visible.map(g => g.period_secs));
  const listEl = document.getElementById("gameList");
  if (!rows.length) {
    listEl.innerHTML = `<div class="empty">No hay juegos que coincidan con el filtro.</div>`;
    return;
  }

  listEl.innerHTML = rows.map((g, idx) => {
    const pct = g.period_secs > 0 ? Math.max(3, Math.round((g.period_secs / maxSecs) * 100)) : 0;
    const share = totalSecs > 0 ? Math.round((g.period_secs / totalSecs) * 100) : 0;
    const isHidden = hiddenSet.has(g.key);
    const col = COLORS[idx % COLORS.length];
    const avg = g.launches > 0 ? fmtTime(g.playtime_secs / g.launches) : "—";
    return `
      <div class="row" style="opacity:${isHidden ? 0.5 : 1}">
        <div class="cover">${coverInner(g)}</div>
        <div style="min-width:0">
          <div class="g-name">${esc(g.name)}</div>
          <div class="g-sub"><span class="src-pill">${esc(sourceLabel(g.exe_path))}</span><span>${fmtRelative(g.last_played_unix)}</span></div>
        </div>
        <div class="col-spark">${miniSparkline(g, col)}</div>
        <div class="col-bar">
          <div class="bar-bg"><div class="bar-fill" style="width:${pct}%;background:${col}"></div></div>
          <div class="bar-lbl">${share}% del periodo</div>
        </div>
        <div class="num-r bold">${fmtTime(g.period_secs)}</div>
        <div class="num-r muted col-avg">${avg}</div>
        <div class="num-r muted col-ses">${g.launches}</div>
        <button class="hide-btn" data-key="${esc(g.key)}" title="${isHidden ? "Mostrar" : "Ocultar"}">${isHidden ? "↺" : "×"}</button>
      </div>`;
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

document.getElementById("searchInput").addEventListener("input", e => { searchText = e.target.value; render(); });
document.getElementById("toggleHiddenBtn").addEventListener("click", () => { showHidden = !showHidden; render(); });
document.getElementById("themeBtn").addEventListener("click", () => {
  applyTheme(document.documentElement.getAttribute("data-theme") === "dark" ? "light" : "dark");
});
document.querySelectorAll("[data-period]").forEach(btn => {
  btn.addEventListener("click", () => {
    document.querySelectorAll("[data-period]").forEach(b => b.classList.remove("active"));
    btn.classList.add("active"); periodMode = btn.dataset.period; render();
  });
});
document.querySelectorAll("[data-chart]").forEach(btn => {
  btn.addEventListener("click", () => {
    document.querySelectorAll("[data-chart]").forEach(b => b.classList.remove("active"));
    btn.classList.add("active"); chartMode = btn.dataset.chart; render();
  });
});
document.querySelectorAll("[data-ctype]").forEach(btn => {
  btn.addEventListener("click", () => {
    document.querySelectorAll("[data-ctype]").forEach(b => b.classList.remove("active"));
    btn.classList.add("active"); chartType = btn.dataset.ctype; render();
  });
});
document.querySelectorAll("[data-sort]").forEach(btn => {
  btn.addEventListener("click", () => {
    document.querySelectorAll("[data-sort]").forEach(b => b.classList.remove("active"));
    btn.classList.add("active"); sortMode = btn.dataset.sort; render();
  });
});

render();
</script>
</body>
</html>
"##;
