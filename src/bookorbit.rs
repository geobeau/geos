use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

const KOREADER_SETTINGS_PATH: &str = "/mnt/us/koreader/settings.reader.lua";
pub const MANIFEST_CACHE_PATH: &str = "/mnt/us/apps/cache/bookorbit_manifest.json";
const CACHE_DIR: &str = "/mnt/us/apps/cache";
const WLAN_OPERSTATE_PATH: &str = "/sys/class/net/wlan0/operstate";
const DEVICE_NAME: &str = "KindlePaperWhite4";

const PAGE_SIZE: usize = 100;
const MAX_PAGES: usize = 200;
const MAX_REDIRECTS: usize = 5;
const MAX_JSON_BYTES: u64 = 64 * 1024 * 1024;
const MAX_THUMB_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SYNC_BYTES: u64 = 1024 * 1024;
const DL_BUF_SIZE: usize = 65536;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Clone, Debug)]
pub struct RemoteBook {
    pub id: String,
    pub book_id: String,
    pub title: String,
    pub author: String,
    pub authors: Vec<String>,
    pub hash: String,
    pub added: i64,
    pub format: String,
    pub size: u64,
    pub path: String,
    pub query: String,
}

pub type ManifestEntry = RemoteBook;

#[derive(Clone, Debug)]
pub struct RemoteProgress {
    pub percentage: f64,
    pub progress: String,
    pub device: String,
    pub timestamp: i64,
}

#[derive(Clone, Debug)]
pub struct ThumbTarget {
    pub cache_key: String,
    pub book_id: String,
    pub title: String,
}

pub enum SyncCmd {
    FetchManifest,
    FetchThumbnails(Vec<ThumbTarget>),
    AutoDownload(Vec<RemoteBook>),
    Download(RemoteBook),
    PushProgress {
        path: String,
        percentage: f64,
        progress: String,
        timestamp: i64,
    },
    PullProgress {
        path: String,
    },
    PullLibraryProgress(Vec<String>),
}

pub enum SyncEvent {
    Manifest(Vec<RemoteBook>),
    Error(String),
    ThumbnailReady(String),
    AutoDownload {
        done: usize,
        total: usize,
    },
    DownloadProgress {
        id: String,
        pct: u8,
    },
    DownloadDone {
        id: String,
        result: Result<String, String>,
    },
    RemoteProgress {
        path: String,
        progress: RemoteProgress,
    },
}

pub struct SyncWorker {
    pub tx: Sender<SyncCmd>,
    pub rx: Receiver<SyncEvent>,
}

impl SyncWorker {
    pub fn spawn(thumb_w: usize, thumb_h: usize) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<SyncCmd>();
        let (ev_tx, ev_rx) = mpsc::channel::<SyncEvent>();

        thread::spawn(move || {
            while let Ok(cmd) = cmd_rx.recv() {
                handle_cmd(cmd, &ev_tx, thumb_w, thumb_h);
            }
        });

        Self {
            tx: cmd_tx,
            rx: ev_rx,
        }
    }

    pub fn send(&self, cmd: SyncCmd) {
        let _ = self.tx.send(cmd);
    }

    pub fn try_recv(&self) -> Option<SyncEvent> {
        self.rx.try_recv().ok()
    }
}

#[derive(Clone, Debug)]
struct Config {
    server_url: String,
    username: String,
    userkey: String,
    device_id: String,
    download_dir: String,
}

impl Config {
    fn load() -> Result<Self, String> {
        let content = fs::read_to_string(KOREADER_SETTINGS_PATH)
            .map_err(|e| format!("cannot read KOReader settings: {}", e))?;

        let mut in_bookorbit = false;
        let mut server_url: Option<String> = None;
        let mut username: Option<String> = None;
        let mut userkey: Option<String> = None;
        let mut device_id: Option<String> = None;
        let mut download_dir: Option<String> = None;
        let mut home_dir: Option<String> = None;

        for raw_line in content.lines() {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            if line == "    [\"bookorbit\"] = {" {
                in_bookorbit = true;
                continue;
            }
            if in_bookorbit {
                if line.starts_with("    }") {
                    in_bookorbit = false;
                    continue;
                }
                if line.starts_with("        [") {
                    if server_url.is_none() {
                        server_url = extract_lua_string(line, "server_url");
                    }
                    if username.is_none() {
                        username = extract_lua_string(line, "username");
                    }
                    if userkey.is_none() {
                        userkey = extract_lua_string(line, "userkey");
                    }
                }
            } else if line.starts_with("    [\"") {
                if device_id.is_none() {
                    device_id = extract_lua_string(line, "device_id");
                }
                if download_dir.is_none() {
                    download_dir = extract_lua_string(line, "download_dir");
                }
                if home_dir.is_none() {
                    home_dir = extract_lua_string(line, "home_dir");
                }
            }
        }

        let server_url = server_url.ok_or_else(|| {
            "BookOrbit server_url not set: sign in from KOReader first".to_string()
        })?;
        let username = username
            .ok_or_else(|| "BookOrbit username not set: sign in from KOReader first".to_string())?;
        let userkey = userkey
            .ok_or_else(|| "BookOrbit userkey not set: sign in from KOReader first".to_string())?;

        let download_dir = download_dir
            .or(home_dir)
            .unwrap_or_else(|| "/mnt/us".to_string());

        Ok(Self {
            server_url: server_url.trim_end_matches('/').to_string(),
            username,
            userkey,
            device_id: device_id.unwrap_or_default(),
            download_dir: download_dir.trim_end_matches('/').to_string(),
        })
    }
}

fn extract_lua_string(line: &str, key: &str) -> Option<String> {
    let trimmed = line.trim();
    let prefix = format!("[\"{}\"] = \"", key);
    let rest = trimmed.strip_prefix(&prefix)?;
    let body = if let Some(s) = rest.strip_suffix("\",") {
        s
    } else if let Some(s) = rest.strip_suffix('"') {
        s
    } else {
        return None;
    };

    let chars: Vec<char> = body.chars().collect();
    let mut out = String::with_capacity(body.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() {
            i += 1;
            match chars[i] {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                other => out.push(other),
            }
        } else {
            out.push(chars[i]);
        }
        i += 1;
    }
    Some(out)
}

pub fn has_wifi() -> bool {
    fs::read_to_string(WLAN_OPERSTATE_PATH)
        .map(|s| s.trim() == "up")
        .unwrap_or(false)
}

pub fn format_device_name(device: &str) -> String {
    if device.is_empty() {
        return "another device".to_string();
    }
    if let Some(rest) = device.strip_prefix("KindlePaperWhite") {
        if rest.is_empty() {
            return "Kindle Paperwhite".to_string();
        }
        if rest.chars().all(|c| c.is_ascii_digit()) {
            return format!("Kindle Paperwhite {}", rest);
        }
    }
    device.to_string()
}

fn handle_cmd(cmd: SyncCmd, ev_tx: &Sender<SyncEvent>, thumb_w: usize, thumb_h: usize) {
    let cfg = match Config::load() {
        Ok(c) => c,
        Err(err) => {
            match cmd {
                SyncCmd::FetchManifest => {
                    let _ = ev_tx.send(SyncEvent::Error(err));
                }
                SyncCmd::Download(book) => {
                    let _ = ev_tx.send(SyncEvent::DownloadDone {
                        id: book.id,
                        result: Err(err),
                    });
                }
                _ => {
                    eprintln!("[kr] sync: {}", err);
                }
            }
            return;
        }
    };

    match cmd {
        SyncCmd::FetchManifest => match fetch_manifest(&cfg) {
            Ok(books) => {
                save_manifest_cache(&books);
                let _ = ev_tx.send(SyncEvent::Manifest(books));
            }
            Err(err) => {
                let _ = ev_tx.send(SyncEvent::Error(err));
            }
        },
        SyncCmd::FetchThumbnails(targets) => {
            fetch_thumbnails(&cfg, &targets, ev_tx, thumb_w, thumb_h);
        }
        SyncCmd::AutoDownload(books) => {
            let total = books.len();
            for (idx, book) in books.iter().enumerate() {
                let _ = ev_tx.send(SyncEvent::AutoDownload {
                    done: idx + 1,
                    total,
                });
                download_book(&cfg, book, ev_tx);
            }
            let _ = ev_tx.send(SyncEvent::AutoDownload { done: 0, total: 0 });
        }
        SyncCmd::Download(book) => {
            download_book(&cfg, &book, ev_tx);
        }
        SyncCmd::PushProgress {
            path,
            percentage,
            progress,
            timestamp,
        } => {
            push_progress(&cfg, &path, percentage, &progress, timestamp);
        }
        SyncCmd::PullProgress { path } => {
            pull_progress(&cfg, &path, ev_tx);
        }
        SyncCmd::PullLibraryProgress(paths) => {
            for path in paths {
                if !has_wifi() {
                    break;
                }
                pull_progress(&cfg, &path, ev_tx);
            }
        }
    }
}

fn build_agent(follow_redirects: bool) -> ureq::Agent {
    let mut builder = ureq::AgentBuilder::new()
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout_read(IO_TIMEOUT)
        .timeout_write(IO_TIMEOUT);
    if !follow_redirects {
        builder = builder.redirects(0);
    }
    builder.build()
}

fn format_ureq_error(err: ureq::Error) -> String {
    match err {
        ureq::Error::Transport(t) => format!("BookOrbit request failed: {}", t),
        ureq::Error::Status(401 | 403, _) => "BookOrbit rejected the credentials".to_string(),
        ureq::Error::Status(code, _) => format!("BookOrbit HTTP {}", code),
    }
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn url_host(url: &str) -> &str {
    url.split("://")
        .nth(1)
        .unwrap_or("")
        .split('/')
        .next()
        .unwrap_or("")
}

fn get_with_redirects(cfg: &Config, initial_url: &str) -> Result<ureq::Response, String> {
    let agent = build_agent(false);
    let mut current_url = initial_url.to_string();

    for _ in 0..=MAX_REDIRECTS {
        let res = agent
            .get(&current_url)
            .set("x-auth-user", &cfg.username)
            .set("x-auth-key", &cfg.userkey)
            .set("Accept-Encoding", "identity")
            .call();

        let resp = match res {
            Ok(r) => r,
            Err(ureq::Error::Status(code, r)) if matches!(code, 301 | 302 | 303 | 307 | 308) => r,
            Err(ureq::Error::Status(401 | 403, _)) => {
                return Err(
                    "BookOrbit rejected the credentials: sign in again from KOReader".to_string(),
                );
            }
            Err(ureq::Error::Status(code, _)) => {
                return Err(format!("BookOrbit HTTP {}", code));
            }
            Err(ureq::Error::Transport(t)) => {
                return Err(format!("BookOrbit request failed: {}", t));
            }
        };

        let status = resp.status();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let loc = resp
                .header("location")
                .ok_or_else(|| "redirect without location".to_string())?;
            let next_url = if loc.starts_with("http") {
                loc.to_string()
            } else if loc.starts_with('/') {
                let scheme = current_url.split("://").next().unwrap_or("https");
                let host = url_host(&current_url);
                format!("{}://{}{}", scheme, host, loc)
            } else {
                return Err("unsupported redirect".to_string());
            };
            if url_host(&next_url) != url_host(initial_url) {
                return Err("redirect to another host refused".to_string());
            }
            current_url = next_url;
            continue;
        }

        return Ok(resp);
    }

    Err("too many redirects".to_string())
}

fn get_json(cfg: &Config, path: &str) -> Result<Value, String> {
    let url = format!("{}{}", cfg.server_url, path);
    let resp = get_with_redirects(cfg, &url)?;
    let mut buf = Vec::new();
    resp.into_reader()
        .take(MAX_JSON_BYTES)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read error: {}", e))?;
    serde_json::from_slice(&buf).map_err(|e| format!("invalid JSON: {}", e))
}

fn value_to_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn sanitize_filename(s: &str) -> String {
    let mut cleaned = String::with_capacity(s.len());
    for c in s.chars() {
        let bad = c.is_control() || "\"\\/:*?<>|".contains(c);
        cleaned.push(if bad { ' ' } else { c });
    }
    cleaned.split_whitespace().collect::<Vec<&str>>().join(" ")
}

fn sanitize_device_path(device_path: &str) -> Option<String> {
    let normalized = device_path.replace('\\', "/");
    let mut parts: Vec<String> = Vec::new();
    for seg in normalized.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return None;
        }
        let clean = sanitize_filename(seg);
        if clean.is_empty() || clean == "." || clean == ".." {
            return None;
        }
        parts.push(clean);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn parse_iso8601(s: &str) -> i64 {
    let bytes = s.as_bytes();
    if bytes.len() < 19 {
        return 0;
    }
    let year: i64 = match s.get(0..4).and_then(|v| v.parse().ok()) {
        Some(v) => v,
        None => return 0,
    };
    let month: i64 = match s.get(5..7).and_then(|v| v.parse().ok()) {
        Some(v) if (1..=12).contains(&v) => v,
        _ => return 0,
    };
    let day: i64 = match s.get(8..10).and_then(|v| v.parse().ok()) {
        Some(v) if (1..=31).contains(&v) => v,
        _ => return 0,
    };
    let hour: i64 = match s.get(11..13).and_then(|v| v.parse().ok()) {
        Some(v) if (0..=23).contains(&v) => v,
        _ => return 0,
    };
    let min: i64 = match s.get(14..16).and_then(|v| v.parse().ok()) {
        Some(v) if (0..=59).contains(&v) => v,
        _ => return 0,
    };
    let sec: i64 = match s.get(17..19).and_then(|v| v.parse().ok()) {
        Some(v) if (0..=60).contains(&v) => v,
        _ => return 0,
    };

    // Days since 1970-01-01 (civil calendar algorithm)
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;

    days * 86400 + hour * 3600 + min * 60 + sec
}

fn pick_preferred_file(files: &[Value]) -> Option<(&Value, String)> {
    for f in files {
        if let Some(fmt) = f.get("format").and_then(value_to_string) {
            let lower = fmt.to_lowercase();
            if lower == "epub" {
                return Some((f, lower));
            }
        }
    }
    for f in files {
        if let Some(fmt) = f.get("format").and_then(value_to_string) {
            let lower = fmt.to_lowercase();
            if lower == "pdf" {
                return Some((f, lower));
            }
        }
    }
    None
}

fn fetch_manifest(cfg: &Config) -> Result<Vec<RemoteBook>, String> {
    let variant: Option<String> = if !cfg.device_id.is_empty() {
        let path = format!(
            "/koreader/plugin/delivery-settings/{}",
            url_encode(&cfg.device_id)
        );
        get_json(cfg, &path)
            .ok()
            .and_then(|v| v.get("readAloudDelivery")?.as_str().map(|s| s.to_string()))
    } else {
        None
    };

    let mut books: Vec<RemoteBook> = Vec::new();
    let mut cursor: Option<String> = None;

    for _ in 0..MAX_PAGES {
        let mut path = format!("/koreader/plugin/catalog/manifest?size={}", PAGE_SIZE);
        if !cfg.device_id.is_empty() {
            path.push_str(&format!("&deviceId={}", url_encode(&cfg.device_id)));
        }
        if let Some(ref v) = variant {
            path.push_str(&format!("&variant={}", url_encode(v)));
        }
        if let Some(ref c) = cursor {
            path.push_str(&format!("&cursor={}", url_encode(c)));
        }

        let json = get_json(cfg, &path)?;
        if let Some(items) = json.get("items").and_then(|v| v.as_array()) {
            for item in items {
                let files = match item.get("files").and_then(|v| v.as_array()) {
                    Some(f) if !f.is_empty() => f,
                    _ => continue,
                };
                let (file_obj, format) = match pick_preferred_file(files) {
                    Some(pair) => pair,
                    None => continue,
                };
                let id = match file_obj.get("id").and_then(value_to_string) {
                    Some(id) if !id.is_empty() => id,
                    _ => continue,
                };
                let title = item
                    .get("title")
                    .and_then(value_to_string)
                    .unwrap_or_else(|| "Untitled".to_string());
                let authors: Vec<String> = item
                    .get("authors")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(|s| s.to_string()))
                            .collect()
                    })
                    .unwrap_or_default();
                let author = authors.join(" & ");

                let rel_path = file_obj
                    .get("devicePath")
                    .and_then(|v| v.as_str())
                    .and_then(sanitize_device_path)
                    .unwrap_or_else(|| {
                        let base = if !author.is_empty() {
                            format!("{} - {}", author, title)
                        } else {
                            title.clone()
                        };
                        let stem = sanitize_filename(&base);
                        let stem = if stem.is_empty() {
                            "book".to_string()
                        } else {
                            stem
                        };
                        format!("{}.{}", stem, format)
                    });
                let full_path = format!("{}/{}", cfg.download_dir, rel_path);

                let added = item
                    .get("addedAt")
                    .and_then(value_to_string)
                    .or_else(|| item.get("updatedAt").and_then(value_to_string))
                    .map(|s| parse_iso8601(&s))
                    .unwrap_or(0);

                let mut query = String::new();
                if let Some(sel) = file_obj.get("selection").and_then(value_to_string) {
                    if let Some(v) = file_obj
                        .get("requestedVariant")
                        .and_then(value_to_string)
                        .or_else(|| file_obj.get("downloadVariant").and_then(value_to_string))
                    {
                        query.push_str(&format!("variant={}&", url_encode(&v)));
                    }
                    query.push_str(&format!("selection={}", url_encode(&sel)));
                }

                let book_id = item.get("id").and_then(value_to_string).unwrap_or_default();
                let hash = file_obj
                    .get("fileHash")
                    .and_then(value_to_string)
                    .unwrap_or_default();
                let size = file_obj
                    .get("sizeBytes")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);

                books.push(RemoteBook {
                    id,
                    book_id,
                    title,
                    author,
                    authors,
                    hash,
                    added,
                    format,
                    size,
                    path: full_path,
                    query,
                });
            }
        }

        let has_next = json
            .get("hasNext")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let next_cursor = json
            .get("nextCursor")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());

        if has_next {
            if let Some(nc) = next_cursor {
                cursor = Some(nc);
                continue;
            }
        }
        break;
    }

    Ok(books)
}

fn save_manifest_cache(books: &[RemoteBook]) {
    let mut arr = Vec::with_capacity(books.len());
    for b in books {
        let mut obj = Map::new();
        obj.insert("id".to_string(), Value::String(b.id.clone()));
        obj.insert("bookId".to_string(), Value::String(b.book_id.clone()));
        obj.insert("title".to_string(), Value::String(b.title.clone()));
        obj.insert(
            "authors".to_string(),
            Value::Array(b.authors.iter().map(|a| Value::String(a.clone())).collect()),
        );
        obj.insert("hash".to_string(), Value::String(b.hash.clone()));
        obj.insert("added".to_string(), Value::from(b.added));
        obj.insert("format".to_string(), Value::String(b.format.clone()));
        obj.insert("size".to_string(), Value::from(b.size));
        obj.insert("path".to_string(), Value::String(b.path.clone()));
        obj.insert("query".to_string(), Value::String(b.query.clone()));
        arr.push(Value::Object(obj));
    }

    let tmp_path = format!("{}.tmp", MANIFEST_CACHE_PATH);
    let write_res = (|| -> std::io::Result<()> {
        fs::create_dir_all(CACHE_DIR)?;
        let data = serde_json::to_vec(&Value::Array(arr))
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        let mut f = File::create(&tmp_path)?;
        f.write_all(&data)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp_path, MANIFEST_CACHE_PATH)?;
        Ok(())
    })();

    if write_res.is_err() {
        eprintln!("[kr] manifest cache write failed");
    }
}

pub fn load_manifest_cache() -> Vec<RemoteBook> {
    let bytes = match fs::read(MANIFEST_CACHE_PATH) {
        Ok(b) => b,
        Err(_) => return Vec::new(),
    };
    let val: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let items = match val.as_array() {
        Some(a) => a,
        None => return Vec::new(),
    };

    let mut books = Vec::with_capacity(items.len());
    for item in items {
        let obj = match item.as_object() {
            Some(o) => o,
            None => continue,
        };
        let authors: Vec<String> = match obj.get("authors").and_then(|v| v.as_array()) {
            Some(arr) => arr
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect(),
            None => continue,
        };
        let id = obj
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let path = obj
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if id.is_empty() || !path.starts_with("/mnt/us/") {
            continue;
        }
        let book_id = obj
            .get("bookId")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let title = obj
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let author = authors.join(" & ");
        let hash = obj
            .get("hash")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let added = obj.get("added").and_then(|v| v.as_i64()).unwrap_or(0);
        let format = obj
            .get("format")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let size = obj.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
        let query = obj
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        books.push(RemoteBook {
            id,
            book_id,
            title,
            author,
            authors,
            hash,
            added,
            format,
            size,
            path,
            query,
        });
    }
    books
}

fn fetch_thumbnails(
    cfg: &Config,
    targets: &[ThumbTarget],
    ev_tx: &Sender<SyncEvent>,
    thumb_w: usize,
    thumb_h: usize,
) {
    for target in targets {
        let preview_ok =
            crate::library::load_remote_cover(&target.cache_key, thumb_w as u32, thumb_h as u32)
                .map(|raw| !crate::library::is_blank_cover_center(&raw, thumb_w, thumb_h))
                .unwrap_or(false);
        let full_ok = crate::library::load_remote_cover_img(&target.cache_key).is_some();
        if preview_ok && full_ok {
            continue;
        }
        if target.book_id.is_empty() {
            eprintln!("[kr] thumbnail failed: {}: no book id", target.title);
            continue;
        }

        let url = format!(
            "{}/koreader/plugin/catalog/books/{}/thumbnail",
            cfg.server_url,
            url_encode(&target.book_id)
        );
        let resp = match get_with_redirects(cfg, &url) {
            Ok(r) => r,
            Err(err) => {
                eprintln!("[kr] thumbnail failed: {}: {}", target.title, err);
                continue;
            }
        };

        let content_type = resp.content_type().to_string();
        if !content_type.starts_with("image/") {
            eprintln!(
                "[kr] thumbnail failed: {}: unexpected content type {}",
                target.title, content_type
            );
            continue;
        }

        let mut bytes = Vec::new();
        if let Err(e) = resp
            .into_reader()
            .take(MAX_THUMB_BYTES)
            .read_to_end(&mut bytes)
        {
            eprintln!("[kr] thumbnail failed: {}: read error: {}", target.title, e);
            continue;
        }
        if bytes.is_empty() {
            eprintln!("[kr] thumbnail failed: {}: empty thumbnail", target.title);
            continue;
        }

        let raw = match crate::library::decode_and_fit_cover(&bytes, thumb_w, thumb_h) {
            Some(buf) => buf,
            None => {
                eprintln!(
                    "[kr] thumbnail undecodable: {} (ct={}, bytes={})",
                    target.title,
                    content_type,
                    bytes.len()
                );
                continue;
            }
        };

        if crate::library::is_blank_cover_center(&raw, thumb_w, thumb_h) {
            eprintln!("[kr] thumbnail blank, skipping: {}", target.title);
            continue;
        }

        let _ = crate::library::save_remote_cover_img(&target.cache_key, &bytes);
        if crate::library::save_remote_cover(&target.cache_key, thumb_w as u32, thumb_h as u32, &raw)
        {
            let _ = ev_tx.send(SyncEvent::ThumbnailReady(target.cache_key.clone()));
        } else {
            eprintln!("[kr] thumbnail save failed: {}", target.title);
        }
    }
}

fn is_valid_dest_path(path: &str) -> bool {
    if !path.starts_with("/mnt/us/") {
        return false;
    }
    !path.split('/').any(|seg| seg == "..")
}

fn download_book(cfg: &Config, book: &RemoteBook, ev_tx: &Sender<SyncEvent>) {
    let result = download_book_inner(cfg, book, ev_tx);
    let _ = ev_tx.send(SyncEvent::DownloadDone {
        id: book.id.clone(),
        result,
    });
}

fn download_book_inner(
    cfg: &Config,
    book: &RemoteBook,
    ev_tx: &Sender<SyncEvent>,
) -> Result<String, String> {
    if !is_valid_dest_path(&book.path) {
        return Err("destination outside /mnt/us".to_string());
    }

    if fs::metadata(&book.path).is_ok() {
        return Ok(book.path.clone());
    }

    if let Some(parent) = Path::new(&book.path).parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("cannot create folder: {}", e))?;
        }
    }

    let mut path = format!(
        "/koreader/plugin/catalog/files/{}/download",
        url_encode(&book.id)
    );
    if !book.query.is_empty() {
        path.push('?');
        path.push_str(&book.query);
    }
    let url = format!("{}{}", cfg.server_url, path);

    let resp = get_with_redirects(cfg, &url)?;
    let content_len: Option<u64> = resp
        .header("content-length")
        .and_then(|s| s.parse::<u64>().ok());
    let total_expected = content_len.unwrap_or(book.size);

    let part_path = format!("{}.part", book.path);
    let mut file = File::create(&part_path).map_err(|e| format!("cannot write file: {}", e))?;

    let mut reader = resp.into_reader();
    let mut buf = vec![0u8; DL_BUF_SIZE];
    let mut written: u64 = 0;
    let mut last_emit = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now);

    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                drop(file);
                let _ = fs::remove_file(&part_path);
                return Err(format!("download interrupted: {}", e));
            }
        };

        if let Err(e) = file.write_all(&buf[..n]) {
            drop(file);
            let _ = fs::remove_file(&part_path);
            return Err(format!("cannot write file: {}", e));
        }
        written += n as u64;

        if last_emit.elapsed() >= PROGRESS_INTERVAL {
            last_emit = Instant::now();
            let pct = if total_expected > 0 {
                ((written.saturating_mul(100)) / total_expected).min(100) as u8
            } else {
                0
            };
            let _ = ev_tx.send(SyncEvent::DownloadProgress {
                id: book.id.clone(),
                pct,
            });
        }
    }

    if let Err(e) = file.sync_all() {
        drop(file);
        let _ = fs::remove_file(&part_path);
        return Err(format!("cannot write file: {}", e));
    }
    drop(file);

    if written == 0 {
        let _ = fs::remove_file(&part_path);
        return Err("empty download".to_string());
    }
    if let Some(expected) = content_len {
        if written != expected {
            let _ = fs::remove_file(&part_path);
            return Err("size mismatch".to_string());
        }
    } else if book.size > 0 && written != book.size {
        let _ = fs::remove_file(&part_path);
        return Err("size mismatch".to_string());
    }

    if let Err(e) = fs::rename(&part_path, &book.path) {
        let _ = fs::remove_file(&part_path);
        return Err(format!("cannot save file: {}", e));
    }

    Ok(book.path.clone())
}

fn push_progress(cfg: &Config, path: &str, percentage: f64, progress: &str, timestamp: i64) {
    let doc_hash = match crate::matching::cached_partial_md5(path) {
        Some(h) => h,
        None => {
            eprintln!("[kr] sync push {}: cannot hash file", path);
            return;
        }
    };

    let mut body = Map::new();
    body.insert("document".to_string(), Value::String(doc_hash));
    body.insert("percentage".to_string(), Value::from(percentage));
    body.insert("progress".to_string(), Value::String(progress.to_string()));
    body.insert("device".to_string(), Value::String(DEVICE_NAME.to_string()));
    body.insert(
        "device_id".to_string(),
        Value::String(cfg.device_id.clone()),
    );
    body.insert("timestamp".to_string(), Value::from(timestamp));

    let payload = match serde_json::to_string(&Value::Object(body)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[kr] sync push {}: failed: {}", path, e);
            return;
        }
    };

    let agent = build_agent(true);
    let url = format!("{}/koreader/syncs/progress", cfg.server_url);
    let res = agent
        .put(&url)
        .set("x-auth-user", &cfg.username)
        .set("x-auth-key", &cfg.userkey)
        .set("Content-Type", "application/json")
        .send_string(&payload);

    match res {
        Ok(resp) => {
            let code = resp.status();
            if (200..300).contains(&code) {
                eprintln!(
                    "[kr] sync push {}: ok pct={} progress={} ts={}",
                    path, percentage, progress, timestamp
                );
            } else {
                eprintln!("[kr] sync push {}: failed: BookOrbit HTTP {}", path, code);
            }
        }
        Err(err) => {
            eprintln!(
                "[kr] sync push {}: failed: {}",
                path,
                format_ureq_error(err)
            );
        }
    }
}

fn pull_progress(cfg: &Config, path: &str, ev_tx: &Sender<SyncEvent>) {
    let doc_hash = match crate::matching::cached_partial_md5(path) {
        Some(h) => h,
        None => {
            eprintln!("[kr] sync pull {}: cannot hash file", path);
            return;
        }
    };

    let agent = build_agent(true);
    let url = format!(
        "{}/koreader/syncs/progress/{}",
        cfg.server_url,
        url_encode(&doc_hash)
    );
    let resp = match agent
        .get(&url)
        .set("x-auth-user", &cfg.username)
        .set("x-auth-key", &cfg.userkey)
        .set("Accept-Encoding", "identity")
        .call()
    {
        Ok(r) => r,
        Err(ureq::Error::Status(404, _)) => {
            eprintln!("[kr] sync pull {}: no remote position", path);
            return;
        }
        Err(err) => {
            eprintln!(
                "[kr] sync pull {}: failed: {}",
                path,
                format_ureq_error(err)
            );
            return;
        }
    };

    if resp.status() != 200 {
        eprintln!(
            "[kr] sync pull {}: failed: BookOrbit HTTP {}",
            path,
            resp.status()
        );
        return;
    }

    let mut buf = Vec::new();
    if let Err(e) = resp
        .into_reader()
        .take(MAX_SYNC_BYTES)
        .read_to_end(&mut buf)
    {
        eprintln!("[kr] sync pull {}: failed: read error: {}", path, e);
        return;
    }

    let val: Value = match serde_json::from_slice(&buf) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[kr] sync pull {}: failed: invalid JSON: {}", path, e);
            return;
        }
    };

    let percentage = match val.get("percentage").and_then(|v| v.as_f64()) {
        Some(p) => p,
        None => {
            eprintln!("[kr] sync pull {}: no remote position", path);
            return;
        }
    };

    let timestamp = val
        .get("timestamp")
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .unwrap_or(0);
    let progress = val
        .get("progress")
        .and_then(value_to_string)
        .unwrap_or_default();
    let device = val
        .get("device")
        .and_then(value_to_string)
        .unwrap_or_default();

    eprintln!(
        "[kr] sync pull {}: ok pct={} progress={} device={} ts={}",
        path, percentage, progress, device, timestamp
    );

    let _ = ev_tx.send(SyncEvent::RemoteProgress {
        path: path.to_string(),
        progress: RemoteProgress {
            percentage,
            progress,
            device,
            timestamp,
        },
    });
}
