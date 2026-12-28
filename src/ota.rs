use std::fs::{self, File, Permissions};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use serde_json::Value;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const REPO: &str = "geobeau/geos";
pub const LATEST_RELEASE_URL: &str = "https://api.github.com/repos/geobeau/geos/releases/latest";
pub const BIN_PATH: &str = "/mnt/us/apps/kindle-reader";
pub const NEW_BIN_PATH: &str = "/mnt/us/apps/kindle-reader.new";
pub const BAK_BIN_PATH: &str = "/mnt/us/apps/kindle-reader.bak";
pub const ASSET_NAME: &str = "kindle-reader";
pub const SHA256_ASSET_NAME: &str = "kindle-reader.sha256";
pub const EXIT_CODE_UPDATED: i32 = 42;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const IO_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_JSON_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SHA_BYTES: u64 = 4096;
const MAX_BIN_BYTES: u64 = 64 * 1024 * 1024;
const DL_BUF_SIZE: usize = 65536;

#[derive(Clone, Debug)]
pub enum OtaResult {
    UpToDate { current: String, latest: String },
    Updated { from: String, to: String },
    NoWifi,
    Error(String),
}

pub fn spawn_update() -> Receiver<OtaResult> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let res = check_and_update();
        let _ = tx.send(res);
    });
    rx
}

pub fn check_and_update() -> OtaResult {
    if !crate::bookorbit::has_wifi() {
        eprintln!("[kr] ota skipped: no Wi-Fi");
        return OtaResult::NoWifi;
    }

    match check_and_update_inner() {
        Ok(res) => res,
        Err(err) => {
            eprintln!("[kr] ota failed: {}", err);
            OtaResult::Error(err)
        }
    }
}

fn build_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout_read(IO_TIMEOUT)
        .timeout_write(IO_TIMEOUT)
        .redirects(5)
        .user_agent(&format!("GeOS/{}", CURRENT_VERSION))
        .build()
}

fn parse_version(tag: &str) -> Option<(u64, u64, u64)> {
    let s = tag.trim().strip_prefix('v').unwrap_or(tag.trim());
    let core = s.split(['-', '+']).next().unwrap_or(s);
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    Some((major, minor, patch))
}

fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_version(current), parse_version(latest)) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => {
            let c = current.trim().strip_prefix('v').unwrap_or(current.trim());
            let l = latest.trim().strip_prefix('v').unwrap_or(latest.trim());
            !l.is_empty() && l != c
        }
    }
}

fn check_and_update_inner() -> Result<OtaResult, String> {
    let agent = build_agent();
    let resp = agent
        .get(LATEST_RELEASE_URL)
        .set("Accept", "application/vnd.github+json")
        .set("X-GitHub-Api-Version", "2022-11-28")
        .call()
        .map_err(|e| format!("release check failed: {}", e))?;

    if resp.status() != 200 {
        return Err(format!("GitHub API HTTP {}", resp.status()));
    }

    let mut json_buf = Vec::new();
    resp.into_reader()
        .take(MAX_JSON_BYTES)
        .read_to_end(&mut json_buf)
        .map_err(|e| format!("read error: {}", e))?;

    let release: Value =
        serde_json::from_slice(&json_buf).map_err(|e| format!("invalid release JSON: {}", e))?;

    let tag = release
        .get("tag_name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "release missing tag_name".to_string())?
        .to_string();

    if !is_newer_version(CURRENT_VERSION, &tag) {
        eprintln!(
            "[kr] ota: up to date (current={}, latest={})",
            CURRENT_VERSION, tag
        );
        return Ok(OtaResult::UpToDate {
            current: CURRENT_VERSION.to_string(),
            latest: tag,
        });
    }

    let assets = release
        .get("assets")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "release missing assets".to_string())?;

    let mut bin_url: Option<String> = None;
    let mut sha_url: Option<String> = None;

    for asset in assets {
        let name = asset.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let url = asset
            .get("browser_download_url")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if name == ASSET_NAME && url.starts_with("https://") {
            bin_url = Some(url.to_string());
        } else if name == SHA256_ASSET_NAME && url.starts_with("https://") {
            sha_url = Some(url.to_string());
        }
    }

    let bin_url =
        bin_url.ok_or_else(|| format!("release {} has no '{}' asset", tag, ASSET_NAME))?;

    let expected_sha = if let Some(ref url) = sha_url {
        Some(fetch_expected_sha256(&agent, url)?)
    } else {
        None
    };

    eprintln!("[kr] ota: downloading {} from {}", tag, bin_url);
    let computed_sha = download_and_hash(&agent, &bin_url, NEW_BIN_PATH)?;

    if let Some(ref expected) = expected_sha {
        if &computed_sha != expected {
            let _ = fs::remove_file(NEW_BIN_PATH);
            return Err(format!(
                "SHA-256 mismatch (expected {}, got {})",
                expected, computed_sha
            ));
        }
        eprintln!("[kr] ota: sha256 verified ({})", computed_sha);
    }

    fs::set_permissions(NEW_BIN_PATH, Permissions::from_mode(0o755)).map_err(|e| {
        let _ = fs::remove_file(NEW_BIN_PATH);
        format!("chmod failed: {}", e)
    })?;

    if Path::new(BIN_PATH).exists() {
        let bak_tmp = format!("{}.tmp", BAK_BIN_PATH);
        fs::copy(BIN_PATH, &bak_tmp).map_err(|e| {
            let _ = fs::remove_file(NEW_BIN_PATH);
            format!("backup copy failed: {}", e)
        })?;
        let _ = fs::set_permissions(&bak_tmp, Permissions::from_mode(0o755));
        if let Ok(f) = File::open(&bak_tmp) {
            let _ = f.sync_all();
        }
        fs::rename(&bak_tmp, BAK_BIN_PATH).map_err(|e| {
            let _ = fs::remove_file(&bak_tmp);
            let _ = fs::remove_file(NEW_BIN_PATH);
            format!("backup rename failed: {}", e)
        })?;
    }

    fs::rename(NEW_BIN_PATH, BIN_PATH).map_err(|e| {
        let _ = fs::remove_file(NEW_BIN_PATH);
        format!("install rename failed: {}", e)
    })?;

    if let Some(parent) = Path::new(BIN_PATH).parent() {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }

    eprintln!("[kr] ota: updated {} -> {}", CURRENT_VERSION, tag);
    Ok(OtaResult::Updated {
        from: CURRENT_VERSION.to_string(),
        to: tag,
    })
}

fn fetch_expected_sha256(agent: &ureq::Agent, url: &str) -> Result<String, String> {
    let resp = agent
        .get(url)
        .call()
        .map_err(|e| format!("checksum fetch failed: {}", e))?;
    if resp.status() != 200 {
        return Err(format!("checksum HTTP {}", resp.status()));
    }
    let mut buf = Vec::new();
    resp.into_reader()
        .take(MAX_SHA_BYTES)
        .read_to_end(&mut buf)
        .map_err(|e| format!("checksum read error: {}", e))?;
    let text = String::from_utf8_lossy(&buf);
    let token = text
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid sha256 file format".to_string());
    }
    Ok(token)
}

fn download_and_hash(agent: &ureq::Agent, url: &str, dest: &str) -> Result<String, String> {
    if let Some(parent) = Path::new(dest).parent() {
        fs::create_dir_all(parent).map_err(|e| format!("cannot create dir: {}", e))?;
    }

    let resp = agent
        .get(url)
        .set("Accept-Encoding", "identity")
        .call()
        .map_err(|e| format!("download failed: {}", e))?;
    if resp.status() != 200 {
        return Err(format!("download HTTP {}", resp.status()));
    }

    let expected_len: Option<u64> = resp
        .header("content-length")
        .and_then(|s| s.parse::<u64>().ok());

    let mut file = File::create(dest).map_err(|e| format!("cannot create {}: {}", dest, e))?;
    let mut reader = resp.into_reader();
    let mut buf = vec![0u8; DL_BUF_SIZE];
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut magic = [0u8; 4];
    let mut magic_len: usize = 0;

    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                drop(file);
                let _ = fs::remove_file(dest);
                return Err(format!("download interrupted: {}", e));
            }
        };

        total += n as u64;
        if total > MAX_BIN_BYTES {
            drop(file);
            let _ = fs::remove_file(dest);
            return Err("downloaded binary exceeds size limit".to_string());
        }

        if magic_len < 4 {
            let take = (4 - magic_len).min(n);
            magic[magic_len..magic_len + take].copy_from_slice(&buf[..take]);
            magic_len += take;
        }

        hasher.update(&buf[..n]);
        if let Err(e) = file.write_all(&buf[..n]) {
            drop(file);
            let _ = fs::remove_file(dest);
            return Err(format!("write failed: {}", e));
        }
    }

    if let Err(e) = file.sync_all() {
        drop(file);
        let _ = fs::remove_file(dest);
        return Err(format!("sync failed: {}", e));
    }
    drop(file);

    if total == 0 {
        let _ = fs::remove_file(dest);
        return Err("empty download".to_string());
    }
    if magic_len < 4 || &magic != b"\x7fELF" {
        let _ = fs::remove_file(dest);
        return Err("downloaded file is not an ELF binary".to_string());
    }
    if let Some(exp) = expected_len {
        if total != exp {
            let _ = fs::remove_file(dest);
            return Err(format!(
                "size mismatch (expected {} bytes, got {})",
                exp, total
            ));
        }
    }

    Ok(hasher.finalize_hex())
}

// Self-contained FIPS 180-4 SHA-256 implementation (no external crypto crate needed).
struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

const SHA256_H0: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

impl Sha256 {
    fn new() -> Self {
        Self {
            state: SHA256_H0,
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);

        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            let take = need.min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }

        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }

        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let total_bits = self.total_bytes.wrapping_mul(8);
        let mut pad = [0u8; 72];
        pad[0] = 0x80;
        let pad_len = if self.buf_len < 56 {
            56 - self.buf_len
        } else {
            120 - self.buf_len
        };
        self.update(&pad[..pad_len]);
        self.update(&total_bits.to_be_bytes());

        let mut out = String::with_capacity(64);
        for word in &self.state {
            out.push_str(&format!("{:08x}", word));
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            let j = i * 4;
            w[i] = u32::from_be_bytes([block[j], block[j + 1], block[j + 2], block[j + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}
