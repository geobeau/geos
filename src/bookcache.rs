use std::fs;
use std::time::UNIX_EPOCH;

use crate::library::{fnv1a64, CACHE_DIR};
use crate::render::Book;

struct Entry {
    book: Book,
    path: String,
    w: u32,
    h: u32,
    font_size: f32,
}

pub struct BookCache {
    max_rss_kb: u64,
    entries: Vec<Entry>,
    max_entries: usize,
}

impl BookCache {
    pub fn new(max_entries: usize, max_rss_kb: u64) -> Self {
        Self {
            max_rss_kb,
            entries: Vec::new(),
            max_entries,
        }
    }

    pub fn get_or_open(
        &mut self,
        path: &str,
        w: u32,
        h: u32,
        font_size: f32,
    ) -> Result<(&mut Book, bool), mupdf::Error> {
        if let Some(idx) = self.entries.iter().position(|e| e.path == path) {
            let mut entry = self.entries.remove(idx);
            if entry.w != w || entry.h != h || entry.font_size != font_size {
                entry.book.relayout(w, h, font_size)?;
                entry.w = w;
                entry.h = h;
                entry.font_size = font_size;
            }
            self.entries.push(entry);
            return Ok((&mut self.entries.last_mut().unwrap().book, true));
        }

        while !self.entries.is_empty()
            && (self.entries.len() >= self.max_entries || rss_kb() > self.max_rss_kb)
        {
            self.entries.remove(0);
        }

        let book = Book::open(path, w, h, font_size)?;
        self.entries.push(Entry {
            book,
            path: path.to_string(),
            w,
            h,
            font_size,
        });
        Ok((&mut self.entries.last_mut().unwrap().book, false))
    }

    #[allow(dead_code)]
    pub fn evict_oldest(&mut self) {
        if !self.entries.is_empty() {
            self.entries.remove(0);
        }
    }

    #[allow(dead_code)]
    pub fn evict(&mut self, path: &str) {
        self.entries.retain(|e| e.path != path);
    }

    #[allow(dead_code)]
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

pub fn rss_kb() -> u64 {
    let Ok(status) = fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            if let Some(tok) = rest.split_whitespace().next() {
                return tok.parse::<u64>().unwrap_or(0);
            }
            return 0;
        }
    }
    0
}

pub fn accel_path(path: &str, w: u32, h: u32, font_size: f32) -> Option<String> {
    if !path.to_ascii_lowercase().ends_with(".epub") {
        return None;
    }
    let (size, mtime) = match fs::metadata(path) {
        Ok(meta) => {
            let sz = meta.len();
            let mt = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            (sz, mt)
        }
        Err(_) => (0, 0),
    };
    let key = format!("{}|{}|{}", path, size, mtime);
    let hash = fnv1a64(key.as_bytes());
    Some(format!(
        "{}/accel_{:016x}_{}x{}_{}.accel",
        CACHE_DIR, hash, w, h, font_size
    ))
}
