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
        percent: 0,
        thumbnail: None,
        sort_key,
        sort_src,
        remote: None,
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

pub fn load_settings() -> Settings {
    let mut settings = Settings::default();
    let Ok(text) = fs::read_to_string(SETTINGS_PATH) else {
        return settings;
    };
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "auto_download" => settings.auto_download = v.trim() == "true",
                "night_mode" => settings.night_mode = v.trim() == "true",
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
            pixels
                .chunks_exact(4)
                .take(n)
                .map(|p| {
                    let k = p[3] as u32;
                    let r = p[0] as u32 * k / 255;
                    let g = p[1] as u32 * k / 255;
                    let b = p[2] as u32 * k / 255;
                    ((299 * r + 587 * g + 114 * b) / 1000) as u8
                })
                .collect()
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
            data.chunks_exact(2).take(n).map(|p| p[0]).collect()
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
                    ((299u32 * p[0] as u32 + 587 * p[1] as u32 + 114 * p[2] as u32) / 1000) as u8
                })
                .collect()
        }
        png::ColorType::Indexed => return None,
    };
    Some((gray, w, h))
}

pub fn decode_and_fit_cover(bytes: &[u8], dst_w: usize, dst_h: usize) -> Option<Vec<u8>> {
    if dst_w == 0 || dst_h == 0 {
        return None;
    }
    let (src, src_w, src_h) = decode_jpeg_gray(bytes).or_else(|| decode_png_gray(bytes))?;
    if src_w == 0 || src_h == 0 || src.len() < src_w.checked_mul(src_h)? {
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

fn render_first_page_cover(path: &str, dst_w: usize, dst_h: usize) -> Option<Vec<u8>> {
    let mut doc = mupdf::Document::open(path).ok()?;
    if doc.is_reflowable().unwrap_or(false) {
        let _ = doc.layout(300.0, 400.0, 9.0);
    }
    let page = doc.load_page(0).ok()?;
    let bounds = page.bounds().ok()?;
    let bw = bounds.x1 - bounds.x0;
    let bh = bounds.y1 - bounds.y0;
    if bw <= 0.0 || bh <= 0.0 {
        return None;
    }

    let scale = (dst_w as f32 / bw).min(dst_h as f32 / bh);
    let matrix = mupdf::Matrix::new_scale(scale, scale);
    let cs = mupdf::Colorspace::device_gray();
    let pixmap = page.to_pixmap(&matrix, &cs, false, false).ok()?;

    let pw = pixmap.width() as usize;
    let ph = pixmap.height() as usize;
    let stride = pixmap.stride();
    if stride <= 0 {
        return None;
    }
    let stride = stride as usize;
    let samples = pixmap.samples();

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
    Some(out)
}

pub fn load_cover(book: &Book, w: usize, h: usize) -> Option<Vec<u8>> {
    if let Some(ref remote) = book.remote {
        return load_remote_cover(&remote.id, w as u32, h as u32);
    }

    let expected = w.checked_mul(h)?;
    let cache_path = cover_cache_path(&book.path, w as u32, h as u32, false);
    if let Ok(raw) = fs::read(&cache_path) {
        if raw.len() == expected {
            return Some(raw);
        }
    }

    let raw = if supported_format(&book.path).is_some() {
        render_first_page_cover(&book.path, w, h)?
    } else if let Some(ref thumb_path) = book.thumbnail {
        let bytes = fs::read(thumb_path).ok()?;
        decode_and_fit_cover(&bytes, w, h)?
    } else {
        return None;
    };

    if fs::create_dir_all(CACHE_DIR).is_ok() {
        let _ = fs::write(&cache_path, &raw);
    }
    Some(raw)
}
