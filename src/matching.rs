use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use unicode_normalization::UnicodeNormalization;

use crate::bookorbit::RemoteBook;
use crate::library::{Book, CACHE_DIR};

pub const HASHES_PATH: &str = "/mnt/us/apps/cache/hashes.tsv";

type HashCacheMap = HashMap<String, (u64, u64, String)>;

static HASH_CACHE: Mutex<Option<HashCacheMap>> = Mutex::new(None);

// RFC 1321 MD5 implementation (self-contained, zero extra crate dependencies).
struct Md5 {
    state: [u32; 4],
    count: u64,
    buf: [u8; 64],
    buf_len: usize,
}

impl Md5 {
    fn new() -> Self {
        Self {
            state: [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476],
            count: 0,
            buf: [0u8; 64],
            buf_len: 0,
        }
    }

    fn update(&mut self, mut input: &[u8]) {
        self.count = self.count.wrapping_add(input.len() as u64);
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            if input.len() < need {
                self.buf[self.buf_len..self.buf_len + input.len()].copy_from_slice(input);
                self.buf_len += input.len();
                return;
            }
            self.buf[self.buf_len..64].copy_from_slice(&input[..need]);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
            input = &input[need..];
        }
        while input.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&input[..64]);
            self.compress(&block);
            input = &input[64..];
        }
        if !input.is_empty() {
            self.buf[..input.len()].copy_from_slice(input);
            self.buf_len = input.len();
        }
    }

    fn finalize(mut self) -> [u8; 16] {
        let bit_len = self.count.wrapping_mul(8);
        let pad_len = if self.buf_len < 56 {
            56 - self.buf_len
        } else {
            120 - self.buf_len
        };
        let mut pad = [0u8; 64];
        pad[0] = 0x80;
        self.update(&pad[..pad_len]);
        self.update(&bit_len.to_le_bytes());

        let mut out = [0u8; 16];
        for (i, &w) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        const S: [u32; 64] = [
            7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20,
            5, 9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
            6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
        ];
        const K: [u32; 64] = [
            0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
            0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
            0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
            0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
            0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
            0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
            0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
            0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
            0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
            0xeb86d391,
        ];

        let mut m = [0u32; 16];
        for i in 0..16 {
            m[i] = u32::from_le_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }

        let [mut a, mut b, mut c, mut d] = self.state;
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let tmp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = tmp;
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
    }
}

/// KOReader-compatible partial MD5: samples 1024-byte chunks at offset 0 and
/// `1024 << (2 * i)` for `i in 0..=10`, stopping on EOF or seek failure.
pub fn partial_md5(path: &str) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let mut hasher = Md5::new();
    let mut buf = [0u8; 1024];

    for i in -1i32..=10 {
        let pos: u64 = if i < 0 { 0 } else { 1024u64 << (2 * i) };
        if file.seek(SeekFrom::Start(pos)).is_err() {
            break;
        }
        let mut read_total = 0usize;
        while read_total < buf.len() {
            match file.read(&mut buf[read_total..]) {
                Ok(0) => break,
                Ok(n) => read_total += n,
                Err(_) => break,
            }
        }
        if read_total == 0 {
            break;
        }
        hasher.update(&buf[..read_total]);
    }

    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for b in digest {
        hex.push_str(&format!("{:02x}", b));
    }
    Some(hex)
}

fn load_hashes_file() -> HashCacheMap {
    let mut map = HashMap::new();
    let Ok(text) = fs::read_to_string(HASHES_PATH) else {
        return map;
    };
    for line in text.lines() {
        let mut cols = line.split('\t');
        let Some(path) = cols.next() else { continue };
        let Some(mtime) = cols.next().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        let Some(size) = cols.next().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        let Some(hash) = cols.next() else { continue };
        if !path.is_empty() && !hash.is_empty() {
            map.insert(path.to_string(), (mtime, size, hash.to_string()));
        }
    }
    map
}

fn save_hashes_map(map: &HashCacheMap) {
    let tmp_path = format!("{}.tmp", HASHES_PATH);
    let mut out = String::new();
    for (path, (mtime, size, hash)) in map {
        out.push_str(&format!("{}\t{}\t{}\t{}\n", path, mtime, size, hash));
    }

    let res = (|| -> std::io::Result<()> {
        fs::create_dir_all(CACHE_DIR)?;
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        f.write_all(out.as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp_path, HASHES_PATH)?;
        Ok(())
    })();

    if res.is_err() {
        eprintln!("[kr] hash cache write failed");
    }
}

fn cached_partial_md5_locked(
    map: &mut HashCacheMap,
    path: &str,
    dirty: &mut bool,
) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    let size = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);

    if let Some((cached_mtime, cached_size, cached_hash)) = map.get(path) {
        if *cached_mtime == mtime && *cached_size == size {
            return Some(cached_hash.clone());
        }
    }

    let hash = partial_md5(path)?;
    map.insert(path.to_string(), (mtime, size, hash.clone()));
    *dirty = true;
    Some(hash)
}

pub fn cached_partial_md5(path: &str) -> Option<String> {
    let mut guard = HASH_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(load_hashes_file);
    let mut dirty = false;
    let hash = cached_partial_md5_locked(map, path, &mut dirty);
    if dirty {
        save_hashes_map(map);
    }
    hash
}

/// NFD decomposition -> strip U+0300..=U+036F combining diacritical marks ->
/// Unicode lowercase -> replace non-alphanumeric with space -> collapse whitespace.
pub fn normalize(s: &str) -> String {
    let mut stripped = String::with_capacity(s.len());
    for c in s.nfd() {
        let code = c as u32;
        if (0x0300..=0x036f).contains(&code) {
            continue;
        }
        for lc in c.to_lowercase() {
            stripped.push(lc);
        }
    }

    let mut cleaned = String::with_capacity(stripped.len());
    for c in stripped.chars() {
        if c.is_alphanumeric() {
            cleaned.push(c);
        } else {
            cleaned.push(' ');
        }
    }

    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn author_matches(local_author: &str, remote_authors: &[String]) -> bool {
    let la = normalize(local_author);
    let ra = normalize(&remote_authors.join(" "));
    if la.is_empty() || ra.is_empty() {
        return true;
    }

    if let Some(first_remote) = remote_authors.first() {
        let norm_first = normalize(first_remote);
        if let Some(last_word) = norm_first.split(' ').last() {
            if !last_word.is_empty() && la.contains(last_word) {
                return true;
            }
        }
    }

    for word in la.split(' ') {
        if word.chars().count() >= 3 && ra.contains(word) {
            return true;
        }
    }

    false
}

pub fn apply_manifest(books: &mut Vec<Book>, manifest: &[RemoteBook]) {
    let mut by_path: HashMap<&str, usize> = HashMap::new();
    let mut by_hash: HashMap<&str, usize> = HashMap::new();
    let mut by_title: HashMap<String, Vec<usize>> = HashMap::new();

    for (idx, item) in manifest.iter().enumerate() {
        if !item.path.is_empty() {
            by_path.insert(item.path.as_str(), idx);
        }
        if !item.hash.is_empty() {
            by_hash.insert(item.hash.as_str(), idx);
        }
        let nt = normalize(&item.title);
        if !nt.is_empty() {
            by_title.entry(nt).or_default().push(idx);
        }
    }

    // Keep only existing local books before re-merging remote entries.
    books.retain(|b| b.remote.is_none());
    let local_count = books.len();

    let mut matched_remote: HashSet<usize> = HashSet::new();
    let mut matched_path = 0usize;
    let mut matched_hash = 0usize;
    let mut matched_title = 0usize;

    {
        let mut guard = HASH_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let hash_map = guard.get_or_insert_with(load_hashes_file);
        let mut dirty = false;

        for book in books.iter_mut() {
            let mut found: Option<(usize, u8)> = None;

            // Pass 1: exact path match
            if let Some(&idx) = by_path.get(book.path.as_str()) {
                found = Some((idx, 0));
            }

            // Pass 2: partial MD5 hash match (EPUB / PDF only)
            if found.is_none() && (book.format == "EPUB" || book.format == "PDF") {
                if let Some(h) = cached_partial_md5_locked(hash_map, &book.path, &mut dirty) {
                    if let Some(&idx) = by_hash.get(h.as_str()) {
                        found = Some((idx, 1));
                    }
                }
            }

            // Pass 3: normalized title + author match
            if found.is_none() {
                let nt = normalize(&book.title);
                if let Some(candidates) = by_title.get(&nt) {
                    for &idx in candidates {
                        if author_matches(&book.author, &manifest[idx].authors) {
                            found = Some((idx, 2));
                            break;
                        }
                    }
                }
            }

            if let Some((idx, kind)) = found {
                match kind {
                    0 => matched_path += 1,
                    1 => matched_hash += 1,
                    _ => matched_title += 1,
                }
                let remote = &manifest[idx];
                book.title = remote.title.nfc().collect();
                book.author = remote.author.nfc().collect();
                if !remote.book_id.is_empty() {
                    book.bookorbit_id = Some(remote.book_id.clone());
                }
                if !remote.id.is_empty() {
                    book.bookorbit_file_id = Some(remote.id.clone());
                }
                matched_remote.insert(idx);
            }
        }

        if dirty {
            save_hashes_map(hash_map);
        }
    }

    eprintln!(
        "[kr] names: {} local, matched path={} hash={} title={}",
        local_count, matched_path, matched_hash, matched_title
    );

    let local_paths: HashSet<String> = books.iter().map(|b| b.path.clone()).collect();

    for (idx, item) in manifest.iter().enumerate() {
        if matched_remote.contains(&idx) {
            continue;
        }
        if !item.path.is_empty()
            && (local_paths.contains(&item.path) || Path::new(&item.path).exists())
        {
            continue;
        }

        let (sort_key, sort_src) = if item.added > 0 {
            (item.added, "manifest")
        } else {
            (-1, "none")
        };

        books.push(Book {
            title: item.title.nfc().collect(),
            author: item.author.nfc().collect(),
            path: item.path.clone(),
            format: item.format.to_ascii_uppercase(),
            percent: 0,
            thumbnail: None,
            sort_key,
            sort_src,
            remote: Some(item.clone()),
            bookorbit_id: if item.book_id.is_empty() {
                None
            } else {
                Some(item.book_id.clone())
            },
            bookorbit_file_id: if item.id.is_empty() {
                None
            } else {
                Some(item.id.clone())
            },
        });
    }
}
