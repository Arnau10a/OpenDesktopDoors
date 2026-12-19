#[allow(dead_code)]
#[path = "../playnite_db.rs"]
mod playnite_db;

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

const STATS_DIR: &str = r"C:\Users\arnau\Desktop\Games\Stats\Sistema";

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

fn slugify(s: &str) -> String {
    let mut out = String::new();
    let mut last_us = false;
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_us = false;
        } else if !last_us && !out.is_empty() {
            out.push('_');
            last_us = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    if out.is_empty() {
        "game".to_string()
    } else {
        out
    }
}

fn normalize_key_name(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn copy_media(src: &Path, dst: &Path) -> bool {
    if !src.exists() {
        return false;
    }
    if dst.exists() {
        return true;
    }
    fs::copy(src, dst).is_ok()
}

fn infer_exe_hint(rec: &playnite_db::PlayniteGameRecord) -> String {
    if let Some(ref dir) = rec.install_dir {
        let s = dir.to_string_lossy();
        if !s.is_empty() {
            return format!("{s}\\{}.exe", rec.name);
        }
    }
    let src = rec.source_name.to_ascii_lowercase();
    if src.contains("steam") {
        format!(
            r"C:\Program Files (x86)\Steam\steamapps\common\{}\{}.exe",
            rec.name, rec.name
        )
    } else if src.contains("epic") {
        format!(r"C:\Program Files\Epic Games\{}\{}.exe", rec.name, rec.name)
    } else if src.contains("riot") {
        format!(r"C:\Riot Games\{}\{}.exe", rec.name, rec.name)
    } else {
        format!(r"D:\Games\{}\{}.exe", rec.name, rec.name)
    }
}

fn main() {
    let stats_dir = PathBuf::from(STATS_DIR);
    let covers_dir = stats_dir.join("covers");
    let _ = fs::create_dir_all(&covers_dir);

    let stats_path = stats_dir.join("stats.json");
    let mut db: StatsDb = fs::read_to_string(&stats_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    // Map normalized game name -> existing stats.json key so we merge cleanly without duplicates.
    let mut name_to_key: HashMap<String, String> = db
        .games
        .iter()
        .map(|(k, g)| (normalize_key_name(&g.name), k.clone()))
        .collect();

    let Some(lib_dir) = playnite_db::default_playnite_library_dir() else {
        println!("No Playnite library found.");
        return;
    };

    let records = playnite_db::load_playnite_library(&lib_dir);
    println!("Playnite records loaded: {}", records.len());

    let mut imported = 0usize;
    let mut merged = 0usize;
    for rec in records {
        if rec.playtime_secs == 0 && rec.play_count == 0 {
            continue;
        }
        let norm = normalize_key_name(&rec.name);
        if norm.contains("blender") {
            continue;
        }

        let slug = slugify(&rec.name);
        let mut cover_rel = None;
        let mut hero_rel = None;
        if let Some(ref c) = rec.cover_path {
            let ext = c.extension().and_then(|e| e.to_str()).unwrap_or("jpg");
            let dst = covers_dir.join(format!("{slug}.{ext}"));
            if copy_media(c, &dst) {
                cover_rel = Some(format!("covers/{slug}.{ext}"));
            }
        }
        if let Some(ref b) = rec.background_path {
            let ext = b.extension().and_then(|e| e.to_str()).unwrap_or("jpg");
            let dst = covers_dir.join(format!("{slug}_hero.{ext}"));
            if copy_media(b, &dst) {
                hero_rel = Some(format!("covers/{slug}_hero.{ext}"));
            }
        }

        if let Some(existing_key) = name_to_key.get(&norm).cloned() {
            if let Some(g) = db.games.get_mut(&existing_key) {
                let prev = g.playtime_secs;
                if rec.playtime_secs > g.playtime_secs {
                    g.playtime_secs = rec.playtime_secs;
                }
                if rec.play_count > g.launches {
                    g.launches = rec.play_count;
                }
                if rec.last_activity_unix > g.last_played_unix {
                    g.last_played_unix = rec.last_activity_unix;
                }
                if g.cover_rel.is_none() {
                    g.cover_rel = cover_rel;
                }
                if g.hero_rel.is_none() {
                    g.hero_rel = hero_rel;
                }
                println!(
                    "MERGED: {} ({:.1}h -> {:.1}h, {} sesiones, src={})",
                    g.name,
                    prev as f64 / 3600.0,
                    g.playtime_secs as f64 / 3600.0,
                    g.launches,
                    rec.source_name
                );
                merged += 1;
            }
        } else {
            let key = format!("playnite::{norm}");
            let exe_hint = infer_exe_hint(&rec);
            println!(
                "IMPORT: {} ({:.1}h, {} sesiones, src={})",
                rec.name,
                rec.playtime_secs as f64 / 3600.0,
                rec.play_count,
                rec.source_name
            );
            db.games.insert(
                key.clone(),
                GameStat {
                    name: rec.name,
                    exe_path: exe_hint,
                    playtime_secs: rec.playtime_secs,
                    launches: rec.play_count,
                    last_played_unix: rec.last_activity_unix,
                    daily_secs: HashMap::new(),
                    cover_rel,
                    hero_rel,
                },
            );
            name_to_key.insert(norm, key);
            imported += 1;
        }
    }

    if let Ok(json) = serde_json::to_string_pretty(&db) {
        let _ = fs::write(&stats_path, json);
    }
    println!(
        "Done! Imported={imported}, Merged={merged}, TotalGames={}",
        db.games.len()
    );
}
