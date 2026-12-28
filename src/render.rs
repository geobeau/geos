use std::ffi::{CStr, CString};
use std::fs;
use std::io;
use std::path::Path;
use std::ptr;
use std::time::Instant;

use mupdf::Error;
use mupdf_sys::{
    fz_bound_page, fz_concat, fz_context, fz_count_chapter_pages, fz_count_chapters,
    fz_device_gray, fz_document, fz_drop_document, fz_drop_page, fz_drop_pixmap,
    fz_is_document_reflowable, fz_layout_document, fz_load_chapter_page, fz_new_pixmap_from_page,
    fz_open_accelerated_document, fz_pixmap_height, fz_pixmap_samples, fz_pixmap_stride,
    fz_pixmap_width, fz_save_accelerator, fz_scale, fz_set_user_css, fz_translate,
    mupdf_drop_base_context, mupdf_drop_error, mupdf_error_t, mupdf_new_base_context,
    mupdf_open_document,
};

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
    ctx: *mut fz_context,
    doc: *mut fz_document,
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

impl Drop for Book {
    fn drop(&mut self) {
        unsafe {
            if !self.doc.is_null() && !self.ctx.is_null() {
                fz_drop_document(self.ctx, self.doc);
                self.doc = ptr::null_mut();
            }
            if !self.ctx.is_null() {
                mupdf_drop_base_context(self.ctx);
                self.ctx = ptr::null_mut();
            }
        }
    }
}

impl Book {
    pub fn open(path: &str, w: u32, h: u32, font_size: f32) -> Result<Self, Error> {
        if !Path::new(path).exists() {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::NotFound,
                format!("book file not found: {}", path),
            )));
        }

        let t0 = Instant::now();
        let c_path = CString::new(path).map_err(Error::Nul)?;
        let c_css = CString::new(USER_CSS).map_err(Error::Nul)?;

        let ctx = unsafe { mupdf_new_base_context() };
        if ctx.is_null() {
            return Err(Error::UnexpectedNullPtr);
        }

        unsafe {
            fz_set_user_css(ctx, c_css.as_ptr());
        }

        let accel = accel_path(path, w, h, font_size);
        let accel_hit = accel
            .as_ref()
            .map(|p| fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false))
            .unwrap_or(false);

        let doc = if accel_hit {
            let accel_str = accel.as_deref().unwrap_or("");
            let c_accel = match CString::new(accel_str) {
                Ok(s) => s,
                Err(e) => {
                    unsafe { mupdf_drop_base_context(ctx) };
                    return Err(Error::Nul(e));
                }
            };
            unsafe { fz_open_accelerated_document(ctx, c_path.as_ptr(), c_accel.as_ptr()) }
        } else {
            let mut err: *mut mupdf_error_t = ptr::null_mut();
            let d = unsafe { mupdf_open_document(ctx, c_path.as_ptr(), &mut err) };
            if !err.is_null() {
                let msg = unsafe {
                    let m = if !(*err).message.is_null() {
                        CStr::from_ptr((*err).message)
                            .to_string_lossy()
                            .into_owned()
                    } else {
                        "MuPDF failed to open document".to_string()
                    };
                    mupdf_drop_error(err);
                    if !d.is_null() {
                        fz_drop_document(ctx, d);
                    }
                    mupdf_drop_base_context(ctx);
                    m
                };
                return Err(Error::InvalidArgument(msg));
            }
            d
        };

        if doc.is_null() {
            unsafe { mupdf_drop_base_context(ctx) };
            return Err(Error::UnexpectedNullPtr);
        }
        let doc_ms = t0.elapsed().as_millis();

        let is_reflowable = unsafe { fz_is_document_reflowable(ctx, doc) != 0 };
        let t_layout = Instant::now();
        if is_reflowable {
            let w_pt = w as f32 / PX_PER_PT;
            let h_pt = h as f32 / PX_PER_PT;
            unsafe {
                fz_layout_document(ctx, doc, w_pt, h_pt, font_size);
            }
        }
        let layout_ms = t_layout.elapsed().as_millis();

        let t_count = Instant::now();
        let num_chapters = unsafe { fz_count_chapters(ctx, doc).max(1) as usize };
        let (chapter_counts, total_pages_cached) = if !is_reflowable || accel_hit {
            let mut counts = Vec::with_capacity(num_chapters);
            let mut sum = 0i32;
            for ch in 0..num_chapters {
                let n = unsafe { fz_count_chapter_pages(ctx, doc, ch as i32).max(0) };
                counts.push(Some(n));
                sum += n;
            }
            (counts, Some(sum.max(1)))
        } else {
            // Defer full per-chapter page counting for uncached reflowable EPUBs.
            (vec![None; num_chapters], None)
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
            "[kr] open {}: doc {} ms, layout {} ms, count {} ms, chapters {}, accel {}",
            path, doc_ms, layout_ms, count_ms, num_chapters, accel_state
        );

        Ok(Self {
            ctx,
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
            .map(|p| fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false))
            .unwrap_or(false);

        if self.is_reflowable {
            let c_css = CString::new(USER_CSS).map_err(Error::Nul)?;
            let w_pt = w as f32 / PX_PER_PT;
            let h_pt = h as f32 / PX_PER_PT;
            let num_chapters = unsafe {
                fz_set_user_css(self.ctx, c_css.as_ptr());
                fz_layout_document(self.ctx, self.doc, w_pt, h_pt, font_size);
                fz_count_chapters(self.ctx, self.doc).max(1) as usize
            };
            self.chapter_counts = vec![None; num_chapters];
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

    #[allow(dead_code)]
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
        let n = unsafe { fz_count_chapter_pages(self.ctx, self.doc, chapter).max(0) };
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
            let n = unsafe { fz_count_chapter_pages(self.ctx, self.doc, idx as i32).max(0) };
            self.chapter_counts[idx] = Some(n);
            self.recompute_total();
        }
        self.total_pages_cached.is_some()
    }

    pub fn count_all_pages(&mut self) -> i32 {
        if let Some(total) = self.total_pages_cached {
            return total;
        }
        for i in 0..self.chapter_counts.len() {
            if self.chapter_counts[i].is_none() {
                let n = unsafe { fz_count_chapter_pages(self.ctx, self.doc, i as i32).max(0) };
                self.chapter_counts[i] = Some(n);
            }
        }
        self.recompute_total();
        self.total_pages_cached.unwrap_or(1)
    }

    fn recompute_total(&mut self) {
        let mut sum = 0i32;
        for slot in &self.chapter_counts {
            match slot {
                Some(n) => sum += (*n).max(0),
                None => {
                    self.total_pages_cached = None;
                    return;
                }
            }
        }
        self.total_pages_cached = Some(sum.max(1));
    }

    /// Returns 1-based global page number if all chapters up to `chapter` and total are counted.
    pub fn global_page(&self, chapter: i32, page: i32) -> Option<i32> {
        let ch = chapter.max(0) as usize;
        let mut offset = 0i32;
        for i in 0..ch.min(self.chapter_counts.len()) {
            offset += self.chapter_counts[i]?.max(0);
        }
        let total = self.total_pages_cached?;
        Some((offset + page.max(0) + 1).clamp(1, total))
    }

    /// Maps a 1-based global page to `(chapter, page_in_chapter)` (0-based).
    pub fn location_for_global_page(&mut self, global_page: i32) -> (i32, i32) {
        let total = self.count_all_pages().max(1);
        let target = global_page.clamp(1, total) - 1;
        let mut rem = target;
        let mut last_non_empty: Option<(i32, i32)> = None;
        for (i, slot) in self.chapter_counts.iter().enumerate() {
            let count = slot.unwrap_or(0).max(0);
            if count == 0 {
                continue;
            }
            if rem < count {
                return (i as i32, rem);
            }
            last_non_empty = Some((i as i32, count - 1));
            rem -= count;
        }
        last_non_empty.unwrap_or((0, 0))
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
        let ch = chapter.clamp(0, self.chapter_count() - 1);
        let pg_count = self.chapter_pages(ch);
        let pg_idx = if pg_count > 0 {
            page.clamp(0, pg_count - 1)
        } else {
            0
        };

        let mupdf_page = unsafe { fz_load_chapter_page(self.ctx, self.doc, ch, pg_idx) };
        if mupdf_page.is_null() {
            return Err(Error::UnexpectedNullPtr);
        }

        let bounds = unsafe { fz_bound_page(self.ctx, mupdf_page) };
        let bw = (bounds.x1 - bounds.x0).max(1.0);
        let bh = (bounds.y1 - bounds.y0).max(1.0);

        let scale = if self.is_reflowable {
            PX_PER_PT
        } else {
            (self.width as f32 / bw).min(self.height as f32 / bh)
        };

        let pixmap = unsafe {
            let ctm = fz_concat(
                fz_translate(-bounds.x0, -bounds.y0),
                fz_scale(scale, scale),
            );
            let cs = fz_device_gray(self.ctx);
            let pix = fz_new_pixmap_from_page(self.ctx, mupdf_page, ctm, cs, 0);
            fz_drop_page(self.ctx, mupdf_page);
            pix
        };
        if pixmap.is_null() {
            return Err(Error::UnexpectedNullPtr);
        }

        let pw = unsafe { (fz_pixmap_width(self.ctx, pixmap).max(0) as usize).min(self.width as usize) };
        let ph = unsafe { (fz_pixmap_height(self.ctx, pixmap).max(0) as usize).min(self.height as usize) };
        let p_stride = unsafe { fz_pixmap_stride(self.ctx, pixmap).max(0) as usize };
        let samples_ptr = unsafe { fz_pixmap_samples(self.ctx, pixmap) };

        let region_start = y_offset.saturating_mul(stride);
        if region_start < buf.len() {
            let bg = if night { 0x00u8 } else { 0xFFu8 };
            buf[region_start..].fill(bg);
        }

        if !samples_ptr.is_null() && pw > 0 && ph > 0 && p_stride >= pw {
            let samples = unsafe { std::slice::from_raw_parts(samples_ptr, ph * p_stride) };
            let ox = (self.width as usize - pw) / 2;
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
                    buf[dst_start..dst_start + pw]
                        .copy_from_slice(&samples[src_start..src_start + pw]);
                }
            }
        }

        unsafe {
            fz_drop_pixmap(self.ctx, pixmap);
        }

        Ok(())
    }

    pub fn save_accel(&self) -> bool {
        if !self.is_reflowable || self.accel_hit {
            return false;
        }
        let path = match &self.accel_path {
            Some(p) => p,
            None => return false,
        };
        if let Some(parent) = Path::new(path).parent() {
            let _ = fs::create_dir_all(parent);
        }
        let tmp = format!("{}.tmp", path);
        let c_tmp = match CString::new(tmp.as_str()) {
            Ok(s) => s,
            Err(_) => return false,
        };
        unsafe {
            fz_save_accelerator(self.ctx, self.doc, c_tmp.as_ptr());
        }
        if fs::metadata(&tmp).map(|m| m.len() > 0).unwrap_or(false) {
            if fs::rename(&tmp, path).is_ok() {
                eprintln!("[kr] saved accel {}", path);
                return true;
            }
        }
        let _ = fs::remove_file(&tmp);
        false
    }
}
