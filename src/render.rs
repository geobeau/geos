use std::path::Path;
use std::time::Instant;

use mupdf::{Colorspace, Context, Document, Error, Matrix};

use crate::bookcache::accel_path;

pub const USER_CSS: &str =
    "@page { margin: 6mm 5mm 6mm 5mm !important; } body { margin: 0 !important; }";
pub const KINDLE_DPI: f32 = 300.0;
pub const POINTS_PER_INCH: f32 = 72.0;
pub const PX_PER_PT: f32 = KINDLE_DPI / POINTS_PER_INCH; // 4.1666665
pub const DEFAULT_FONT_SIZE: f32 = 9.0;
pub const MIN_FONT_SIZE: f32 = 6.0;
pub const MAX_FONT_SIZE: f32 = 16.0;

pub struct Book {
    doc: Document,
    pub path: String,
    pub width: u32,
    pub height: u32,
    pub font_size: f32,
    pub is_reflowable: bool,
    pub accel_path: Option<String>,
    pub accel_hit: bool,
    chapter_counts: Vec<Option<i32>>,
    total_pages_cached: Option<i32>,
}

impl Book {
    pub fn open(path: &str, w: u32, h: u32, font_size: f32) -> Result<Self, Error> {
        let t0 = Instant::now();
        let mut ctx = Context::get();
        let _ = ctx.set_user_css(USER_CSS);

        let accel = accel_path(path, w, h, font_size);
        let accel_hit = accel
            .as_ref()
            .map(|p| Path::new(p).exists())
            .unwrap_or(false);

        let mut doc = Document::open(path)?;
        let doc_ms = t0.elapsed().as_millis();

        let is_reflowable = doc.is_reflowable().unwrap_or(false);
        let t_layout = Instant::now();
        if is_reflowable {
            let w_pt = w as f32 / PX_PER_PT;
            let h_pt = h as f32 / PX_PER_PT;
            doc.layout(w_pt, h_pt, font_size)?;
        }
        let layout_ms = t_layout.elapsed().as_millis();

        let t_count = Instant::now();
        let (chapter_counts, total_pages_cached) = if !is_reflowable {
            let pages = doc.page_count().unwrap_or(1).max(1);
            (vec![Some(pages)], Some(pages))
        } else if accel_hit {
            let pages = doc.page_count().unwrap_or(1).max(1);
            (vec![Some(pages)], Some(pages))
        } else {
            // Defer full page count for reflowable EPUBs until background counting runs.
            (vec![None], None)
        };
        let count_ms = t_count.elapsed().as_millis();

        let accel_state = if !is_reflowable {
            "n/a"
        } else if accel_hit {
            "hit"
        } else {
            "pending"
        };
        eprintln!(
            "[kr] open {}: doc {} ms, layout {} ms, count {} ms, accel {}",
            path, doc_ms, layout_ms, count_ms, accel_state
        );

        Ok(Self {
            doc,
            path: path.to_string(),
            width: w,
            height: h,
            font_size,
            is_reflowable,
            accel_path: accel,
            accel_hit,
            chapter_counts,
            total_pages_cached,
        })
    }

    pub fn relayout(&mut self, w: u32, h: u32, font_size: f32) -> Result<(), Error> {
        let t0 = Instant::now();
        self.width = w;
        self.height = h;
        self.font_size = font_size;
        self.accel_path = accel_path(&self.path, w, h, font_size);
        self.accel_hit = self
            .accel_path
            .as_ref()
            .map(|p| Path::new(p).exists())
            .unwrap_or(false);

        if self.is_reflowable {
            let mut ctx = Context::get();
            let _ = ctx.set_user_css(USER_CSS);
            let w_pt = w as f32 / PX_PER_PT;
            let h_pt = h as f32 / PX_PER_PT;
            self.doc.layout(w_pt, h_pt, font_size)?;
            self.chapter_counts = vec![None];
            self.total_pages_cached = None;
        }
        eprintln!(
            "[kr] relayout {} ({}x{} @ {:.0} pt) in {} ms",
            self.path,
            w,
            h,
            font_size,
            t0.elapsed().as_millis()
        );
        Ok(())
    }

    pub fn chapter_count(&self) -> i32 {
        self.chapter_counts.len().max(1) as i32
    }

    pub fn is_chapter_counted(&self, ch: i32) -> bool {
        if ch < 0 || ch as usize >= self.chapter_counts.len() {
            return true;
        }
        self.chapter_counts[ch as usize].is_some()
    }

    pub fn chapter_pages(&mut self, chapter: i32) -> i32 {
        if chapter < 0 || chapter as usize >= self.chapter_counts.len() {
            return 0;
        }
        if let Some(n) = self.chapter_counts[chapter as usize] {
            return n;
        }
        let n = self.doc.page_count().unwrap_or(1).max(1);
        self.chapter_counts[chapter as usize] = Some(n);
        self.recompute_total();
        n
    }

    pub fn total_pages(&self) -> Option<i32> {
        self.total_pages_cached
    }

    /// Counts one uncounted chapter nearest to `near`.
    /// Returns `true` when all chapters are counted.
    pub fn count_next_chapter(&mut self, near: i32) -> bool {
        if self.total_pages_cached.is_some() {
            return true;
        }
        let mut best_idx: Option<usize> = None;
        let mut best_dist = i32::MAX;
        for (i, entry) in self.chapter_counts.iter().enumerate() {
            if entry.is_none() {
                let d = (i as i32 - near).abs();
                if d < best_dist {
                    best_dist = d;
                    best_idx = Some(i);
                }
            }
        }
        if let Some(idx) = best_idx {
            let n = self.doc.page_count().unwrap_or(1).max(1);
            self.chapter_counts[idx] = Some(n);
            self.recompute_total();
        }
        self.total_pages_cached.is_some()
    }

    pub fn count_all_pages(&mut self) -> i32 {
        if let Some(total) = self.total_pages_cached {
            return total;
        }
        let n = self.doc.page_count().unwrap_or(1).max(1);
        for slot in &mut self.chapter_counts {
            if slot.is_none() {
                *slot = Some(n);
            }
        }
        self.recompute_total();
        self.total_pages_cached.unwrap_or(n)
    }

    fn recompute_total(&mut self) {
        let mut sum = 0i32;
        for slot in &self.chapter_counts {
            match slot {
                Some(n) => sum += *n,
                None => {
                    self.total_pages_cached = None;
                    return;
                }
            }
        }
        self.total_pages_cached = Some(sum.max(1));
    }

    /// Returns 1-based global page number if all chapters up to `chapter` are counted.
    pub fn global_page(&self, chapter: i32, page: i32) -> Option<i32> {
        let ch = chapter.max(0) as usize;
        let mut offset = 0i32;
        for i in 0..ch.min(self.chapter_counts.len()) {
            offset += self.chapter_counts[i]?;
        }
        let total = self.total_pages_cached?;
        Some((offset + page.max(0) + 1).clamp(1, total))
    }

    /// Maps a 1-based global page to `(chapter, page_in_chapter)` (0-based).
    pub fn location_for_global_page(&mut self, global_page: i32) -> (i32, i32) {
        let total = self.count_all_pages().max(1);
        let target = global_page.clamp(1, total) - 1;
        let mut rem = target;
        for (i, slot) in self.chapter_counts.iter().enumerate() {
            let count = slot.unwrap_or(0).max(1);
            if rem < count {
                return (i as i32, rem);
            }
            rem -= count;
        }
        let last_ch = self.chapter_counts.len().saturating_sub(1);
        let last_pg = self.chapter_counts[last_ch].unwrap_or(1).saturating_sub(1);
        (last_ch as i32, last_pg)
    }

    pub fn render_page(
        &mut self,
        chapter: i32,
        page: i32,
        buf: &mut [u8],
        stride: usize,
        y_offset: usize,
        night: bool,
    ) -> Result<(), Error> {
        let flat_page = self.flat_page_index(chapter, page);
        let mupdf_page = self.doc.load_page(flat_page)?;

        let scale = if self.is_reflowable {
            PX_PER_PT
        } else {
            let bounds = mupdf_page.bounds()?;
            let bw = bounds.x1 - bounds.x0;
            let bh = bounds.y1 - bounds.y0;
            if bw > 0.0 && bh > 0.0 {
                (self.width as f32 / bw).min(self.height as f32 / bh)
            } else {
                PX_PER_PT
            }
        };

        let matrix = Matrix::new_scale(scale, scale);
        let cs = Colorspace::device_gray();
        let pixmap = mupdf_page.to_pixmap(&matrix, &cs, false, false)?;

        let pw = (pixmap.width().max(0) as usize).min(self.width as usize);
        let ph = (pixmap.height().max(0) as usize).min(self.height as usize);
        let p_stride = pixmap.stride().max(0) as usize;
        let samples = pixmap.samples();

        // Clear the page region of the framebuffer to white (0xFF) before blitting,
        // then invert in-place if night mode is active.
        let region_start = y_offset.saturating_mul(stride);
        if region_start < buf.len() {
            let bg = if night { 0x00u8 } else { 0xFFu8 };
            buf[region_start..].fill(bg);
        }

        let ox = if self.is_reflowable {
            0
        } else {
            (self.width as usize - pw) / 2
        };
        let oy = if self.is_reflowable {
            0
        } else {
            (self.height as usize - ph) / 2
        };

        for row in 0..ph {
            let src_start = row * p_stride;
            let dst_start = (y_offset + oy + row) * stride + ox;
            if src_start + pw > samples.len() || dst_start + pw > buf.len() {
                break;
            }
            if night {
                for col in 0..pw {
                    buf[dst_start + col] = 255 - samples[src_start + col];
                }
            } else {
                buf[dst_start..dst_start + pw].copy_from_slice(&samples[src_start..src_start + pw]);
            }
        }

        Ok(())
    }

    fn flat_page_index(&mut self, chapter: i32, page: i32) -> i32 {
        let ch = chapter.max(0) as usize;
        let mut offset = 0i32;
        for i in 0..ch.min(self.chapter_counts.len()) {
            offset += self.chapter_pages(i as i32);
        }
        let max_page = self.doc.page_count().unwrap_or(1).max(1) - 1;
        (offset + page.max(0)).clamp(0, max_page)
    }

    pub fn save_accel(&self) -> bool {
        // High-level mupdf 0.8.0 does not expose fz_save_accelerator; keep marker hook.
        false
    }
}
