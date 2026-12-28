use std::collections::HashMap;

use fontdue::{Font as FontdueFont, FontSettings, Metrics};

static FONT_BYTES: &[u8] = include_bytes!("../assets/DroidSansMono.ttf");

pub struct Font {
    font: FontdueFont,
    px: f32,
    pub char_w: i32,
    pub line_h: i32,
    pub ascent: i32,
    cache: HashMap<char, (Metrics, Vec<u8>)>,
}

impl Font {
    pub fn new(px: f32) -> Self {
        let font =
            FontdueFont::from_bytes(FONT_BYTES, FontSettings::default()).expect("invalid font");
        let m = font.metrics('M', px);
        let char_w = m.advance_width.ceil() as i32;
        let (ascent, line_h) = if let Some(lm) = font.horizontal_line_metrics(px) {
            let asc = lm.ascent.round() as i32;
            let lh = (lm.ascent - lm.descent + lm.line_gap).ceil() as i32;
            (asc, lh)
        } else {
            let asc = (px * 0.85).round() as i32;
            let lh = (px * 1.18).ceil() as i32;
            (asc, lh)
        };

        Self {
            font,
            px,
            char_w: char_w.max(1),
            line_h: line_h.max(1),
            ascent,
            cache: HashMap::new(),
        }
    }

    pub fn has_glyph(&self, ch: char) -> bool {
        self.font.lookup_glyph_index(ch) != 0
    }

    pub fn draw_text(
        &mut self,
        buf: &mut [u8],
        stride: usize,
        x: i32,
        y: i32,
        text: &str,
        color: u8,
    ) {
        self.draw_text_spaced(buf, stride, x, y, text, color, self.char_w);
    }

    pub fn draw_text_spaced(
        &mut self,
        buf: &mut [u8],
        stride: usize,
        x: i32,
        y: i32,
        text: &str,
        color: u8,
        advance: i32,
    ) {
        if stride == 0 || text.is_empty() {
            return;
        }
        let adv = advance.max(1);
        let buf_h = (buf.len() / stride) as i32;
        let mut pen_x = x;

        for raw_ch in text.chars() {
            let ch = match raw_ch {
                '\u{2018}' | '\u{2019}' => '\'',
                '\u{201C}' | '\u{201D}' => '"',
                other => other,
            };

            let code = ch as u32;
            let is_combining = (0x0300..=0x036F).contains(&code);
            let x_back = if is_combining { adv } else { 0 };

            if self.font.lookup_glyph_index(ch) != 0 {
                let px = self.px;
                let font_ref = &self.font;
                let (metrics, bitmap) = self
                    .cache
                    .entry(ch)
                    .or_insert_with(|| font_ref.rasterize(ch, px));

                let gw = metrics.width as i32;
                let gh = metrics.height as i32;
                if gw > 0 && gh > 0 {
                    let gx = pen_x + metrics.xmin - x_back;
                    let gy = y + self.ascent - (metrics.ymin + gh);

                    for row in 0..gh {
                        let py = gy + row;
                        if py < 0 || py >= buf_h {
                            continue;
                        }
                        let dst_row = py as usize * stride;
                        let src_row = (row as usize) * metrics.width;
                        for col in 0..gw {
                            let px_x = gx + col;
                            if px_x < 0 || px_x >= stride as i32 {
                                continue;
                            }
                            let alpha = bitmap[src_row + col as usize];
                            if alpha == 0 {
                                continue;
                            }
                            let idx = dst_row + px_x as usize;
                            if idx >= buf.len() {
                                continue;
                            }
                            let dst = buf[idx] as i32;
                            let diff = color as i32 - dst;
                            let blended = dst + (diff * alpha as i32) / 255;
                            buf[idx] = blended as u8;
                        }
                    }
                }
            }

            if !is_combining {
                pen_x += adv;
            }
        }
    }
}
