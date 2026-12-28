use std::fs;
use std::sync::atomic::{AtomicI32, Ordering};

use crate::font::Font;
use crate::library::Book;
use crate::wifi::{WifiNetwork, WifiStatus};

pub const COLOR_BLACK: u8 = 0x00;
pub const COLOR_WHITE: u8 = 0xFF;

const TZ_AUTO: i32 = i32::MIN;
static TZ_OFFSET_MINS: AtomicI32 = AtomicI32::new(TZ_AUTO);

pub fn set_tz_offset_mins(offset: Option<i32>) {
    let val = match offset {
        Some(mins) => mins.clamp(-720, 840),
        None => TZ_AUTO,
    };
    TZ_OFFSET_MINS.store(val, Ordering::Relaxed);
}

pub fn format_tz_offset(offset: Option<i32>) -> String {
    match offset {
        None => String::from("Auto"),
        Some(mins) => {
            let mins = mins.clamp(-720, 840);
            let sign = if mins < 0 { '-' } else { '+' };
            let abs = mins.abs();
            let h = abs / 60;
            let m = abs % 60;
            if m == 0 {
                format!("UTC{}{}", sign, h)
            } else {
                format!("UTC{}{}:{:02}", sign, h, m)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(&self, px: i32, py: i32) -> bool {
        self.w > 0
            && self.h > 0
            && px >= self.x
            && px < self.x + self.w
            && py >= self.y
            && py < self.y + self.h
    }
}

#[derive(Clone, Debug)]
pub struct SysStatus {
    pub time: String,
    pub wifi: bool,
    pub battery: u8,
}

pub fn read_sys_status() -> SysStatus {
    let wifi = fs::read_to_string("/sys/class/net/wlan0/operstate")
        .map(|s| s.trim() == "up")
        .unwrap_or(false);

    let battery = fs::read_to_string("/sys/class/power_supply/bd71827_bat/capacity")
        .ok()
        .and_then(|s| s.trim().parse::<u8>().ok())
        .unwrap_or(100)
        .min(100);

    let time = read_local_hhmm();

    SysStatus {
        time,
        wifi,
        battery,
    }
}

fn read_local_hhmm() -> String {
    unsafe {
        let mut now: libc::time_t = 0;
        libc::time(&mut now);
        let mut tm: libc::tm = std::mem::zeroed();
        let offset = TZ_OFFSET_MINS.load(Ordering::Relaxed);
        let ok = if offset == TZ_AUTO {
            !libc::localtime_r(&now, &mut tm).is_null()
        } else {
            let shifted = now.saturating_add((offset as libc::time_t) * 60);
            !libc::gmtime_r(&shifted, &mut tm).is_null()
        };
        if ok {
            return format!("{:02}:{:02}", tm.tm_hour, tm.tm_min);
        }
    }
    String::from("--:--")
}

pub fn fill_rect(buf: &mut [u8], stride: usize, r: Rect, color: u8) {
    if stride == 0 || r.w <= 0 || r.h <= 0 {
        return;
    }
    let buf_h = (buf.len() / stride) as i32;
    let x0 = r.x.max(0);
    let y0 = r.y.max(0);
    let x1 = (r.x + r.w).min(stride as i32);
    let y1 = (r.y + r.h).min(buf_h);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let span = (x1 - x0) as usize;
    for y in y0..y1 {
        let start = y as usize * stride + x0 as usize;
        if start + span <= buf.len() {
            buf[start..start + span].fill(color);
        }
    }
}

/// Draws a 2px-thick rectangular outline matching `0x280844`.
pub fn draw_rect(buf: &mut [u8], stride: usize, r: Rect, color: u8) {
    if r.w <= 0 || r.h <= 0 {
        return;
    }
    let t = 2;
    fill_rect(buf, stride, Rect::new(r.x, r.y, r.w, t), color);
    fill_rect(buf, stride, Rect::new(r.x, r.y + r.h - t, r.w, t), color);
    fill_rect(buf, stride, Rect::new(r.x, r.y, t, r.h), color);
    fill_rect(buf, stride, Rect::new(r.x + r.w - t, r.y, t, r.h), color);
}

/// Draws a 2px-tall dashed horizontal line (e.g. Anki card divider: dash=14, step=24).
pub fn draw_dashed_hline(
    buf: &mut [u8],
    stride: usize,
    x: i32,
    y: i32,
    w: i32,
    dash: i32,
    step: i32,
    color: u8,
) {
    if w <= 0 || dash <= 0 || step <= 0 {
        return;
    }
    let mut cx = x;
    let x_end = x + w;
    while cx < x_end {
        let dw = dash.min(x_end - cx);
        fill_rect(buf, stride, Rect::new(cx, y, dw, 2), color);
        cx += step;
    }
}

/// Draws the Kindle status-bar battery icon (`0x2872ec`).
pub fn draw_battery(
    buf: &mut [u8],
    stride: usize,
    font_small: &mut Font,
    x: i32,
    cy: i32,
    w: i32,
    h: i32,
    pct: u8,
    bg: u8,
    fg: u8,
) {
    let pct = pct.min(100);
    let y = cy - h / 2;
    let body = Rect::new(x, y, w, h);

    if pct < 15 {
        // Low-battery warning: solid fill with inverted digits.
        fill_rect(buf, stride, body, fg);
    } else {
        draw_rect(buf, stride, body, fg);
    }

    // Round off 2x2 outer corners with `bg`.
    fill_rect(buf, stride, Rect::new(x, y, 2, 2), bg);
    fill_rect(buf, stride, Rect::new(x + w - 2, y, 2, 2), bg);
    fill_rect(buf, stride, Rect::new(x, y + h - 2, 2, 2), bg);
    fill_rect(buf, stride, Rect::new(x + w - 2, y + h - 2, 2, 2), bg);

    // Positive terminal nub on the right side (5px wide).
    let nub_h = (h / 2).max(8);
    let nub_y = cy - nub_h / 2;
    fill_rect(buf, stride, Rect::new(x + w, nub_y, 5, nub_h), fg);

    // Percentage label centered inside battery body.
    let label = format!("{}", pct);
    let tw = label.chars().count() as i32 * font_small.char_w;
    let tx = x + (w - tw) / 2;
    let ty = cy - font_small.line_h / 2;
    let text_color = if pct < 15 { bg } else { fg };
    font_small.draw_text(buf, stride, tx, ty, &label, text_color);
}

/// Truncates `s` to at most `max_chars` Unicode scalar values, appending `"..."` if cut.
pub fn truncate_text(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars <= 3 {
        return ".".repeat(max_chars);
    }
    let mut out: String = s.chars().take(max_chars - 3).collect();
    out.push_str("...");
    out
}

/// Word-wraps `s` into at most `max_lines` lines of width `max_chars`.
/// Ellipsizes the final line if remaining text does not fit.
pub fn wrap_text(s: &str, max_chars: usize, max_lines: usize) -> Vec<String> {
    if max_chars == 0 || max_lines == 0 {
        return Vec::new();
    }
    let mut lines: Vec<String> = Vec::new();
    let words: Vec<&str> = s.split_whitespace().collect();
    if words.is_empty() {
        return lines;
    }

    let mut cur = String::new();
    let mut cur_len = 0usize;
    let mut idx = 0usize;

    while idx < words.len() {
        let word = words[idx];
        let wlen = word.chars().count();

        if cur.is_empty() {
            if wlen <= max_chars {
                cur.push_str(word);
                cur_len = wlen;
                idx += 1;
            } else {
                // Break long word cleanly.
                let chunk: String = word.chars().take(max_chars).collect();
                lines.push(chunk);
                if lines.len() == max_lines {
                    if let Some(last) = lines.last_mut() {
                        *last = truncate_text(&format!("{}...", last), max_chars);
                    }
                    return lines;
                }
                let rest: String = word.chars().skip(max_chars).collect();
                cur = rest;
                cur_len = cur.chars().count();
                idx += 1;
                while cur_len > max_chars {
                    let chunk: String = cur.chars().take(max_chars).collect();
                    lines.push(chunk);
                    if lines.len() == max_lines {
                        if let Some(last) = lines.last_mut() {
                            *last = truncate_text(&format!("{}...", last), max_chars);
                        }
                        return lines;
                    }
                    cur = cur.chars().skip(max_chars).collect();
                    cur_len = cur.chars().count();
                }
            }
        } else if cur_len + 1 + wlen <= max_chars {
            cur.push(' ');
            cur.push_str(word);
            cur_len += 1 + wlen;
            idx += 1;
        } else {
            if lines.len() + 1 == max_lines {
                let remaining = words[idx..].join(" ");
                let combined = format!("{} {}", cur, remaining);
                lines.push(truncate_text(&combined, max_chars));
                return lines;
            }
            lines.push(cur);
            cur = String::new();
            cur_len = 0;
        }
    }

    if !cur.is_empty() && lines.len() < max_lines {
        lines.push(cur);
    }
    lines
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibraryAction {
    Select(usize),
    Open,
    Sync,
    Search,
    ClearSearch,
    Menu,
    Quit,
    ScrollUp,
    ScrollDown,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuAction {
    ToggleAutoDownload,
    ToggleDarkMode,
    LumDec,
    LumInc,
    ToggleWifi,
    OpenWifi,
    TzDec,
    TzInc,
    TzReset,
    CheckUpdate,
    OpenSurprise,
    Back,
    Quit,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WifiAction {
    ToggleWifi,
    Scan,
    Select(usize),
    ScrollUp,
    ScrollDown,
    Back,
    Quit,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyboardMode {
    Lower,
    Upper,
    Symbols,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyAction {
    Char(char),
    Del,
    Space,
    Clear,
    Cancel,
    Ok,
    ToggleShift,
    ToggleSymbols,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReaderAction {
    Prev,
    Next,
    Menu,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReaderMenuAction {
    Library,
    ToggleDark,
    FontDec,
    FontInc,
    LumDec,
    LumInc,
    JumpTo,
    Dismiss,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TextSizeAction {
    Dec,
    Inc,
    Ok,
    Set(f32),
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncDialogAction {
    Jump,
    Stay,
    None,
}

pub const WIFI_VISIBLE_ROWS: usize = 8;
pub const PROGRESS_BAR_W: i32 = 175;

#[derive(Clone, Copy, Debug, Default)]
pub struct MenuLayout {
    pub auto_dl_row: Rect,
    pub dark_mode_row: Rect,
    pub lum_dec_btn: Rect,
    pub lum_inc_btn: Rect,
    pub wifi_toggle_btn: Rect,
    pub wifi_networks_btn: Rect,
    pub tz_dec_btn: Rect,
    pub tz_reset_btn: Rect,
    pub tz_inc_btn: Rect,
    pub update_btn: Rect,
    pub surprise_btn: Rect,
    pub back_btn: Rect,
}

#[derive(Clone, Debug, Default)]
pub struct WifiLayout {
    pub toggle_btn: Rect,
    pub scan_btn: Rect,
    pub scroll_up_btn: Rect,
    pub scroll_dn_btn: Rect,
    pub row_rects: Vec<(Rect, usize)>,
    pub back_btn: Rect,
}

#[derive(Clone, Debug, Default)]
pub struct KeyboardLayout {
    pub panel: Rect,
    pub keys: Vec<(Rect, char)>,
    pub shift_btn: Rect,
    pub sym_btn: Rect,
    pub del_btn: Rect,
    pub space_btn: Rect,
    pub clear_btn: Rect,
    pub cancel_btn: Rect,
    pub ok_btn: Rect,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct JumpBarLayout {
    pub panel: Rect,
    pub track: Rect,
    pub total: i32,
}

pub struct Ui {
    pub font: Font,
    pub font_small: Font,
    pub font_big: Font,
    pub width: i32,
    pub height: i32,
    pub margin: i32,
    pub top_h: i32,
    pub box_top: i32,
    pub list_inner_top: i32,
    pub list_bottom: i32,
    pub list_w: i32,
    pub left_w: i32,
    pub right_w: i32,
    pub preview_bottom: i32,
    pub actions_box: Rect,
    pub char_w: i32,
    pub line_h: i32,
    pub row_gap: i32,
    #[allow(dead_code)]
    pub max_chars: usize,
    pub remote_icon: char,
    pub quit_btn: Rect,
    pub cover_box: Rect,
    pub open_btn: Rect,
    pub sync_btn: Rect,
    pub search_btn: Rect,
    pub menu_btn: Rect,
    pub scroll_up_btn: Rect,
    pub scroll_dn_btn: Rect,
    pub search_clear_btn: Rect,
    pub row_rects: Vec<(Rect, usize)>,
    pub dark_mode: bool,
}

impl Ui {
    /// Initializes exact layout geometry matching `0x275b08..0x275f68`.
    pub fn new(width: i32, height: i32) -> Self {
        let font = Font::new(34.0);
        let font_small = Font::new(24.0);
        let font_big = Font::new(48.0);

        let char_w = font.char_w;
        let line_h = font.line_h;
        let half_lh = line_h / 2;

        let remote_icon = if font.has_glyph('\u{2193}') {
            '\u{2193}'
        } else {
            '*'
        };

        let margin = 8;
        let right_w = (width * 46) / 100; // 493 at W=1072
        let left_w = width - right_w; // 579
        let right_x = left_w + 8; // 587
        let act_w = (right_w - 56) / 3; // 145
        let action_btn_y = height - 112; // 1336

        let r0 = action_btn_y - half_lh; // 1316
        let actions_h = height - r0; // 132
        let actions_y = r0 - 8; // 1308
        let r0_b = actions_y - half_lh; // 1288
        let preview_bottom = r0_b - 8; // 1280

        let list_w = (width * 48) / 100; // 514
        let max_chars = (((list_w - 48) / char_w) - 3).max(1) as usize; // 19

        let top_h = line_h + 16; // 56
        let box_top = top_h + half_lh + 6; // 82
        let list_inner_top = box_top + half_lh + 6; // 108
        let list_bottom = height - 8; // 1440

        let cover_y = box_top + half_lh + 12; // 114
        let cover_w = right_w - 24; // 469 (inner 449)
        let cover_h = ((preview_bottom - box_top) * 40) / 100; // 479 (inner 459)
        let cover_box = Rect::new(left_w + 4, cover_y, cover_w, cover_h);

        let quit_x = width - 3 * char_w - 32; // 977
        let quit_btn = Rect::new(quit_x, 0, width - quit_x, top_h); // (977, 0, 95, 56)

        let open_btn = Rect::new(right_x, r0_b - 112, right_w - 32, 92); // (587, 1176, 461, 92)

        let sync_btn = Rect::new(right_x, action_btn_y, act_w, 92); // (587, 1336, 145, 92)
        let search_btn = Rect::new(right_x + act_w + 12, action_btn_y, act_w, 92); // (744, 1336, 145, 92)
        let menu_btn = Rect::new(left_w - 8 + 2 * act_w + 40, action_btn_y, act_w, 92); // (901, 1336, 145, 92)

        let scroll_x = list_w + 8; // 522
        let scroll_w = (left_w - 8) - scroll_x - 16; // 33
        let scroll_up_btn = Rect::new(scroll_x, box_top, scroll_w, 72); // (522, 82, 33, 72)
        let scroll_dn_btn = Rect::new(scroll_x, height - 80, scroll_w, 72); // (522, 1368, 33, 72)

        let actions_box = Rect::new(left_w - 8, actions_y, right_w, actions_h); // (571, 1308, 493, 132)

        Self {
            font,
            font_small,
            font_big,
            width,
            height,
            margin,
            top_h,
            box_top,
            list_inner_top,
            list_bottom,
            list_w,
            left_w,
            right_w,
            preview_bottom,
            actions_box,
            char_w,
            line_h,
            row_gap: 4,
            max_chars,
            remote_icon,
            quit_btn,
            cover_box,
            open_btn,
            sync_btn,
            search_btn,
            menu_btn,
            scroll_up_btn,
            scroll_dn_btn,
            search_clear_btn: Rect::default(),
            row_rects: Vec::new(),
            dark_mode: false,
        }
    }

    pub fn bg(&self) -> u8 {
        if self.dark_mode {
            COLOR_BLACK
        } else {
            COLOR_WHITE
        }
    }

    pub fn fg(&self) -> u8 {
        if self.dark_mode {
            COLOR_WHITE
        } else {
            COLOR_BLACK
        }
    }

    pub fn progress_bar_width(&self) -> i32 {
        7 * self.char_w + PROGRESS_BAR_W
    }

    /// Inner cover thumbnail dimensions (`449x459` at 1072x1448).
    pub fn cover_size(&self) -> (usize, usize) {
        (
            (self.cover_box.w - 20).max(1) as usize,
            (self.cover_box.h - 20).max(1) as usize,
        )
    }

    pub fn draw_status_bar(&mut self, buf: &mut [u8], stride: usize, status: &SysStatus) {
        self.draw_status_bar_with_msg(buf, stride, status, None);
    }

    /// Draws the double-ruled top status bar (`0x283f44..0x284ec8`):
    /// `"GeOS v1.0.4"`, `HH:MM`, `"[WiFi]"` / `"[No WiFi]"`, optional sync msg, battery icon, `"[X]"`.
    pub fn draw_status_bar_with_msg(
        &mut self,
        buf: &mut [u8],
        stride: usize,
        status: &SysStatus,
        sync_msg: Option<&str>,
    ) {
        let (bg, fg) = (self.bg(), self.fg());
        let cy = self.top_h / 2;
        // Double 2px horizontal rule across screen width.
        fill_rect(buf, stride, Rect::new(0, cy - 3, self.width, 2), fg);
        fill_rect(buf, stride, Rect::new(0, cy + 1, self.width, 2), fg);

        enum Pill<'a> {
            Text(String),
            Battery,
            Ref(&'a str),
        }

        let wifi_label = if status.wifi { "[WiFi]" } else { "[No WiFi]" };
        let version_pill = format!("GeOS v{}", env!("CARGO_PKG_VERSION"));
        let mut pills: Vec<Pill<'_>> = vec![
            Pill::Text(version_pill),
            Pill::Ref(status.time.as_str()),
            Pill::Ref(wifi_label),
        ];
        if let Some(msg) = sync_msg {
            if !msg.is_empty() {
                pills.push(Pill::Ref(msg));
            }
        }
        pills.push(Pill::Battery);
        pills.push(Pill::Ref("[X]"));

        let batt_w = (7 * self.char_w) / 2; // 73
        let batt_total_w = batt_w + 5; // +5px nub = 78
        let batt_h = (8 * self.line_h) / 10; // 32

        let widths: Vec<i32> = pills
            .iter()
            .map(|p| match p {
                Pill::Text(s) => s.chars().count() as i32 * self.char_w,
                Pill::Ref(s) => s.chars().count() as i32 * self.char_w,
                Pill::Battery => batt_total_w,
            })
            .collect();

        let total_w: i32 = widths.iter().sum();
        let pad_x = 24;
        let inner_w = (self.width - 2 * pad_x).max(0);
        let gaps = (pills.len().saturating_sub(1)) as i32;
        let gap = if gaps > 0 {
            ((inner_w - total_w) / gaps).max(12)
        } else {
            0
        };

        let ty = (self.top_h - self.line_h) / 2;
        let mut x = pad_x;

        for (i, pill) in pills.iter().enumerate() {
            let pw = widths[i];
            // Right-align the final "[X]" pill inside `quit_btn`.
            let px = if i + 1 == pills.len() {
                self.width - pw - pad_x
            } else {
                x
            };
            // Clear the double rule behind each pill with 8px horizontal padding.
            fill_rect(buf, stride, Rect::new(px - 8, ty, pw + 16, self.line_h), bg);
            match pill {
                Pill::Text(s) => {
                    self.font.draw_text(buf, stride, px, ty, s, fg);
                }
                Pill::Ref(s) => {
                    self.font.draw_text(buf, stride, px, ty, s, fg);
                }
                Pill::Battery => {
                    draw_battery(
                        buf,
                        stride,
                        &mut self.font_small,
                        px,
                        cy,
                        batt_w,
                        batt_h,
                        status.battery,
                        bg,
                        fg,
                    );
                }
            }
            x = px + pw + gap;
        }
    }

    /// Draws a bordered box with a title inlaid across the top border (`0x283c64`).
    pub fn draw_box(&mut self, buf: &mut [u8], stride: usize, r: Rect, title: &str) {
        let (bg, fg) = (self.bg(), self.fg());
        draw_rect(buf, stride, r, fg);
        if !title.is_empty() {
            let tx = r.x + self.char_w;
            let tw = title.chars().count() as i32 * self.char_w;
            let ty = r.y - self.line_h / 2 + 1;
            fill_rect(buf, stride, Rect::new(tx, r.y, tw, 2), bg);
            self.font.draw_text(buf, stride, tx, ty, title, fg);
        }
    }

    /// Draws a bordered button with centered label.
    pub fn draw_button(
        &mut self,
        buf: &mut [u8],
        stride: usize,
        r: Rect,
        label: &str,
        inverted: bool,
    ) {
        let (base_bg, base_fg) = (self.bg(), self.fg());
        let (bg, fg) = if inverted {
            (base_fg, base_bg)
        } else {
            (base_bg, base_fg)
        };
        fill_rect(buf, stride, r, bg);
        draw_rect(buf, stride, r, base_fg);
        let tw = label.chars().count() as i32 * self.char_w;
        let tx = r.x + (r.w - tw) / 2;
        let ty = r.y + (r.h - self.line_h) / 2;
        self.font.draw_text(buf, stride, tx, ty, label, fg);
    }

    /// Draws the TUI progress bar `[████░░]  42%` (175px bar, 75% longer than original).
    pub fn draw_progress_bar(
        &mut self,
        buf: &mut [u8],
        stride: usize,
        x: i32,
        y: i32,
        pct: u8,
        color: u8,
    ) {
        let pct = pct.min(100);
        self.font.draw_text(buf, stride, x, y, "[", color);

        let bar_x = x + self.char_w;
        let bar_w = PROGRESS_BAR_W;
        let bar_y0 = y + 6;
        let bar_y1 = y + self.line_h - 6;
        let bar_h = (bar_y1 - bar_y0).max(2);

        let fill_w = ((pct as i32 * bar_w + 50) / 100).clamp(0, bar_w);
        if fill_w > 0 {
            fill_rect(buf, stride, Rect::new(bar_x, bar_y0, fill_w, bar_h), color);
        }

        // Unfilled portion: crisp 1px track outline + higher-contrast 25% dot grid for e-ink.
        if fill_w < bar_w && stride > 0 {
            let ux0 = bar_x + fill_w;
            let uw = bar_w - fill_w;
            fill_rect(buf, stride, Rect::new(ux0, bar_y0, uw, 1), color);
            fill_rect(buf, stride, Rect::new(ux0, bar_y1 - 1, uw, 1), color);
            fill_rect(buf, stride, Rect::new(bar_x + bar_w - 1, bar_y0, 1, bar_h), color);

            let buf_h = (buf.len() / stride) as i32;
            let ux0_c = ux0.max(0);
            let ux1_c = (bar_x + bar_w).min(stride as i32);
            for py in bar_y0.max(0)..bar_y1.min(buf_h) {
                if (py - bar_y0) % 2 != 0 {
                    continue;
                }
                let row = py as usize * stride;
                let mut px = ux0_c + if ((py - bar_y0) / 2) % 2 == 0 { 0 } else { 1 };
                while px < ux1_c {
                    let idx = row + px as usize;
                    if idx < buf.len() {
                        buf[idx] = color;
                    }
                    px += 2;
                }
            }
        }

        let tail = format!("] {:>3}%", pct);
        self.font
            .draw_text(buf, stride, bar_x + bar_w, y, &tail, color);
    }

    /// Draws the vertical scrollbar track, thumb, and up/down triangle arrows (`0x287940`).
    pub fn draw_scrollbar(
        &self,
        buf: &mut [u8],
        stride: usize,
        x: i32,
        y_top: i32,
        y_bot: i32,
        total: usize,
        visible: usize,
        scroll: usize,
    ) {
        let fg = self.fg();
        let track_x = x + 7;
        let track_w = 18;
        let span = y_bot - y_top;
        if span < 90 {
            return;
        }

        // Up arrow triangle inside top 32px
        for dy in 0..14 {
            let w = ((dy * 18) / 14).max(2);
            let ax = track_x + (track_w - w) / 2;
            fill_rect(buf, stride, Rect::new(ax, y_top + 10 + dy, w, 1), fg);
        }

        // Down arrow triangle inside bottom 32px
        for dy in 0..14 {
            let w = (((13 - dy) * 18) / 14).max(2);
            let ax = track_x + (track_w - w) / 2;
            fill_rect(buf, stride, Rect::new(ax, y_bot - 24 + dy, w, 1), fg);
        }

        // Outer track box between arrows
        let track_r = Rect::new(track_x, y_top + 36, track_w, span - 72);
        draw_rect(buf, stride, track_r, fg);

        let inner_h = (span - 80).max(16);
        let tot = total.max(1) as i32;
        let vis = visible.max(1).min(total.max(1)) as i32;
        let thumb_h = ((vis * inner_h) / tot).clamp(16, inner_h);
        let max_scroll = total.saturating_sub(visible);
        let thumb_y = if max_scroll > 0 {
            y_top + 40 + ((inner_h - thumb_h) * scroll.min(max_scroll) as i32) / max_scroll as i32
        } else {
            y_top + 40
        };
        fill_rect(buf, stride, Rect::new(x + 12, thumb_y, 10, thumb_h), fg);
    }

    const LIST_TEXT_INSET: i32 = 28;

    fn list_title_advance(&self) -> i32 {
        (self.char_w - 2).max(1)
    }

    fn list_title_max_chars(&self) -> usize {
        ((self.list_w - 16 - Self::LIST_TEXT_INSET - 8) / self.list_title_advance()).max(1) as usize
    }

    fn list_author_max_chars(&self) -> usize {
        ((self.list_w - 16 - Self::LIST_TEXT_INSET - 8) / self.font_small.char_w).max(1) as usize
    }

    fn book_row_lines(&self, book: &Book) -> (Vec<String>, Option<String>) {
        let title_lines = wrap_text(&book.title, self.list_title_max_chars(), 2);
        let author_line = if !book.author.is_empty() {
            wrap_text(&book.author, self.list_author_max_chars(), 1)
                .into_iter()
                .next()
        } else {
            None
        };
        (title_lines, author_line)
    }

    fn book_row_height(&self, book: &Book) -> i32 {
        let (title_lines, author_line) = self.book_row_lines(book);
        let t_count = title_lines.len().max(1) as i32;
        let a_h = if author_line.is_some() {
            self.font_small.line_h
        } else {
            0
        };
        // Title lines + optional author + progress/remote line + vertical padding + row_gap
        t_count * self.line_h + a_h + self.line_h + 12 + self.row_gap
    }

    fn list_avail_height(&self, search_active: bool) -> i32 {
        let base = self.list_bottom - self.list_inner_top - 6;
        if search_active {
            base - self.line_h - 12
        } else {
            base
        }
    }

    pub fn max_scroll(&self, books: &[Book], filtered: &[usize], search_active: bool) -> usize {
        if filtered.is_empty() {
            return 0;
        }
        let avail = self.list_avail_height(search_active);
        let mut h = 0i32;
        let mut idx = filtered.len();
        while idx > 0 {
            let rh = self.book_row_height(&books[filtered[idx - 1]]);
            if h > 0 && h - self.row_gap + rh > avail {
                break;
            }
            h += rh;
            idx -= 1;
        }
        idx
    }

    pub fn page_down_scroll(
        &self,
        books: &[Book],
        filtered: &[usize],
        scroll: usize,
        search_active: bool,
    ) -> usize {
        if filtered.is_empty() {
            return 0;
        }
        let avail = self.list_avail_height(search_active);
        let mut h = 0i32;
        let mut count = 0usize;
        for &bi in &filtered[scroll.min(filtered.len())..] {
            let rh = self.book_row_height(&books[bi]);
            if count > 0 && h - self.row_gap + rh > avail {
                break;
            }
            h += rh;
            count += 1;
        }
        let step = count.max(1);
        let max_s = self.max_scroll(books, filtered, search_active);
        (scroll + step).min(max_s)
    }

    pub fn page_up_scroll(
        &self,
        books: &[Book],
        filtered: &[usize],
        scroll: usize,
        search_active: bool,
    ) -> usize {
        if scroll == 0 || filtered.is_empty() {
            return 0;
        }
        let avail = self.list_avail_height(search_active);
        let mut h = 0i32;
        let mut idx = scroll.min(filtered.len());
        while idx > 0 {
            let rh = self.book_row_height(&books[filtered[idx - 1]]);
            if idx < scroll && h - self.row_gap + rh > avail {
                break;
            }
            h += rh;
            idx -= 1;
        }
        idx
    }

    /// Renders the complete Library screen (`0x282340..0x283c64`).
    #[allow(clippy::too_many_arguments)]
    pub fn draw_library(
        &mut self,
        buf: &mut [u8],
        stride: usize,
        books: &[Book],
        filtered: &[usize],
        selected: usize,
        scroll: usize,
        search: &str,
        cover: Option<&[u8]>,
        status: &SysStatus,
        dl_status: Option<u8>,
        sync_msg: Option<&str>,
    ) {
        let (bg, fg) = (self.bg(), self.fg());
        buf.fill(bg);
        self.row_rects.clear();
        self.search_clear_btn = Rect::default();

        self.draw_status_bar_with_msg(buf, stride, status, sync_msg);

        let search_active = !search.is_empty();
        let list_title = if search_active {
            format!(" Library ({}/{} Books) ", filtered.len(), books.len())
        } else {
            format!(" Library ({} Books) ", books.len())
        };
        let left_box = Rect::new(
            self.margin,
            self.box_top,
            self.list_w,
            self.list_bottom - self.box_top,
        );
        self.draw_box(buf, stride, left_box, &list_title);

        let avail = self.list_avail_height(search_active);
        let row_x = self.margin + 8;
        let row_w = self.list_w - 16;
        let mut cur_y = self.list_inner_top;
        let mut visible_count = 0usize;

        if filtered.is_empty() {
            let msg = if search_active {
                "No match"
            } else {
                "No books"
            };
            self.font.draw_text(buf, stride, row_x + 8, cur_y, msg, fg);
        } else {
            let start = scroll.min(filtered.len());
            for (vis_offset, &book_idx) in filtered[start..].iter().enumerate() {
                let list_pos = start + vis_offset;
                let book = &books[book_idx];
                let (title_lines, author_line) = self.book_row_lines(book);
                let rh = self.book_row_height(book);
                let draw_h = rh - self.row_gap;

                if visible_count > 0 && (cur_y - self.list_inner_top) + draw_h > avail {
                    break;
                }

                let is_sel = list_pos == selected;
                let row_rect = Rect::new(row_x, cur_y, row_w, draw_h);
                if is_sel {
                    fill_rect(buf, stride, row_rect, fg);
                }
                let row_fg = if is_sel { bg } else { fg };

                let is_remote_only = book.remote.is_some();
                let text_x = row_x + Self::LIST_TEXT_INSET;
                let title_adv = self.list_title_advance();
                let mut ty = cur_y + 4;
                for (li, line) in title_lines.iter().enumerate() {
                    if li == 0 && is_remote_only {
                        let icon_s = self.remote_icon.to_string();
                        self.font
                            .draw_text(buf, stride, row_x + 6, ty, &icon_s, row_fg);
                    }
                    self.font
                        .draw_text_spaced(buf, stride, text_x, ty, line, row_fg, title_adv);
                    ty += self.line_h;
                }
                if let Some(ref author) = author_line {
                    self.font_small
                        .draw_text(buf, stride, text_x, ty, author, row_fg);
                    ty += self.font_small.line_h;
                }

                if is_remote_only {
                    let sz_mb = book
                        .remote
                        .as_ref()
                        .map(|r| r.size as f64 / (1024.0 * 1024.0))
                        .unwrap_or(0.0);
                    let meta = format!("{} {:.1} MB", book.format.to_uppercase(), sz_mb);
                    self.font.draw_text(buf, stride, text_x, ty, &meta, row_fg);
                } else {
                    self.draw_progress_bar(buf, stride, text_x, ty, book.percent, row_fg);
                }

                self.row_rects.push((row_rect, list_pos));
                cur_y += rh;
                visible_count += 1;
            }
        }

        if search_active {
            let sb_y = self.list_bottom - self.line_h - 10;
            let sb_rect = Rect::new(row_x, sb_y, row_w, self.line_h + 6);
            self.search_clear_btn = sb_rect;
            fill_rect(buf, stride, Rect::new(row_x, sb_y - 4, row_w, 2), fg);
            let max_q = ((row_w / self.char_w) - 12).max(1) as usize;
            let q_trunc = truncate_text(search, max_q);
            let label = format!(" Search: {} [X]", q_trunc);
            self.font
                .draw_text(buf, stride, row_x + 4, sb_y + 2, &label, fg);
        }

        // Scrollbar strip between left list box and right preview pane
        self.draw_scrollbar(
            buf,
            stride,
            self.scroll_up_btn.x,
            self.box_top,
            self.list_bottom,
            filtered.len(),
            visible_count.max(1),
            scroll,
        );

        // Right Pane: Book Preview box
        let preview_box = Rect::new(
            self.left_w - 8,
            self.box_top,
            self.right_w,
            self.preview_bottom - self.box_top,
        );
        self.draw_box(buf, stride, preview_box, " Book Preview ");

        // Cover frame
        draw_rect(buf, stride, self.cover_box, fg);
        let (cw, ch) = self.cover_size();
        if let Some(raw) = cover {
            if raw.len() == cw * ch {
                let ox = (self.cover_box.x + 10) as usize;
                let oy = (self.cover_box.y + 10) as usize;
                for row in 0..ch {
                    let dst = (oy + row) * stride + ox;
                    let src = row * cw;
                    if dst + cw <= buf.len() {
                        buf[dst..dst + cw].copy_from_slice(&raw[src..src + cw]);
                    }
                }
            } else {
                self.draw_no_cover(buf, stride);
            }
        } else {
            self.draw_no_cover(buf, stride);
        }

        // Selected book metadata inside Book Preview box
        let sel_book = filtered.get(selected).and_then(|&idx| books.get(idx));

        if let Some(book) = sel_book {
            let mx = self.left_w + 8;
            let mut my = self.cover_box.y + self.cover_box.h + 16;
            let meta_max_y = self.open_btn.y - 12;
            let meta_cols = ((self.right_w - 32) / self.char_w).max(1) as usize;
            let val_cols = meta_cols.saturating_sub(10).max(4);
            let preview_inner_right = self.left_w - 8 + self.right_w - 16;

            // Title
            let t_lines = wrap_text(&book.title, val_cols, 3);
            for (i, line) in t_lines.iter().enumerate() {
                if my + self.line_h > meta_max_y {
                    break;
                }
                if i == 0 {
                    self.font.draw_text(buf, stride, mx, my, "Title:", fg);
                }
                self.font
                    .draw_text(buf, stride, mx + 10 * self.char_w, my, line, fg);
                my += self.line_h;
            }

            // Author
            if !book.author.is_empty() && my + self.line_h <= meta_max_y {
                let a_lines = wrap_text(&book.author, val_cols, 2);
                for (i, line) in a_lines.iter().enumerate() {
                    if my + self.line_h > meta_max_y {
                        break;
                    }
                    if i == 0 {
                        self.font.draw_text(buf, stride, mx, my, "Author:", fg);
                    }
                    self.font
                        .draw_text(buf, stride, mx + 10 * self.char_w, my, line, fg);
                    my += self.line_h;
                }
            }

            // Format
            if my + self.line_h <= meta_max_y {
                self.font.draw_text(buf, stride, mx, my, "Format:", fg);
                let fmt_upper = book.format.to_uppercase();
                self.font
                    .draw_text(buf, stride, mx + 10 * self.char_w, my, &fmt_upper, fg);
                my += self.line_h;
            }

            // Size (for remote books)
            if my + self.line_h <= meta_max_y {
                if let Some(ref rem) = book.remote {
                    let sz_mb = rem.size as f64 / (1024.0 * 1024.0);
                    let sz_str = format!("{:.1} MB", sz_mb);
                    self.font.draw_text(buf, stride, mx, my, "Size:", fg);
                    self.font
                        .draw_text(buf, stride, mx + 10 * self.char_w, my, &sz_str, fg);
                    my += self.line_h;
                }
            }

            // Progress (wrap gauge to next line if inline would overflow Book Preview box)
            if my + self.line_h <= meta_max_y {
                self.font.draw_text(buf, stride, mx, my, "Progress:", fg);
                let bar_x_inline = mx + 10 * self.char_w;
                if bar_x_inline + self.progress_bar_width() <= preview_inner_right {
                    self.draw_progress_bar(buf, stride, bar_x_inline, my, book.percent, fg);
                } else if my + 2 * self.line_h <= meta_max_y {
                    self.draw_progress_bar(buf, stride, mx, my + self.line_h, book.percent, fg);
                }
            }

            // Primary Open / Download button (`0x284ec8`)
            self.draw_open_button(buf, stride, book, dl_status);
        } else {
            draw_rect(buf, stride, self.open_btn, fg);
        }

        // Right Bottom: Actions box + 3 buttons (`Sync`, `Search`, `Menu`)
        self.draw_box(buf, stride, self.actions_box, " Actions ");
        self.draw_button(buf, stride, self.sync_btn, "Sync", false);
        self.draw_button(buf, stride, self.search_btn, "Search", false);
        self.draw_button(buf, stride, self.menu_btn, "Menu", false);
    }

    fn draw_no_cover(&mut self, buf: &mut [u8], stride: usize) {
        let fg = self.fg();
        let label = "no cover";
        let tw = label.chars().count() as i32 * self.char_w;
        let tx = self.cover_box.x + (self.cover_box.w - tw) / 2;
        let ty = self.cover_box.y + (self.cover_box.h - self.line_h) / 2;
        self.font.draw_text(buf, stride, tx, ty, label, fg);
    }

    fn draw_open_button(
        &mut self,
        buf: &mut [u8],
        stride: usize,
        book: &Book,
        dl_status: Option<u8>,
    ) {
        let (bg, fg) = (self.bg(), self.fg());
        fill_rect(buf, stride, self.open_btn, bg);
        draw_rect(buf, stride, self.open_btn, fg);

        if let Some(pct) = dl_status {
            let pct = pct.min(100);
            let bar_x = self.open_btn.x + 14;
            let bar_w = (self.open_btn.w - 5 * self.char_w - 28).max(40);
            let bar_h = self.line_h - 4;
            let bar_y = self.open_btn.y + (self.open_btn.h - bar_h) / 2;
            draw_rect(buf, stride, Rect::new(bar_x, bar_y, bar_w, bar_h), fg);
            let fill_w = ((bar_w - 8) * pct as i32) / 100;
            if fill_w > 0 {
                fill_rect(
                    buf,
                    stride,
                    Rect::new(bar_x + 4, bar_y + 4, fill_w, bar_h - 8),
                    fg,
                );
            }
            let txt = format!("{:>3}%", pct);
            let tx = bar_x + bar_w + 10;
            let ty = self.open_btn.y + (self.open_btn.h - self.line_h) / 2;
            self.font.draw_text(buf, stride, tx, ty, &txt, fg);
        } else {
            let label = if book.remote.is_some() {
                "Download"
            } else {
                "Open"
            };
            let tw = label.chars().count() as i32 * self.char_w;
            let tx = self.open_btn.x + (self.open_btn.w - tw) / 2;
            let ty = self.open_btn.y + (self.open_btn.h - self.line_h) / 2;
            self.font.draw_text(buf, stride, tx, ty, label, fg);
        }
    }

    pub fn hit_library(&self, x: i32, y: i32) -> LibraryAction {
        if self.quit_btn.contains(x, y) {
            return LibraryAction::Quit;
        }
        if self.open_btn.contains(x, y) || self.cover_box.contains(x, y) {
            return LibraryAction::Open;
        }
        if self.sync_btn.contains(x, y) {
            return LibraryAction::Sync;
        }
        if self.search_btn.contains(x, y) {
            return LibraryAction::Search;
        }
        if self.menu_btn.contains(x, y) {
            return LibraryAction::Menu;
        }
        if self.scroll_up_btn.contains(x, y) {
            return LibraryAction::ScrollUp;
        }
        if self.scroll_dn_btn.contains(x, y) {
            return LibraryAction::ScrollDown;
        }
        if self.search_clear_btn.contains(x, y) {
            return LibraryAction::ClearSearch;
        }
        for &(r, idx) in &self.row_rects {
            if r.contains(x, y) {
                return LibraryAction::Select(idx);
            }
        }
        LibraryAction::None
    }

    /// Computes hitboxes for the Library Menu / Settings screen (`1072x1448`, zero overlaps).
    pub fn menu_layout(&self) -> MenuLayout {
        let box_x = 24;
        let box_w = self.width - 48; // 1024
        let btn_x = box_x + 16; // 40
        let btn_w = box_w - 32; // 992
        let btn_h = 92;
        let half_w = (btn_w - 16) / 2; // 488

        // Section 1: BookOrbit (`y = 84..232`)
        let auto_dl_row = Rect::new(btn_x, 118, btn_w, btn_h);
        // Section 2: Appearance (`y = 256..516`)
        let dark_mode_row = Rect::new(btn_x, 290, btn_w, btn_h);
        let lum_dec_btn = Rect::new(btn_x, 398, half_w, btn_h);
        let lum_inc_btn = Rect::new(btn_x + half_w + 16, 398, btn_w - half_w - 16, btn_h);
        // Section 3: Network & Time (`y = 540..800`)
        let wifi_toggle_btn = Rect::new(btn_x, 574, half_w, btn_h);
        let wifi_networks_btn = Rect::new(btn_x + half_w + 16, 574, btn_w - half_w - 16, btn_h);
        let step_w = 120;
        let tz_dec_btn = Rect::new(btn_x, 682, step_w, btn_h);
        let tz_reset_btn = Rect::new(btn_x + step_w + 16, 682, btn_w - 2 * (step_w + 16), btn_h);
        let tz_inc_btn = Rect::new(btn_x + btn_w - step_w, 682, step_w, btn_h);
        // Section 4: System / OTA Update (`y = 824..972`)
        let update_btn = Rect::new(btn_x, 858, btn_w, btn_h);
        // Section 5: Beta / Surprise (`y = 996..1144`)
        let surprise_btn = Rect::new(btn_x, 1030, btn_w, btn_h);
        // Bottom Back button (`y = 1332..1424`)
        let back_btn = Rect::new(box_x, self.height - 116, box_w, btn_h);

        MenuLayout {
            auto_dl_row,
            dark_mode_row,
            lum_dec_btn,
            lum_inc_btn,
            wifi_toggle_btn,
            wifi_networks_btn,
            tz_dec_btn,
            tz_reset_btn,
            tz_inc_btn,
            update_btn,
            surprise_btn,
            back_btn,
        }
    }

    /// Draws a simple double-ruled modal header bar (`" Menu "`, `" Wi-Fi "`, etc.) + battery + `[X]`.
    fn draw_subscreen_header(
        &mut self,
        buf: &mut [u8],
        stride: usize,
        title: &str,
        status: &SysStatus,
    ) {
        let (bg, fg) = (self.bg(), self.fg());
        let cy = self.top_h / 2;
        fill_rect(buf, stride, Rect::new(0, cy - 3, self.width, 2), fg);
        fill_rect(buf, stride, Rect::new(0, cy + 1, self.width, 2), fg);

        let ty = (self.top_h - self.line_h) / 2;
        let tw = title.chars().count() as i32 * self.char_w;
        fill_rect(buf, stride, Rect::new(16, ty, tw + 16, self.line_h), bg);
        self.font.draw_text(buf, stride, 24, ty, title, fg);

        // Right-aligned [X]
        let quit_txt = "[X]";
        let qw = quit_txt.chars().count() as i32 * self.char_w;
        let qx = self.width - qw - 24;
        fill_rect(buf, stride, Rect::new(qx - 8, ty, qw + 16, self.line_h), bg);
        self.font.draw_text(buf, stride, qx, ty, quit_txt, fg);

        // Battery icon to the left of [X]
        let batt_w = (7 * self.char_w) / 2;
        let batt_h = (8 * self.line_h) / 10;
        let bx = qx - batt_w - 36;
        fill_rect(
            buf,
            stride,
            Rect::new(bx - 8, ty, batt_w + 21, self.line_h),
            bg,
        );
        draw_battery(
            buf,
            stride,
            &mut self.font_small,
            bx,
            cy,
            batt_w,
            batt_h,
            status.battery,
            bg,
            fg,
        );

        // Clock pill to the left of battery
        let cw = status.time.chars().count() as i32 * self.char_w;
        let cx = bx - cw - 36;
        if cx > 36 + tw {
            fill_rect(buf, stride, Rect::new(cx - 8, ty, cw + 16, self.line_h), bg);
            self.font.draw_text(buf, stride, cx, ty, &status.time, fg);
        }
    }

    /// Renders the Settings / Menu screen with BookOrbit, Appearance, Network & Time, System OTA, and Beta sections.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_menu(
        &mut self,
        buf: &mut [u8],
        stride: usize,
        auto_download: bool,
        dark_mode: bool,
        frontlight: Option<(i32, i32)>,
        wifi_enabled: bool,
        tz_offset: Option<i32>,
        status: &SysStatus,
    ) -> MenuLayout {
        self.dark_mode = dark_mode;
        let (bg, fg) = (self.bg(), self.fg());
        buf.fill(bg);
        self.draw_subscreen_header(buf, stride, " Menu ", status);

        let layout = self.menu_layout();
        let box_x = 24;
        let box_w = self.width - 48;

        // Section 1: BookOrbit (`y = 84..232`)
        let bo_box = Rect::new(box_x, 84, box_w, 148);
        self.draw_box(buf, stride, bo_box, " BookOrbit ");
        draw_rect(buf, stride, layout.auto_dl_row, fg);

        let toggle_str = if auto_download { "[ON]" } else { "[OFF]" };
        let toggle_w = toggle_str.chars().count() as i32 * self.char_w;
        let toggle_x = layout.auto_dl_row.x + layout.auto_dl_row.w - toggle_w - 20;
        let toggle_y = layout.auto_dl_row.y + (layout.auto_dl_row.h - self.line_h) / 2;
        self.font
            .draw_text(buf, stride, toggle_x, toggle_y, toggle_str, fg);

        let label_max_cols = ((toggle_x - layout.auto_dl_row.x - 32) / self.char_w).max(8) as usize;
        let dl_lines = wrap_text(
            "Automatically download newly added books",
            label_max_cols,
            2,
        );
        let block_h = dl_lines.len() as i32 * self.line_h;
        let mut ly = layout.auto_dl_row.y + (layout.auto_dl_row.h - block_h) / 2;
        for line in &dl_lines {
            self.font
                .draw_text(buf, stride, layout.auto_dl_row.x + 20, ly, line, fg);
            ly += self.line_h;
        }

        // Section 2: Appearance (`y = 256..516`)
        let app_box = Rect::new(box_x, 256, box_w, 260);
        let app_title = match frontlight {
            Some((cur, max)) => format!(" Appearance (Lum {}/{}) ", cur, max),
            None => " Appearance ".to_string(),
        };
        self.draw_box(buf, stride, app_box, &app_title);
        draw_rect(buf, stride, layout.dark_mode_row, fg);
        let dm_toggle = if dark_mode { "[ON]" } else { "[OFF]" };
        let dm_tw = dm_toggle.chars().count() as i32 * self.char_w;
        let dm_tx = layout.dark_mode_row.x + layout.dark_mode_row.w - dm_tw - 20;
        let dm_y = layout.dark_mode_row.y + (layout.dark_mode_row.h - self.line_h) / 2;
        self.font
            .draw_text(buf, stride, dm_tx, dm_y, dm_toggle, fg);
        self.font.draw_text(
            buf,
            stride,
            layout.dark_mode_row.x + 20,
            dm_y,
            "Dark mode",
            fg,
        );
        self.draw_button(buf, stride, layout.lum_dec_btn, "Lum-", false);
        self.draw_button(buf, stride, layout.lum_inc_btn, "Lum+", false);

        // Section 3: Network & Time (`y = 540..800`)
        let nt_box = Rect::new(box_x, 540, box_w, 260);
        self.draw_box(buf, stride, nt_box, " Network & Time ");

        // Row 1: Wi-Fi toggle + Networks >
        draw_rect(buf, stride, layout.wifi_toggle_btn, fg);
        let wt_y = layout.wifi_toggle_btn.y + (layout.wifi_toggle_btn.h - self.line_h) / 2;
        self.font.draw_text(
            buf,
            stride,
            layout.wifi_toggle_btn.x + 20,
            wt_y,
            "Wi-Fi",
            fg,
        );
        let wf_state = if wifi_enabled { "[ON]" } else { "[OFF]" };
        let wf_sw = wf_state.chars().count() as i32 * self.char_w;
        self.font.draw_text(
            buf,
            stride,
            layout.wifi_toggle_btn.x + layout.wifi_toggle_btn.w - wf_sw - 20,
            wt_y,
            wf_state,
            fg,
        );

        draw_rect(buf, stride, layout.wifi_networks_btn, fg);
        let wn_y = layout.wifi_networks_btn.y + (layout.wifi_networks_btn.h - self.line_h) / 2;
        self.font.draw_text(
            buf,
            stride,
            layout.wifi_networks_btn.x + 20,
            wn_y,
            "Networks",
            fg,
        );
        self.font.draw_text(
            buf,
            stride,
            layout.wifi_networks_btn.x + layout.wifi_networks_btn.w - self.char_w - 20,
            wn_y,
            ">",
            fg,
        );

        // Row 2: Timezone [-]  [Timezone: Auto / UTC+1]  [+]
        self.draw_button(buf, stride, layout.tz_dec_btn, "[-]", false);
        let tz_label = format!("Timezone: {}", format_tz_offset(tz_offset));
        self.draw_button(buf, stride, layout.tz_reset_btn, &tz_label, false);
        self.draw_button(buf, stride, layout.tz_inc_btn, "[+]", false);

        // Section 4: System (OTA Update button, `y = 824..972`)
        let sys_box = Rect::new(box_x, 824, box_w, 148);
        self.draw_box(buf, stride, sys_box, " System ");
        draw_rect(buf, stride, layout.update_btn, fg);
        let uy = layout.update_btn.y + (layout.update_btn.h - self.line_h) / 2;
        self.font.draw_text(
            buf,
            stride,
            layout.update_btn.x + 20,
            uy,
            "Update GeOS",
            fg,
        );
        let ver_badge = format!("v{} >", env!("CARGO_PKG_VERSION"));
        let vw = ver_badge.chars().count() as i32 * self.char_w;
        self.font.draw_text(
            buf,
            stride,
            layout.update_btn.x + layout.update_btn.w - vw - 20,
            uy,
            &ver_badge,
            fg,
        );

        // Section 5: Beta (Anki flashcard launcher, `y = 996..1144`)
        let beta_box = Rect::new(box_x, 996, box_w, 148);
        self.draw_box(buf, stride, beta_box, " Beta ");
        draw_rect(buf, stride, layout.surprise_btn, fg);
        let sy = layout.surprise_btn.y + (layout.surprise_btn.h - self.line_h) / 2;
        self.font.draw_text(
            buf,
            stride,
            layout.surprise_btn.x + 20,
            sy,
            "Open surprise",
            fg,
        );
        self.font.draw_text(
            buf,
            stride,
            layout.surprise_btn.x + layout.surprise_btn.w - self.char_w - 20,
            sy,
            ">",
            fg,
        );

        // Bottom Back button
        self.draw_button(buf, stride, layout.back_btn, "Back", false);

        layout
    }

    pub fn hit_menu(&self, layout: &MenuLayout, x: i32, y: i32) -> MenuAction {
        if self.quit_btn.contains(x, y) {
            return MenuAction::Quit;
        }
        if layout.auto_dl_row.contains(x, y) {
            return MenuAction::ToggleAutoDownload;
        }
        if layout.dark_mode_row.contains(x, y) {
            return MenuAction::ToggleDarkMode;
        }
        if layout.lum_dec_btn.contains(x, y) {
            return MenuAction::LumDec;
        }
        if layout.lum_inc_btn.contains(x, y) {
            return MenuAction::LumInc;
        }
        if layout.wifi_toggle_btn.contains(x, y) {
            return MenuAction::ToggleWifi;
        }
        if layout.wifi_networks_btn.contains(x, y) {
            return MenuAction::OpenWifi;
        }
        if layout.tz_dec_btn.contains(x, y) {
            return MenuAction::TzDec;
        }
        if layout.tz_reset_btn.contains(x, y) {
            return MenuAction::TzReset;
        }
        if layout.tz_inc_btn.contains(x, y) {
            return MenuAction::TzInc;
        }
        if layout.update_btn.contains(x, y) {
            return MenuAction::CheckUpdate;
        }
        if layout.surprise_btn.contains(x, y) {
            return MenuAction::OpenSurprise;
        }
        if layout.back_btn.contains(x, y) {
            return MenuAction::Back;
        }
        MenuAction::None
    }

    /// Renders the Wi-Fi Networks management screen (`1072x1448`).
    pub fn draw_wifi_screen(
        &mut self,
        buf: &mut [u8],
        stride: usize,
        wifi_status: &WifiStatus,
        networks: &[WifiNetwork],
        scroll: usize,
        status: &SysStatus,
    ) -> WifiLayout {
        let (bg, fg) = (self.bg(), self.fg());
        buf.fill(bg);
        self.draw_subscreen_header(buf, stride, " Wi-Fi ", status);

        let box_x = 24;
        let box_w = self.width - 48; // 1024

        // Status box (`y = 84..192`)
        let status_box = Rect::new(box_x, 84, box_w, 108);
        self.draw_box(buf, stride, status_box, " Status ");
        let status_line = if !wifi_status.enabled {
            String::from("Off")
        } else if wifi_status.connected {
            let ssid = wifi_status.ssid.as_deref().unwrap_or("Unknown");
            match wifi_status.ip.as_deref() {
                Some(ip) if !ip.is_empty() => format!("Connected: {} ({})", ssid, ip),
                _ => format!("Connected: {}", ssid),
            }
        } else {
            String::from("Not connected")
        };
        let max_status_cols = ((box_w - 40) / self.char_w).max(8) as usize;
        let status_trunc = truncate_text(&status_line, max_status_cols);
        self.font
            .draw_text(buf, stride, box_x + 20, 122, &status_trunc, fg);

        // Action row (`y = 212..304`, `h = 92`)
        let half_w = (box_w - 16) / 2; // 504
        let toggle_btn = Rect::new(box_x, 212, half_w, 92);
        let scan_btn = Rect::new(box_x + half_w + 16, 212, box_w - half_w - 16, 92);
        let toggle_lbl = if wifi_status.enabled {
            "Wi-Fi [ON]"
        } else {
            "Wi-Fi [OFF]"
        };
        self.draw_button(buf, stride, toggle_btn, toggle_lbl, false);
        self.draw_button(buf, stride, scan_btn, "Scan", false);

        // Networks box (`y = 336..1312`, `h = 976`)
        let net_box = Rect::new(box_x, 336, box_w, 976);
        let net_title = if networks.is_empty() {
            String::from(" Networks ")
        } else {
            format!(" Networks ({}) ", networks.len())
        };
        self.draw_box(buf, stride, net_box, &net_title);

        let needs_scroll = networks.len() > WIFI_VISIBLE_ROWS;
        let scroll_x = box_x + box_w - 48; // 1000
        let scroll_up_btn = if needs_scroll {
            Rect::new(scroll_x, 368, 36, 72)
        } else {
            Rect::default()
        };
        let scroll_dn_btn = if needs_scroll {
            Rect::new(scroll_x, 1224, 36, 72)
        } else {
            Rect::default()
        };

        let row_x = box_x + 16; // 40
        let row_w = if needs_scroll {
            box_w - 76 // 948
        } else {
            box_w - 32 // 992
        };
        let row_h = 104;
        let row_gap = 10;
        let mut row_rects = Vec::new();

        if !wifi_status.enabled {
            self.font
                .draw_text(buf, stride, row_x + 12, 390, "Wi-Fi is turned off", fg);
        } else if networks.is_empty() {
            self.font.draw_text(
                buf,
                stride,
                row_x + 12,
                390,
                "No networks found - tap Scan",
                fg,
            );
        } else {
            let start = scroll.min(networks.len().saturating_sub(1));
            let end = (start + WIFI_VISIBLE_ROWS).min(networks.len());
            let mut cur_y = 374;

            for (offset, net) in networks[start..end].iter().enumerate() {
                let net_idx = start + offset;
                let r = Rect::new(row_x, cur_y, row_w, row_h);
                let (row_bg, row_fg) = if net.active { (fg, bg) } else { (bg, fg) };
                fill_rect(buf, stride, r, row_bg);
                draw_rect(buf, stride, r, fg);

                // Signal bars (1..=4 vertical bars on left)
                let bars = crate::wifi::signal_bars(net.rssi) as i32;
                let bar_base_x = r.x + 16;
                let bar_bottom = r.y + (r.h + 32) / 2;
                for b in 0..4 {
                    let bh = (b + 1) * 8;
                    let bx = bar_base_x + b * 9;
                    let br = Rect::new(bx, bar_bottom - bh, 6, bh);
                    if b < bars {
                        fill_rect(buf, stride, br, row_fg);
                    } else {
                        draw_rect(buf, stride, br, row_fg);
                    }
                }

                // Right-side tags: [Lock]/[Open] + [Saved]/[*]
                let sec_tag = if net.secured { "[Lock]" } else { "[Open]" };
                let state_tag = if net.active {
                    " [*]"
                } else if net.saved_id.is_some() {
                    " [Saved]"
                } else {
                    ""
                };
                let right_badge = format!("{}{}", sec_tag, state_tag);
                let badge_w = right_badge.chars().count() as i32 * self.char_w;
                let badge_x = r.x + r.w - badge_w - 16;
                let text_y = r.y + (r.h - self.line_h) / 2;
                self.font
                    .draw_text(buf, stride, badge_x, text_y, &right_badge, row_fg);

                // SSID between signal bars and right badges
                let ssid_x = bar_base_x + 44;
                let ssid_max_cols = ((badge_x - ssid_x - 16) / self.char_w).max(4) as usize;
                let ssid_txt = truncate_text(&net.ssid, ssid_max_cols);
                self.font
                    .draw_text(buf, stride, ssid_x, text_y, &ssid_txt, row_fg);

                row_rects.push((r, net_idx));
                cur_y += row_h + row_gap;
            }
        }

        if needs_scroll {
            self.draw_scrollbar(
                buf,
                stride,
                scroll_x,
                368,
                1296,
                networks.len(),
                WIFI_VISIBLE_ROWS,
                scroll,
            );
        }

        let back_btn = Rect::new(box_x, self.height - 116, box_w, 92);
        self.draw_button(buf, stride, back_btn, "Back", false);

        WifiLayout {
            toggle_btn,
            scan_btn,
            scroll_up_btn,
            scroll_dn_btn,
            row_rects,
            back_btn,
        }
    }

    pub fn hit_wifi_screen(&self, layout: &WifiLayout, x: i32, y: i32) -> WifiAction {
        if self.quit_btn.contains(x, y) {
            return WifiAction::Quit;
        }
        if layout.toggle_btn.contains(x, y) {
            return WifiAction::ToggleWifi;
        }
        if layout.scan_btn.contains(x, y) {
            return WifiAction::Scan;
        }
        if layout.scroll_up_btn.contains(x, y) {
            return WifiAction::ScrollUp;
        }
        if layout.scroll_dn_btn.contains(x, y) {
            return WifiAction::ScrollDown;
        }
        if layout.back_btn.contains(x, y) {
            return WifiAction::Back;
        }
        for &(r, idx) in &layout.row_rects {
            if r.contains(x, y) {
                return WifiAction::Select(idx);
            }
        }
        WifiAction::None
    }

    /// Renders the on-screen QWERTY search keyboard modal (`0x278d08..0x279ec0`).
    pub fn draw_keyboard(&mut self, buf: &mut [u8], stride: usize, query: &str) -> KeyboardLayout {
        self.draw_keyboard_modal(buf, stride, "Search", query, KeyboardMode::Lower, false)
    }

    /// Renders a full keyboard modal supporting Lowercase, UPPERCASE, and Symbols + optional masking.
    pub fn draw_keyboard_modal(
        &mut self,
        buf: &mut [u8],
        stride: usize,
        title: &str,
        text: &str,
        mode: KeyboardMode,
        mask: bool,
    ) -> KeyboardLayout {
        let (bg, fg) = (self.bg(), self.fg());
        let panel_w = self.width - 16; // 1056
        let panel_h = self.line_h * 2 + 560; // 640
        let panel_x = 8;
        let panel_y = (self.height - panel_h) / 2;
        let panel = Rect::new(panel_x, panel_y, panel_w, panel_h);

        fill_rect(buf, stride, panel, bg);
        draw_rect(buf, stride, panel, fg);
        draw_rect(
            buf,
            stride,
            Rect::new(panel_x + 6, panel_y + 6, panel_w - 12, panel_h - 12),
            fg,
        );

        // Title + Input line
        let title_y = panel_y + 24;
        let max_t = ((panel_w - 56) / self.char_w).max(4) as usize;
        let title_trunc = truncate_text(title, max_t);
        self.font
            .draw_text(buf, stride, 36, title_y, &title_trunc, fg);

        let input_y = title_y + self.line_h + 10;
        let input_rect = Rect::new(36, input_y, panel_w - 56, self.line_h + 16);
        draw_rect(buf, stride, input_rect, fg);
        let max_q = ((input_rect.w - 24) / self.char_w).max(1) as usize;
        let visible_text = if mask {
            let n = text.chars().count();
            let capped = n.min(max_q.saturating_sub(1));
            format!("{}_", "*".repeat(capped))
        } else {
            let chars: Vec<char> = text.chars().collect();
            let cap = max_q.saturating_sub(1);
            let tail: String = if chars.len() > cap {
                chars[chars.len() - cap..].iter().collect()
            } else {
                text.to_string()
            };
            format!("{}_", tail)
        };
        self.font.draw_text(
            buf,
            stride,
            input_rect.x + 12,
            input_rect.y + 8,
            &visible_text,
            fg,
        );

        // 4 key rows: key size 94x90, stride 100
        let rows: [&str; 4] = match mode {
            KeyboardMode::Lower => ["1234567890", "qwertyuiop", "asdfghjkl", "zxcvbnm"],
            KeyboardMode::Upper => ["1234567890", "QWERTYUIOP", "ASDFGHJKL", "ZXCVBNM"],
            KeyboardMode::Symbols => [
                "!@#$%^&*()",
                "-_=+[]{}|;",
                ":'\",.<>/?",
                "`~\\0123",
            ],
        };
        let key_w = 94;
        let key_h = 90;
        let key_step_x = 100;
        let key_step_y = 98;
        let mut keys = Vec::new();
        let start_y = input_rect.y + input_rect.h + 18;

        for (ri, row_str) in rows.iter().enumerate() {
            let count = row_str.chars().count() as i32;
            let row_total_w = (count - 1) * key_step_x + key_w;
            let rx0 = panel_x + (panel_w - row_total_w) / 2;
            let ry = start_y + ri as i32 * key_step_y;
            for (ci, ch) in row_str.chars().enumerate() {
                let kr = Rect::new(rx0 + ci as i32 * key_step_x, ry, key_w, key_h);
                draw_rect(buf, stride, kr, fg);
                let mut sbuf = [0u8; 4];
                let s = ch.encode_utf8(&mut sbuf);
                let tx = kr.x + (kr.w - self.char_w) / 2;
                let ty = kr.y + (kr.h - self.line_h) / 2;
                self.font.draw_text(buf, stride, tx, ty, s, fg);
                keys.push((kr, ch));
            }
        }

        // Shift and Symbols buttons flanking Row 3 (which has 7 keys centered at x=189..883)
        let row3_y = start_y + 3 * key_step_y;
        let shift_btn = Rect::new(36, row3_y, 140, key_h);
        let sym_btn = Rect::new(panel_x + panel_w - 28 - 140, row3_y, 140, key_h);
        let (shift_lbl, shift_inv) = match mode {
            KeyboardMode::Lower => ("ABC", false),
            KeyboardMode::Upper => ("ABC", true),
            KeyboardMode::Symbols => ("abc", false),
        };
        let (sym_lbl, sym_inv) = match mode {
            KeyboardMode::Symbols => ("abc", true),
            _ => ("!@#", false),
        };
        self.draw_button(buf, stride, shift_btn, shift_lbl, shift_inv);
        self.draw_button(buf, stride, sym_btn, sym_lbl, sym_inv);

        // Bottom control row: Del, Space, Clear, Cancel, OK
        let by = start_y + 4 * key_step_y;
        let bh = 90;
        let gap = 10;
        let bx0 = 36;
        let bw_total = panel_w - 56; // 1000
        let w_del = 150;
        let w_space = 270;
        let w_clear = 180;
        let w_cancel = 200;
        let w_ok = bw_total - (w_del + w_space + w_clear + w_cancel + 4 * gap);

        let del_btn = Rect::new(bx0, by, w_del, bh);
        let space_btn = Rect::new(del_btn.x + del_btn.w + gap, by, w_space, bh);
        let clear_btn = Rect::new(space_btn.x + space_btn.w + gap, by, w_clear, bh);
        let cancel_btn = Rect::new(clear_btn.x + clear_btn.w + gap, by, w_cancel, bh);
        let ok_btn = Rect::new(cancel_btn.x + cancel_btn.w + gap, by, w_ok, bh);

        self.draw_button(buf, stride, del_btn, "Del", false);
        self.draw_button(buf, stride, space_btn, "Space", false);
        self.draw_button(buf, stride, clear_btn, "Clear", false);
        self.draw_button(buf, stride, cancel_btn, "Cancel", false);
        self.draw_button(buf, stride, ok_btn, "OK", false);

        KeyboardLayout {
            panel,
            keys,
            shift_btn,
            sym_btn,
            del_btn,
            space_btn,
            clear_btn,
            cancel_btn,
            ok_btn,
        }
    }

    pub fn hit_keyboard(&self, layout: &KeyboardLayout, x: i32, y: i32) -> KeyAction {
        for &(r, ch) in &layout.keys {
            if r.contains(x, y) {
                return KeyAction::Char(ch);
            }
        }
        if layout.shift_btn.contains(x, y) {
            return KeyAction::ToggleShift;
        }
        if layout.sym_btn.contains(x, y) {
            return KeyAction::ToggleSymbols;
        }
        if layout.del_btn.contains(x, y) {
            return KeyAction::Del;
        }
        if layout.space_btn.contains(x, y) {
            return KeyAction::Space;
        }
        if layout.clear_btn.contains(x, y) {
            return KeyAction::Clear;
        }
        if layout.cancel_btn.contains(x, y) {
            return KeyAction::Cancel;
        }
        if layout.ok_btn.contains(x, y) {
            return KeyAction::Ok;
        }
        KeyAction::None
    }

    /// Renders a centered double-bordered modal toast message (`0x2974c4`).
    pub fn draw_toast(&mut self, buf: &mut [u8], stride: usize, msg: &str) -> Rect {
        let (bg, fg) = (self.bg(), self.fg());
        let lines = wrap_text(msg, 28, 2);
        let box_w = 28 * self.char_w + 56;
        let box_h = (lines.len().max(1) as i32) * self.line_h + 56;
        let bx = (self.width - box_w) / 2;
        let by = (self.height - box_h) / 2;
        let r = Rect::new(bx, by, box_w, box_h);

        fill_rect(buf, stride, r, bg);
        draw_rect(buf, stride, r, fg);
        draw_rect(
            buf,
            stride,
            Rect::new(bx + 6, by + 6, box_w - 12, box_h - 12),
            fg,
        );

        let mut ty = by + 28;
        for line in &lines {
            let tw = line.chars().count() as i32 * self.char_w;
            let tx = bx + (box_w - tw) / 2;
            self.font.draw_text(buf, stride, tx, ty, line, fg);
            ty += self.line_h;
        }
        r
    }

    /// Renders a clean full-screen sleep fallback card when no book cover image is available.
    pub fn draw_sleep_fallback(
        &mut self,
        buf: &mut [u8],
        stride: usize,
        title: &str,
        author: &str,
    ) {
        let (bg, fg) = (self.bg(), self.fg());
        buf.fill(bg);
        let pad = 64;
        let outer = Rect::new(pad, pad, self.width - 2 * pad, self.height - 2 * pad);
        draw_rect(buf, stride, outer, fg);
        draw_rect(
            buf,
            stride,
            Rect::new(
                outer.x + 8,
                outer.y + 8,
                outer.w - 16,
                outer.h - 16,
            ),
            fg,
        );

        let title_cols = ((outer.w - 96) / self.font_big.char_w.max(1)).max(6) as usize;
        let title_lines = if title.is_empty() {
            vec!["GeOS".to_string()]
        } else {
            wrap_text(title, title_cols, 5)
        };
        let author_cols = ((outer.w - 96) / self.char_w.max(1)).max(8) as usize;
        let author_lines = if author.is_empty() {
            Vec::new()
        } else {
            wrap_text(author, author_cols, 2)
        };

        let block_h = title_lines.len() as i32 * self.font_big.line_h
            + if author_lines.is_empty() {
                0
            } else {
                24 + author_lines.len() as i32 * self.line_h
            };
        let mut y = outer.y + (outer.h - block_h) / 2;

        for line in &title_lines {
            let tw = line.chars().count() as i32 * self.font_big.char_w;
            let tx = outer.x + (outer.w - tw) / 2;
            self.font_big.draw_text(buf, stride, tx, y, line, fg);
            y += self.font_big.line_h;
        }
        if !author_lines.is_empty() {
            y += 24;
            for line in &author_lines {
                let tw = line.chars().count() as i32 * self.char_w;
                let tx = outer.x + (outer.w - tw) / 2;
                self.font.draw_text(buf, stride, tx, y, line, fg);
                y += self.line_h;
            }
        }

        let badge = "Sleeping";
        let bw = badge.chars().count() as i32 * self.char_w;
        let bx = outer.x + (outer.w - bw) / 2;
        let by = outer.y + outer.h - self.line_h - 48;
        self.font.draw_text(buf, stride, bx, by, badge, fg);
    }
}

pub struct ReaderUi {
    pub font: Font,
    pub font_small: Font,
    pub width: i32,
    pub height: i32,
    pub bar_h: i32,
    pub page_h: i32,
    pub menu_y0: i32,
    pub menu_y1: i32,
    pub btn_close: Rect,
    pub btn_night: Rect,
    pub btn_font_dec: Rect,
    pub btn_font_inc: Rect,
    pub btn_lum_dec: Rect,
    pub btn_lum_inc: Rect,
    pub btn_jump: Rect,
    pub btn_size_dec: Rect,
    pub btn_size_inc: Rect,
    pub btn_size_ok: Rect,
    pub size_slider_track: Rect,
    pub btn_sync_jump: Rect,
    pub btn_sync_stay: Rect,
}

impl ReaderUi {
    /// Initializes exact reader layout geometry matching `0x2a9b20..0x2a9cf8`.
    pub fn new(width: i32, height: i32) -> Self {
        let font = Font::new(34.0);
        let font_small = Font::new(24.0);

        let line_h = font.line_h; // 40
        let bar_h = line_h + 16; // 56
        let page_h = height - bar_h; // 1392
        let btn_h = (line_h + 12).max(92); // 92

        let y_row1 = bar_h; // 56
        let y_row2 = line_h + btn_h + 24; // 156
        let menu_y0 = bar_h; // 56
        let menu_y1 = line_h + 2 * btn_h + 32; // 256

        // Row 1: 4 buttons (width = (W - 68) / 4 = 251, gap = 12, margin = 16)
        let w4 = (width - 68) / 4; // 251
        let btn_close = Rect::new(16, y_row1, w4, btn_h); // (16, 56, 251, 92)
        let btn_night = Rect::new(28 + w4, y_row1, w4, btn_h); // (279, 56, 251, 92)
        let btn_font_dec = Rect::new(16 + 2 * (w4 + 12), y_row1, w4, btn_h); // (542, 56, 251, 92)
        let btn_font_inc = Rect::new(52 + 3 * w4, y_row1, w4, btn_h); // (805, 56, 251, 92)

        // Row 2: 3 buttons (width = (W - 56) / 3 = 338, gap = 12, margin = 16)
        let w3 = (width - 56) / 3; // 338
        let btn_lum_dec = Rect::new(16, y_row2, w3, btn_h); // (16, 156, 338, 92)
        let btn_lum_inc = Rect::new(28 + w3, y_row2, w3, btn_h); // (366, 156, 338, 92)
        let btn_jump = Rect::new(40 + 2 * w3, y_row2, w3, btn_h); // (716, 156, 338, 92)

        Self {
            font,
            font_small,
            width,
            height,
            bar_h,
            page_h,
            menu_y0,
            menu_y1,
            btn_close,
            btn_night,
            btn_font_dec,
            btn_font_inc,
            btn_lum_dec,
            btn_lum_inc,
            btn_jump,
            btn_size_dec: Rect::default(),
            btn_size_inc: Rect::default(),
            btn_size_ok: Rect::default(),
            size_slider_track: Rect::default(),
            btn_sync_jump: Rect::default(),
            btn_sync_stay: Rect::default(),
        }
    }

    fn colors(night: bool) -> (u8, u8) {
        if night {
            (COLOR_BLACK, COLOR_WHITE)
        } else {
            (COLOR_WHITE, COLOR_BLACK)
        }
    }

    /// Draws the reader top status bar (`0x280080..0x2806bc`):
    /// double horizontal rule, `[HH:MM]` left, `[p. X/Y · N%]` centered, battery icon right.
    pub fn draw_top_bar(
        &mut self,
        buf: &mut [u8],
        stride: usize,
        page: Option<(i32, i32)>,
        pct: u8,
        status: &SysStatus,
        night: bool,
    ) {
        let (bg, fg) = Self::colors(night);
        fill_rect(buf, stride, Rect::new(0, 0, self.width, self.bar_h), bg);

        let cy = self.bar_h / 2;
        fill_rect(buf, stride, Rect::new(0, cy - 3, self.width, 2), fg);
        fill_rect(buf, stride, Rect::new(0, cy + 1, self.width, 2), fg);

        let ty = (self.bar_h - self.font.line_h) / 2;
        let sep = if self.font.has_glyph('\u{00B7}') {
            '\u{00B7}'
        } else {
            '-'
        };

        // Left pill: [HH:MM]
        let left_pill = format!("[{}]", status.time);
        self.draw_pill(buf, stride, 24, ty, &left_pill, bg, fg);

        // Center pill: [p. X/Y · N%] or [p. ?/? · N%]
        let center_pill = match page {
            Some((cur, total)) => format!("[p. {}/{} {} {}%]", cur, total, sep, pct),
            None => format!("[p. ?/? {} {}%]", sep, pct),
        };
        let cw = center_pill.chars().count() as i32 * self.font.char_w;
        let cx = (self.width - cw) / 2;
        self.draw_pill(buf, stride, cx, ty, &center_pill, bg, fg);

        // Right pill: battery icon
        let batt_w = (7 * self.font.char_w) / 2;
        let batt_h = (8 * self.font.line_h) / 10;
        let bx = self.width - batt_w - 29;
        fill_rect(
            buf,
            stride,
            Rect::new(bx - 8, ty, self.width - 16 - (bx - 8), self.font.line_h),
            bg,
        );
        draw_battery(
            buf,
            stride,
            &mut self.font_small,
            bx,
            cy,
            batt_w,
            batt_h,
            status.battery,
            bg,
            fg,
        );
    }

    fn draw_pill(
        &mut self,
        buf: &mut [u8],
        stride: usize,
        x: i32,
        y: i32,
        text: &str,
        bg: u8,
        fg: u8,
    ) {
        let tw = text.chars().count() as i32 * self.font.char_w;
        fill_rect(
            buf,
            stride,
            Rect::new((x - 8).max(0), y, tw + 16, self.font.line_h),
            bg,
        );
        self.font.draw_text(buf, stride, x, y, text, fg);
    }

    /// Draws the 2-row, 7-button reader menu overlay (`0x2af9e4..0x2afe10`).
    pub fn draw_menu(&mut self, buf: &mut [u8], stride: usize, night: bool) {
        let (bg, fg) = Self::colors(night);
        fill_rect(
            buf,
            stride,
            Rect::new(0, self.menu_y0, self.width, self.menu_y1 - self.menu_y0),
            bg,
        );
        // 2px bottom divider line at y = menu_y1 - 4 .. menu_y1 - 2
        fill_rect(
            buf,
            stride,
            Rect::new(0, self.menu_y1 - 4, self.width, 2),
            fg,
        );

        let dark_label = if night { "Light" } else { "Dark" };
        let buttons = [
            (self.btn_close, "Close book"),
            (self.btn_night, dark_label),
            (self.btn_font_dec, "A-"),
            (self.btn_font_inc, "A+"),
            (self.btn_lum_dec, "Lum-"),
            (self.btn_lum_inc, "Lum+"),
            (self.btn_jump, "Jump to"),
        ];

        for (r, label) in buttons {
            draw_rect(buf, stride, r, fg);
            let tw = label.chars().count() as i32 * self.font.char_w;
            let tx = r.x + (r.w - tw) / 2;
            let ty = r.y + (r.h - self.font.line_h) / 2;
            self.font.draw_text(buf, stride, tx, ty, label, fg);
        }
    }

    pub fn hit_menu(&self, x: i32, y: i32) -> ReaderMenuAction {
        if self.btn_close.contains(x, y) {
            return ReaderMenuAction::Library;
        }
        if self.btn_night.contains(x, y) {
            return ReaderMenuAction::ToggleDark;
        }
        if self.btn_font_dec.contains(x, y) {
            return ReaderMenuAction::FontDec;
        }
        if self.btn_font_inc.contains(x, y) {
            return ReaderMenuAction::FontInc;
        }
        if self.btn_lum_dec.contains(x, y) {
            return ReaderMenuAction::LumDec;
        }
        if self.btn_lum_inc.contains(x, y) {
            return ReaderMenuAction::LumInc;
        }
        if self.btn_jump.contains(x, y) {
            return ReaderMenuAction::JumpTo;
        }
        ReaderMenuAction::Dismiss
    }

    /// Maps a tap `(x, y)` on the open book page to Prev / Menu / Next (`0x2ac4e4..0x2ac520`).
    pub fn hit_reader(&self, x: i32, y: i32) -> ReaderAction {
        let top_zone = (self.height * 12) / 100; // 173 at H=1448
        if y < top_zone {
            return ReaderAction::Menu;
        }
        let left_third = self.width / 3; // 357
        let right_third = (2 * self.width) / 3; // 714
        if x < left_third {
            ReaderAction::Prev
        } else if x < right_third {
            ReaderAction::Menu
        } else {
            ReaderAction::Next
        }
    }

    /// Draws the centered text-size slider dialog (`0x273228..0x273b00`).
    pub fn draw_text_size_dialog(
        &mut self,
        buf: &mut [u8],
        stride: usize,
        font_size: f32,
        applying: bool,
        night: bool,
    ) -> Rect {
        let (bg, fg) = Self::colors(night);
        let box_w = self.width - 160; // 912
        let box_h = self.font_small.line_h + 2 * self.font.line_h + 238; // 347
        let bx = 80;
        let by = (self.height - box_h) / 2;
        let dialog = Rect::new(bx, by, box_w, box_h);

        fill_rect(buf, stride, dialog, bg);
        draw_rect(buf, stride, dialog, fg);
        draw_rect(
            buf,
            stride,
            Rect::new(bx + 6, by + 6, box_w - 12, box_h - 12),
            fg,
        );

        let title = if applying {
            format!("Applying {:.0} pt", font_size)
        } else {
            String::from("Text size")
        };
        let title_y = by + 28;
        self.font.draw_text(buf, stride, 108, title_y, &title, fg);

        // Slider track at x = 132..width-132 (width 808)
        let track_x = 132;
        let track_w = self.width - 264;
        let slider_base_y = title_y + 2 * self.font.line_h;
        fill_rect(
            buf,
            stride,
            Rect::new(track_x, slider_base_y + 39, track_w, 2),
            fg,
        );
        self.size_slider_track = Rect::new(track_x - 20, slider_base_y, track_w + 40, 80);

        // Tick marks for 6..=16 pt
        for pt in 6..=16 {
            let frac = (pt as f32 - 6.0) / 10.0;
            let tx = track_x + (frac * track_w as f32).round() as i32;
            fill_rect(
                buf,
                stride,
                Rect::new(tx - 1, slider_base_y + 30, 2, 20),
                fg,
            );
        }

        // Knob for current font_size
        let clamped = font_size.clamp(6.0, 16.0);
        let kx = track_x + (((clamped - 6.0) / 10.0) * track_w as f32).round() as i32;
        fill_rect(
            buf,
            stride,
            Rect::new(kx - 4, slider_base_y + 16, 8, 48),
            fg,
        );

        // Current pt value centered above knob
        let val_str = format!("{:.0} pt", clamped);
        let vw = val_str.chars().count() as i32 * self.font.char_w;
        let vx = (kx - vw / 2).clamp(96, self.width - 96 - vw);
        let vy = title_y + self.font.line_h + 8;
        self.font.draw_text(buf, stride, vx, vy, &val_str, fg);

        // Min "6" and Max "16" labels below slider
        let lbl_y = slider_base_y + 70;
        self.font_small.draw_text(
            buf,
            stride,
            track_x - self.font_small.char_w / 2,
            lbl_y,
            "6",
            fg,
        );
        self.font_small.draw_text(
            buf,
            stride,
            track_x + track_w - self.font_small.char_w,
            lbl_y,
            "16",
            fg,
        );

        // Bottom 3 buttons: A-, A+, OK (hidden while applying)
        let btn_w = (self.width - 248) / 3; // 274
        let btn_h = 92;
        let btn_y = slider_base_y + self.font_small.line_h + 90;
        self.btn_size_dec = Rect::new(108, btn_y, btn_w, btn_h);
        self.btn_size_inc = Rect::new(124 + btn_w, btn_y, btn_w, btn_h);
        self.btn_size_ok = Rect::new(140 + 2 * btn_w, btn_y, btn_w, btn_h);

        if !applying {
            for (r, label) in [
                (self.btn_size_dec, "A-"),
                (self.btn_size_inc, "A+"),
                (self.btn_size_ok, "OK"),
            ] {
                draw_rect(buf, stride, r, fg);
                let tw = label.chars().count() as i32 * self.font.char_w;
                let tx = r.x + (r.w - tw) / 2;
                let ty = r.y + (r.h - self.font.line_h) / 2;
                self.font.draw_text(buf, stride, tx, ty, label, fg);
            }
        }

        dialog
    }

    pub fn hit_text_size(&self, x: i32, y: i32) -> TextSizeAction {
        if self.btn_size_dec.contains(x, y) {
            return TextSizeAction::Dec;
        }
        if self.btn_size_inc.contains(x, y) {
            return TextSizeAction::Inc;
        }
        if self.btn_size_ok.contains(x, y) {
            return TextSizeAction::Ok;
        }
        if self.size_slider_track.contains(x, y) {
            let track_x = 132;
            let track_w = (self.width - 264).max(1);
            let frac = ((x - track_x) as f32 / track_w as f32).clamp(0.0, 1.0);
            let pt = (6.0 + frac * 10.0).round().clamp(6.0, 16.0);
            return TextSizeAction::Set(pt);
        }
        TextSizeAction::None
    }

    /// Draws the BookOrbit newer-position sync dialog (`0x27f89c..0x27fd18`).
    pub fn draw_sync_dialog(
        &mut self,
        buf: &mut [u8],
        stride: usize,
        line1: &str,
        line2: &str,
        night: bool,
    ) -> Rect {
        let (bg, fg) = Self::colors(night);
        let char_w = self.font.char_w;
        let line_h = self.font.line_h;

        let max_cols = ((self.width - 120) / char_w).max(1) as usize;
        let inner_w = max_cols as i32 * char_w;
        let box_w = inner_w + 56;
        let btn_h = line_h + 24; // 64
        let box_h = 3 * line_h + btn_h + 76; // 260
        let bx = (self.width - box_w) / 2;
        let by = (self.height - box_h) / 2;
        let dialog = Rect::new(bx, by, box_w, box_h);

        fill_rect(buf, stride, dialog, bg);
        draw_rect(buf, stride, dialog, fg);
        draw_rect(
            buf,
            stride,
            Rect::new(bx + 6, by + 6, box_w - 12, box_h - 12),
            fg,
        );

        let tx = bx + 28;
        let ty = by + 28;
        let h_txt = truncate_text("BookOrbit has a newer position", max_cols);
        self.font.draw_text(buf, stride, tx, ty, &h_txt, fg);

        let l1 = truncate_text(line1, max_cols);
        self.font.draw_text(buf, stride, tx, ty + line_h, &l1, fg);

        let l2 = truncate_text(line2, max_cols);
        self.font
            .draw_text(buf, stride, tx, ty + 2 * line_h, &l2, fg);

        let btn_y = by + box_h - line_h - 52;
        let btn_w = (inner_w - 16) / 2;
        self.btn_sync_jump = Rect::new(tx, btn_y, btn_w, btn_h);
        self.btn_sync_stay = Rect::new(tx + btn_w + 16, btn_y, btn_w, btn_h);

        for (r, label) in [(self.btn_sync_jump, "Jump"), (self.btn_sync_stay, "Stay")] {
            draw_rect(buf, stride, r, fg);
            let tw = label.chars().count() as i32 * char_w;
            let lx = r.x + (r.w - tw) / 2;
            let ly = r.y + (r.h - line_h) / 2;
            self.font.draw_text(buf, stride, lx, ly, label, fg);
        }

        dialog
    }

    pub fn hit_sync_dialog(&self, x: i32, y: i32) -> SyncDialogAction {
        if self.btn_sync_jump.contains(x, y) {
            return SyncDialogAction::Jump;
        }
        if self.btn_sync_stay.contains(x, y) {
            return SyncDialogAction::Stay;
        }
        SyncDialogAction::None
    }

    /// Draws the bottom Jump-to-Page scrubber bar (`0x2ab0f0..0x2ab420` + `0x27fd6c`).
    pub fn draw_jump_bar(
        &mut self,
        buf: &mut [u8],
        stride: usize,
        prev_page: i32,
        new_page: i32,
        total: i32,
        night: bool,
    ) -> JumpBarLayout {
        let (bg, fg) = Self::colors(night);
        let total = total.max(1);
        let panel_y = self.height - 104 - 2 * self.font.line_h; // 1264
        let panel_h = self.height - panel_y; // 184
        let panel = Rect::new(0, panel_y, self.width, panel_h);

        fill_rect(buf, stride, panel, bg);
        // Double top divider rule
        fill_rect(buf, stride, Rect::new(0, panel_y, self.width, 2), fg);
        fill_rect(buf, stride, Rect::new(0, panel_y + 4, self.width, 2), fg);

        let track = Rect::new(64, panel_y + self.font.line_h + 24, self.width - 128, 24);
        draw_rect(buf, stride, track, fg);

        // Previous page marker (below track)
        let prev_label = format!("prev p. {}", prev_page.clamp(1, total));
        self.draw_jump_marker(buf, stride, track, prev_page, total, &prev_label, false, fg);

        // New target page marker (above track)
        let new_label = format!("new p. {}", new_page.clamp(1, total));
        self.draw_jump_marker(buf, stride, track, new_page, total, &new_label, true, fg);

        JumpBarLayout {
            panel,
            track,
            total,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_jump_marker(
        &mut self,
        buf: &mut [u8],
        stride: usize,
        track: Rect,
        page: i32,
        total: i32,
        label: &str,
        above: bool,
        fg: u8,
    ) {
        let frac = if total > 1 {
            ((page - 1) as f32 / (total - 1) as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let mx = track.x + 4 + (frac * (track.w - 8) as f32).round() as i32;
        fill_rect(
            buf,
            stride,
            Rect::new(mx - 3, track.y - 6, 6, track.h + 12),
            fg,
        );

        let tw = label.chars().count() as i32 * self.font.char_w;
        let lx = (mx - tw / 2).clamp(8, (self.width - tw - 8).max(8));
        let ly = if above {
            track.y - 6 - self.font.line_h
        } else {
            track.y + track.h + 6
        };
        self.font.draw_text(buf, stride, lx, ly, label, fg);
    }

    pub fn jump_page_at_x(&self, layout: &JumpBarLayout, x: i32) -> i32 {
        let usable = (layout.track.w - 8).max(1);
        let frac = ((x - (layout.track.x + 4)) as f32 / usable as f32).clamp(0.0, 1.0);
        let total = layout.total.max(1);
        (1 + (frac * (total - 1) as f32).round() as i32).clamp(1, total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rects_overlap(a: Rect, b: Rect) -> bool {
        a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h
    }

    #[test]
    fn menu_layout_has_no_overlaps_and_fits_screen() {
        let ui = Ui::new(1072, 1448);
        let lay = ui.menu_layout();
        let rects = [
            ui.quit_btn,
            lay.auto_dl_row,
            lay.dark_mode_row,
            lay.lum_dec_btn,
            lay.lum_inc_btn,
            lay.wifi_toggle_btn,
            lay.wifi_networks_btn,
            lay.tz_dec_btn,
            lay.tz_reset_btn,
            lay.tz_inc_btn,
            lay.update_btn,
            lay.surprise_btn,
            lay.back_btn,
        ];
        for (i, r) in rects.iter().enumerate() {
            assert!(r.x >= 0 && r.y >= 0 && r.w > 0 && r.h > 0);
            assert!(r.x + r.w <= ui.width, "rect {} exceeds width", i);
            assert!(r.y + r.h <= ui.height, "rect {} exceeds height", i);
            for (j, other) in rects.iter().enumerate().skip(i + 1) {
                assert!(
                    !rects_overlap(*r, *other),
                    "rects {} ({:?}) and {} ({:?}) overlap",
                    i,
                    r,
                    j,
                    other
                );
            }
        }
    }

    #[test]
    fn ui_theme_colors_flip_with_dark_mode() {
        let mut ui = Ui::new(1072, 1448);
        assert!(!ui.dark_mode);
        assert_eq!((ui.bg(), ui.fg()), (COLOR_WHITE, COLOR_BLACK));
        ui.dark_mode = true;
        assert_eq!((ui.bg(), ui.fg()), (COLOR_BLACK, COLOR_WHITE));
    }

    #[test]
    fn longer_progress_bar_fits_containers() {
        let ui = Ui::new(1072, 1448);
        assert_eq!(PROGRESS_BAR_W, 175);
        let bar_total = ui.progress_bar_width();
        let row_inner = (ui.list_w - 16) - Ui::LIST_TEXT_INSET;
        assert!(
            bar_total <= row_inner,
            "bar {} exceeds library row inner width {}",
            bar_total,
            row_inner
        );
        let preview_inner = ui.right_w - 32;
        assert!(
            bar_total <= preview_inner,
            "bar {} exceeds preview inner width {}",
            bar_total,
            preview_inner
        );
        let anki_lay = crate::anki::layout(&ui);
        let left_x = anki_lay.header.x + 16 + bar_total + 2 * ui.char_w;
        let max_left_label_w = 8 * ui.char_w;
        assert!(
            left_x + max_left_label_w <= anki_lay.header.x + anki_lay.header.w,
            "anki left label overflows header"
        );
    }
}
