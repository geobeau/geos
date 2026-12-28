use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Cursor, Write};
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::bookorbit::RemoteBook;

pub const STATE_DIR: &str = "/mnt/us/apps/state";
pub const POSITIONS_PATH: &str = "/mnt/us/apps/state/positions.tsv";
const POSITIONS_TMP_PATH: &str = "/mnt/us/apps/state/positions.tsv.tmp";
pub const SETTINGS_PATH: &str = "/mnt/us/apps/state/settings.txt";
const SETTINGS_TMP_PATH: &str = "/mnt/us/apps/state/settings.txt.tmp";
pub const CACHE_DIR: &str = "/mnt/us/apps/cache";
pub const REMOTE_PROGRESS_PATH: &str = "/mnt/us/apps/cache/remote_progress.tsv";
const REMOTE_PROGRESS_TMP_PATH: &str = "/mnt/us/apps/cache/remote_progress.tsv.tmp";
const CC_DB_PATH: &str = "/var/local/cc.db";
const SCAN_ROOT: &str = "/mnt/us";

const CC_DB_QUERY: &str = "select p_titles_0_nominal, p_credits_0_name_collation, p_location, p_percentFinished, p_thumbnail, p_lastAccess, p_mimeType from Entries where p_type='Entry:Item' and p_isVisibleInHome=1 and p_location is not null";

const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x00000100000001b3;

#[derive(Clone, Debug)]
pub struct Book {
    pub title: String,
    pub author: String,
    pub path: String,
    pub format: String,
    pub percent: u8,
    pub thumbnail: Option<String>,
    pub sort_key: i64,
    pub sort_src: &'static str,
    pub remote: Option<RemoteBook>,
    pub bookorbit_id: Option<String>,
    pub bookorbit_file_id: Option<String>,
}

impl Book {
    pub fn bookorbit_cover_key(&self) -> Option<&str> {
        self.remote
            .as_ref()
            .map(|r| r.id.as_str())
            .or(self.bookorbit_file_id.as_deref())
            .or(self.bookorbit_id.as_deref())
            .filter(|s| !s.is_empty())
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SavedPos {
    pub page: i32,
    pub total: i32,
    pub font_size: f32,
    pub ts: u64,
    pub chapter: i32,
    pub chapter_page: i32,
    pub percent: i32,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Settings {
    pub auto_download: bool,
    pub night_mode: bool,
    pub tz_offset_mins: Option<i32>,
}

static POSITIONS: Mutex<Option<HashMap<String, SavedPos>>> = Mutex::new(None);
static REMOTE_PROGRESS: Mutex<Option<HashMap<String, (u8, i64)>>> = Mutex::new(None);

pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h = FNV_OFFSET_BASIS;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

pub fn supported_format(path: &str) -> Option<&'static str> {
    let ext = Path::new(path).extension()?.to_str()?;
    match ext.to_ascii_lowercase().as_str() {
        "pdf" => Some("pdf"),
        "epub" => Some("epub"),
        _ => None,
    }
}

pub fn clean_title(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    for i in 0..chars.len() {
        if chars[i] == '_' && i + 1 < chars.len() && chars[i + 1] == ' ' {
            out.push(':');
        } else {
            out.push(chars[i]);
        }
    }
    out
}

pub fn parse_filename(path: &str) -> (String, String) {
    let stem = Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let stem_clean = stem.replace('_', " ");
    let collapsed = stem_clean.split_whitespace().collect::<Vec<_>>().join(" ");

    if let Some((left, right)) = collapsed.split_once(" - ") {
        let right_t = right.trim();
        let left_t = left.trim();
        if !right_t.is_empty() {
            if !left_t.chars().any(|c| c.is_alphabetic()) {
                return (right_t.to_string(), String::new());
            }
            if !left_t.is_empty() {
                return (right_t.to_string(), left_t.to_string());
            }
        }
    }
    (collapsed, String::new())
}

pub fn book_from_file(path: &str) -> Option<Book> {
    let fmt = supported_format(path)?;
    let (mut title, mut author) = parse_filename(path);

    if let Ok(doc) = mupdf::Document::open(path) {
        if let Ok(t) = doc.metadata(mupdf::MetadataName::Title) {
            let trimmed = t.trim();
            if !trimmed.is_empty() {
                title = trimmed.to_string();
            }
        }
        if let Ok(a) = doc.metadata(mupdf::MetadataName::Author) {
            let trimmed = a.trim();
            if !trimmed.is_empty() {
                author = trimmed.to_string();
            }
        }
    }

    let mtime = file_mtime_secs(path);
    let state_ts = position_timestamp(path).unwrap_or(0) as i64;
    let (sort_key, sort_src) = pick_sort_key(0, mtime, state_ts);

    Some(Book {
        title,
        author,
        path: path.to_string(),
        format: fmt.to_ascii_uppercase(),
        percent: display_percent(path, 0),
        thumbnail: None,
        sort_key,
        sort_src,
        remote: None,
        bookorbit_id: None,
        bookorbit_file_id: None,
    })
}

fn file_mtime_secs(path: &str) -> i64 {
    fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn normalize_catalog_ts(raw: i64) -> i64 {
    if raw > 100_000_000_000 {
        raw / 1000
    } else if raw > 0 {
        raw
    } else {
        0
    }
}

fn pick_sort_key(catalog_ts: i64, mtime: i64, state_ts: i64) -> (i64, &'static str) {
    let mut best = 0i64;
    let mut src: &'static str = "none";
    if catalog_ts > 0 {
        best = catalog_ts;
        src = "catalog";
    }
    if mtime > best {
        best = mtime;
        src = "mtime";
    }
    if state_ts > best {
        best = state_ts;
        src = "state";
    }
    (best, src)
}

fn is_ignored_path(path: &str) -> bool {
    path.contains("/koreader/") || path.contains("/apps/")
}

fn walk_dir(dir: &Path, out: &mut Vec<String>) {
    let entries = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let Some(ps) = p.to_str() else {
            continue;
        };
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };
        if ft.is_dir() {
            let with_slash = format!("{}/", ps);
            if !is_ignored_path(&with_slash) {
                walk_dir(&p, out);
            }
        } else if ft.is_file() {
            if supported_format(ps).is_some() && !is_ignored_path(ps) {
                out.push(ps.to_string());
            }
        }
    }
}

fn load_catalog() -> Vec<(i64, Book)> {
    let ignore_author = std::env::var("KR_IGNORE_AUTHOR")
        .ok()
        .map(|s| s.to_lowercase())
        .filter(|s| !s.is_empty());

    let output = match Command::new("sqlite3")
        .args([
            "-readonly",
            "-separator",
            "\x1f",
            "-newline",
            "\x1e",
            CC_DB_PATH,
            CC_DB_QUERY,
        ])
        .output()
    {
        Ok(o) => o,
        Err(e) => {
            eprintln!("[kr] sqlite3 catalog failed: {}", e);
            return Vec::new();
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        eprintln!("[kr] sqlite3 catalog failed: {}", stderr.trim());
        return Vec::new();
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut items = Vec::new();

    for record in stdout.split('\x1e') {
        if record.is_empty() {
            continue;
        }
        let cols: Vec<&str> = record.split('\x1f').collect();
        if cols.len() < 7 {
            continue;
        }
        let raw_title = cols[0];
        let raw_author = cols[1];
        let location = cols[2];
        let pct_str = cols[3];
        let thumb = cols[4];
        let last_access_str = cols[5];
        let mime = cols[6];

        if location.is_empty() {
            continue;
        }
        if mime.starts_with("text/") || mime == "text/x-shellscript" {
            continue;
        }

        let author_blank = raw_author.trim().is_empty()
            || ignore_author
                .as_deref()
                .map(|ign| raw_author.to_lowercase().contains(ign))
                .unwrap_or(false);

        let (mut title, author) = if let Some((t_part, rest)) = raw_title.split_once(" -- ") {
            let a_part = rest.split(" -- ").next().unwrap_or("").trim();
            let chosen_author = if author_blank {
                a_part
            } else {
                raw_author.trim()
            };
            (clean_title(t_part.trim()), clean_title(chosen_author))
        } else {
            let chosen_author = if author_blank { "" } else { raw_author.trim() };
            (clean_title(raw_title.trim()), chosen_author.to_string())
        };

        if title.is_empty() {
            title = parse_filename(location).0;
        }

        let format = Path::new(location)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_uppercase())
            .unwrap_or_else(|| "?".to_string());

        let percent = pct_str
            .trim()
            .parse::<f64>()
            .ok()
            .map(|v| v.round().clamp(0.0, 100.0) as u8)
            .unwrap_or(0);

        let thumbnail = if thumb.is_empty() {
            None
        } else {
            Some(thumb.to_string())
        };

        let catalog_ts = last_access_str.trim().parse::<i64>().unwrap_or(0);

        items.push((
            catalog_ts,
            Book {
                title,
                author,
                path: location.to_string(),
                format,
                percent,
                thumbnail,
                sort_key: 0,
                sort_src: "none",
                remote: None,
                bookorbit_id: None,
                bookorbit_file_id: None,
            },
        ));
    }

    items
}

pub fn load() -> Vec<Book> {
    let mut entries = load_catalog();
    let mut seen: HashSet<String> = entries.iter().map(|(_, b)| b.path.clone()).collect();

    let mut walked = Vec::new();
    walk_dir(Path::new(SCAN_ROOT), &mut walked);

    for path in walked {
        if seen.contains(&path) {
            continue;
        }
        seen.insert(path.clone());
        if let Some(book) = book_from_file(&path) {
            entries.push((0, book));
        }
    }

    for (raw_catalog_ts, book) in &mut entries {
        let catalog_ts = normalize_catalog_ts(*raw_catalog_ts);
        let mtime = file_mtime_secs(&book.path);
        let state_ts = position_timestamp(&book.path).unwrap_or(0) as i64;
        let (key, src) = pick_sort_key(catalog_ts, mtime, state_ts);
        book.sort_key = key;
        book.sort_src = src;
        book.percent = display_percent(&book.path, book.percent);
    }

    let mut books: Vec<Book> = entries.into_iter().map(|(_, b)| b).collect();
    books.sort_by(|a, b| b.sort_key.cmp(&a.sort_key));
    eprintln!("[kr] library: {} books", books.len());
    books
}

pub fn sort_books(books: &mut [Book]) {
    books.sort_by(|a, b| b.sort_key.cmp(&a.sort_key));
    for (idx, book) in books.iter().take(5).enumerate() {
        eprintln!(
            "[kr] order #{} key={} src={} {}",
            idx + 1,
            book.sort_key,
            book.sort_src,
            book.title
        );
    }
}

pub fn refresh_sort_keys(books: &mut [Book]) {
    for book in books.iter_mut() {
        if book.remote.is_some() {
            continue;
        }
        let mtime = file_mtime_secs(&book.path);
        let state_ts = position_timestamp(&book.path).unwrap_or(0) as i64;
        let mut best = if book.sort_src == "catalog" {
            book.sort_key
        } else {
            0
        };
        let mut src = if best > 0 { "catalog" } else { "none" };
        if mtime > best {
            best = mtime;
            src = "mtime";
        }
        if state_ts > best {
            best = state_ts;
            src = "state";
        }
        book.sort_key = best;
        book.sort_src = src;
    }
    sort_books(books);
}

fn read_positions_file() -> HashMap<String, SavedPos> {
    let mut map = HashMap::new();
    let Ok(bytes) = fs::read(POSITIONS_PATH) else {
        return map;
    };
    let text = String::from_utf8_lossy(&bytes);

    for line in text.lines() {
        let mut cols = line.split('\t');
        let Some(path) = cols.next() else { continue };
        if path.is_empty() {
            continue;
        }
        let Some(page) = cols.next().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        let Some(total) = cols.next().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        let Some(font_size) = cols.next().and_then(|s| s.parse::<f32>().ok()) else {
            continue;
        };
        let Some(ts) = cols.next().and_then(|s| s.trim().parse::<u64>().ok()) else {
            continue;
        };
        let chapter = cols
            .next()
            .and_then(|s| s.trim().parse::<i32>().ok())
            .unwrap_or(-1);
        let chapter_page = cols
            .next()
            .and_then(|s| s.trim().parse::<i32>().ok())
            .unwrap_or(-1);
        let percent = cols
            .next()
            .and_then(|s| s.trim().parse::<i32>().ok())
            .unwrap_or(-1);

        if page < 0 || total < 0 || !font_size.is_finite() {
            continue;
        }
        if total == 0 && chapter < 0 {
            continue;
        }

        map.insert(
            path.to_string(),
            SavedPos {
                page,
                total,
                font_size,
                ts,
                chapter,
                chapter_page,
                percent,
            },
        );
    }

    map
}

pub fn load_position(path: &str) -> Option<SavedPos> {
    let mut guard = POSITIONS.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(read_positions_file);
    map.get(path).copied()
}

pub fn position_timestamp(path: &str) -> Option<u64> {
    let mut guard = POSITIONS.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(read_positions_file);
    map.get(path).map(|p| p.ts)
}

pub fn save_position(path: &str, mut pos: SavedPos) {
    if path.is_empty() || path.chars().any(|c| matches!(c, '\t' | '\n' | '\r')) {
        return;
    }

    pos.ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let mut guard = POSITIONS.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(read_positions_file);
    map.insert(path.to_string(), pos);

    if fs::create_dir_all(STATE_DIR).is_err() {
        return;
    }

    let mut entries: Vec<(&String, &SavedPos)> = map.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));

    let mut buf = String::new();
    for (k, v) in entries {
        buf.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            k, v.page, v.total, v.font_size, v.ts, v.chapter, v.chapter_page, v.percent
        ));
    }

    let wrote = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(POSITIONS_TMP_PATH)?;
        f.write_all(buf.as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(POSITIONS_TMP_PATH, POSITIONS_PATH)?;
        if let Ok(dir) = File::open(STATE_DIR) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    let _ = wrote;
}

fn read_remote_progress_file() -> HashMap<String, (u8, i64)> {
    let mut map = HashMap::new();
    let Ok(bytes) = fs::read(REMOTE_PROGRESS_PATH) else {
        return map;
    };
    let text = String::from_utf8_lossy(&bytes);
    for line in text.lines() {
        let mut cols = line.split('\t');
        let Some(path) = cols.next() else { continue };
        let Some(pct) = cols.next().and_then(|s| s.trim().parse::<u8>().ok()) else {
            continue;
        };
        let Some(ts) = cols.next().and_then(|s| s.trim().parse::<i64>().ok()) else {
            continue;
        };
        if !path.is_empty() {
            map.insert(path.to_string(), (pct.min(100), ts));
        }
    }
    map
}

pub fn load_remote_progress(path: &str) -> Option<(u8, i64)> {
    let mut guard = REMOTE_PROGRESS.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(read_remote_progress_file);
    map.get(path).copied()
}

pub fn save_remote_progress(path: &str, pct: u8, ts: i64) {
    if path.is_empty() || path.chars().any(|c| matches!(c, '\t' | '\n' | '\r')) {
        return;
    }
    let pct = pct.min(100);
    let mut guard = REMOTE_PROGRESS.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(read_remote_progress_file);
    if let Some(&(old_pct, old_ts)) = map.get(path) {
        if old_pct == pct && old_ts == ts {
            return;
        }
    }
    map.insert(path.to_string(), (pct, ts));

    if fs::create_dir_all(CACHE_DIR).is_err() {
        return;
    }
    let mut entries: Vec<(&String, &(u8, i64))> = map.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));

    let mut buf = String::new();
    for (k, (p, t)) in entries {
        buf.push_str(&format!("{}\t{}\t{}\n", k, p, t));
    }

    let _ = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(REMOTE_PROGRESS_TMP_PATH)?;
        f.write_all(buf.as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(REMOTE_PROGRESS_TMP_PATH, REMOTE_PROGRESS_PATH)?;
        Ok(())
    })();
}

pub fn pick_display_percent(local: Option<SavedPos>, remote: Option<(u8, i64)>, fallback: u8) -> u8 {
    let local_info = local.and_then(|pos| {
        let pct = if pos.percent >= 0 {
            Some(pos.percent.clamp(0, 100) as u8)
        } else if pos.total > 0 {
            Some((((pos.page + 1).max(0) * 100) / pos.total).clamp(0, 100) as u8)
        } else {
            None
        };
        pct.map(|p| (p, pos.ts as i64))
    });

    if let Some((remote_pct, remote_ts)) = remote {
        let local_ts = local_info.map(|(_, t)| t).unwrap_or(0);
        if remote_ts > local_ts {
            return remote_pct.min(100);
        }
    }

    if let Some((local_pct, _)) = local_info {
        return local_pct;
    }

    fallback.min(100)
}

pub fn saved_percent(path: &str) -> Option<u8> {
    let pos = load_position(path)?;
    if pos.percent >= 0 {
        Some(pos.percent.clamp(0, 100) as u8)
    } else if pos.total > 0 {
        Some((((pos.page + 1).max(0) * 100) / pos.total).clamp(0, 100) as u8)
    } else {
        None
    }
}

pub fn display_percent(path: &str, fallback: u8) -> u8 {
    let local = load_position(path);
    let remote = load_remote_progress(path);
    pick_display_percent(local, remote, fallback)
}

pub fn load_settings() -> Settings {
    let mut settings = Settings::default();
    let Ok(text) = fs::read_to_string(SETTINGS_PATH) else {
        return settings;
    };
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "auto_download" => settings.auto_download = v.trim() == "true",
                "night_mode" | "dark_mode" => settings.night_mode = v.trim() == "true",
                "tz_offset" => {
                    let val = v.trim();
                    if val.eq_ignore_ascii_case("auto") || val.is_empty() {
                        settings.tz_offset_mins = None;
                    } else if let Ok(mins) = val.parse::<i32>() {
                        settings.tz_offset_mins = Some(mins.clamp(-720, 840));
                    }
                }
                _ => {}
            }
        }
    }
    settings
}

pub fn save_settings(settings: &Settings) {
    let _ = fs::create_dir_all(STATE_DIR);
    let tz_val = match settings.tz_offset_mins {
        None => "auto".to_string(),
        Some(mins) => mins.clamp(-720, 840).to_string(),
    };
    let content = format!(
        "auto_download={}\nnight_mode={}\ntz_offset={}\n",
        settings.auto_download, settings.night_mode, tz_val
    );
    let _ = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(SETTINGS_TMP_PATH)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(SETTINGS_TMP_PATH, SETTINGS_PATH)?;
        if let Ok(dir) = File::open(STATE_DIR) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
}

pub fn cover_cache_path(key: &str, w: u32, h: u32, remote: bool) -> String {
    let hash = fnv1a64(key.as_bytes());
    if remote {
        format!("{}/r_{:016x}_{}x{}.raw", CACHE_DIR, hash, w, h)
    } else {
        format!("{}/{:016x}_{}x{}.raw", CACHE_DIR, hash, w, h)
    }
}

pub fn load_remote_cover(key: &str, w: u32, h: u32) -> Option<Vec<u8>> {
    let path = cover_cache_path(key, w, h, true);
    let data = fs::read(&path).ok()?;
    let expected = (w as usize).checked_mul(h as usize)?;
    if data.len() == expected {
        Some(data)
    } else {
        None
    }
}

pub fn save_remote_cover(key: &str, w: u32, h: u32, raw: &[u8]) -> bool {
    let expected = match (w as usize).checked_mul(h as usize) {
        Some(n) => n,
        None => return false,
    };
    if raw.len() != expected {
        return false;
    }
    if fs::create_dir_all(CACHE_DIR).is_err() {
        return false;
    }
    let final_path = cover_cache_path(key, w, h, true);
    let tmp_path = format!("{}.tmp", final_path);
    let res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        f.write_all(raw)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp_path, &final_path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp_path);
        false
    } else {
        true
    }
}

pub fn remote_cover_img_path(key: &str) -> String {
    let hash = fnv1a64(key.as_bytes());
    format!("{}/r_{:016x}.img", CACHE_DIR, hash)
}

pub fn load_remote_cover_img(key: &str) -> Option<Vec<u8>> {
    let data = fs::read(remote_cover_img_path(key)).ok()?;
    if data.is_empty() {
        None
    } else {
        Some(data)
    }
}

pub fn save_remote_cover_img(key: &str, bytes: &[u8]) -> bool {
    if bytes.is_empty() || fs::create_dir_all(CACHE_DIR).is_err() {
        return false;
    }
    let final_path = remote_cover_img_path(key);
    let tmp_path = format!("{}.tmp", final_path);
    let res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp_path, &final_path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp_path);
        false
    } else {
        true
    }
}

pub fn is_blank_pixmap(samples: &[u8], w: usize, h: usize, stride: usize) -> bool {
    if w == 0 || h == 0 || stride < w || samples.len() < (h - 1) * stride + w {
        return true;
    }
    let mut min_v = 255u8;
    let mut max_v = 0u8;
    let mut sum = 0u64;
    let total = (w * h) as u64;
    for y in 0..h {
        let row = &samples[y * stride..y * stride + w];
        for &v in row {
            if v < min_v {
                min_v = v;
            }
            if v > max_v {
                max_v = v;
            }
            sum += v as u64;
        }
    }
    if max_v.saturating_sub(min_v) < 20 {
        return true;
    }
    let mean = (sum / total) as i32;
    let mut outliers = 0u64;
    for y in 0..h {
        let row = &samples[y * stride..y * stride + w];
        for &v in row {
            if (v as i32 - mean).abs() >= 20 {
                outliers += 1;
            }
        }
    }
    // Fewer than 0.15% pixels differing by >= 20 from mean -> essentially blank.
    outliers.saturating_mul(2000) < total.saturating_mul(3)
}

pub fn is_blank_cover_center(raw: &[u8], w: usize, h: usize) -> bool {
    if w == 0 || h == 0 || raw.len() != w.saturating_mul(h) {
        return true;
    }
    let x0 = w / 5;
    let x1 = (w * 4) / 5;
    let y0 = h / 5;
    let y1 = (h * 4) / 5;
    let cw = x1.saturating_sub(x0);
    let ch = y1.saturating_sub(y0);
    if cw == 0 || ch == 0 {
        return is_blank_pixmap(raw, w, h, w);
    }
    let start = y0 * w + x0;
    is_blank_pixmap(&raw[start..], cw, ch, w)
}

fn decode_jpeg_gray(bytes: &[u8]) -> Option<(Vec<u8>, usize, usize)> {
    let mut decoder = jpeg_decoder::Decoder::new(Cursor::new(bytes));
    let pixels = decoder.decode().ok()?;
    let info = decoder.info()?;
    let w = info.width as usize;
    let h = info.height as usize;
    let n = w.checked_mul(h)?;
    let gray = match info.pixel_format {
        jpeg_decoder::PixelFormat::L8 => {
            if pixels.len() < n {
                return None;
            }
            pixels[..n].to_vec()
        }
        jpeg_decoder::PixelFormat::L16 => {
            if pixels.len() < n * 2 {
                return None;
            }
            pixels.chunks_exact(2).take(n).map(|c| c[0]).collect()
        }
        jpeg_decoder::PixelFormat::RGB24 => {
            if pixels.len() < n * 3 {
                return None;
            }
            pixels
                .chunks_exact(3)
                .take(n)
                .map(|p| {
                    ((299u32 * p[0] as u32 + 587 * p[1] as u32 + 114 * p[2] as u32) / 1000) as u8
                })
                .collect()
        }
        jpeg_decoder::PixelFormat::CMYK32 => {
            if pixels.len() < n * 4 {
                return None;
            }
            let adobe: Vec<u8> = pixels
                .chunks_exact(4)
                .take(n)
                .map(|p| {
                    let k = p[3] as u32;
                    let r = p[0] as u32 * k / 255;
                    let g = p[1] as u32 * k / 255;
                    let b = p[2] as u32 * k / 255;
                    ((299 * r + 587 * g + 114 * b) / 1000) as u8
                })
                .collect();
            let max_v = adobe.iter().copied().max().unwrap_or(0);
            if max_v < 20 {
                // Non-Adobe CMYK where K=0 means no black ink rather than full black.
                pixels
                    .chunks_exact(4)
                    .take(n)
                    .map(|p| {
                        let k = 255u32 - p[3] as u32;
                        let r = (255u32 - p[0] as u32) * k / 255;
                        let g = (255u32 - p[1] as u32) * k / 255;
                        let b = (255u32 - p[2] as u32) * k / 255;
                        ((299 * r + 587 * g + 114 * b) / 1000) as u8
                    })
                    .collect()
            } else {
                adobe
            }
        }
    };
    Some((gray, w, h))
}

fn decode_png_gray(bytes: &[u8]) -> Option<(Vec<u8>, usize, usize)> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let data = &buf[..info.buffer_size()];
    let w = info.width as usize;
    let h = info.height as usize;
    let n = w.checked_mul(h)?;

    let gray = match info.color_type {
        png::ColorType::Grayscale => {
            if data.len() < n {
                return None;
            }
            data[..n].to_vec()
        }
        png::ColorType::GrayscaleAlpha => {
            if data.len() < n * 2 {
                return None;
            }
            data.chunks_exact(2)
                .take(n)
                .map(|p| {
                    let a = p[1] as u32;
                    ((p[0] as u32 * a + 255 * (255 - a)) / 255) as u8
                })
                .collect()
        }
        png::ColorType::Rgb => {
            if data.len() < n * 3 {
                return None;
            }
            data.chunks_exact(3)
                .take(n)
                .map(|p| {
                    ((299u32 * p[0] as u32 + 587 * p[1] as u32 + 114 * p[2] as u32) / 1000) as u8
                })
                .collect()
        }
        png::ColorType::Rgba => {
            if data.len() < n * 4 {
                return None;
            }
            data.chunks_exact(4)
                .take(n)
                .map(|p| {
                    let lum = (299u32 * p[0] as u32 + 587 * p[1] as u32 + 114 * p[2] as u32) / 1000;
                    let a = p[3] as u32;
                    ((lum * a + 255 * (255 - a)) / 255) as u8
                })
                .collect()
        }
        png::ColorType::Indexed => return None,
    };
    Some((gray, w, h))
}

pub fn scale_gray_cover(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
) -> Option<Vec<u8>> {
    if dst_w == 0 || dst_h == 0 || src_w == 0 || src_h == 0 || src.len() < src_w.checked_mul(src_h)?
    {
        return None;
    }

    let scale = (dst_w as f32 / src_w as f32).min(dst_h as f32 / src_h as f32);
    let out_w = ((src_w as f32 * scale) as usize).clamp(1, dst_w);
    let out_h = ((src_h as f32 * scale) as usize).clamp(1, dst_h);
    let ox = (dst_w - out_w) / 2;
    let oy = (dst_h - out_h) / 2;

    let mut dst = vec![0u8; dst_w.checked_mul(dst_h)?];
    let max_sx = (src_w - 1) as f32;
    let max_sy = (src_h - 1) as f32;

    for y in 0..out_h {
        let sy = (((y as f32) + 0.5) / scale - 0.5).clamp(0.0, max_sy);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(src_h - 1);
        let fy = sy - y0 as f32;

        let dst_row = (oy + y) * dst_w + ox;
        for x in 0..out_w {
            let sx = (((x as f32) + 0.5) / scale - 0.5).clamp(0.0, max_sx);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(src_w - 1);
            let fx = sx - x0 as f32;

            let p00 = src[y0 * src_w + x0] as f32;
            let p10 = src[y0 * src_w + x1] as f32;
            let p01 = src[y1 * src_w + x0] as f32;
            let p11 = src[y1 * src_w + x1] as f32;

            let top = p00 + (p10 - p00) * fx;
            let bot = p01 + (p11 - p01) * fx;
            let val = (top + (bot - top) * fy).round().clamp(0.0, 255.0) as u8;
            dst[dst_row + x] = val;
        }
    }

    Some(dst)
}

pub fn decode_and_fit_cover(bytes: &[u8], dst_w: usize, dst_h: usize) -> Option<Vec<u8>> {
    if dst_w == 0 || dst_h == 0 {
        return None;
    }
    let (src, src_w, src_h) = decode_jpeg_gray(bytes).or_else(|| decode_png_gray(bytes))?;
    scale_gray_cover(&src, src_w, src_h, dst_w, dst_h)
}

fn render_first_page_cover(path: &str, dst_w: usize, dst_h: usize) -> Option<Vec<u8>> {
    let mut doc = mupdf::Document::open(path).ok()?;
    if doc.is_reflowable().unwrap_or(false) {
        let _ = doc.layout(300.0, 400.0, 9.0);
    }
    let total_pages = doc.page_count().unwrap_or(0);
    if total_pages <= 0 {
        return None;
    }
    let max_try = total_pages.min(2);
    let cs = mupdf::Colorspace::device_gray();

    for page_idx in 0..max_try {
        let Ok(page) = doc.load_page(page_idx) else {
            continue;
        };
        let Ok(bounds) = page.bounds() else {
            continue;
        };
        let bw = bounds.x1 - bounds.x0;
        let bh = bounds.y1 - bounds.y0;
        if bw <= 0.0 || bh <= 0.0 {
            continue;
        }

        let scale = (dst_w as f32 / bw).min(dst_h as f32 / bh);
        let matrix = mupdf::Matrix::new(
            scale,
            0.0,
            0.0,
            scale,
            -bounds.x0 * scale,
            -bounds.y0 * scale,
        );
        let Ok(pixmap) = page.to_pixmap(&matrix, &cs, false, false) else {
            continue;
        };

        let pw = pixmap.width().max(0) as usize;
        let ph = pixmap.height().max(0) as usize;
        let stride = pixmap.stride();
        if stride <= 0 || pw == 0 || ph == 0 {
            continue;
        }
        let stride = stride as usize;
        let samples = pixmap.samples();

        if is_blank_pixmap(samples, pw, ph, stride) {
            continue;
        }

        let copy_w = pw.min(dst_w);
        let copy_h = ph.min(dst_h);
        let ox = (dst_w - copy_w) / 2;
        let oy = (dst_h - copy_h) / 2;

        let mut out = vec![0u8; dst_w.checked_mul(dst_h)?];
        for y in 0..copy_h {
            let src_start = y * stride;
            let dst_start = (oy + y) * dst_w + ox;
            if src_start + copy_w <= samples.len() && dst_start + copy_w <= out.len() {
                out[dst_start..dst_start + copy_w]
                    .copy_from_slice(&samples[src_start..src_start + copy_w]);
            }
        }
        return Some(out);
    }

    None
}

pub fn load_cover(book: &Book, w: usize, h: usize) -> Option<Vec<u8>> {
    // 1. Prefer cached BookOrbit thumbnail for both remote and matched local books.
    if let Some(key) = book.bookorbit_cover_key() {
        if let Some(raw) = load_remote_cover(key, w as u32, h as u32) {
            if !is_blank_cover_center(&raw, w, h) {
                return Some(raw);
            }
        }
    }

    if book.remote.is_some() {
        return None;
    }

    let expected = w.checked_mul(h)?;
    let cache_path = cover_cache_path(&book.path, w as u32, h as u32, false);
    if let Ok(raw) = fs::read(&cache_path) {
        if raw.len() == expected && !is_blank_cover_center(&raw, w, h) {
            return Some(raw);
        }
    }

    let mut raw = if supported_format(&book.path).is_some() {
        render_first_page_cover(&book.path, w, h)
    } else {
        None
    };

    if raw.is_none() {
        if let Some(ref thumb_path) = book.thumbnail {
            if let Ok(bytes) = fs::read(thumb_path) {
                if let Some(decoded) = decode_and_fit_cover(&bytes, w, h) {
                    if !is_blank_cover_center(&decoded, w, h) {
                        raw = Some(decoded);
                    }
                }
            }
        }
    }

    let raw = raw?;
    if !is_blank_cover_center(&raw, w, h) && fs::create_dir_all(CACHE_DIR).is_ok() {
        let _ = fs::write(&cache_path, &raw);
    }
    Some(raw)
}

pub fn load_sleep_cover(
    path: &str,
    thumbnail: Option<&str>,
    bookorbit_key: Option<&str>,
    preview_size: (usize, usize),
    dst_w: usize,
    dst_h: usize,
) -> Option<Vec<u8>> {
    // 1. Original-resolution BookOrbit thumbnail cached on disk.
    if let Some(key) = bookorbit_key {
        if let Some(bytes) = load_remote_cover_img(key) {
            if let Some(raw) = decode_and_fit_cover(&bytes, dst_w, dst_h) {
                if !is_blank_cover_center(&raw, dst_w, dst_h) {
                    return Some(raw);
                }
            }
        }
    }

    // 2. Render directly from the local EPUB/PDF.
    if !path.is_empty() && supported_format(path).is_some() {
        if let Some(raw) = render_first_page_cover(path, dst_w, dst_h) {
            if !is_blank_cover_center(&raw, dst_w, dst_h) {
                return Some(raw);
            }
        }
    }

    // 3. Kindle catalog thumbnail file.
    if let Some(tp) = thumbnail {
        if let Ok(bytes) = fs::read(tp) {
            if let Some(raw) = decode_and_fit_cover(&bytes, dst_w, dst_h) {
                if !is_blank_cover_center(&raw, dst_w, dst_h) {
                    return Some(raw);
                }
            }
        }
    }

    // 4. Upscale cached preview thumbnail from BookOrbit if present.
    if let Some(key) = bookorbit_key {
        let (pw, ph) = preview_size;
        if let Some(raw) = load_remote_cover(key, pw as u32, ph as u32) {
            if !is_blank_cover_center(&raw, pw, ph) {
                if let Some(scaled) = scale_gray_cover(&raw, pw, ph, dst_w, dst_h) {
                    return Some(scaled);
                }
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_pos(page: i32, total: i32, ts: u64, percent: i32) -> SavedPos {
        SavedPos {
            page,
            total,
            font_size: 9.0,
            ts,
            chapter: 0,
            chapter_page: page,
            percent,
        }
    }

    #[test]
    fn display_percent_selection() {
        assert_eq!(pick_display_percent(None, None, 17), 17);
        assert_eq!(
            pick_display_percent(Some(mk_pos(9, 100, 100, 42)), None, 5),
            42
        );
        assert_eq!(
            pick_display_percent(Some(mk_pos(24, 100, 100, -1)), None, 5),
            25
        );
        assert_eq!(
            pick_display_percent(Some(mk_pos(9, 100, 100, 42)), Some((65, 200)), 5),
            65
        );
        assert_eq!(
            pick_display_percent(Some(mk_pos(9, 100, 300, 42)), Some((65, 200)), 5),
            42
        );
        assert_eq!(pick_display_percent(None, Some((88, 10)), 0), 88);
    }

    #[test]
    fn blank_cover_detection() {
        let all_black = vec![0x00u8; 100 * 100];
        assert!(is_blank_pixmap(&all_black, 100, 100, 100));
        assert!(is_blank_cover_center(&all_black, 100, 100));

        let all_white = vec![0xFFu8; 100 * 100];
        assert!(is_blank_pixmap(&all_white, 100, 100, 100));
        assert!(is_blank_cover_center(&all_white, 100, 100));

        // Blank white page inside black letterbox bars must still be detected as blank.
        let mut letterbox_white = vec![0x00u8; 100 * 100];
        for y in 0..100 {
            for x in 15..85 {
                letterbox_white[y * 100 + x] = 0xFF;
            }
        }
        assert!(is_blank_cover_center(&letterbox_white, 100, 100));

        // Dark cover with a light title band in the center is NOT blank.
        let mut dark_with_title = vec![0x10u8; 100 * 100];
        for y in 40..55 {
            for x in 30..70 {
                dark_with_title[y * 100 + x] = 0xE0;
            }
        }
        assert!(!is_blank_pixmap(&dark_with_title, 100, 100, 100));
        assert!(!is_blank_cover_center(&dark_with_title, 100, 100));
    }

    #[test]
    fn png_rgba_composites_over_white() {
        let mut png_bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png_bytes, 2, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("png header");
            // Pixel 0: fully transparent black -> white (255). Pixel 1: opaque black -> 0.
            writer
                .write_image_data(&[0, 0, 0, 0, 0, 0, 0, 255])
                .expect("png data");
        }
        let (gray, w, h) = decode_png_gray(&png_bytes).expect("decode png");
        assert_eq!((w, h), (2, 1));
        assert_eq!(gray, vec![255, 0]);
    }

    #[test]
    fn scale_cover_preserves_size_and_contrast() {
        let mut src = vec![0x10u8; 20 * 20];
        for y in 6..14 {
            for x in 6..14 {
                src[y * 20 + x] = 0xF0;
            }
        }
        let scaled = scale_gray_cover(&src, 20, 20, 40, 40).expect("scale");
        assert_eq!(scaled.len(), 40 * 40);
        assert!(!is_blank_cover_center(&scaled, 40, 40));
    }
}
