use std::collections::HashMap;
use std::fs;
use std::process::Command;
use std::thread;
use std::time::Duration;

const WLAN_IFACE: &str = "wlan0";
const WLAN_OPERSTATE_PATH: &str = "/sys/class/net/wlan0/operstate";
const READY_POLL_INTERVAL: Duration = Duration::from_millis(400);
const READY_POLL_ATTEMPTS: usize = 35;
const SCAN_RETRY_INTERVAL: Duration = Duration::from_millis(600);
const SCAN_RETRY_ATTEMPTS: usize = 6;
const SCAN_WAIT: Duration = Duration::from_millis(2200);
const SCAN_EMPTY_RETRY_WAIT: Duration = Duration::from_millis(1500);
const CONNECT_POLL_INTERVAL: Duration = Duration::from_millis(500);
const CONNECT_POLL_ATTEMPTS: usize = 20;

#[derive(Clone, Debug, Default)]
pub struct WifiStatus {
    pub enabled: bool,
    pub connected: bool,
    pub ssid: Option<String>,
    pub ip: Option<String>,
}

#[derive(Clone, Debug)]
pub struct WifiNetwork {
    pub ssid: String,
    pub rssi: i32,
    pub secured: bool,
    pub saved_id: Option<u32>,
    pub active: bool,
}

#[allow(dead_code)]
pub fn signal_bars(rssi: i32) -> u8 {
    if rssi >= -55 {
        4
    } else if rssi >= -67 {
        3
    } else if rssi >= -78 {
        2
    } else {
        1
    }
}

fn lipc_get_int(publisher: &str, prop: &str) -> Option<i32> {
    let out = Command::new("lipc-get-prop")
        .args([publisher, prop])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<i32>()
        .ok()
}

fn lipc_set_int(publisher: &str, prop: &str, val: i32) -> Result<(), String> {
    let out = Command::new("lipc-set-prop")
        .args([publisher, prop, &val.to_string()])
        .output()
        .map_err(|e| format!("lipc-set-prop failed: {}", e))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "lipc-set-prop {} {} failed (exit {:?})",
            publisher,
            prop,
            out.status.code()
        ))
    }
}

fn operstate_up() -> bool {
    fs::read_to_string(WLAN_OPERSTATE_PATH)
        .map(|s| s.trim() == "up")
        .unwrap_or(false)
}

fn is_wireless_enabled() -> Option<bool> {
    lipc_get_int("com.lab126.cmd", "wirelessEnable")
        .or_else(|| lipc_get_int("com.lab126.wifid", "enable"))
        .map(|v| v != 0)
}

fn wpa_cli(args: &[&str]) -> Result<String, String> {
    let out = Command::new("wpa_cli")
        .arg("-i")
        .arg(WLAN_IFACE)
        .args(args)
        .output()
        .map_err(|e| format!("wpa_cli exec failed: {}", e))?;
    if !out.status.success() {
        // Log only the subcommand name (never full args, which may hold Wi-Fi passwords).
        let cmd = args.first().copied().unwrap_or("");
        let stderr = String::from_utf8_lossy(&out.stderr);
        eprintln!(
            "[kr] wifi: wpa_cli {} exit {:?}: {}",
            cmd,
            out.status.code(),
            stderr.trim()
        );
        return Err(format!("wpa_cli failed (exit {:?})", out.status.code()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn wpa_cli_expect_ok(args: &[&str], op: &str) -> Result<(), String> {
    let out = wpa_cli(args)?;
    if out.lines().any(|l| l.trim() == "OK") {
        Ok(())
    } else {
        Err(format!("wpa_cli {} failed", op))
    }
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn unescape_wpa_ssid(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'x' | b'X' if i + 3 < bytes.len() => {
                    if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 2]), hex_val(bytes[i + 3])) {
                        out.push((hi << 4) | lo);
                        i += 4;
                        continue;
                    }
                    out.push(bytes[i]);
                    i += 1;
                }
                b'\\' => {
                    out.push(b'\\');
                    i += 2;
                }
                b'"' => {
                    out.push(b'"');
                    i += 2;
                }
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 2;
                }
                b't' => {
                    out.push(b'\t');
                    i += 2;
                }
                other => {
                    out.push(other);
                    i += 2;
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn strip_kindle_brackets(s: &str) -> String {
    if s.len() >= 2 && s.starts_with('[') && s.ends_with(']') {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

fn encode_wpa_ssid_arg(ssid: &str) -> String {
    let safe_quoted = ssid
        .bytes()
        .all(|b| (0x20..=0x7e).contains(&b) && b != b'"' && b != b'\\');
    if safe_quoted {
        format!("\"{}\"", ssid)
    } else {
        let mut hex = String::with_capacity(ssid.len() * 2);
        for &b in ssid.as_bytes() {
            hex.push_str(&format!("{:02x}", b));
        }
        hex
    }
}

fn encode_wpa_psk_arg(password: &str) -> String {
    let is_raw_hex = password.len() == 64 && password.bytes().all(|b| b.is_ascii_hexdigit());
    if is_raw_hex {
        return password.to_string();
    }
    let needs_escape = password.bytes().any(|b| b == b'"' || b == b'\\');
    if !needs_escape {
        format!("\"{}\"", password)
    } else {
        let mut escaped = String::with_capacity(password.len() + 8);
        escaped.push_str("P\"");
        for ch in password.chars() {
            match ch {
                '\\' => escaped.push_str("\\\\"),
                '"' => escaped.push_str("\\\""),
                _ => escaped.push(ch),
            }
        }
        escaped.push('"');
        escaped
    }
}

fn parse_wpa_status(output: &str) -> (Option<String>, Option<String>, Option<String>) {
    let mut state: Option<String> = None;
    let mut ssid: Option<String> = None;
    let mut ip: Option<String> = None;

    for line in output.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k.trim() {
            "wpa_state" if !v.is_empty() => state = Some(v.to_string()),
            "ssid" if !v.is_empty() => {
                let decoded = unescape_wpa_ssid(v);
                if !decoded.is_empty() {
                    ssid = Some(decoded);
                }
            }
            "ip_address" if !v.is_empty() => ip = Some(v.to_string()),
            _ => {}
        }
    }

    (state, ssid, ip)
}

pub fn get_status() -> WifiStatus {
    let lipc_enabled = is_wireless_enabled();
    let up = operstate_up();
    let wpa_out = wpa_cli(&["status"]).ok();

    let (wpa_state, ssid, ip) = match wpa_out.as_deref() {
        Some(out) => parse_wpa_status(out),
        None => (None, None, None),
    };

    let enabled = match lipc_enabled {
        Some(flag) => flag,
        None => {
            up || wpa_state
                .as_deref()
                .map(|s| s != "INTERFACE_DISABLED")
                .unwrap_or(false)
        }
    };

    if !enabled {
        return WifiStatus {
            enabled: false,
            connected: false,
            ssid: None,
            ip: None,
        };
    }

    let completed = matches!(wpa_state.as_deref(), Some("COMPLETED"));
    let connected = completed && (ip.is_some() || up || ssid.is_some());

    WifiStatus {
        enabled: true,
        connected,
        ssid: if connected { ssid } else { None },
        ip: if connected { ip } else { None },
    }
}

pub fn set_enabled(on: bool) -> Result<(), String> {
    let val = if on { 1 } else { 0 };
    let r1 = lipc_set_int("com.lab126.cmd", "wirelessEnable", val);
    let r2 = lipc_set_int("com.lab126.wifid", "enable", val);

    if r1.is_ok() || r2.is_ok() {
        eprintln!("[kr] wifi: set_enabled({})", on);
        Ok(())
    } else {
        let err = r1
            .err()
            .or_else(|| r2.err())
            .unwrap_or_else(|| "failed to toggle Wi-Fi".to_string());
        eprintln!("[kr] wifi: set_enabled({}) failed: {}", on, err);
        Err(err)
    }
}

fn list_saved_networks() -> HashMap<String, (u32, bool)> {
    let mut saved: HashMap<String, (u32, bool)> = HashMap::new();
    let Ok(out) = wpa_cli(&["list_networks"]) else {
        return saved;
    };

    for line in out.lines().skip(1) {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 2 {
            continue;
        }
        let Ok(id) = cols[0].trim().parse::<u32>() else {
            continue;
        };
        let raw_ssid = unescape_wpa_ssid(cols[1]);
        let ssid = strip_kindle_brackets(&raw_ssid);
        if ssid.is_empty() || ssid.bytes().all(|b| b == 0) {
            continue;
        }
        let flags = cols.get(3).copied().unwrap_or("");
        let is_current = flags.contains("CURRENT");

        match saved.get(&ssid) {
            Some(&(_, existing_current)) if existing_current && !is_current => {}
            _ => {
                saved.insert(ssid, (id, is_current));
            }
        }
    }

    saved
}

pub(crate) fn is_wpa_state_ready(state: Option<&str>) -> bool {
    matches!(
        state,
        Some(s) if !s.is_empty() && !matches!(s, "INTERFACE_DISABLED" | "UNINITIALIZED")
    )
}

pub fn is_ready() -> bool {
    let Ok(out) = wpa_cli(&["status"]) else {
        return false;
    };
    let (state, _, _) = parse_wpa_status(&out);
    is_wpa_state_ready(state.as_deref())
}

pub fn wait_for_ready() -> Result<(), String> {
    for _ in 0..READY_POLL_ATTEMPTS {
        if is_wireless_enabled() == Some(false) {
            return Err("Wi-Fi is turned off".to_string());
        }
        if is_ready() {
            return Ok(());
        }
        thread::sleep(READY_POLL_INTERVAL);
    }
    Err("Wi-Fi is still starting - tap Scan again".to_string())
}

pub fn enable_and_wait() -> Result<(), String> {
    set_enabled(true)?;
    wait_for_ready()
}

fn parse_scan_results(
    results_out: &str,
    saved: &HashMap<String, (u32, bool)>,
    status_after: &WifiStatus,
) -> Vec<WifiNetwork> {
    let mut dedup: HashMap<String, (i32, bool)> = HashMap::new();
    for line in results_out.lines().skip(1) {
        let mut parts = line.splitn(5, '\t');
        let _bssid = parts.next();
        let _freq = parts.next();
        let Some(sig_str) = parts.next() else {
            continue;
        };
        let Some(flags) = parts.next() else {
            continue;
        };
        let Some(raw_ssid) = parts.next() else {
            continue;
        };

        let ssid = unescape_wpa_ssid(raw_ssid);
        if ssid.is_empty() || ssid.bytes().all(|b| b == 0) {
            continue;
        }

        let rssi = sig_str.trim().parse::<i32>().unwrap_or(-100);
        let secured = flags.contains("WPA")
            || flags.contains("WEP")
            || flags.contains("RSN")
            || flags.contains("SAE")
            || flags.contains("EAP");

        dedup
            .entry(ssid)
            .and_modify(|entry| {
                if rssi > entry.0 {
                    entry.0 = rssi;
                    entry.1 = secured;
                }
            })
            .or_insert((rssi, secured));
    }

    let mut networks: Vec<WifiNetwork> = dedup
        .into_iter()
        .map(|(ssid, (rssi, secured))| {
            let (saved_id, flag_current) = saved
                .get(&ssid)
                .map(|&(id, cur)| (Some(id), cur))
                .unwrap_or((None, false));
            let active = flag_current
                || (status_after.connected && status_after.ssid.as_deref() == Some(ssid.as_str()));
            WifiNetwork {
                ssid,
                rssi,
                secured,
                saved_id,
                active,
            }
        })
        .collect();

    networks.sort_by(|a, b| {
        b.active
            .cmp(&a.active)
            .then_with(|| b.rssi.cmp(&a.rssi))
            .then_with(|| a.ssid.cmp(&b.ssid))
    });

    networks
}

pub fn scan_networks() -> Result<Vec<WifiNetwork>, String> {
    if is_wireless_enabled() == Some(false) {
        return Err("Wi-Fi is turned off".to_string());
    }

    wait_for_ready()?;

    let mut last_err: Option<String> = None;
    let mut scan_started = false;
    for attempt in 0..SCAN_RETRY_ATTEMPTS {
        match wpa_cli(&["scan"]) {
            Ok(out) => {
                if out
                    .lines()
                    .any(|l| matches!(l.trim(), "OK" | "FAIL-BUSY"))
                {
                    scan_started = true;
                    break;
                }
                last_err = Some("Wi-Fi scan failed".to_string());
            }
            Err(e) => {
                last_err = Some(e);
            }
        }
        if attempt + 1 < SCAN_RETRY_ATTEMPTS {
            thread::sleep(SCAN_RETRY_INTERVAL);
        }
    }
    if !scan_started {
        return Err(last_err.unwrap_or_else(|| "Wi-Fi scan failed".to_string()));
    }

    thread::sleep(SCAN_WAIT);

    let results_out = wpa_cli(&["scan_results"])?;
    let saved = list_saved_networks();
    let status_after = get_status();
    let mut networks = parse_scan_results(&results_out, &saved, &status_after);

    if networks.is_empty() {
        thread::sleep(SCAN_EMPTY_RETRY_WAIT);
        if let Ok(retry_out) = wpa_cli(&["scan_results"]) {
            let status_retry = get_status();
            networks = parse_scan_results(&retry_out, &saved, &status_retry);
        }
    }

    eprintln!("[kr] wifi: scan found {} networks", networks.len());
    Ok(networks)
}

fn wait_for_connection(expected_ssid: Option<&str>) -> bool {
    let mut completed_seen = false;
    for _ in 0..CONNECT_POLL_ATTEMPTS {
        thread::sleep(CONNECT_POLL_INTERVAL);
        let st = get_status();
        if st.connected {
            let ssid_ok = match expected_ssid {
                Some(want) => st.ssid.as_deref() == Some(want),
                None => true,
            };
            if ssid_ok {
                if st.ip.is_some() {
                    return true;
                }
                completed_seen = true;
            }
        }
    }
    completed_seen
}

pub fn connect_saved(id: u32) -> Result<(), String> {
    let id_str = id.to_string();
    eprintln!("[kr] wifi: connect_saved id={}", id);
    wpa_cli_expect_ok(&["enable_network", &id_str], "enable_network")?;
    wpa_cli_expect_ok(&["select_network", &id_str], "select_network")?;
    let _ = wpa_cli(&["save_config"]);

    if wait_for_connection(None) {
        Ok(())
    } else {
        Err("Connection timed out".to_string())
    }
}

pub fn connect_new(ssid: &str, password: Option<&str>) -> Result<(), String> {
    if ssid.is_empty() || ssid.len() > 32 {
        return Err("Invalid SSID".to_string());
    }
    if ssid.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r') {
        return Err("Invalid characters in SSID".to_string());
    }

    let password = password.filter(|p| !p.is_empty());
    if let Some(pw) = password {
        if pw.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r') {
            return Err("Invalid characters in password".to_string());
        }
        let is_raw_hex = pw.len() == 64 && pw.bytes().all(|b| b.is_ascii_hexdigit());
        if !is_raw_hex && !(8..=63).contains(&pw.len()) {
            return Err("Password must be 8-63 characters".to_string());
        }
    }

    eprintln!(
        "[kr] wifi: connect_new ssid={} secured={}",
        ssid,
        password.is_some()
    );

    let existing_id = list_saved_networks().get(ssid).map(|&(id, _)| id);
    let (id, created_new) = match existing_id {
        Some(id) => (id, false),
        None => {
            let out = wpa_cli(&["add_network"])?;
            let id = out
                .lines()
                .rev()
                .find_map(|l| l.trim().parse::<u32>().ok())
                .ok_or_else(|| "wpa_cli add_network failed".to_string())?;
            (id, true)
        }
    };

    let id_str = id.to_string();
    let ssid_arg = encode_wpa_ssid_arg(ssid);

    let config_res: Result<(), String> = (|| {
        wpa_cli_expect_ok(&["set_network", &id_str, "ssid", &ssid_arg], "set ssid")?;
        if let Some(pw) = password {
            let psk_arg = encode_wpa_psk_arg(pw);
            wpa_cli_expect_ok(&["set_network", &id_str, "psk", &psk_arg], "set psk")?;
        } else {
            wpa_cli_expect_ok(
                &["set_network", &id_str, "key_mgmt", "NONE"],
                "set key_mgmt",
            )?;
        }
        let _ = wpa_cli(&["set_network", &id_str, "scan_ssid", "1"]);
        wpa_cli_expect_ok(&["enable_network", &id_str], "enable_network")?;
        wpa_cli_expect_ok(&["select_network", &id_str], "select_network")?;
        Ok(())
    })();

    if let Err(err) = config_res {
        if created_new {
            let _ = wpa_cli(&["remove_network", &id_str]);
        }
        return Err(err);
    }

    if wait_for_connection(Some(ssid)) {
        let _ = wpa_cli(&["save_config"]);
        Ok(())
    } else {
        if created_new {
            let _ = wpa_cli(&["remove_network", &id_str]);
        }
        Err("Could not connect (check password or signal)".to_string())
    }
}

pub fn forget_network(id: u32) -> Result<(), String> {
    let id_str = id.to_string();
    eprintln!("[kr] wifi: forget_network id={}", id);
    wpa_cli_expect_ok(&["remove_network", &id_str], "remove_network")?;
    let _ = wpa_cli(&["save_config"]);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wpa_state_readiness() {
        assert!(!is_wpa_state_ready(None));
        assert!(!is_wpa_state_ready(Some("")));
        assert!(!is_wpa_state_ready(Some("INTERFACE_DISABLED")));
        assert!(!is_wpa_state_ready(Some("UNINITIALIZED")));
        assert!(is_wpa_state_ready(Some("DISCONNECTED")));
        assert!(is_wpa_state_ready(Some("INACTIVE")));
        assert!(is_wpa_state_ready(Some("SCANNING")));
        assert!(is_wpa_state_ready(Some("COMPLETED")));
    }
}
