mod anki;
mod bookcache;
mod bookorbit;
mod font;
mod library;
mod matching;
mod ota;
mod power;
mod render;
mod ui;
mod wifi;

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::io::AsRawFd;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use evdev::{AbsoluteAxisCode, Device, EventSummary, KeyCode};
use unicode_normalization::UnicodeNormalization;

use crate::anki::{AnkiAction, AnkiExit, AnkiState};
use crate::bookcache::BookCache;
use crate::bookorbit::{RemoteBook, RemoteProgress, SyncCmd, SyncEvent, SyncWorker, ThumbTarget};
use crate::library::{Book, SavedPos, Settings};
use crate::ota::OtaResult;
use crate::power::PowerMonitor;
use crate::render::{DEFAULT_FONT_SIZE, MAX_FONT_SIZE, MIN_FONT_SIZE};
use crate::ui::{
    format_tz_offset, read_sys_status, set_tz_offset_mins, JumpBarLayout, KeyAction, KeyboardMode,
    LibraryAction, MenuAction, ReaderAction, ReaderMenuAction, ReaderUi, Rect, SyncDialogAction,
    SysStatus, TextSizeAction, Ui, WifiAction, WIFI_VISIBLE_ROWS,
};
use crate::wifi::WifiNetwork;

// Framebuffer & Kindle MXCFB e-ink controller ioctl constants
const FBIOGET_VSCREENINFO: libc::c_ulong = 0x4600;
const FBIOGET_FSCREENINFO: libc::c_ulong = 0x4602;
const MXCFB_SEND_UPDATE: libc::c_ulong = 0x4050_462e;
const MXCFB_WAIT_FOR_UPDATE_COMPLETE: libc::c_ulong = 0xc008_462f;
const GRAYSCALE_8BIT_INVERTED: u32 = 2;

const WAVEFORM_MODE_DU: u32 = 1;
const WAVEFORM_MODE_GC16: u32 = 2;
const WAVEFORM_MODE_GL16: u32 = 3;
const WAVEFORM_MODE_REAGL: u32 = 4;
const WAVEFORM_MODE_A2: u32 = 6;

const UPDATE_MODE_PARTIAL: u32 = 0;
const UPDATE_MODE_FULL: u32 = 1;
const TEMP_USE_AMBIENT: i32 = 0x1000;

const SWIPE_THRESHOLD: i32 = 120;
const SYNC_PUSH_TURNS: u32 = 10;
const SYNC_PUSH_INTERVAL_SECS: u64 = 120;
const BG_COUNT_IDLE_MS: u64 = 700;

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
static SIGTERM_RECEIVED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_stop_signal(sig: libc::c_int) {
    if sig == libc::SIGTERM {
        SIGTERM_RECEIVED.store(true, Ordering::Relaxed);
    } else {
        STOP_REQUESTED.store(true, Ordering::Relaxed);
    }
}

fn install_signal_handlers() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_stop_signal as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0; // no SA_RESTART so poll() wakes cleanly on SIGTERM/SIGINT
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
    }
}

fn stop_requested() -> bool {
    STOP_REQUESTED.load(Ordering::Relaxed)
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MxcfbRect {
    top: u32,
    left: u32,
    width: u32,
    height: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MxcfbUpdateData {
    update_region: MxcfbRect,
    waveform_mode: u32,
    update_mode: u32,
    update_marker: u32,
    temp: i32,
    flags: u32,
    dither_mode: i32,
    quant_bit: i32,
    alt_buffer_data: [u32; 7],
    hist_bw_waveform_mode: u32,
    hist_gray_waveform_mode: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MxcfbUpdateMarkerData {
    update_marker: u32,
    collision_test: u32,
}

const _: () = assert!(std::mem::size_of::<MxcfbUpdateData>() == 80);
const _: () = assert!(std::mem::size_of::<MxcfbUpdateMarkerData>() == 8);

struct Fb {
    file: File,
    ptr: *mut u8,
    len: usize,
    width: u32,
    height: u32,
    stride: usize,
    buf: Vec<u8>,
    marker: u32,
    hw_inverted: bool,
}

fn copy_to_fb(src: &[u8], dst_ptr: *mut u8, hw_inverted: bool) {
    unsafe {
        if hw_inverted {
            let dst = std::slice::from_raw_parts_mut(dst_ptr, src.len());
            for (d, &s) in dst.iter_mut().zip(src.iter()) {
                *d = !s;
            }
        } else {
            std::ptr::copy_nonoverlapping(src.as_ptr(), dst_ptr, src.len());
        }
    }
}

impl Fb {
    fn open() -> Self {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/fb0")
            .expect("open /dev/fb0");
        let fd = file.as_raw_fd();

        let mut vinfo = [0u8; 160];
        let rc_v = unsafe { libc::ioctl(fd, FBIOGET_VSCREENINFO as _, vinfo.as_mut_ptr()) };
        if rc_v < 0 {
            panic!("FBIOGET_VSCREENINFO: {}", io::Error::last_os_error());
        }
        let width = u32::from_le_bytes([vinfo[0], vinfo[1], vinfo[2], vinfo[3]]);
        let height = u32::from_le_bytes([vinfo[4], vinfo[5], vinfo[6], vinfo[7]]);
        let grayscale = u32::from_le_bytes([vinfo[28], vinfo[29], vinfo[30], vinfo[31]]);
        let hw_inverted = grayscale == GRAYSCALE_8BIT_INVERTED;

        let mut finfo = [0u8; 68];
        let rc_f = unsafe { libc::ioctl(fd, FBIOGET_FSCREENINFO as _, finfo.as_mut_ptr()) };
        if rc_f < 0 {
            panic!("FBIOGET_FSCREENINFO: {}", io::Error::last_os_error());
        }
        let stride = u32::from_le_bytes([finfo[44], finfo[45], finfo[46], finfo[47]]) as usize;
        let len = stride * height as usize;

        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            panic!("mmap /dev/fb0: {}", io::Error::last_os_error());
        }

        eprintln!(
            "[kr] fb {}x{} stride={} len={} grayscale={} hw_inverted={} rss={}",
            width,
            height,
            stride,
            len,
            grayscale,
            hw_inverted,
            read_vmrss()
        );

        Self {
            file,
            ptr: ptr as *mut u8,
            len,
            width,
            height,
            stride,
            buf: vec![0xFFu8; len],
            marker: 0,
            hw_inverted,
        }
    }

    fn next_marker(&mut self) -> u32 {
        self.marker = (self.marker % 1000) + 1;
        self.marker
    }

    fn present(&self) {
        copy_to_fb(&self.buf[..self.len], self.ptr, self.hw_inverted);
    }

    fn present_raw(&self) {
        copy_to_fb(&self.buf[..self.len], self.ptr, false);
    }

    fn present_region(&self, top: u32, height: u32) {
        let start = (top as usize).saturating_mul(self.stride);
        let bytes = (height as usize).saturating_mul(self.stride);
        if start >= self.len || bytes == 0 {
            return;
        }
        let count = bytes.min(self.len - start);
        unsafe {
            copy_to_fb(
                &self.buf[start..start + count],
                self.ptr.add(start),
                self.hw_inverted,
            );
        }
    }

    fn send_update(
        &mut self,
        region: MxcfbRect,
        waveform_mode: u32,
        update_mode: u32,
        full_hist: bool,
    ) -> u32 {
        let marker = self.next_marker();
        let (hist_bw, hist_gray) = if full_hist && waveform_mode == WAVEFORM_MODE_REAGL {
            (WAVEFORM_MODE_REAGL, WAVEFORM_MODE_REAGL)
        } else {
            (WAVEFORM_MODE_DU, WAVEFORM_MODE_GC16)
        };

        let mut data = MxcfbUpdateData {
            update_region: region,
            waveform_mode,
            update_mode,
            update_marker: marker,
            temp: TEMP_USE_AMBIENT,
            flags: 0,
            dither_mode: 0,
            quant_bit: 0,
            alt_buffer_data: [0u32; 7],
            hist_bw_waveform_mode: hist_bw,
            hist_gray_waveform_mode: hist_gray,
        };

        let rc = unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                MXCFB_SEND_UPDATE as _,
                &mut data as *mut MxcfbUpdateData,
            )
        };
        if rc < 0 {
            panic!("MXCFB_SEND_UPDATE: {}", io::Error::last_os_error());
        }
        marker
    }

    fn wait_marker(&self, marker: u32) {
        let mut wait = MxcfbUpdateMarkerData {
            update_marker: marker,
            collision_test: 0,
        };
        let rc = unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                MXCFB_WAIT_FOR_UPDATE_COMPLETE as _,
                &mut wait as *mut MxcfbUpdateMarkerData,
            )
        };
        if rc < 0 {
            panic!(
                "MXCFB_WAIT_FOR_UPDATE_COMPLETE: {}",
                io::Error::last_os_error()
            );
        }
    }

    fn refresh_full(&mut self, waveform_mode: u32, update_mode: u32) -> Duration {
        let t0 = Instant::now();
        self.present();
        let region = MxcfbRect {
            top: 0,
            left: 0,
            width: self.width,
            height: self.height,
        };
        let marker = self.send_update(region, waveform_mode, update_mode, true);
        self.wait_marker(marker);
        t0.elapsed()
    }

    fn refresh_full_raw(&mut self, waveform_mode: u32, update_mode: u32) -> Duration {
        let t0 = Instant::now();
        self.present_raw();
        let region = MxcfbRect {
            top: 0,
            left: 0,
            width: self.width,
            height: self.height,
        };
        let marker = self.send_update(region, waveform_mode, update_mode, true);
        self.wait_marker(marker);
        t0.elapsed()
    }

    fn clamp_rect(&self, r: Rect) -> Option<MxcfbRect> {
        let x0 = r.x.clamp(0, self.width as i32) as u32;
        let y0 = r.y.clamp(0, self.height as i32) as u32;
        let x1 = (r.x + r.w).clamp(0, self.width as i32) as u32;
        let y1 = (r.y + r.h).clamp(0, self.height as i32) as u32;
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        Some(MxcfbRect {
            top: y0,
            left: x0,
            width: x1 - x0,
            height: y1 - y0,
        })
    }

    fn send_region_async(&mut self, r: Rect, waveform_mode: u32, update_mode: u32) -> Option<u32> {
        let region = self.clamp_rect(r)?;
        self.present_region(region.top, region.height);
        Some(self.send_update(region, waveform_mode, update_mode, false))
    }

    fn refresh_region(&mut self, r: Rect, waveform_mode: u32, update_mode: u32) {
        if let Some(marker) = self.send_region_async(r, waveform_mode, update_mode) {
            self.wait_marker(marker);
        }
    }
}

impl Drop for Fb {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.len);
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct TouchEvent {
    x: u32,
    y: u32,
    start_x: u32,
    start_y: u32,
}

struct Touch {
    dev: Device,
    width: u32,
    height: u32,
    max_x: i32,
    max_y: i32,
    cur_x: i32,
    cur_y: i32,
    start_x: i32,
    start_y: i32,
    down: bool,
    start_pending: bool,
}

impl Touch {
    fn open(width: u32, height: u32) -> Self {
        let mut dev = Device::open("/dev/input/event2")
            .or_else(|_| Self::find_touch_device())
            .expect("open touch");

        let _ = dev.grab();

        // Put evdev fd into non-blocking mode so poll()+fetch_events() never stalls.
        let fd = dev.as_raw_fd();
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }

        let (max_x, max_y) = match dev.get_abs_state() {
            Ok(abs) => {
                let mx = abs[AbsoluteAxisCode::ABS_MT_POSITION_X.0 as usize].maximum;
                let my = abs[AbsoluteAxisCode::ABS_MT_POSITION_Y.0 as usize].maximum;
                (mx, my)
            }
            Err(_) => (width as i32 - 1, height as i32 - 1),
        };

        eprintln!("[kr] touch abs max {}x{}", max_x, max_y);

        Self {
            dev,
            width,
            height,
            max_x,
            max_y,
            cur_x: 0,
            cur_y: 0,
            start_x: 0,
            start_y: 0,
            down: false,
            start_pending: false,
        }
    }

    fn find_touch_device() -> io::Result<Device> {
        for idx in 0..16 {
            let path = format!("/dev/input/event{}", idx);
            if let Ok(dev) = Device::open(&path) {
                if let Some(axes) = dev.supported_absolute_axes() {
                    if axes.contains(AbsoluteAxisCode::ABS_MT_POSITION_X)
                        && axes.contains(AbsoluteAxisCode::ABS_MT_POSITION_Y)
                    {
                        return Ok(dev);
                    }
                }
            }
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no multitouch evdev device found",
        ))
    }

    fn raw_fd(&self) -> libc::c_int {
        self.dev.as_raw_fd()
    }

    fn scale(val: i32, max: i32, dim: u32) -> u32 {
        if max >= 1 && dim >= 1 {
            let clamped = val.clamp(0, max) as u64;
            ((clamped * (dim as u64 - 1)) / (max as u64)) as u32
        } else {
            val.max(0) as u32
        }
    }

    fn poll_touch(&mut self) -> io::Result<Option<TouchEvent>> {
        let mut released = false;
        let events = match self.dev.fetch_events() {
            Ok(iter) => iter,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            Err(e) => return Err(e),
        };

        for ev in events {
            match ev.destructure() {
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_MT_POSITION_X, v) => {
                    self.cur_x = v;
                }
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_MT_POSITION_Y, v) => {
                    self.cur_y = v;
                }
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_MT_TRACKING_ID, v) => {
                    if v >= 0 {
                        self.down = true;
                        self.start_pending = true;
                    } else if self.down {
                        self.down = false;
                        released = true;
                    }
                }
                EventSummary::Key(_, KeyCode::BTN_TOUCH, 0) => {
                    if self.down {
                        self.down = false;
                        released = true;
                    }
                }
                EventSummary::Synchronization(_, _, _) => {
                    if self.start_pending {
                        self.start_x = self.cur_x;
                        self.start_y = self.cur_y;
                        self.start_pending = false;
                    }
                }
                _ => {}
            }
        }

        if released {
            let x = Self::scale(self.cur_x, self.max_x, self.width);
            let y = Self::scale(self.cur_y, self.max_y, self.height);
            let sx = Self::scale(self.start_x, self.max_x, self.width);
            let sy = Self::scale(self.start_y, self.max_y, self.height);
            Ok(Some(TouchEvent {
                x,
                y,
                start_x: sx,
                start_y: sy,
            }))
        } else {
            Ok(None)
        }
    }
}

#[derive(Clone, Debug)]
struct SleepBookInfo {
    title: String,
    author: String,
    path: String,
    thumbnail: Option<String>,
    bookorbit_cover_key: Option<String>,
}

impl SleepBookInfo {
    fn from_book(book: &Book) -> Self {
        Self {
            title: book.title.clone(),
            author: book.author.clone(),
            path: book.path.clone(),
            thumbnail: book.thumbnail.clone(),
            bookorbit_cover_key: book.bookorbit_cover_key().map(|s| s.to_string()),
        }
    }

    fn from_path(path: &str) -> Self {
        let (title, author) = library::parse_filename(path);
        Self {
            title,
            author,
            path: path.to_string(),
            thumbnail: None,
            bookorbit_cover_key: None,
        }
    }
}

fn wait_for_input_or_power(touch_fd: libc::c_int, power_fd: libc::c_int, timeout_ms: i32) -> bool {
    if power_fd >= 0 {
        let mut pfds = [
            libc::pollfd {
                fd: touch_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: power_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, timeout_ms) };
        rc > 0 && (pfds[0].revents & libc::POLLIN) != 0
    } else {
        let mut pfd = libc::pollfd {
            fd: touch_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd as *mut libc::pollfd, 1, timeout_ms) };
        rc > 0 && (pfd.revents & libc::POLLIN) != 0
    }
}

/// Handles `goingToScreenSaver` sleep transitions (displaying the full-screen book cover)
/// and ignores legacy launcher `SIGTERM` emitted when `powerd` enters sleep.
/// Returns `true` if the device slept and has just woken up.
fn handle_power_and_signals(
    fb: &mut Fb,
    touch: &mut Touch,
    ui: &mut Ui,
    power: &PowerMonitor,
    sleep_book: Option<&SleepBookInfo>,
) -> bool {
    power.drain_wake_pipe();
    let mut do_sleep = power.poll_sleep_event();

    if SIGTERM_RECEIVED.swap(false, Ordering::Relaxed) {
        let deadline = Instant::now() + Duration::from_millis(150);
        let mut sleeping = do_sleep || power::is_powerd_sleeping();
        while !sleeping && Instant::now() < deadline {
            if power.poll_sleep_event() || power::is_powerd_sleeping() {
                sleeping = true;
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        if sleeping {
            eprintln!("[kr] ignoring legacy launcher SIGTERM during sleep");
            do_sleep = true;
        } else {
            STOP_REQUESTED.store(true, Ordering::Relaxed);
            return false;
        }
    }

    if !do_sleep {
        return false;
    }

    power::defer_suspend(4);
    let saved_fb = fb.buf.clone();

    let w = fb.width as usize;
    let h = fb.height as usize;
    let preview_sz = ui.cover_size();
    let sleep_cover = sleep_book.and_then(|info| {
        library::load_sleep_cover(
            &info.path,
            info.thumbnail.as_deref(),
            info.bookorbit_cover_key.as_deref(),
            preview_sz,
            w,
            h,
        )
    });

    if let Some(raw) = sleep_cover {
        if raw.len() == w * h {
            let bg = 0x00u8;
            fb.buf.fill(bg);
            for row in 0..h {
                let dst = row * fb.stride;
                let src = row * w;
                if dst + w <= fb.buf.len() {
                    fb.buf[dst..dst + w].copy_from_slice(&raw[src..src + w]);
                }
            }
        } else {
            let (t, a) = sleep_book
                .map(|b| (b.title.as_str(), b.author.as_str()))
                .unwrap_or(("GeOS", ""));
            ui.draw_sleep_fallback(&mut fb.buf, fb.stride, t, a);
        }
    } else {
        let (t, a) = sleep_book
            .map(|b| (b.title.as_str(), b.author.as_str()))
            .unwrap_or(("GeOS", ""));
        ui.draw_sleep_fallback(&mut fb.buf, fb.stride, t, a);
    }

    fb.refresh_full(WAVEFORM_MODE_GC16, UPDATE_MODE_FULL);
    eprintln!("[kr] sleep: cover displayed, waiting for wake");
    power.wait_for_wake();
    eprintln!("[kr] wake: restoring screen");

    while let Ok(Some(_)) = touch.poll_touch() {}
    fb.buf.copy_from_slice(&saved_fb);
    fb.refresh_full(WAVEFORM_MODE_GC16, UPDATE_MODE_FULL);
    true
}

fn read_vmrss() -> String {
    let Ok(status) = fs::read_to_string("/proc/self/status") else {
        return "?".to_string();
    };
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest.trim().to_string();
        }
    }
    "?".to_string()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn parse_wave(name: &str) -> (u32, u32) {
    match name {
        "gc16" => (WAVEFORM_MODE_GC16, UPDATE_MODE_FULL),
        "reagl" => (WAVEFORM_MODE_REAGL, UPDATE_MODE_FULL),
        "gl16" => (WAVEFORM_MODE_GL16, UPDATE_MODE_PARTIAL),
        "du" => (WAVEFORM_MODE_DU, UPDATE_MODE_PARTIAL),
        "a2" => (WAVEFORM_MODE_A2, UPDATE_MODE_PARTIAL),
        _ => panic!("--wave gc16|reagl|gl16|du|a2"),
    }
}

fn lipc_get_int(prop: &str) -> Option<i32> {
    let out = Command::new("lipc-get-prop")
        .args(["com.lab126.powerd", prop])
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

fn read_frontlight() -> Option<(i32, i32)> {
    let cur = lipc_get_int("flIntensity")?;
    let max = lipc_get_int("flMaxIntensity").unwrap_or(24).max(1);
    Some((cur.clamp(0, max), max))
}

fn adjust_frontlight(delta: i32) -> Option<(i32, i32)> {
    let Some(cur) = lipc_get_int("flIntensity") else {
        eprintln!("[kr] frontlight: cannot read flIntensity");
        return None;
    };
    let max = lipc_get_int("flMaxIntensity").unwrap_or(24).max(1);
    let next = (cur + delta).clamp(0, max);
    let status = Command::new("lipc-set-prop")
        .args(["com.lab126.powerd", "flIntensity", &next.to_string()])
        .status();
    let res = match status {
        Ok(s) if s.success() => "ok".to_string(),
        Ok(s) => format!("exit {}", s),
        Err(e) => format!("err {}", e),
    };
    eprintln!("[kr] frontlight {} -> {} (max {}): {}", cur, next, max, res);
    Some((next, max))
}

fn main() {
    install_signal_handlers();

    let args: Vec<String> = std::env::args().collect();
    let mut restore_path: Option<String> = None;
    let mut wave_name = "gc16".to_string();
    let mut book_path: Option<String> = None;
    let mut start_page: Option<usize> = None;
    let mut bench_turns: usize = 0;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--restore" => {
                if i + 1 < args.len() {
                    restore_path = Some(args[i + 1].clone());
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "--wave" => {
                if i + 1 < args.len() {
                    wave_name = args[i + 1].clone();
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "--idle" => {
                // Auto-shutdown timer intentionally removed; ignore legacy --idle flag if passed.
                i += if i + 1 < args.len() { 2 } else { 1 };
            }
            "--page" => {
                if i + 1 < args.len() {
                    start_page = args[i + 1].parse::<usize>().ok();
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "--bench" => {
                if i + 1 < args.len() {
                    bench_turns = args[i + 1].parse::<usize>().unwrap_or(0);
                    i += 2;
                } else {
                    i += 1;
                }
            }
            other => {
                if library::supported_format(other).is_some() {
                    book_path = Some(other.to_string());
                }
                i += 1;
            }
        }
    }

    let mut fb = Fb::open();

    if let Some(dump_path) = restore_path {
        let dump = fs::read(&dump_path).expect("read screen dump");
        let n = dump.len().min(fb.len);
        fb.buf[..n].copy_from_slice(&dump[..n]);
        let dt = fb.refresh_full_raw(WAVEFORM_MODE_GC16, UPDATE_MODE_FULL);
        eprintln!("[kr] restored {} bytes, refresh {:?}", n, dt);
        return;
    }

    let (wave_mode, update_mode) = parse_wave(&wave_name);
    let mut settings = library::load_settings();
    set_tz_offset_mins(settings.tz_offset_mins);
    let mut touch = Touch::open(fb.width, fb.height);
    let mut power = PowerMonitor::start();

    if let Some(path) = book_path {
        let mut ui = Ui::new(fb.width as i32, fb.height as i32);
        ui.dark_mode = settings.night_mode;
        let mut rui = ReaderUi::new(fb.width as i32, fb.height as i32);
        let mut cache = BookCache::new(1, 180_000);
        let sync = SyncWorker::spawn(1, 1);
        let sleep_book = SleepBookInfo::from_path(&path);
        run_reader(
            &mut fb,
            &mut touch,
            &mut ui,
            &mut rui,
            &mut power,
            &mut cache,
            &path,
            &sleep_book,
            start_page,
            bench_turns,
            wave_mode,
            update_mode,
            &mut settings,
            Some(&sync),
            false,
        )
        .expect("open EPUB");
    } else {
        run_library(
            &mut fb,
            &mut touch,
            &mut power,
            wave_mode,
            update_mode,
            &mut settings,
        );
    }

    power.shutdown();
    eprintln!("[kr] quit");
}

fn filter_books(books: &[Book], query: &str) -> Vec<usize> {
    let norm_q = matching::normalize(query);
    if norm_q.is_empty() {
        return (0..books.len()).collect();
    }
    let tokens: Vec<&str> = norm_q.split_whitespace().collect();
    books
        .iter()
        .enumerate()
        .filter_map(|(i, b)| {
            let hay = format!(
                "{} {}",
                matching::normalize(&b.title),
                matching::normalize(&b.author)
            );
            if tokens.iter().all(|tok| hay.contains(tok)) {
                Some(i)
            } else {
                None
            }
        })
        .collect()
}

fn format_sync_status(
    syncing: bool,
    auto_dl: Option<(usize, usize)>,
    ota_checking: bool,
) -> Option<String> {
    if ota_checking {
        return Some("Updating...".to_string());
    }
    if let Some((done, total)) = auto_dl {
        if total > 0 && done < total {
            return Some(format!("DL {}/{}", done, total));
        }
    }
    if syncing {
        return Some("Syncing...".to_string());
    }
    None
}

fn selected_dl_status(
    books: &[Book],
    filtered: &[usize],
    selected: usize,
    downloading: &HashMap<String, u8>,
) -> Option<u8> {
    let &book_idx = filtered.get(selected)?;
    let remote = books.get(book_idx)?.remote.as_ref()?;
    downloading.get(&remote.id).copied()
}

fn load_selected_cover(
    ui: &Ui,
    books: &[Book],
    filtered: &[usize],
    selected: usize,
) -> Option<Vec<u8>> {
    let &book_idx = filtered.get(selected)?;
    let book = books.get(book_idx)?;
    let (cw, ch) = ui.cover_size();
    library::load_cover(book, cw, ch)
}

fn build_thumb_targets(
    books: &[Book],
    filtered: &[usize],
    selected: usize,
    cover_w: usize,
    cover_h: usize,
) -> Vec<ThumbTarget> {
    let mut seen = std::collections::HashSet::new();
    let mut targets = Vec::new();
    let mut push_book = |book: &Book| {
        let Some(key) = book.bookorbit_cover_key() else {
            return;
        };
        let Some(book_id) = book.bookorbit_id.as_deref().filter(|s| !s.is_empty()) else {
            return;
        };
        if !seen.insert(key.to_string()) {
            return;
        }
        let preview_ok = library::load_remote_cover(key, cover_w as u32, cover_h as u32)
            .map(|raw| !library::is_blank_cover_center(&raw, cover_w, cover_h))
            .unwrap_or(false);
        let full_ok = library::load_remote_cover_img(key).is_some();
        if preview_ok && full_ok {
            return;
        }
        targets.push(ThumbTarget {
            cache_key: key.to_string(),
            book_id: book_id.to_string(),
            title: book.title.clone(),
        });
    };

    if let Some(&idx) = filtered.get(selected) {
        if let Some(book) = books.get(idx) {
            push_book(book);
        }
    }
    for book in books {
        push_book(book);
    }
    targets
}

fn run_library(
    fb: &mut Fb,
    touch: &mut Touch,
    power: &mut PowerMonitor,
    wave_mode: u32,
    update_mode: u32,
    settings: &mut Settings,
) {
    let mut ui = Ui::new(fb.width as i32, fb.height as i32);
    ui.dark_mode = settings.night_mode;
    let mut rui = ReaderUi::new(fb.width as i32, fb.height as i32);
    let (cover_w, cover_h) = ui.cover_size();

    let mut books = library::load();
    let cached_manifest = bookorbit::load_manifest_cache();
    if !cached_manifest.is_empty() {
        matching::apply_manifest(&mut books, &cached_manifest);
    }

    let sync = SyncWorker::spawn(cover_w, cover_h);
    let mut syncing = false;
    let mut silent_sync = false;
    let mut auto_dl: Option<(usize, usize)> = None;
    let mut downloading: HashMap<String, u8> = HashMap::new();
    let mut pending_open_id: Option<String> = None;
    let mut ota_rx: Option<Receiver<OtaResult>> = None;

    if bookorbit::has_wifi() {
        syncing = true;
        silent_sync = true;
        sync.send(SyncCmd::FetchManifest);
    }

    let mut search_query = String::new();
    let mut filtered = filter_books(&books, &search_query);
    let mut selected: usize = 0;
    let mut scroll: usize = 0;
    let mut cover = load_selected_cover(&ui, &books, &filtered, selected);
    let mut toast: Option<(String, Instant)> = None;
    let mut book_cache = BookCache::new(3, 180_000);

    let mut status = read_sys_status();
    let mut last_status_poll = Instant::now();

    let draw_full = |fb: &mut Fb,
                     ui: &mut Ui,
                     books: &[Book],
                     filtered: &[usize],
                     selected: usize,
                     scroll: usize,
                     search_query: &str,
                     cover: Option<&[u8]>,
                     status: &SysStatus,
                     downloading: &HashMap<String, u8>,
                     sync_msg: Option<&str>,
                     toast: Option<&str>,
                     wm: u32,
                     um: u32| {
        let dl = selected_dl_status(books, filtered, selected, downloading);
        ui.draw_library(
            &mut fb.buf,
            fb.stride,
            books,
            filtered,
            selected,
            scroll,
            search_query,
            cover,
            status,
            dl,
            sync_msg,
        );
        if let Some(msg) = toast {
            ui.draw_toast(&mut fb.buf, fb.stride, msg);
        }
        let dt = fb.refresh_full(wm, um);
        eprintln!("[kr] library refresh {:.1} ms", dt.as_secs_f64() * 1000.0);
    };

    let sync_msg = format_sync_status(syncing, auto_dl, ota_rx.is_some());
    draw_full(
        fb,
        &mut ui,
        &books,
        &filtered,
        selected,
        scroll,
        &search_query,
        cover.as_deref(),
        &status,
        &downloading,
        sync_msg.as_deref(),
        toast.as_ref().map(|(m, _)| m.as_str()),
        WAVEFORM_MODE_GC16,
        UPDATE_MODE_FULL,
    );

    loop {
        if stop_requested() {
            break;
        }

        let poll_ms = if ota_rx.is_some() || syncing || !downloading.is_empty() {
            100
        } else {
            500
        };
        let has_touch = wait_for_input_or_power(touch.raw_fd(), power.wake_fd(), poll_ms);

        let sleep_book = filtered
            .get(selected)
            .and_then(|&idx| books.get(idx))
            .map(SleepBookInfo::from_book);
        let woke = handle_power_and_signals(fb, touch, &mut ui, power, sleep_book.as_ref());

        if stop_requested() {
            break;
        }

        let mut need_full_redraw = false;
        let mut need_cover_refresh = false;
        let mut need_status_refresh = woke;
        let mut need_detail_refresh = false;
        let mut auto_open_path: Option<(String, SleepBookInfo)> = None;

        // Check toast expiration
        if toast
            .as_ref()
            .map(|(_, expires)| Instant::now() >= *expires)
            .unwrap_or(false)
        {
            toast = None;
            need_full_redraw = true;
        }

        // Poll background OTA check if active
        let ota_result = ota_rx.as_ref().and_then(|rx| rx.try_recv().ok());
        if let Some(res) = ota_result {
            ota_rx = None;
            match res {
                OtaResult::Updated { from, to } => {
                    eprintln!("[kr] ota updated {} -> {}, restarting", from, to);
                    let msg = format!("Updated {} -> {}, restarting...", from, to);
                    ui.draw_toast(&mut fb.buf, fb.stride, &msg);
                    fb.refresh_full(WAVEFORM_MODE_GC16, UPDATE_MODE_FULL);
                    thread::sleep(Duration::from_millis(800));
                    power.shutdown();
                    std::process::exit(ota::EXIT_CODE_UPDATED);
                }
                OtaResult::UpToDate { current, latest } => {
                    eprintln!("[kr] ota up to date: {} (latest {})", current, latest);
                    toast = Some((
                        format!("GeOS {} is up to date", current),
                        Instant::now() + Duration::from_secs(3),
                    ));
                    need_full_redraw = true;
                }
                OtaResult::NoWifi => {
                    toast = Some((
                        "Update skipped: no Wi-Fi".to_string(),
                        Instant::now() + Duration::from_secs(3),
                    ));
                    need_full_redraw = true;
                }
                OtaResult::Error(err) => {
                    eprintln!("[kr] ota error: {}", err);
                    toast = Some((
                        format!("Update failed: {}", err),
                        Instant::now() + Duration::from_secs(4),
                    ));
                    need_full_redraw = true;
                }
            }
        }

        // Drain BookOrbit background sync events
        while let Some(ev) = sync.try_recv() {
            match ev {
                SyncEvent::Manifest(entries) => {
                    eprintln!("[kr] remote list: {} books", entries.len());
                    syncing = false;
                    let prev_books_len = books.len();
                    let prev_snapshot: Vec<(String, String, bool)> = filtered
                        .iter()
                        .filter_map(|&idx| {
                            books
                                .get(idx)
                                .map(|b| (b.path.clone(), b.title.clone(), b.remote.is_some()))
                        })
                        .collect();
                    let prev_key = filtered
                        .get(selected)
                        .and_then(|&idx| books.get(idx))
                        .map(|b| b.path.clone());

                    matching::apply_manifest(&mut books, &entries);
                    filtered = filter_books(&books, &search_query);
                    if let Some(ref key) = prev_key {
                        if let Some(pos) = filtered.iter().position(|&idx| books[idx].path == *key)
                        {
                            selected = pos;
                        }
                    }
                    if selected >= filtered.len() {
                        selected = filtered.len().saturating_sub(1);
                    }
                    let max_sc = ui.max_scroll(&books, &filtered, !search_query.is_empty());
                    scroll = scroll.min(max_sc);

                    let new_snapshot: Vec<(String, String, bool)> = filtered
                        .iter()
                        .filter_map(|&idx| {
                            books
                                .get(idx)
                                .map(|b| (b.path.clone(), b.title.clone(), b.remote.is_some()))
                        })
                        .collect();
                    let visible_changed =
                        books.len() != prev_books_len || new_snapshot != prev_snapshot;

                    let remote_only: Vec<RemoteBook> =
                        books.iter().filter_map(|b| b.remote.clone()).collect();
                    eprintln!(
                        "[kr] manifest: {} books, {} not on device",
                        entries.len(),
                        remote_only.len()
                    );
                    let thumb_targets =
                        build_thumb_targets(&books, &filtered, selected, cover_w, cover_h);
                    if !thumb_targets.is_empty() {
                        sync.send(SyncCmd::FetchThumbnails(thumb_targets));
                    }
                    let local_paths: Vec<String> = books
                        .iter()
                        .filter(|b| b.remote.is_none() && library::supported_format(&b.path).is_some())
                        .map(|b| b.path.clone())
                        .collect();
                    if !local_paths.is_empty() {
                        sync.send(SyncCmd::PullLibraryProgress(local_paths));
                    }
                    if !remote_only.is_empty() && settings.auto_download {
                        let to_dl: Vec<RemoteBook> = remote_only
                            .into_iter()
                            .filter(|r| !downloading.contains_key(&r.id))
                            .collect();
                        if !to_dl.is_empty() {
                            sync.send(SyncCmd::AutoDownload(to_dl));
                        }
                    }
                    let sel_has_bo_key = filtered
                        .get(selected)
                        .and_then(|&idx| books.get(idx))
                        .and_then(|b| b.bookorbit_cover_key())
                        .is_some();
                    if visible_changed {
                        cover = load_selected_cover(&ui, &books, &filtered, selected);
                        need_full_redraw = true;
                    } else {
                        if cover.is_none() || sel_has_bo_key {
                            let new_cov = load_selected_cover(&ui, &books, &filtered, selected);
                            if new_cov.is_some() && new_cov != cover {
                                cover = new_cov;
                                need_cover_refresh = true;
                            }
                        }
                        need_status_refresh = true;
                    }
                }
                SyncEvent::Error(msg) => {
                    eprintln!("[kr] remote error: {}", msg);
                    syncing = false;
                    need_status_refresh = true;
                    if !silent_sync {
                        toast = Some((msg, Instant::now() + Duration::from_secs(3)));
                        need_full_redraw = true;
                    }
                }
                SyncEvent::ThumbnailReady(id) => {
                    let is_selected = filtered
                        .get(selected)
                        .and_then(|&idx| books.get(idx))
                        .and_then(|b| b.bookorbit_cover_key())
                        .map(|k| k == id.as_str())
                        .unwrap_or(false);
                    if is_selected {
                        cover = load_selected_cover(&ui, &books, &filtered, selected);
                        need_cover_refresh = true;
                    }
                }
                SyncEvent::AutoDownload { done, total } => {
                    auto_dl = if total > 0 && done < total {
                        Some((done, total))
                    } else {
                        None
                    };
                    need_status_refresh = true;
                }
                SyncEvent::DownloadProgress { id, pct } => {
                    downloading.insert(id.clone(), pct);
                    let is_selected = filtered
                        .get(selected)
                        .and_then(|&idx| books.get(idx))
                        .and_then(|b| b.remote.as_ref())
                        .map(|r| r.id == id)
                        .unwrap_or(false);
                    if is_selected {
                        need_detail_refresh = true;
                    }
                }
                SyncEvent::DownloadDone { id, result } => {
                    downloading.remove(&id);
                    let was_selected = filtered
                        .get(selected)
                        .and_then(|&idx| books.get(idx))
                        .and_then(|b| b.remote.as_ref())
                        .map(|r| r.id == id)
                        .unwrap_or(false);
                    let should_open = pending_open_id.as_deref() == Some(id.as_str());
                    if should_open {
                        pending_open_id = None;
                    }

                    match result {
                        Ok(local_path) => {
                            eprintln!("[kr] download ok: {}", local_path);
                            let mut opened_info: Option<SleepBookInfo> = None;
                            if let Some(pos) = books.iter().position(|b| {
                                b.remote.as_ref().map(|r| r.id == id).unwrap_or(false)
                            }) {
                                let prev_title: String = books[pos].title.nfc().collect();
                                let prev_author: String = books[pos].author.nfc().collect();
                                let prev_bo_id = books[pos].bookorbit_id.clone();
                                let prev_bo_file_id = books[pos].bookorbit_file_id.clone();
                                let now_ts = unix_now() as i64;
                                if let Some(mut fresh) = library::book_from_file(&local_path) {
                                    if !prev_title.is_empty() {
                                        fresh.title = prev_title;
                                    }
                                    if !prev_author.is_empty() {
                                        fresh.author = prev_author;
                                    }
                                    fresh.bookorbit_id = prev_bo_id;
                                    fresh.bookorbit_file_id = prev_bo_file_id;
                                    fresh.sort_key = now_ts;
                                    fresh.sort_src = "download";
                                    fresh.remote = None;
                                    books[pos] = fresh;
                                } else {
                                    books[pos].path = local_path.clone();
                                    books[pos].sort_key = now_ts;
                                    books[pos].sort_src = "download";
                                    books[pos].remote = None;
                                }
                                opened_info = Some(SleepBookInfo::from_book(&books[pos]));
                                library::sort_books(&mut books);
                                filtered = filter_books(&books, &search_query);
                                if let Some(sel_pos) = filtered
                                    .iter()
                                    .position(|&idx| books[idx].path == local_path)
                                {
                                    selected = sel_pos;
                                }
                                cover = load_selected_cover(&ui, &books, &filtered, selected);
                            }
                            if should_open {
                                let info = opened_info
                                    .unwrap_or_else(|| SleepBookInfo::from_path(&local_path));
                                auto_open_path = Some((local_path, info));
                            } else {
                                need_full_redraw = true;
                            }
                        }
                        Err(err) => {
                            eprintln!("[kr] download failed: {}: {}", id, err);
                            if was_selected || should_open {
                                toast = Some((
                                    format!("Download failed: {}", err),
                                    Instant::now() + Duration::from_secs(3),
                                ));
                                need_full_redraw = true;
                            }
                        }
                    }
                }
                SyncEvent::RemoteProgress { path, progress } => {
                    let pct = (progress.percentage * 100.0).round().clamp(0.0, 100.0) as u8;
                    library::save_remote_progress(&path, pct, progress.timestamp);
                    if let Some(book) = books.iter_mut().find(|b| b.path == path) {
                        let new_pct = library::display_percent(&book.path, book.percent);
                        if new_pct != book.percent {
                            book.percent = new_pct;
                            need_full_redraw = true;
                        }
                    }
                }
            }
        }

        // Periodic status bar refresh (every 30s)
        if last_status_poll.elapsed() >= Duration::from_secs(30) {
            let new_status = read_sys_status();
            if new_status.time != status.time
                || new_status.wifi != status.wifi
                || new_status.battery != status.battery
            {
                status = new_status;
                need_status_refresh = true;
            }
            last_status_poll = Instant::now();
        }

        // Open freshly downloaded book if user requested it
        if let Some((open_path, open_info)) = auto_open_path {
            if let Err(e) = run_reader(
                fb,
                touch,
                &mut ui,
                &mut rui,
                power,
                &mut book_cache,
                &open_path,
                &open_info,
                None,
                0,
                wave_mode,
                update_mode,
                settings,
                Some(&sync),
                true,
            ) {
                eprintln!("[kr] open failed: {}: {:?}", open_path, e);
                toast = Some((
                    format!("Cannot open book: {:?}", e),
                    Instant::now() + Duration::from_secs(3),
                ));
            }
            ui.dark_mode = settings.night_mode;
            refresh_library_after_reader(
                &mut books,
                &search_query,
                &mut filtered,
                &mut selected,
                &mut scroll,
                &ui,
            );
            cover = load_selected_cover(&ui, &books, &filtered, selected);
            status = read_sys_status();
            let sm = format_sync_status(syncing, auto_dl, ota_rx.is_some());
            draw_full(
                fb,
                &mut ui,
                &books,
                &filtered,
                selected,
                scroll,
                &search_query,
                cover.as_deref(),
                &status,
                &downloading,
                sm.as_deref(),
                toast.as_ref().map(|(m, _)| m.as_str()),
                WAVEFORM_MODE_GC16,
                UPDATE_MODE_FULL,
            );
            continue;
        }

        // Apply any deferred background redraws before waiting or handling next touch
        if need_full_redraw {
            let sm = format_sync_status(syncing, auto_dl, ota_rx.is_some());
            draw_full(
                fb,
                &mut ui,
                &books,
                &filtered,
                selected,
                scroll,
                &search_query,
                cover.as_deref(),
                &status,
                &downloading,
                sm.as_deref(),
                toast.as_ref().map(|(m, _)| m.as_str()),
                WAVEFORM_MODE_GC16,
                UPDATE_MODE_PARTIAL,
            );
        } else if need_cover_refresh || need_detail_refresh || need_status_refresh {
            let sm = format_sync_status(syncing, auto_dl, ota_rx.is_some());
            let dl = selected_dl_status(&books, &filtered, selected, &downloading);
            ui.draw_library(
                &mut fb.buf,
                fb.stride,
                &books,
                &filtered,
                selected,
                scroll,
                &search_query,
                cover.as_deref(),
                &status,
                dl,
                sm.as_deref(),
            );
            if need_cover_refresh {
                fb.refresh_region(ui.cover_box, WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL);
            }
            if need_detail_refresh {
                fb.refresh_region(ui.open_btn, WAVEFORM_MODE_DU, UPDATE_MODE_PARTIAL);
            }
            if need_status_refresh {
                fb.refresh_region(
                    Rect::new(0, 0, ui.width, ui.top_h),
                    WAVEFORM_MODE_DU,
                    UPDATE_MODE_PARTIAL,
                );
            }
        }

        if !has_touch {
            continue;
        }

        let Ok(Some(ev)) = touch.poll_touch() else {
            continue;
        };

        let t_tap = Instant::now();
        let dx = ev.x as i32 - ev.start_x as i32;
        let dy = ev.y as i32 - ev.start_y as i32;

        // Vertical swipe scrolls the book list
        if dy.abs() >= SWIPE_THRESHOLD && dy.abs() > dx.abs() {
            let search_active = !search_query.is_empty();
            let old_scroll = scroll;
            if dy < 0 {
                scroll = ui.page_down_scroll(&books, &filtered, scroll, search_active);
            } else {
                scroll = ui.page_up_scroll(&books, &filtered, scroll, search_active);
            }
            eprintln!(
                "[kr] library vswipe dir={} scroll={}",
                if dy < 0 { "down" } else { "up" },
                scroll
            );
            if scroll != old_scroll {
                let sm = format_sync_status(syncing, auto_dl, ota_rx.is_some());
                draw_full(
                    fb,
                    &mut ui,
                    &books,
                    &filtered,
                    selected,
                    scroll,
                    &search_query,
                    cover.as_deref(),
                    &status,
                    &downloading,
                    sm.as_deref(),
                    toast.as_ref().map(|(m, _)| m.as_str()),
                    WAVEFORM_MODE_GC16,
                    UPDATE_MODE_PARTIAL,
                );
            }
            continue;
        }

        let action = ui.hit_library(ev.x as i32, ev.y as i32);
        eprintln!(
            "[kr] library tap x={} y={} selected={} -> {:?}",
            ev.x, ev.y, selected, action
        );

        match action {
            LibraryAction::Quit => break,
            LibraryAction::Select(idx) => {
                if idx < filtered.len() && idx != selected {
                    selected = idx;
                    // Stage 1: update list highlight quickly with DU partial refresh
                    let t1 = Instant::now();
                    let sm = format_sync_status(syncing, auto_dl, ota_rx.is_some());
                    let dl = selected_dl_status(&books, &filtered, selected, &downloading);
                    ui.draw_library(
                        &mut fb.buf,
                        fb.stride,
                        &books,
                        &filtered,
                        selected,
                        scroll,
                        &search_query,
                        cover.as_deref(),
                        &status,
                        dl,
                        sm.as_deref(),
                    );
                    let list_rect = Rect::new(
                        ui.margin,
                        ui.box_top,
                        ui.list_w,
                        ui.list_bottom - ui.box_top,
                    );
                    let draw1_ms = t1.elapsed().as_secs_f64() * 1000.0;
                    let t_send = Instant::now();
                    let row_marker =
                        fb.send_region_async(list_rect, WAVEFORM_MODE_DU, UPDATE_MODE_PARTIAL);
                    let send_rows_ms = t_send.elapsed().as_secs_f64() * 1000.0;

                    // Load cover while e-ink controller refreshes list rows
                    let t_cov = Instant::now();
                    cover = load_selected_cover(&ui, &books, &filtered, selected);
                    let cover_ms = t_cov.elapsed().as_secs_f64() * 1000.0;

                    if let Some(m) = row_marker {
                        fb.wait_marker(m);
                    }

                    // Stage 2: redraw right preview panel + cover with GC16 partial refresh
                    let t2 = Instant::now();
                    ui.draw_library(
                        &mut fb.buf,
                        fb.stride,
                        &books,
                        &filtered,
                        selected,
                        scroll,
                        &search_query,
                        cover.as_deref(),
                        &status,
                        dl,
                        sm.as_deref(),
                    );
                    let right_rect = Rect::new(
                        ui.left_w,
                        ui.box_top,
                        ui.width - ui.left_w,
                        ui.preview_bottom - ui.box_top,
                    );
                    let draw2_ms = t2.elapsed().as_secs_f64() * 1000.0;
                    fb.refresh_region(right_rect, WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL);
                    let total_ms = t_tap.elapsed().as_secs_f64() * 1000.0;
                    eprintln!(
                        "[kr] select: draw1+copy {:.1} ms | send rows {:.1} ms | cover {:.1} ms | draw2+copy {:.1} ms | total from tap {:.1} ms",
                        draw1_ms, send_rows_ms, cover_ms, draw2_ms, total_ms
                    );
                }
            }
            LibraryAction::Open => {
                if let Some(&book_idx) = filtered.get(selected) {
                    if let Some(remote) = books[book_idx].remote.clone() {
                        if !bookorbit::has_wifi() {
                            toast = Some((
                                "Download skipped: no Wi-Fi".to_string(),
                                Instant::now() + Duration::from_secs(3),
                            ));
                        } else if !downloading.contains_key(&remote.id) {
                            downloading.insert(remote.id.clone(), 0);
                            pending_open_id = Some(remote.id.clone());
                            sync.send(SyncCmd::Download(remote));
                        }
                        let sm = format_sync_status(syncing, auto_dl, ota_rx.is_some());
                        draw_full(
                            fb,
                            &mut ui,
                            &books,
                            &filtered,
                            selected,
                            scroll,
                            &search_query,
                            cover.as_deref(),
                            &status,
                            &downloading,
                            sm.as_deref(),
                            toast.as_ref().map(|(m, _)| m.as_str()),
                            WAVEFORM_MODE_GC16,
                            UPDATE_MODE_PARTIAL,
                        );
                    } else {
                        let path = books[book_idx].path.clone();
                        let open_info = SleepBookInfo::from_book(&books[book_idx]);
                        if let Err(e) = run_reader(
                            fb,
                            touch,
                            &mut ui,
                            &mut rui,
                            power,
                            &mut book_cache,
                            &path,
                            &open_info,
                            None,
                            0,
                            wave_mode,
                            update_mode,
                            settings,
                            Some(&sync),
                            true,
                        ) {
                            eprintln!("[kr] open failed: {}: {:?}", path, e);
                            toast = Some((
                                format!("Cannot open book: {:?}", e),
                                Instant::now() + Duration::from_secs(3),
                            ));
                        }
                        ui.dark_mode = settings.night_mode;
                        refresh_library_after_reader(
                            &mut books,
                            &search_query,
                            &mut filtered,
                            &mut selected,
                            &mut scroll,
                            &ui,
                        );
                        cover = load_selected_cover(&ui, &books, &filtered, selected);
                        status = read_sys_status();
                        let sm = format_sync_status(syncing, auto_dl, ota_rx.is_some());
                        draw_full(
                            fb,
                            &mut ui,
                            &books,
                            &filtered,
                            selected,
                            scroll,
                            &search_query,
                            cover.as_deref(),
                            &status,
                            &downloading,
                            sm.as_deref(),
                            toast.as_ref().map(|(m, _)| m.as_str()),
                            WAVEFORM_MODE_GC16,
                            UPDATE_MODE_FULL,
                        );
                    }
                }
            }
            LibraryAction::Sync => {
                if !bookorbit::has_wifi() {
                    toast = Some((
                        "Sync skipped: no Wi-Fi".to_string(),
                        Instant::now() + Duration::from_secs(3),
                    ));
                } else {
                    syncing = true;
                    silent_sync = false;
                    sync.send(SyncCmd::FetchManifest);
                }
                let sm = format_sync_status(syncing, auto_dl, ota_rx.is_some());
                draw_full(
                    fb,
                    &mut ui,
                    &books,
                    &filtered,
                    selected,
                    scroll,
                    &search_query,
                    cover.as_deref(),
                    &status,
                    &downloading,
                    sm.as_deref(),
                    toast.as_ref().map(|(m, _)| m.as_str()),
                    WAVEFORM_MODE_GC16,
                    UPDATE_MODE_PARTIAL,
                );
            }
            LibraryAction::Search => {
                if let Some(new_q) = run_search_modal(
                    fb,
                    touch,
                    &mut ui,
                    power,
                    sleep_book.as_ref(),
                    &search_query,
                ) {
                    search_query = new_q;
                    filtered = filter_books(&books, &search_query);
                    selected = 0;
                    scroll = 0;
                    cover = load_selected_cover(&ui, &books, &filtered, selected);
                }
                let sm = format_sync_status(syncing, auto_dl, ota_rx.is_some());
                draw_full(
                    fb,
                    &mut ui,
                    &books,
                    &filtered,
                    selected,
                    scroll,
                    &search_query,
                    cover.as_deref(),
                    &status,
                    &downloading,
                    sm.as_deref(),
                    toast.as_ref().map(|(m, _)| m.as_str()),
                    WAVEFORM_MODE_GC16,
                    UPDATE_MODE_PARTIAL,
                );
            }
            LibraryAction::ClearSearch => {
                if !search_query.is_empty() {
                    search_query.clear();
                    filtered = filter_books(&books, &search_query);
                    selected = 0;
                    scroll = 0;
                    cover = load_selected_cover(&ui, &books, &filtered, selected);
                    let sm = format_sync_status(syncing, auto_dl, ota_rx.is_some());
                    draw_full(
                        fb,
                        &mut ui,
                        &books,
                        &filtered,
                        selected,
                        scroll,
                        &search_query,
                        cover.as_deref(),
                        &status,
                        &downloading,
                        sm.as_deref(),
                        toast.as_ref().map(|(m, _)| m.as_str()),
                        WAVEFORM_MODE_GC16,
                        UPDATE_MODE_PARTIAL,
                    );
                }
            }
            LibraryAction::Menu => {
                let menu_exit = run_settings_menu(
                    fb,
                    touch,
                    &mut ui,
                    power,
                    sleep_book.as_ref(),
                    settings,
                    &mut ota_rx,
                    &mut toast,
                );
                if menu_exit {
                    break;
                }
                status = read_sys_status();
                let sm = format_sync_status(syncing, auto_dl, ota_rx.is_some());
                draw_full(
                    fb,
                    &mut ui,
                    &books,
                    &filtered,
                    selected,
                    scroll,
                    &search_query,
                    cover.as_deref(),
                    &status,
                    &downloading,
                    sm.as_deref(),
                    toast.as_ref().map(|(m, _)| m.as_str()),
                    WAVEFORM_MODE_GC16,
                    UPDATE_MODE_PARTIAL,
                );
            }
            LibraryAction::ScrollUp => {
                let new_scroll =
                    ui.page_up_scroll(&books, &filtered, scroll, !search_query.is_empty());
                if new_scroll != scroll {
                    scroll = new_scroll;
                    let sm = format_sync_status(syncing, auto_dl, ota_rx.is_some());
                    draw_full(
                        fb,
                        &mut ui,
                        &books,
                        &filtered,
                        selected,
                        scroll,
                        &search_query,
                        cover.as_deref(),
                        &status,
                        &downloading,
                        sm.as_deref(),
                        toast.as_ref().map(|(m, _)| m.as_str()),
                        WAVEFORM_MODE_GC16,
                        UPDATE_MODE_PARTIAL,
                    );
                }
            }
            LibraryAction::ScrollDown => {
                let new_scroll =
                    ui.page_down_scroll(&books, &filtered, scroll, !search_query.is_empty());
                if new_scroll != scroll {
                    scroll = new_scroll;
                    let sm = format_sync_status(syncing, auto_dl, ota_rx.is_some());
                    draw_full(
                        fb,
                        &mut ui,
                        &books,
                        &filtered,
                        selected,
                        scroll,
                        &search_query,
                        cover.as_deref(),
                        &status,
                        &downloading,
                        sm.as_deref(),
                        toast.as_ref().map(|(m, _)| m.as_str()),
                        WAVEFORM_MODE_GC16,
                        UPDATE_MODE_PARTIAL,
                    );
                }
            }
            LibraryAction::None => {}
        }
    }
}

fn refresh_library_after_reader(
    books: &mut [Book],
    search_query: &str,
    filtered: &mut Vec<usize>,
    selected: &mut usize,
    scroll: &mut usize,
    ui: &Ui,
) {
    let prev_path = filtered
        .get(*selected)
        .and_then(|&idx| books.get(idx))
        .map(|b| b.path.clone());

    for book in books.iter_mut() {
        if book.remote.is_none() {
            book.percent = library::display_percent(&book.path, book.percent);
        }
    }
    library::refresh_sort_keys(books);
    *filtered = filter_books(books, search_query);
    if let Some(ref p) = prev_path {
        if let Some(pos) = filtered.iter().position(|&idx| books[idx].path == *p) {
            *selected = pos;
        }
    }
    if *selected >= filtered.len() {
        *selected = filtered.len().saturating_sub(1);
    }
    let max_sc = ui.max_scroll(books, filtered, !search_query.is_empty());
    *scroll = (*scroll).min(max_sc);
}

fn run_search_modal(
    fb: &mut Fb,
    touch: &mut Touch,
    ui: &mut Ui,
    power: &PowerMonitor,
    sleep_book: Option<&SleepBookInfo>,
    initial: &str,
) -> Option<String> {
    let mut query = initial.to_string();
    let mut layout = ui.draw_keyboard(&mut fb.buf, fb.stride, &query);
    fb.refresh_region(layout.panel, WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL);

    loop {
        if stop_requested() {
            return None;
        }
        let has_touch = wait_for_input_or_power(touch.raw_fd(), power.wake_fd(), 500);
        let _ = handle_power_and_signals(fb, touch, ui, power, sleep_book);
        if stop_requested() {
            return None;
        }
        if !has_touch {
            continue;
        }
        let Ok(Some(ev)) = touch.poll_touch() else {
            continue;
        };
        let act = ui.hit_keyboard(&layout, ev.x as i32, ev.y as i32);
        eprintln!("[kr] search tap x={} y={} -> {:?}", ev.x, ev.y, act);
        match act {
            KeyAction::Char(ch) => {
                if query.chars().count() < 64 {
                    query.push(ch);
                    layout = ui.draw_keyboard(&mut fb.buf, fb.stride, &query);
                    fb.refresh_region(layout.panel, WAVEFORM_MODE_DU, UPDATE_MODE_PARTIAL);
                }
            }
            KeyAction::Space => {
                if !query.is_empty() && query.chars().count() < 64 {
                    query.push(' ');
                    layout = ui.draw_keyboard(&mut fb.buf, fb.stride, &query);
                    fb.refresh_region(layout.panel, WAVEFORM_MODE_DU, UPDATE_MODE_PARTIAL);
                }
            }
            KeyAction::Del => {
                if query.pop().is_some() {
                    layout = ui.draw_keyboard(&mut fb.buf, fb.stride, &query);
                    fb.refresh_region(layout.panel, WAVEFORM_MODE_DU, UPDATE_MODE_PARTIAL);
                }
            }
            KeyAction::Clear => {
                if !query.is_empty() {
                    query.clear();
                    layout = ui.draw_keyboard(&mut fb.buf, fb.stride, &query);
                    fb.refresh_region(layout.panel, WAVEFORM_MODE_DU, UPDATE_MODE_PARTIAL);
                }
            }
            KeyAction::Cancel => return None,
            KeyAction::Ok => return Some(query),
            KeyAction::ToggleShift | KeyAction::ToggleSymbols | KeyAction::None => {}
        }
    }
}

/// Password-capable keyboard modal for Wi-Fi authentication.
/// SECURITY: Never logs characters, length, or the entered password.
fn run_password_modal(
    fb: &mut Fb,
    touch: &mut Touch,
    ui: &mut Ui,
    power: &PowerMonitor,
    sleep_book: Option<&SleepBookInfo>,
    ssid: &str,
) -> Option<String> {
    let title = format!(" Password: {} ", ssid);
    let mut text = String::new();
    let mut mode = KeyboardMode::Lower;
    let mut layout = ui.draw_keyboard_modal(&mut fb.buf, fb.stride, &title, &text, mode, true);
    fb.refresh_region(layout.panel, WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL);

    loop {
        if stop_requested() {
            return None;
        }
        let has_touch = wait_for_input_or_power(touch.raw_fd(), power.wake_fd(), 500);
        let _ = handle_power_and_signals(fb, touch, ui, power, sleep_book);
        if stop_requested() {
            return None;
        }
        if !has_touch {
            continue;
        }
        let Ok(Some(ev)) = touch.poll_touch() else {
            continue;
        };
        let act = ui.hit_keyboard(&layout, ev.x as i32, ev.y as i32);
        match act {
            KeyAction::Char(ch) => {
                if text.chars().count() < 64 {
                    text.push(ch);
                    layout =
                        ui.draw_keyboard_modal(&mut fb.buf, fb.stride, &title, &text, mode, true);
                    fb.refresh_region(layout.panel, WAVEFORM_MODE_DU, UPDATE_MODE_PARTIAL);
                }
            }
            KeyAction::Space => {
                if text.chars().count() < 64 {
                    text.push(' ');
                    layout =
                        ui.draw_keyboard_modal(&mut fb.buf, fb.stride, &title, &text, mode, true);
                    fb.refresh_region(layout.panel, WAVEFORM_MODE_DU, UPDATE_MODE_PARTIAL);
                }
            }
            KeyAction::Del => {
                if text.pop().is_some() {
                    layout =
                        ui.draw_keyboard_modal(&mut fb.buf, fb.stride, &title, &text, mode, true);
                    fb.refresh_region(layout.panel, WAVEFORM_MODE_DU, UPDATE_MODE_PARTIAL);
                }
            }
            KeyAction::Clear => {
                if !text.is_empty() {
                    text.clear();
                    layout =
                        ui.draw_keyboard_modal(&mut fb.buf, fb.stride, &title, &text, mode, true);
                    fb.refresh_region(layout.panel, WAVEFORM_MODE_DU, UPDATE_MODE_PARTIAL);
                }
            }
            KeyAction::ToggleShift => {
                mode = match mode {
                    KeyboardMode::Lower => KeyboardMode::Upper,
                    KeyboardMode::Upper => KeyboardMode::Lower,
                    KeyboardMode::Symbols => KeyboardMode::Upper,
                };
                layout = ui.draw_keyboard_modal(&mut fb.buf, fb.stride, &title, &text, mode, true);
                fb.refresh_region(layout.panel, WAVEFORM_MODE_DU, UPDATE_MODE_PARTIAL);
            }
            KeyAction::ToggleSymbols => {
                mode = match mode {
                    KeyboardMode::Symbols => KeyboardMode::Lower,
                    KeyboardMode::Lower | KeyboardMode::Upper => KeyboardMode::Symbols,
                };
                layout = ui.draw_keyboard_modal(&mut fb.buf, fb.stride, &title, &text, mode, true);
                fb.refresh_region(layout.panel, WAVEFORM_MODE_DU, UPDATE_MODE_PARTIAL);
            }
            KeyAction::Cancel => return None,
            KeyAction::Ok => return Some(text),
            KeyAction::None => {}
        }
    }
}

enum WifiOpResult {
    Toggle(bool, Result<(), String>),
    Scan(Result<Vec<WifiNetwork>, String>),
    Connect(String, Result<(), String>),
}

fn spawn_wifi_scan() -> Receiver<WifiOpResult> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let res = wifi::scan_networks();
        let _ = tx.send(WifiOpResult::Scan(res));
    });
    rx
}

fn spawn_wifi_toggle(on: bool) -> Receiver<WifiOpResult> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let res = if on {
            wifi::enable_and_wait()
        } else {
            wifi::set_enabled(false)
        };
        let _ = tx.send(WifiOpResult::Toggle(on, res));
    });
    rx
}

fn spawn_wifi_connect_saved(ssid: String, id: u32) -> Receiver<WifiOpResult> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let res = wifi::connect_saved(id);
        let _ = tx.send(WifiOpResult::Connect(ssid, res));
    });
    rx
}

fn spawn_wifi_connect_new(ssid: String, password: Option<String>) -> Receiver<WifiOpResult> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let res = wifi::connect_new(&ssid, password.as_deref());
        let _ = tx.send(WifiOpResult::Connect(ssid, res));
    });
    rx
}

/// Returns `true` if user chose Quit (exit app), `false` to return to Settings Menu.
fn run_wifi_screen(
    fb: &mut Fb,
    touch: &mut Touch,
    ui: &mut Ui,
    power: &PowerMonitor,
    sleep_book: Option<&SleepBookInfo>,
) -> bool {
    let mut wifi_status = wifi::get_status();
    let mut networks: Vec<WifiNetwork> = Vec::new();
    let mut scroll: usize = 0;
    let mut status = read_sys_status();
    let mut toast: Option<(String, Instant)> = None;
    let mut op_rx: Option<Receiver<WifiOpResult>> = None;

    if wifi_status.enabled {
        let msg = if !wifi::is_ready() {
            "Starting Wi-Fi..."
        } else {
            "Scanning Wi-Fi..."
        };
        op_rx = Some(spawn_wifi_scan());
        toast = Some((msg.to_string(), Instant::now() + Duration::from_secs(25)));
    }

    let mut layout = ui.draw_wifi_screen(
        &mut fb.buf,
        fb.stride,
        &wifi_status,
        &networks,
        scroll,
        &status,
    );
    if let Some((ref msg, _)) = toast {
        ui.draw_toast(&mut fb.buf, fb.stride, msg);
    }
    fb.refresh_full(WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL);

    loop {
        if stop_requested() {
            return true;
        }

        let poll_ms = if op_rx.is_some() { 100 } else { 500 };
        let has_touch = wait_for_input_or_power(touch.raw_fd(), power.wake_fd(), poll_ms);
        let woke = handle_power_and_signals(fb, touch, ui, power, sleep_book);
        if stop_requested() {
            return true;
        }

        let mut redraw = woke;
        if woke {
            status = read_sys_status();
        }

        if toast
            .as_ref()
            .map(|(_, expires)| Instant::now() >= *expires)
            .unwrap_or(false)
        {
            toast = None;
            redraw = true;
        }

        let op_res = op_rx.as_ref().and_then(|rx| rx.try_recv().ok());
        if let Some(res) = op_res {
            op_rx = None;
            match res {
                WifiOpResult::Toggle(on, outcome) => {
                    wifi_status = wifi::get_status();
                    status = read_sys_status();
                    match outcome {
                        Ok(()) => {
                            eprintln!("[kr] wifi set_enabled({}) ok", on);
                            if on {
                                op_rx = Some(spawn_wifi_scan());
                                toast = Some((
                                    "Scanning Wi-Fi...".to_string(),
                                    Instant::now() + Duration::from_secs(20),
                                ));
                            } else {
                                networks.clear();
                                scroll = 0;
                                toast = None;
                            }
                        }
                        Err(e) => {
                            eprintln!("[kr] wifi toggle failed: {}", e);
                            toast = Some((
                                format!("Wi-Fi error: {}", e),
                                Instant::now() + Duration::from_secs(3),
                            ));
                        }
                    }
                    redraw = true;
                }
                WifiOpResult::Scan(outcome) => {
                    wifi_status = wifi::get_status();
                    status = read_sys_status();
                    match outcome {
                        Ok(list) => {
                            eprintln!("[kr] wifi scan: {} networks", list.len());
                            networks = list;
                            scroll = 0;
                            toast = None;
                        }
                        Err(e) => {
                            eprintln!("[kr] wifi scan failed: {}", e);
                            toast = Some((
                                format!("Scan failed: {}", e),
                                Instant::now() + Duration::from_secs(3),
                            ));
                        }
                    }
                    redraw = true;
                }
                WifiOpResult::Connect(ssid, outcome) => {
                    wifi_status = wifi::get_status();
                    status = read_sys_status();
                    match outcome {
                        Ok(()) => {
                            eprintln!("[kr] wifi connected to {}", ssid);
                            for n in &mut networks {
                                n.active = n.ssid == ssid;
                            }
                            toast = Some((
                                format!("Connected to {}", ssid),
                                Instant::now() + Duration::from_secs(3),
                            ));
                        }
                        Err(e) => {
                            eprintln!("[kr] wifi connect failed ({}): {}", ssid, e);
                            toast = Some((
                                format!("Connect failed: {}", e),
                                Instant::now() + Duration::from_secs(4),
                            ));
                        }
                    }
                    redraw = true;
                }
            }
        }

        if redraw {
            layout = ui.draw_wifi_screen(
                &mut fb.buf,
                fb.stride,
                &wifi_status,
                &networks,
                scroll,
                &status,
            );
            if let Some((ref msg, _)) = toast {
                ui.draw_toast(&mut fb.buf, fb.stride, msg);
            }
            fb.refresh_full(WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL);
        }

        if !has_touch {
            continue;
        }
        let Ok(Some(ev)) = touch.poll_touch() else {
            continue;
        };

        let dx = ev.x as i32 - ev.start_x as i32;
        let dy = ev.y as i32 - ev.start_y as i32;
        if dy.abs() >= SWIPE_THRESHOLD && dy.abs() > dx.abs() {
            let old_scroll = scroll;
            if dy < 0 {
                if scroll + WIFI_VISIBLE_ROWS < networks.len() {
                    scroll = (scroll + WIFI_VISIBLE_ROWS)
                        .min(networks.len().saturating_sub(WIFI_VISIBLE_ROWS));
                }
            } else {
                scroll = scroll.saturating_sub(WIFI_VISIBLE_ROWS);
            }
            if scroll != old_scroll {
                layout = ui.draw_wifi_screen(
                    &mut fb.buf,
                    fb.stride,
                    &wifi_status,
                    &networks,
                    scroll,
                    &status,
                );
                fb.refresh_full(WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL);
            }
            continue;
        }

        let act = ui.hit_wifi_screen(&layout, ev.x as i32, ev.y as i32);
        eprintln!("[kr] wifi tap x={} y={} -> {:?}", ev.x, ev.y, act);

        match act {
            WifiAction::Quit => return true,
            WifiAction::Back => return false,
            WifiAction::ToggleWifi => {
                if op_rx.is_none() {
                    let target = !wifi_status.enabled;
                    op_rx = Some(spawn_wifi_toggle(target));
                    toast = Some((
                        if target {
                            "Starting Wi-Fi...".to_string()
                        } else {
                            "Disabling Wi-Fi...".to_string()
                        },
                        Instant::now() + Duration::from_secs(25),
                    ));
                    layout = ui.draw_wifi_screen(
                        &mut fb.buf,
                        fb.stride,
                        &wifi_status,
                        &networks,
                        scroll,
                        &status,
                    );
                    if let Some((ref msg, _)) = toast {
                        ui.draw_toast(&mut fb.buf, fb.stride, msg);
                    }
                    fb.refresh_full(WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL);
                }
            }
            WifiAction::Scan => {
                if op_rx.is_none() {
                    if !wifi_status.enabled {
                        toast = Some((
                            "Enable Wi-Fi first".to_string(),
                            Instant::now() + Duration::from_secs(3),
                        ));
                    } else {
                        op_rx = Some(spawn_wifi_scan());
                        toast = Some((
                            "Scanning Wi-Fi...".to_string(),
                            Instant::now() + Duration::from_secs(25),
                        ));
                    }
                    layout = ui.draw_wifi_screen(
                        &mut fb.buf,
                        fb.stride,
                        &wifi_status,
                        &networks,
                        scroll,
                        &status,
                    );
                    if let Some((ref msg, _)) = toast {
                        ui.draw_toast(&mut fb.buf, fb.stride, msg);
                    }
                    fb.refresh_full(WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL);
                }
            }
            WifiAction::ScrollUp => {
                let new_scroll = scroll.saturating_sub(WIFI_VISIBLE_ROWS);
                if new_scroll != scroll {
                    scroll = new_scroll;
                    layout = ui.draw_wifi_screen(
                        &mut fb.buf,
                        fb.stride,
                        &wifi_status,
                        &networks,
                        scroll,
                        &status,
                    );
                    fb.refresh_full(WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL);
                }
            }
            WifiAction::ScrollDown => {
                if scroll + WIFI_VISIBLE_ROWS < networks.len() {
                    scroll = (scroll + WIFI_VISIBLE_ROWS)
                        .min(networks.len().saturating_sub(WIFI_VISIBLE_ROWS));
                    layout = ui.draw_wifi_screen(
                        &mut fb.buf,
                        fb.stride,
                        &wifi_status,
                        &networks,
                        scroll,
                        &status,
                    );
                    fb.refresh_full(WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL);
                }
            }
            WifiAction::Select(idx) => {
                if op_rx.is_none() {
                    if let Some(net) = networks.get(idx).cloned() {
                        if net.active {
                            toast = Some((
                                format!("Connected: {}", net.ssid),
                                Instant::now() + Duration::from_secs(2),
                            ));
                        } else if let Some(saved_id) = net.saved_id {
                            eprintln!("[kr] wifi connecting saved network {}", net.ssid);
                            toast = Some((
                                format!("Connecting to {}...", net.ssid),
                                Instant::now() + Duration::from_secs(20),
                            ));
                            op_rx = Some(spawn_wifi_connect_saved(net.ssid, saved_id));
                        } else if !net.secured {
                            eprintln!("[kr] wifi connecting open network {}", net.ssid);
                            toast = Some((
                                format!("Connecting to {}...", net.ssid),
                                Instant::now() + Duration::from_secs(20),
                            ));
                            op_rx = Some(spawn_wifi_connect_new(net.ssid, None));
                        } else if let Some(password) =
                            run_password_modal(fb, touch, ui, power, sleep_book, &net.ssid)
                        {
                            eprintln!("[kr] wifi connecting secured network {}", net.ssid);
                            toast = Some((
                                format!("Connecting to {}...", net.ssid),
                                Instant::now() + Duration::from_secs(20),
                            ));
                            op_rx = Some(spawn_wifi_connect_new(net.ssid, Some(password)));
                        }
                        layout = ui.draw_wifi_screen(
                            &mut fb.buf,
                            fb.stride,
                            &wifi_status,
                            &networks,
                            scroll,
                            &status,
                        );
                        if let Some((ref msg, _)) = toast {
                            ui.draw_toast(&mut fb.buf, fb.stride, msg);
                        }
                        fb.refresh_full(WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL);
                    }
                }
            }
            WifiAction::None => {}
        }
    }
}

/// Returns `true` if user chose Quit (exit app), `false` to return to Library.
#[allow(clippy::too_many_arguments)]
fn run_settings_menu(
    fb: &mut Fb,
    touch: &mut Touch,
    ui: &mut Ui,
    power: &mut PowerMonitor,
    sleep_book: Option<&SleepBookInfo>,
    settings: &mut Settings,
    ota_rx: &mut Option<Receiver<OtaResult>>,
    toast: &mut Option<(String, Instant)>,
) -> bool {
    let mut status = read_sys_status();
    let mut frontlight = read_frontlight();
    let mut wifi_enabled = wifi::get_status().enabled;
    let mut layout = ui.draw_menu(
        &mut fb.buf,
        fb.stride,
        settings.auto_download,
        settings.night_mode,
        frontlight,
        wifi_enabled,
        settings.tz_offset_mins,
        &status,
    );
    if let Some((ref msg, _)) = toast {
        ui.draw_toast(&mut fb.buf, fb.stride, msg);
    }
    fb.refresh_full(WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL);

    loop {
        if stop_requested() {
            return true;
        }

        let poll_ms = if ota_rx.is_some() { 100 } else { 500 };
        let has_touch = wait_for_input_or_power(touch.raw_fd(), power.wake_fd(), poll_ms);
        let woke = handle_power_and_signals(fb, touch, ui, power, sleep_book);
        if stop_requested() {
            return true;
        }

        let mut redraw = woke;
        if woke {
            frontlight = read_frontlight();
        }

        if toast
            .as_ref()
            .map(|(_, expires)| Instant::now() >= *expires)
            .unwrap_or(false)
        {
            *toast = None;
            redraw = true;
        }

        let ota_result = ota_rx.as_ref().and_then(|rx| rx.try_recv().ok());
        if let Some(res) = ota_result {
            *ota_rx = None;
            match res {
                OtaResult::Updated { from, to } => {
                    eprintln!("[kr] ota updated {} -> {}, restarting", from, to);
                    let msg = format!("Updated {} -> {}, restarting...", from, to);
                    let _ = ui.draw_menu(
                        &mut fb.buf,
                        fb.stride,
                        settings.auto_download,
                        settings.night_mode,
                        frontlight,
                        wifi_enabled,
                        settings.tz_offset_mins,
                        &status,
                    );
                    ui.draw_toast(&mut fb.buf, fb.stride, &msg);
                    fb.refresh_full(WAVEFORM_MODE_GC16, UPDATE_MODE_FULL);
                    thread::sleep(Duration::from_millis(800));
                    power.shutdown();
                    std::process::exit(ota::EXIT_CODE_UPDATED);
                }
                OtaResult::UpToDate { current, latest } => {
                    eprintln!("[kr] ota up to date: {} (latest {})", current, latest);
                    *toast = Some((
                        format!("GeOS {} is up to date", current),
                        Instant::now() + Duration::from_secs(3),
                    ));
                    redraw = true;
                }
                OtaResult::NoWifi => {
                    *toast = Some((
                        "Update skipped: no Wi-Fi".to_string(),
                        Instant::now() + Duration::from_secs(3),
                    ));
                    redraw = true;
                }
                OtaResult::Error(err) => {
                    eprintln!("[kr] ota error: {}", err);
                    *toast = Some((
                        format!("Update failed: {}", err),
                        Instant::now() + Duration::from_secs(4),
                    ));
                    redraw = true;
                }
            }
        }

        if redraw {
            status = read_sys_status();
            layout = ui.draw_menu(
                &mut fb.buf,
                fb.stride,
                settings.auto_download,
                settings.night_mode,
                frontlight,
                wifi_enabled,
                settings.tz_offset_mins,
                &status,
            );
            if let Some((ref msg, _)) = toast {
                ui.draw_toast(&mut fb.buf, fb.stride, msg);
            }
            fb.refresh_full(WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL);
        }

        if !has_touch {
            continue;
        }
        let Ok(Some(ev)) = touch.poll_touch() else {
            continue;
        };

        let act = ui.hit_menu(&layout, ev.x as i32, ev.y as i32);
        eprintln!("[kr] settings tap x={} y={} -> {:?}", ev.x, ev.y, act);

        match act {
            MenuAction::ToggleAutoDownload => {
                settings.auto_download = !settings.auto_download;
                library::save_settings(settings);
                eprintln!("[kr] settings auto_download={}", settings.auto_download);
                layout = ui.draw_menu(
                    &mut fb.buf,
                    fb.stride,
                    settings.auto_download,
                    settings.night_mode,
                    frontlight,
                    wifi_enabled,
                    settings.tz_offset_mins,
                    &status,
                );
                fb.refresh_region(layout.auto_dl_row, WAVEFORM_MODE_DU, UPDATE_MODE_PARTIAL);
            }
            MenuAction::ToggleDarkMode => {
                settings.night_mode = !settings.night_mode;
                ui.dark_mode = settings.night_mode;
                library::save_settings(settings);
                eprintln!("[kr] settings dark_mode={}", settings.night_mode);
                layout = ui.draw_menu(
                    &mut fb.buf,
                    fb.stride,
                    settings.auto_download,
                    settings.night_mode,
                    frontlight,
                    wifi_enabled,
                    settings.tz_offset_mins,
                    &status,
                );
                fb.refresh_full(WAVEFORM_MODE_GC16, UPDATE_MODE_FULL);
            }
            MenuAction::LumDec | MenuAction::LumInc => {
                let delta = if act == MenuAction::LumDec { -2 } else { 2 };
                if let Some(updated) = adjust_frontlight(delta) {
                    frontlight = Some(updated);
                }
                layout = ui.draw_menu(
                    &mut fb.buf,
                    fb.stride,
                    settings.auto_download,
                    settings.night_mode,
                    frontlight,
                    wifi_enabled,
                    settings.tz_offset_mins,
                    &status,
                );
                let header_strip =
                    Rect::new(24, 256 - ui.line_h / 2, ui.width - 48, ui.line_h + 4);
                fb.refresh_region(header_strip, WAVEFORM_MODE_DU, UPDATE_MODE_PARTIAL);
            }
            MenuAction::ToggleWifi => {
                let target = !wifi_enabled;
                match wifi::set_enabled(target) {
                    Ok(()) => {
                        wifi_enabled = target;
                        status = read_sys_status();
                        eprintln!("[kr] settings wifi_enabled={}", wifi_enabled);
                        layout = ui.draw_menu(
                            &mut fb.buf,
                            fb.stride,
                            settings.auto_download,
                            settings.night_mode,
                            frontlight,
                            wifi_enabled,
                            settings.tz_offset_mins,
                            &status,
                        );
                        fb.refresh_region(
                            Rect::new(0, 0, ui.width, ui.top_h),
                            WAVEFORM_MODE_DU,
                            UPDATE_MODE_PARTIAL,
                        );
                        fb.refresh_region(
                            layout.wifi_toggle_btn,
                            WAVEFORM_MODE_DU,
                            UPDATE_MODE_PARTIAL,
                        );
                    }
                    Err(e) => {
                        eprintln!("[kr] settings wifi toggle failed: {}", e);
                        *toast = Some((
                            format!("Wi-Fi error: {}", e),
                            Instant::now() + Duration::from_secs(3),
                        ));
                        layout = ui.draw_menu(
                            &mut fb.buf,
                            fb.stride,
                            settings.auto_download,
                            settings.night_mode,
                            frontlight,
                            wifi_enabled,
                            settings.tz_offset_mins,
                            &status,
                        );
                        if let Some((ref msg, _)) = toast {
                            ui.draw_toast(&mut fb.buf, fb.stride, msg);
                        }
                        fb.refresh_full(WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL);
                    }
                }
            }
            MenuAction::OpenWifi => {
                eprintln!("[kr] settings open wifi");
                if run_wifi_screen(fb, touch, ui, power, sleep_book) {
                    return true;
                }
                wifi_enabled = wifi::get_status().enabled;
                status = read_sys_status();
                frontlight = read_frontlight();
                layout = ui.draw_menu(
                    &mut fb.buf,
                    fb.stride,
                    settings.auto_download,
                    settings.night_mode,
                    frontlight,
                    wifi_enabled,
                    settings.tz_offset_mins,
                    &status,
                );
                fb.refresh_full(WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL);
            }
            MenuAction::TzDec | MenuAction::TzInc | MenuAction::TzReset => {
                settings.tz_offset_mins = match act {
                    MenuAction::TzDec => {
                        Some((settings.tz_offset_mins.unwrap_or(0) - 60).clamp(-720, 840))
                    }
                    MenuAction::TzInc => {
                        Some((settings.tz_offset_mins.unwrap_or(0) + 60).clamp(-720, 840))
                    }
                    MenuAction::TzReset => None,
                    _ => settings.tz_offset_mins,
                };
                set_tz_offset_mins(settings.tz_offset_mins);
                library::save_settings(settings);
                eprintln!(
                    "[kr] settings tz_offset={}",
                    format_tz_offset(settings.tz_offset_mins)
                );
                status = read_sys_status();
                layout = ui.draw_menu(
                    &mut fb.buf,
                    fb.stride,
                    settings.auto_download,
                    settings.night_mode,
                    frontlight,
                    wifi_enabled,
                    settings.tz_offset_mins,
                    &status,
                );
                let tz_row_rect = Rect::new(
                    layout.tz_dec_btn.x,
                    layout.tz_dec_btn.y,
                    (layout.tz_inc_btn.x + layout.tz_inc_btn.w) - layout.tz_dec_btn.x,
                    layout.tz_dec_btn.h,
                );
                fb.refresh_region(
                    Rect::new(0, 0, ui.width, ui.top_h),
                    WAVEFORM_MODE_DU,
                    UPDATE_MODE_PARTIAL,
                );
                fb.refresh_region(tz_row_rect, WAVEFORM_MODE_DU, UPDATE_MODE_PARTIAL);
            }
            MenuAction::CheckUpdate => {
                if ota_rx.is_none() {
                    eprintln!(
                        "[kr] settings check update (current {})",
                        ota::CURRENT_VERSION
                    );
                    *ota_rx = Some(ota::spawn_update());
                    *toast = Some((
                        "Checking for GeOS updates...".to_string(),
                        Instant::now() + Duration::from_secs(60),
                    ));
                    let _ = ui.draw_menu(
                        &mut fb.buf,
                        fb.stride,
                        settings.auto_download,
                        settings.night_mode,
                        frontlight,
                        wifi_enabled,
                        settings.tz_offset_mins,
                        &status,
                    );
                    if let Some((ref msg, _)) = toast {
                        ui.draw_toast(&mut fb.buf, fb.stride, msg);
                    }
                    fb.refresh_full(WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL);
                }
            }
            MenuAction::OpenSurprise => {
                eprintln!("[kr] settings open surprise");
                match run_anki(fb, touch, ui, power, sleep_book) {
                    AnkiExit::Quit => return true,
                    AnkiExit::Back => {
                        status = read_sys_status();
                        frontlight = read_frontlight();
                        layout = ui.draw_menu(
                            &mut fb.buf,
                            fb.stride,
                            settings.auto_download,
                            settings.night_mode,
                            frontlight,
                            wifi_enabled,
                            settings.tz_offset_mins,
                            &status,
                        );
                        fb.refresh_full(WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL);
                    }
                }
            }
            MenuAction::Back => return false,
            MenuAction::Quit => return true,
            MenuAction::None => {}
        }
    }
}

fn run_anki(
    fb: &mut Fb,
    touch: &mut Touch,
    ui: &mut Ui,
    power: &PowerMonitor,
    sleep_book: Option<&SleepBookInfo>,
) -> AnkiExit {
    let mut state = AnkiState::new();
    let mut undo_stack: Vec<AnkiState> = Vec::new();
    let lay = anki::layout(ui);
    let mut status = read_sys_status();

    eprintln!("[kr] anki open");
    anki::render(&mut fb.buf, fb.stride, ui, &state, &status);
    fb.refresh_full(WAVEFORM_MODE_GC16, UPDATE_MODE_FULL);

    loop {
        if stop_requested() {
            return AnkiExit::Quit;
        }
        let has_touch = wait_for_input_or_power(touch.raw_fd(), power.wake_fd(), 500);
        let woke = handle_power_and_signals(fb, touch, ui, power, sleep_book);
        if stop_requested() {
            return AnkiExit::Quit;
        }
        if woke {
            status = read_sys_status();
            anki::render(&mut fb.buf, fb.stride, ui, &state, &status);
            fb.refresh_region(
                Rect::new(0, 0, ui.width, ui.top_h),
                WAVEFORM_MODE_DU,
                UPDATE_MODE_PARTIAL,
            );
        }
        if !has_touch {
            continue;
        }
        let Ok(Some(ev)) = touch.poll_touch() else {
            continue;
        };

        let act = anki::hit_test(ui, &state, ev.x, ev.y);
        eprintln!(
            "[kr] anki tap x={} y={} done={} left={} -> {:?}",
            ev.x,
            ev.y,
            state.done,
            state.queue.len(),
            act
        );

        let card_and_actions = Rect::new(
            lay.card.x,
            lay.card.y,
            lay.card.w,
            (lay.action_row.y + lay.action_row.h) - lay.card.y,
        );

        match act {
            AnkiAction::Quit => {
                eprintln!("[kr] anki quit");
                return AnkiExit::Quit;
            }
            AnkiAction::Back => {
                eprintln!("[kr] anki back");
                return AnkiExit::Back;
            }
            AnkiAction::ShowAnswer => {
                if !state.revealed && !state.is_complete() {
                    undo_stack.push(state.clone());
                    state.revealed = true;
                    eprintln!("[kr] anki reveal");
                    status = read_sys_status();
                    anki::render(&mut fb.buf, fb.stride, ui, &state, &status);
                    fb.refresh_region(card_and_actions, WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL);
                }
            }
            AnkiAction::Rate(rating) => {
                if state.revealed && !state.is_complete() {
                    undo_stack.push(state.clone());
                    state.rate(rating);
                    let label = anki::RATINGS.get(rating).copied().unwrap_or("?");
                    eprintln!(
                        "[kr] anki rate {} done={} left={}",
                        label,
                        state.done,
                        state.queue.len()
                    );
                    status = read_sys_status();
                    anki::render(&mut fb.buf, fb.stride, ui, &state, &status);
                    fb.refresh_region(lay.header, WAVEFORM_MODE_DU, UPDATE_MODE_PARTIAL);
                    fb.refresh_region(card_and_actions, WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL);
                }
            }
            AnkiAction::Revert => {
                if let Some(prev) = undo_stack.pop() {
                    state = prev;
                    eprintln!(
                        "[kr] anki revert done={} left={} revealed={}",
                        state.done,
                        state.queue.len(),
                        state.revealed
                    );
                    status = read_sys_status();
                    anki::render(&mut fb.buf, fb.stride, ui, &state, &status);
                    fb.refresh_region(lay.header, WAVEFORM_MODE_DU, UPDATE_MODE_PARTIAL);
                    fb.refresh_region(card_and_actions, WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL);
                } else {
                    eprintln!("[kr] anki revert: nothing to undo");
                }
            }
            AnkiAction::Restart => {
                eprintln!("[kr] anki restart");
                undo_stack.clear();
                state = AnkiState::new();
                status = read_sys_status();
                anki::render(&mut fb.buf, fb.stride, ui, &state, &status);
                fb.refresh_full(WAVEFORM_MODE_GC16, UPDATE_MODE_FULL);
            }
            AnkiAction::None => {}
        }
    }
}

fn save_reader_position(
    path: &str,
    book: &render::Book,
    chapter: i32,
    page: i32,
    font_size: f32,
) -> (i32, i32, u8) {
    let total = book.total_pages().unwrap_or(0);
    let global = book.global_page(chapter, page).unwrap_or(page + 1);
    let (save_page, save_total, save_pct_opt, pct_u8) = if total > 0 {
        let p = ((global * 100) / total).clamp(0, 100) as u8;
        ((global - 1).max(0), total, p as i32, p)
    } else if let Some(prev) = library::load_position(path) {
        let prev_pct = if prev.percent >= 0 {
            prev.percent.clamp(0, 100)
        } else if prev.total > 0 {
            (((prev.page + 1).max(0) * 100) / prev.total).clamp(0, 100)
        } else {
            -1
        };
        let (sp, st) = if prev.chapter == chapter && prev.chapter_page == page {
            (prev.page, prev.total)
        } else {
            ((global - 1).max(0), 0)
        };
        let pu = if prev_pct >= 0 { prev_pct as u8 } else { 0 };
        (sp, st, prev_pct, pu)
    } else {
        ((global - 1).max(0), 0, -1, 0)
    };
    let saved = SavedPos {
        page: save_page,
        total: save_total,
        font_size,
        ts: unix_now(),
        chapter,
        chapter_page: page,
        percent: save_pct_opt,
    };
    library::save_position(path, saved);
    (global, save_total, pct_u8)
}

fn request_sync_push(
    sync: Option<&SyncWorker>,
    path: &str,
    book: &render::Book,
    chapter: i32,
    page: i32,
) {
    let Some(worker) = sync else {
        return;
    };
    if !bookorbit::has_wifi() {
        eprintln!("[kr] sync push skipped: no Wi-Fi");
        return;
    }
    let Some(total) = book.total_pages() else {
        return;
    };
    let Some(global) = book.global_page(chapter, page) else {
        return;
    };
    let percentage = if total > 0 {
        (global as f64 / total as f64).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let progress = format!("{}", global);
    let timestamp = unix_now() as i64;
    worker.send(SyncCmd::PushProgress {
        path: path.to_string(),
        percentage,
        progress,
        timestamp,
    });
}

fn median(vals: &mut [f64]) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = vals.len() / 2;
    if vals.len() % 2 == 1 {
        vals[mid]
    } else {
        (vals[mid - 1] + vals[mid]) / 2.0
    }
}

#[allow(clippy::too_many_arguments)]
fn run_reader(
    fb: &mut Fb,
    touch: &mut Touch,
    sleep_ui: &mut Ui,
    rui: &mut ReaderUi,
    power: &PowerMonitor,
    book_cache: &mut BookCache,
    path: &str,
    sleep_book: &SleepBookInfo,
    cli_page: Option<usize>,
    bench_turns: usize,
    wave_mode: u32,
    update_mode: u32,
    settings: &mut Settings,
    sync: Option<&SyncWorker>,
    from_library: bool,
) -> Result<(), mupdf::Error> {
    let saved = library::load_position(path);
    let mut font_size = saved
        .map(|s| s.font_size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE))
        .unwrap_or(DEFAULT_FONT_SIZE);
    let content_w = fb.width;
    let content_h = rui.page_h.max(1) as u32;
    let bar_h = rui.bar_h.max(0) as usize;

    let (book, cache_hit) = book_cache.get_or_open(path, content_w, content_h, font_size)?;
    eprintln!(
        "[kr] reader open {} (cache={}, reflowable={}, font={:.0}pt, night={})",
        path,
        if cache_hit { "hit" } else { "miss" },
        book.is_reflowable,
        font_size,
        settings.night_mode
    );

    // Initialize position from CLI --page or saved position
    let (mut chapter, mut page) = if let Some(p) = cli_page {
        book.location_for_global_page((p as i32).max(1))
    } else if let Some(s) = saved {
        if s.chapter >= 0
            && s.chapter < book.chapter_count()
            && s.chapter_page >= 0
            && (s.font_size - font_size).abs() < 0.01
        {
            let ch = s.chapter;
            let ch_pages = book.chapter_pages(ch).max(1);
            (ch, s.chapter_page.clamp(0, ch_pages - 1))
        } else if s.total > 0 {
            let frac = ((s.page + 1).max(1) as f64 / s.total as f64).clamp(0.0, 1.0);
            let total_now = book.count_all_pages().max(1);
            let target = ((frac * total_now as f64).round() as i32).clamp(1, total_now);
            book.location_for_global_page(target)
        } else {
            (0, 0)
        }
    } else {
        (0, 0)
    };

    // Persist night mode across restarts using settings.night_mode
    let mut night = settings.night_mode;

    // Benchmark mode (--bench N)
    if bench_turns > 0 {
        let mut render_ms = Vec::with_capacity(bench_turns);
        let mut refresh_ms = Vec::with_capacity(bench_turns);
        let status = read_sys_status();
        for _ in 0..bench_turns {
            let t0 = Instant::now();
            book.render_page(chapter, page, &mut fb.buf, fb.stride, bar_h, night)?;
            let page_info = book
                .total_pages()
                .and_then(|t| book.global_page(chapter, page).map(|g| (g, t)));
            let pct = page_info
                .map(|(g, t)| ((g * 100) / t.max(1)).clamp(0, 100) as u8)
                .unwrap_or_else(|| library::saved_percent(path).unwrap_or(0));
            rui.draw_top_bar(&mut fb.buf, fb.stride, page_info, pct, &status, night);
            render_ms.push(t0.elapsed().as_secs_f64() * 1000.0);

            let dt = fb.refresh_full(wave_mode, update_mode);
            refresh_ms.push(dt.as_secs_f64() * 1000.0);

            let ch_pages = book.chapter_pages(chapter);
            if page + 1 < ch_pages {
                page += 1;
            } else if chapter + 1 < book.chapter_count() {
                chapter += 1;
                page = 0;
            } else {
                chapter = 0;
                page = 0;
            }
        }
        let r_mean = render_ms.iter().sum::<f64>() / render_ms.len() as f64;
        let f_mean = refresh_ms.iter().sum::<f64>() / refresh_ms.len() as f64;
        let r_med = median(&mut render_ms);
        let f_med = median(&mut refresh_ms);
        eprintln!(
            "[kr] bench {} over {} turns: render mean {:.1} median {:.1} ms | refresh mean {:.1} median {:.1} ms",
            path, bench_turns, r_mean, r_med, f_mean, f_med
        );
        return Ok(());
    }

    // Request BookOrbit remote progress on open
    if let Some(worker) = sync {
        if bookorbit::has_wifi() {
            eprintln!("[kr] sync pull requested");
            worker.send(SyncCmd::PullProgress {
                path: path.to_string(),
            });
        } else {
            eprintln!("[kr] sync pull skipped: no Wi-Fi");
        }
    }

    let local_saved_ts = saved.map(|s| s.ts as i64).unwrap_or(0);
    let mut pending_remote: Option<RemoteProgress> = None;
    let mut sync_dialog_shown = false;

    let mut menu_open = false;
    let mut jump_layout: Option<JumpBarLayout> = None;
    let mut jump_origin: (i32, i32) = (chapter, page);

    let mut turns_since_push: u32 = 0;
    let mut last_push = Instant::now();
    let mut dirty_sync = false;
    let mut last_input = Instant::now();
    let count_start = Instant::now();
    let mut all_counted = book.total_pages().is_some();

    let render_current = |fb: &mut Fb,
                          rui: &mut ReaderUi,
                          book: &mut render::Book,
                          chapter: i32,
                          page: i32,
                          night: bool,
                          wm: u32,
                          um: u32|
     -> Result<(), mupdf::Error> {
        let t0 = Instant::now();
        book.render_page(chapter, page, &mut fb.buf, fb.stride, bar_h, night)?;
        let status = read_sys_status();
        let page_info = book
            .total_pages()
            .and_then(|t| book.global_page(chapter, page).map(|g| (g, t)));
        let pct = page_info
            .map(|(g, t)| ((g * 100) / t.max(1)).clamp(0, 100) as u8)
            .unwrap_or_else(|| library::saved_percent(path).unwrap_or(0));
        rui.draw_top_bar(&mut fb.buf, fb.stride, page_info, pct, &status, night);
        let render_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let refresh_dt = fb.refresh_full(wm, um);
        eprintln!(
            "[kr] page ch={} p={} render {:.1} ms refresh {:.1} ms rss={}",
            chapter,
            page,
            render_ms,
            refresh_dt.as_secs_f64() * 1000.0,
            read_vmrss()
        );
        Ok(())
    };

    render_current(fb, rui, book, chapter, page, night, wave_mode, update_mode)?;
    save_reader_position(path, book, chapter, page, font_size);

    loop {
        if stop_requested() {
            break;
        }

        // Poll BookOrbit sync events for remote progress
        if let Some(worker) = sync {
            while let Some(ev) = worker.try_recv() {
                if let SyncEvent::RemoteProgress {
                    path: ev_path,
                    progress,
                } = ev
                {
                    let pct = (progress.percentage * 100.0).round().clamp(0.0, 100.0) as u8;
                    library::save_remote_progress(&ev_path, pct, progress.timestamp);
                    if ev_path == path && !sync_dialog_shown {
                        pending_remote = Some(progress);
                    }
                }
            }
        }

        // If we have a remote progress and total pages are known, offer jump dialog if newer
        if !sync_dialog_shown && !menu_open && jump_layout.is_none() && pending_remote.is_some() {
            if let Some(total) = book.total_pages() {
                if let Some(remote) = pending_remote.take() {
                    let remote_page =
                        ((remote.percentage * total as f64).round() as i32).clamp(1, total);
                    let cur_page = book.global_page(chapter, page).unwrap_or(1);
                    eprintln!(
                        "[kr] sync pull: remote p. {} of {} ts {} (local p. {} ts {})",
                        remote_page, total, remote.timestamp, cur_page, local_saved_ts
                    );
                    sync_dialog_shown = true;
                    if remote.timestamp > local_saved_ts && (remote_page - cur_page).abs() >= 1 {
                        let dev_name = bookorbit::format_device_name(&remote.device);
                        let line1 = format!("p. {} of {} on {}", remote_page, total, dev_name);
                        let line2 = format!("Currently on p. {}", cur_page);
                        let dlg_rect =
                            rui.draw_sync_dialog(&mut fb.buf, fb.stride, &line1, &line2, night);
                        fb.refresh_region(dlg_rect, WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL);

                        loop {
                            if stop_requested() {
                                break;
                            }
                            let has_t =
                                wait_for_input_or_power(touch.raw_fd(), power.wake_fd(), 500);
                            let _ = handle_power_and_signals(
                                fb,
                                touch,
                                sleep_ui,
                                power,
                                Some(sleep_book),
                            );
                            if stop_requested() {
                                break;
                            }
                            if !has_t {
                                continue;
                            }
                            let Ok(Some(ev)) = touch.poll_touch() else {
                                continue;
                            };
                            last_input = Instant::now();
                            match rui.hit_sync_dialog(ev.x as i32, ev.y as i32) {
                                SyncDialogAction::Jump => {
                                    eprintln!("[kr] sync dialog: jump to p. {}", remote_page);
                                    let (ch, pg) = book.location_for_global_page(remote_page);
                                    chapter = ch;
                                    page = pg;
                                    save_reader_position(path, book, chapter, page, font_size);
                                    render_current(
                                        fb,
                                        rui,
                                        book,
                                        chapter,
                                        page,
                                        night,
                                        wave_mode,
                                        update_mode,
                                    )?;
                                    break;
                                }
                                SyncDialogAction::Stay => {
                                    eprintln!("[kr] sync dialog: stay");
                                    render_current(
                                        fb,
                                        rui,
                                        book,
                                        chapter,
                                        page,
                                        night,
                                        wave_mode,
                                        update_mode,
                                    )?;
                                    break;
                                }
                                SyncDialogAction::None => {}
                            }
                        }
                    }
                }
            }
        }

        // Throttled sync push
        if dirty_sync
            && (turns_since_push >= SYNC_PUSH_TURNS
                || last_push.elapsed() >= Duration::from_secs(SYNC_PUSH_INTERVAL_SECS))
        {
            request_sync_push(sync, path, book, chapter, page);
            turns_since_push = 0;
            last_push = Instant::now();
            dirty_sync = false;
        }

        let poll_ms = if !all_counted { 10 } else { 500 };
        let has_touch = wait_for_input_or_power(touch.raw_fd(), power.wake_fd(), poll_ms);
        let woke = handle_power_and_signals(fb, touch, sleep_ui, power, Some(sleep_book));

        if stop_requested() {
            break;
        }

        if woke {
            let status = read_sys_status();
            let page_info = book
                .total_pages()
                .and_then(|t| book.global_page(chapter, page).map(|g| (g, t)));
            let pct = page_info
                .map(|(g, t)| ((g * 100) / t.max(1)).clamp(0, 100) as u8)
                .unwrap_or_else(|| library::saved_percent(path).unwrap_or(0));
            rui.draw_top_bar(&mut fb.buf, fb.stride, page_info, pct, &status, night);
            fb.refresh_region(
                Rect::new(0, 0, rui.width, rui.bar_h),
                WAVEFORM_MODE_DU,
                UPDATE_MODE_PARTIAL,
            );
        }

        if !has_touch {
            // Incremental background page counting when idle >= 700ms
            if !all_counted && last_input.elapsed() >= Duration::from_millis(BG_COUNT_IDLE_MS) {
                if book.count_next_chapter(chapter) {
                    all_counted = true;
                    let total = book.total_pages().unwrap_or(1);
                    eprintln!(
                        "[kr] count done: {} pages in {} ms (background)",
                        total,
                        count_start.elapsed().as_millis()
                    );
                    let _ = book.save_accel();
                    save_reader_position(path, book, chapter, page, font_size);
                    // Update top status bar with exact page count
                    let status = read_sys_status();
                    let page_info = book.global_page(chapter, page).map(|g| (g, total));
                    let pct = page_info
                        .map(|(g, t)| ((g * 100) / t.max(1)).clamp(0, 100) as u8)
                        .unwrap_or(0);
                    rui.draw_top_bar(&mut fb.buf, fb.stride, page_info, pct, &status, night);
                    fb.refresh_region(
                        Rect::new(0, 0, rui.width, rui.bar_h),
                        WAVEFORM_MODE_DU,
                        UPDATE_MODE_PARTIAL,
                    );
                }
            }
            continue;
        }

        let Ok(Some(ev)) = touch.poll_touch() else {
            continue;
        };
        last_input = Instant::now();

        let dx = ev.x as i32 - ev.start_x as i32;
        let dy = ev.y as i32 - ev.start_y as i32;
        let is_hswipe = dx.abs() >= SWIPE_THRESHOLD && dx.abs() > dy.abs();
        let is_vswipe = dy.abs() >= SWIPE_THRESHOLD && dy.abs() > dx.abs();

        // Vertical swipe handling (open/close menu)
        if is_vswipe {
            if menu_open {
                eprintln!("[kr] reader vswipe dy={} with menu open", dy);
                if dy < 0 {
                    menu_open = false;
                    render_current(fb, rui, book, chapter, page, night, wave_mode, update_mode)?;
                }
                continue;
            }
            if dy > 0 {
                if jump_layout.is_some() {
                    eprintln!("[kr] reader vswipe down: closing jump, opening menu");
                    jump_layout = None;
                    book.render_page(chapter, page, &mut fb.buf, fb.stride, bar_h, night)?;
                    let status = read_sys_status();
                    let page_info = book
                        .total_pages()
                        .and_then(|t| book.global_page(chapter, page).map(|g| (g, t)));
                    let pct = page_info
                        .map(|(g, t)| ((g * 100) / t.max(1)).clamp(0, 100) as u8)
                        .unwrap_or_else(|| library::saved_percent(path).unwrap_or(0));
                    rui.draw_top_bar(&mut fb.buf, fb.stride, page_info, pct, &status, night);
                }
                menu_open = true;
                rui.draw_menu(&mut fb.buf, fb.stride, night);
                fb.refresh_region(
                    Rect::new(0, rui.menu_y0, rui.width, rui.menu_y1 - rui.menu_y0),
                    WAVEFORM_MODE_GC16,
                    UPDATE_MODE_PARTIAL,
                );
            } else {
                eprintln!("[kr] reader vswipe up ignored");
            }
            continue;
        }

        // Jump slider mode handling
        if let Some(jlay) = jump_layout {
            if is_hswipe {
                eprintln!("[kr] reader swipe ignored in jump mode");
                continue;
            }
            let px = ev.x as i32;
            let py = ev.y as i32;
            if jlay.panel.contains(px, py) {
                let new_pg = rui.jump_page_at_x(&jlay, px);
                let prev_pg = book.global_page(jump_origin.0, jump_origin.1).unwrap_or(1);
                eprintln!(
                    "[kr] reader jump tap x={} y={} prev={} new={}",
                    ev.x, ev.y, prev_pg, new_pg
                );
                let (ch, pg) = book.location_for_global_page(new_pg);
                chapter = ch;
                page = pg;
                book.render_page(chapter, page, &mut fb.buf, fb.stride, bar_h, night)?;
                let status = read_sys_status();
                let page_info = Some((new_pg, jlay.total));
                let pct = ((new_pg * 100) / jlay.total.max(1)).clamp(0, 100) as u8;
                rui.draw_top_bar(&mut fb.buf, fb.stride, page_info, pct, &status, night);
                let updated =
                    rui.draw_jump_bar(&mut fb.buf, fb.stride, prev_pg, new_pg, jlay.total, night);
                jump_layout = Some(updated);
                fb.refresh_full(wave_mode, update_mode);
            } else {
                jump_layout = None;
                save_reader_position(path, book, chapter, page, font_size);
                dirty_sync = true;
                turns_since_push += 1;
                render_current(fb, rui, book, chapter, page, night, wave_mode, update_mode)?;
            }
            continue;
        }

        // Menu overlay tap handling
        if menu_open {
            let mact = rui.hit_menu(ev.x as i32, ev.y as i32);
            eprintln!("[kr] reader tap x={} y={} menu -> {:?}", ev.x, ev.y, mact);
            match mact {
                ReaderMenuAction::Library => {
                    break;
                }
                ReaderMenuAction::ToggleDark => {
                    night = !night;
                    settings.night_mode = night;
                    sleep_ui.dark_mode = night;
                    library::save_settings(settings);
                    eprintln!("[kr] settings dark_mode={}", night);
                    menu_open = false;
                    render_current(fb, rui, book, chapter, page, night, wave_mode, update_mode)?;
                }
                ReaderMenuAction::FontDec | ReaderMenuAction::FontInc => {
                    if !book.is_reflowable {
                        eprintln!("[kr] A-/A+ ignored on fixed-layout book");
                        continue;
                    }
                    let delta = if mact == ReaderMenuAction::FontDec {
                        -1.0
                    } else {
                        1.0
                    };
                    let initial_size = (font_size + delta).clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
                    menu_open = false;
                    let new_size = run_text_size_modal(
                        fb,
                        touch,
                        sleep_ui,
                        rui,
                        power,
                        Some(sleep_book),
                        initial_size,
                        night,
                    );
                    if (new_size - font_size).abs() >= 0.01 {
                        let old_frac = match (book.global_page(chapter, page), book.total_pages()) {
                            (Some(g), Some(t)) if t > 0 => (g as f64 / t as f64).clamp(0.0, 1.0),
                            _ => 0.0,
                        };
                        let dlg = rui.draw_text_size_dialog(
                            &mut fb.buf,
                            fb.stride,
                            new_size,
                            true,
                            night,
                        );
                        fb.refresh_region(dlg, WAVEFORM_MODE_DU, UPDATE_MODE_PARTIAL);

                        font_size = new_size;
                        book.relayout(content_w, content_h, font_size)?;
                        let total_now = book.count_all_pages().max(1);
                        let _ = book.save_accel();
                        all_counted = true;
                        let target_pg =
                            ((old_frac * total_now as f64).round() as i32).clamp(1, total_now);
                        let (ch, pg) = book.location_for_global_page(target_pg);
                        chapter = ch;
                        page = pg;
                        save_reader_position(path, book, chapter, page, font_size);
                        dirty_sync = true;
                    }
                    render_current(fb, rui, book, chapter, page, night, wave_mode, update_mode)?;
                }
                ReaderMenuAction::LumDec => {
                    let _ = adjust_frontlight(-2);
                }
                ReaderMenuAction::LumInc => {
                    let _ = adjust_frontlight(2);
                }
                ReaderMenuAction::JumpTo => {
                    menu_open = false;
                    let total = book.count_all_pages().max(1);
                    let _ = book.save_accel();
                    all_counted = true;
                    let cur = book.global_page(chapter, page).unwrap_or(1);
                    jump_origin = (chapter, page);
                    book.render_page(chapter, page, &mut fb.buf, fb.stride, bar_h, night)?;
                    let status = read_sys_status();
                    let pct = ((cur * 100) / total).clamp(0, 100) as u8;
                    rui.draw_top_bar(
                        &mut fb.buf,
                        fb.stride,
                        Some((cur, total)),
                        pct,
                        &status,
                        night,
                    );
                    let jlay = rui.draw_jump_bar(&mut fb.buf, fb.stride, cur, cur, total, night);
                    jump_layout = Some(jlay);
                    fb.refresh_full(wave_mode, update_mode);
                }
                ReaderMenuAction::Dismiss => {
                    menu_open = false;
                    render_current(fb, rui, book, chapter, page, night, wave_mode, update_mode)?;
                }
            }
            continue;
        }

        // Normal reading tap / horizontal swipe
        let act = if is_hswipe {
            if dx < 0 {
                ReaderAction::Next
            } else {
                ReaderAction::Prev
            }
        } else {
            rui.hit_reader(ev.x as i32, ev.y as i32)
        };

        eprintln!(
            "[kr] reader tap x={} y={} chapter={} page={} -> {:?}",
            ev.x, ev.y, chapter, page, act
        );

        match act {
            ReaderAction::Menu => {
                if !from_library && ev.x < 160 && ev.y < 160 {
                    break;
                }
                menu_open = true;
                rui.draw_menu(&mut fb.buf, fb.stride, night);
                fb.refresh_region(
                    Rect::new(0, rui.menu_y0, rui.width, rui.menu_y1 - rui.menu_y0),
                    WAVEFORM_MODE_GC16,
                    UPDATE_MODE_PARTIAL,
                );
            }
            ReaderAction::Next => {
                let ch_pages = book.chapter_pages(chapter);
                let mut moved = false;
                if page + 1 < ch_pages {
                    page += 1;
                    moved = true;
                } else {
                    let mut next_ch = chapter + 1;
                    while next_ch < book.chapter_count() {
                        if book.chapter_pages(next_ch) > 0 {
                            chapter = next_ch;
                            page = 0;
                            moved = true;
                            break;
                        }
                        next_ch += 1;
                    }
                }
                if moved {
                    render_current(fb, rui, book, chapter, page, night, wave_mode, update_mode)?;
                    save_reader_position(path, book, chapter, page, font_size);
                    turns_since_push += 1;
                    dirty_sync = true;
                }
            }
            ReaderAction::Prev => {
                let mut moved = false;
                if page > 0 {
                    page -= 1;
                    moved = true;
                } else {
                    let mut prev_ch = chapter - 1;
                    while prev_ch >= 0 {
                        let prev_pages = book.chapter_pages(prev_ch);
                        if prev_pages > 0 {
                            chapter = prev_ch;
                            page = prev_pages - 1;
                            moved = true;
                            break;
                        }
                        prev_ch -= 1;
                    }
                }
                if moved {
                    render_current(fb, rui, book, chapter, page, night, wave_mode, update_mode)?;
                    save_reader_position(path, book, chapter, page, font_size);
                    turns_since_push += 1;
                    dirty_sync = true;
                }
            }
        }
    }

    // Save final position and push sync progress on exit
    save_reader_position(path, book, chapter, page, font_size);
    if dirty_sync {
        request_sync_push(sync, path, book, chapter, page);
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_text_size_modal(
    fb: &mut Fb,
    touch: &mut Touch,
    sleep_ui: &mut Ui,
    rui: &mut ReaderUi,
    power: &PowerMonitor,
    sleep_book: Option<&SleepBookInfo>,
    initial_size: f32,
    night: bool,
) -> f32 {
    let mut size = initial_size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
    let mut dlg = rui.draw_text_size_dialog(&mut fb.buf, fb.stride, size, false, night);
    fb.refresh_region(dlg, WAVEFORM_MODE_GC16, UPDATE_MODE_PARTIAL);

    loop {
        if stop_requested() {
            return size;
        }
        let has_touch = wait_for_input_or_power(touch.raw_fd(), power.wake_fd(), 500);
        let _ = handle_power_and_signals(fb, touch, sleep_ui, power, sleep_book);
        if stop_requested() {
            return size;
        }
        if !has_touch {
            continue;
        }
        let Ok(Some(ev)) = touch.poll_touch() else {
            continue;
        };
        let act = rui.hit_text_size(ev.x as i32, ev.y as i32);
        match act {
            TextSizeAction::Dec => {
                let next = (size - 1.0).clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
                if (next - size).abs() >= 0.01 {
                    size = next;
                    dlg = rui.draw_text_size_dialog(&mut fb.buf, fb.stride, size, false, night);
                    fb.refresh_region(dlg, WAVEFORM_MODE_DU, UPDATE_MODE_PARTIAL);
                }
            }
            TextSizeAction::Inc => {
                let next = (size + 1.0).clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
                if (next - size).abs() >= 0.01 {
                    size = next;
                    dlg = rui.draw_text_size_dialog(&mut fb.buf, fb.stride, size, false, night);
                    fb.refresh_region(dlg, WAVEFORM_MODE_DU, UPDATE_MODE_PARTIAL);
                }
            }
            TextSizeAction::Set(v) => {
                let next = v.round().clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
                if (next - size).abs() >= 0.01 {
                    size = next;
                    dlg = rui.draw_text_size_dialog(&mut fb.buf, fb.stride, size, false, night);
                    fb.refresh_region(dlg, WAVEFORM_MODE_DU, UPDATE_MODE_PARTIAL);
                }
            }
            TextSizeAction::Ok => return size,
            TextSizeAction::None => {}
        }
    }
}
