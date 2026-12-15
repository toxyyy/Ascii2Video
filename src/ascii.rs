//! The conversion engine: glyph atlas, frame sampling, character selection and rendering.
//!
//! Pipeline for one frame:
//! 1. `sample_grid` area-averages the source frame down to a sub-grid of
//!    `SUB_W x SUB_H` samples per character cell.
//! 2. `convert` turns each cell's samples into a glyph + foreground/background colour.
//! 3. `render` paints the cell grid into an RGB image using the pre-rasterised glyph masks.

use std::collections::HashSet;

use anyhow::{Context as _, Result, anyhow};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

/// Samples per cell, horizontally and vertically. Monospace cells are roughly 1:2.
pub const SUB_W: usize = 4;
pub const SUB_H: usize = 8;
pub const SUB_N: usize = SUB_W * SUB_H;

/// Shape-matching tuning: score = BRIGHTNESS_WEIGHT·Δcoverage² − w·correlation.
const BRIGHTNESS_WEIGHT: f32 = 10.0;
const SHAPE_WEIGHT: f32 = 6.0;
/// Local luma std-dev at which shape gets its full weight.
const SHAPE_FULL_STD: f32 = 0.04;
/// Below this std-dev a cell is treated as flat and uses the brightness ramp.
const SHAPE_MIN_STD: f32 = 0.008;

/// A packed RGB24 image.
#[derive(Clone)]
pub struct RgbFrame {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RenderMode {
    /// Pick characters by brightness only (classic ASCII art).
    Brightness,
    /// Pick characters by brightness *and* by how well their shape matches local edges.
    Shape,
}

impl RenderMode {
    pub const ALL: [Self; 2] = [Self::Shape, Self::Brightness];
    pub fn label(self) -> &'static str {
        match self {
            Self::Brightness => "Brightness ramp",
            Self::Shape => "Shape matching (high detail)",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Charset {
    Full,
    Detailed,
    Standard,
    Blocks,
    Binary,
    Custom,
}

impl Charset {
    pub const ALL: [Self; 6] = [
        Self::Full,
        Self::Detailed,
        Self::Standard,
        Self::Blocks,
        Self::Binary,
        Self::Custom,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::Full => "All printable ASCII",
            Self::Detailed => "Detailed ramp (70)",
            Self::Standard => "Standard ramp (10)",
            Self::Blocks => "Unicode blocks",
            Self::Binary => "Binary 0/1",
            Self::Custom => "Custom",
        }
    }
    pub fn chars(self, custom: &str) -> String {
        match self {
            Self::Full => (0x20u8..0x7f).map(char::from).collect(),
            Self::Detailed => {
                " .'`^\",:;Il!i><~+_-?][}{1)(|\\/tfjrxnuvczXYUJCLQ0OZmwqpdbkhao*#MW&8%B@$".into()
            }
            Self::Standard => " .:-=+*#%@".into(),
            // Shades first so the brightness ramp prefers them over quadrants of equal coverage.
            Self::Blocks => " ░▒▓█▀▄▌▐▖▗▘▝▚▞▙▛▜▟".into(),
            Self::Binary => " 01".into(),
            Self::Custom => {
                let mut s = String::from(" ");
                s.push_str(custom);
                s
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ColorMode {
    Color,
    Grayscale,
    Mono,
}

impl ColorMode {
    pub const ALL: [Self; 3] = [Self::Color, Self::Grayscale, Self::Mono];
    pub fn label(self) -> &'static str {
        match self {
            Self::Color => "Full colour",
            Self::Grayscale => "Grayscale",
            Self::Mono => "Single colour",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BgMode {
    Solid,
    Tinted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Aspect {
    Source,
    Wide16x9,
    Tall9x16,
    Square,
    Classic4x3,
    Ultra21x9,
}

impl Aspect {
    pub const ALL: [Self; 6] = [
        Self::Source,
        Self::Wide16x9,
        Self::Tall9x16,
        Self::Square,
        Self::Classic4x3,
        Self::Ultra21x9,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::Source => "Source",
            Self::Wide16x9 => "16:9",
            Self::Tall9x16 => "9:16",
            Self::Square => "1:1",
            Self::Classic4x3 => "4:3",
            Self::Ultra21x9 => "21:9",
        }
    }
    fn ratio(self) -> Option<f64> {
        match self {
            Self::Source => None,
            Self::Wide16x9 => Some(16.0 / 9.0),
            Self::Tall9x16 => Some(9.0 / 16.0),
            Self::Square => Some(1.0),
            Self::Classic4x3 => Some(4.0 / 3.0),
            Self::Ultra21x9 => Some(21.0 / 9.0),
        }
    }
    /// Centred crop `(x, y, w, h)` of a `w x h` source that has this aspect ratio.
    pub fn crop(self, w: usize, h: usize) -> (usize, usize, usize, usize) {
        let Some(r) = self.ratio() else {
            return (0, 0, w, h);
        };
        if (w as f64 / h as f64) > r {
            let cw = ((h as f64 * r).round() as usize).clamp(1, w);
            ((w - cw) / 2, 0, cw, h)
        } else {
            let ch = ((w as f64 / r).round() as usize).clamp(1, h);
            (0, (h - ch) / 2, w, ch)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub columns: usize,
    pub font_size: f32,
    /// Output aspect ratio (videos only; stills always use the source ratio).
    pub aspect: Aspect,
    pub render_mode: RenderMode,
    pub charset: Charset,
    pub custom_chars: String,
    /// 0 = pure brightness, 1 = strong preference for shape.
    pub detail: f32,
    pub color_mode: ColorMode,
    pub mono_color: [u8; 3],
    /// 0 = raw cell colour, 1 = colour pushed to full brightness.
    pub vividness: f32,
    pub bg_mode: BgMode,
    pub bg_color: [u8; 3],
    pub bg_tint: f32,
    pub brightness: f32,
    pub contrast: f32,
    pub gamma: f32,
    pub saturation: f32,
    pub invert: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            columns: 200,
            font_size: 14.0,
            aspect: Aspect::Source,
            render_mode: RenderMode::Shape,
            charset: Charset::Full,
            custom_chars: "#*+-.".into(),
            detail: 0.8,
            color_mode: ColorMode::Color,
            mono_color: [40, 255, 90],
            vividness: 0.5,
            bg_mode: BgMode::Solid,
            bg_color: [0, 0, 0],
            bg_tint: 0.2,
            brightness: 0.0,
            contrast: 1.0,
            gamma: 1.0,
            saturation: 1.1,
            invert: false,
        }
    }
}

impl Settings {
    /// Anything that requires the glyph atlas to be rebuilt.
    pub fn atlas_key(&self) -> (u32, String) {
        (
            self.font_size.to_bits(),
            self.charset.chars(&self.custom_chars),
        )
    }
}

// ---------------------------------------------------------------------------
// Glyph atlas
// ---------------------------------------------------------------------------

pub struct Glyph {
    pub ch: char,
    /// Coverage mask, `cell_w * cell_h`, 0..=255.
    pub mask: Vec<u8>,
    /// Mean coverage 0..1.
    pub coverage: f32,
    /// Zero-mean, unit-length sub-grid pattern (all zeros for flat glyphs).
    pub pattern: [f32; SUB_N],
}

pub struct GlyphAtlas {
    pub cell_w: usize,
    pub cell_h: usize,
    pub glyphs: Vec<Glyph>,
    /// Coverage normalised so the densest glyph is 1.0.
    pub norm_coverage: Vec<f32>,
    /// Brightness (0..255) -> glyph index, for the plain ramp.
    lut: Vec<u16>,
}

pub const DEFAULT_FONT: &[u8] = epaint_default_fonts::HACK_REGULAR;

impl GlyphAtlas {
    pub fn new(font_bytes: &[u8], px: f32, chars: &str) -> Result<Self> {
        let font = fontdue::Font::from_bytes(font_bytes, fontdue::FontSettings::default())
            .map_err(|e| anyhow!("could not load font: {e}"))?;
        let lm = font
            .horizontal_line_metrics(px)
            .context("font has no horizontal metrics")?;
        let cell_w = font.metrics('M', px).advance_width.round().max(1.0) as usize;
        let cell_h = (lm.ascent - lm.descent).ceil().max(2.0) as usize;
        let baseline = lm.ascent.round() as i32;

        let mut seen = HashSet::new();
        let mut glyphs = Vec::new();
        for ch in chars.chars() {
            if ch.is_control() || !seen.insert(ch) {
                continue;
            }
            let mask = if let Some(m) = block_mask(ch, cell_w, cell_h) {
                m
            } else if ch == ' ' {
                vec![0; cell_w * cell_h]
            } else {
                if font.lookup_glyph_index(ch) == 0 {
                    continue; // font doesn't have it
                }
                let (m, bmp) = font.rasterize(ch, px);
                let mut mask = vec![0u8; cell_w * cell_h];
                let top = baseline - (m.ymin + m.height as i32);
                for gy in 0..m.height {
                    let y = top + gy as i32;
                    if y < 0 || y >= cell_h as i32 {
                        continue;
                    }
                    for gx in 0..m.width {
                        let x = m.xmin + gx as i32;
                        if x < 0 || x >= cell_w as i32 {
                            continue;
                        }
                        let d = &mut mask[y as usize * cell_w + x as usize];
                        *d = (*d).max(bmp[gy * m.width + gx]);
                    }
                }
                mask
            };
            glyphs.push(make_glyph(ch, mask, cell_w, cell_h));
        }
        if glyphs.is_empty() {
            glyphs.push(make_glyph(' ', vec![0; cell_w * cell_h], cell_w, cell_h));
        }

        let max_cov = glyphs
            .iter()
            .map(|g| g.coverage)
            .fold(0.0f32, f32::max)
            .max(1e-6);
        let norm_coverage: Vec<f32> = glyphs.iter().map(|g| g.coverage / max_cov).collect();
        let lut = (0..256)
            .map(|v| {
                let target = v as f32 / 255.0;
                let mut best = 0;
                let mut best_d = f32::MAX;
                for (i, &c) in norm_coverage.iter().enumerate() {
                    let d = (c - target).abs();
                    if d < best_d - 1e-6 {
                        best_d = d;
                        best = i;
                    }
                }
                best as u16
            })
            .collect();

        Ok(Self {
            cell_w,
            cell_h,
            glyphs,
            norm_coverage,
            lut,
        })
    }
}

fn make_glyph(ch: char, mask: Vec<u8>, w: usize, h: usize) -> Glyph {
    let coverage = mask.iter().map(|&v| v as f32).sum::<f32>() / (255.0 * (w * h) as f32);
    let mut sub = [0f32; SUB_N];
    for sy in 0..SUB_H {
        let y0 = sy * h / SUB_H;
        let y1 = ((sy + 1) * h / SUB_H).max(y0 + 1).min(h);
        for sx in 0..SUB_W {
            let x0 = sx * w / SUB_W;
            let x1 = ((sx + 1) * w / SUB_W).max(x0 + 1).min(w);
            let mut sum = 0u32;
            for y in y0..y1 {
                for x in x0..x1 {
                    sum += mask[y * w + x] as u32;
                }
            }
            sub[sy * SUB_W + sx] = sum as f32 / (255.0 * ((y1 - y0) * (x1 - x0)) as f32);
        }
    }
    Glyph {
        ch,
        mask,
        coverage,
        pattern: zero_mean_unit(&sub),
    }
}

fn zero_mean_unit(v: &[f32; SUB_N]) -> [f32; SUB_N] {
    let mean = v.iter().sum::<f32>() / SUB_N as f32;
    let mut out = [0f32; SUB_N];
    let mut norm = 0.0;
    for i in 0..SUB_N {
        out[i] = v[i] - mean;
        norm += out[i] * out[i];
    }
    let norm = norm.sqrt();
    if norm > 1e-4 {
        for o in &mut out {
            *o /= norm;
        }
    } else {
        out = [0.0; SUB_N];
    }
    out
}

/// Block elements are drawn procedurally so they tile perfectly regardless of the font.
fn block_mask(ch: char, w: usize, h: usize) -> Option<Vec<u8>> {
    let (hx, hy) = (w / 2, h / 2);
    let quad = |ul: bool, ur: bool, ll: bool, lr: bool| {
        let mut m = vec![0u8; w * h];
        for y in 0..h {
            for x in 0..w {
                let on = match (x < hx, y < hy) {
                    (true, true) => ul,
                    (false, true) => ur,
                    (true, false) => ll,
                    (false, false) => lr,
                };
                if on {
                    m[y * w + x] = 255;
                }
            }
        }
        m
    };
    let flat = |v: u8| vec![v; w * h];
    Some(match ch {
        '█' => flat(255),
        '▓' => flat(191),
        '▒' => flat(128),
        '░' => flat(64),
        '▀' => quad(true, true, false, false),
        '▄' => quad(false, false, true, true),
        '▌' => quad(true, false, true, false),
        '▐' => quad(false, true, false, true),
        '▘' => quad(true, false, false, false),
        '▝' => quad(false, true, false, false),
        '▖' => quad(false, false, true, false),
        '▗' => quad(false, false, false, true),
        '▚' => quad(true, false, false, true),
        '▞' => quad(false, true, true, false),
        '▙' => quad(true, false, true, true),
        '▛' => quad(true, true, true, false),
        '▜' => quad(true, true, false, true),
        '▟' => quad(false, true, true, true),
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Conversion
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
pub struct Cell {
    pub glyph: u16,
    pub fg: [u8; 3],
    pub bg: [u8; 3],
}

pub struct CellGrid {
    pub cols: usize,
    pub rows: usize,
    pub cells: Vec<Cell>,
}

/// Number of rows that keeps the source aspect ratio for a given column count.
pub fn grid_rows(cols: usize, src_w: usize, src_h: usize, atlas: &GlyphAtlas) -> usize {
    let r = cols as f64 * src_h as f64 / src_w.max(1) as f64 * atlas.cell_w as f64
        / atlas.cell_h as f64;
    (r.round() as usize).max(1)
}

/// Grid size `(cols, rows)` for a source of `src_w x src_h` after the aspect crop.
pub fn grid_dims(s: &Settings, src_w: usize, src_h: usize, atlas: &GlyphAtlas) -> (usize, usize) {
    let (_, _, w, h) = s.aspect.crop(src_w, src_h);
    let cols = s.columns.max(1);
    (cols, grid_rows(cols, w, h, atlas))
}

/// Output image size for a grid, rounded up to even numbers (required by most video codecs).
pub fn output_size(cols: usize, rows: usize, atlas: &GlyphAtlas) -> (usize, usize) {
    let w = cols * atlas.cell_w;
    let h = rows * atlas.cell_h;
    (w + (w & 1), h + (h & 1))
}

/// Area-average `frame` into an `out_w x out_h` grid of linear 0..1 RGB.
fn sample_grid(
    frame: &RgbFrame,
    (cx, cy, sw, sh): (usize, usize, usize, usize),
    out_w: usize,
    out_h: usize,
) -> Vec<[f32; 3]> {
    let fw = frame.width;
    let span = |i: usize, src: usize, out: usize| {
        let a = i * src / out;
        let b = ((i + 1) * src / out).max(a + 1).min(src);
        (a, b)
    };
    let xs: Vec<(usize, usize)> = (0..out_w).map(|i| span(i, sw, out_w)).collect();
    let mut out = vec![[0f32; 3]; out_w * out_h];
    out.par_chunks_mut(out_w).enumerate().for_each(|(oy, row)| {
        let (y0, y1) = span(oy, sh, out_h);
        let mut acc = vec![[0u32; 3]; out_w];
        for y in y0..y1 {
            let row_start = ((cy + y) * fw + cx) * 3;
            let src = &frame.data[row_start..row_start + sw * 3];
            for (ox, &(x0, x1)) in xs.iter().enumerate() {
                let a = &mut acc[ox];
                for p in src[x0 * 3..x1 * 3].as_chunks::<3>().0 {
                    a[0] += p[0] as u32;
                    a[1] += p[1] as u32;
                    a[2] += p[2] as u32;
                }
            }
        }
        let rows = (y1 - y0) as f32;
        for (ox, o) in row.iter_mut().enumerate() {
            let n = rows * (xs[ox].1 - xs[ox].0) as f32 * 255.0;
            *o = [
                acc[ox][0] as f32 / n,
                acc[ox][1] as f32 / n,
                acc[ox][2] as f32 / n,
            ];
        }
    });
    out
}

#[inline]
fn luma(c: [f32; 3]) -> f32 {
    0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]
}

struct Adjust {
    brightness: f32,
    contrast: f32,
    saturation: f32,
    invert: bool,
    gamma_lut: Vec<f32>,
}

impl Adjust {
    fn new(s: &Settings) -> Self {
        let g = 1.0 / s.gamma.max(0.05);
        Self {
            brightness: s.brightness,
            contrast: s.contrast,
            saturation: s.saturation,
            invert: s.invert,
            gamma_lut: (0..=1024).map(|i| (i as f32 / 1024.0).powf(g)).collect(),
        }
    }
    #[inline]
    fn apply(&self, c: [f32; 3]) -> [f32; 3] {
        let mut c = c.map(|v| (v - 0.5) * self.contrast + 0.5 + self.brightness);
        let l = luma(c);
        for v in &mut c {
            *v = (l + (*v - l) * self.saturation).clamp(0.0, 1.0);
            *v = self.gamma_lut[(*v * 1024.0) as usize];
            if self.invert {
                *v = 1.0 - *v;
            }
        }
        c
    }
}

#[inline]
fn to_u8(c: [f32; 3]) -> [u8; 3] {
    c.map(|v| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8)
}

#[inline]
fn scale(c: [u8; 3], k: f32) -> [f32; 3] {
    c.map(|v| v as f32 / 255.0 * k)
}

/// Convert a source frame into a grid of coloured characters.
pub fn convert(frame: &RgbFrame, s: &Settings, atlas: &GlyphAtlas) -> CellGrid {
    let cols = s.columns.max(1);
    let crop = s.aspect.crop(frame.width, frame.height);
    let rows = grid_rows(cols, crop.2, crop.3, atlas);
    let gw = cols * SUB_W;
    let samples = sample_grid(frame, crop, gw, rows * SUB_H);
    let adj = Adjust::new(s);

    let mut cells = vec![Cell::default(); cols * rows];
    cells.par_chunks_mut(cols).enumerate().for_each(|(r, row)| {
        let mut px = [[0f32; 3]; SUB_N];
        let mut lum = [0f32; SUB_N];
        for (c, cell) in row.iter_mut().enumerate() {
            for sy in 0..SUB_H {
                let base = (r * SUB_H + sy) * gw + c * SUB_W;
                for sx in 0..SUB_W {
                    let i = sy * SUB_W + sx;
                    px[i] = adj.apply(samples[base + sx]);
                    lum[i] = luma(px[i]);
                }
            }
            *cell = char_cell(&px, &lum, s, atlas);
        }
    });
    CellGrid { cols, rows, cells }
}

fn mean(px: &[[f32; 3]]) -> [f32; 3] {
    let mut m = [0f32; 3];
    for p in px {
        m[0] += p[0];
        m[1] += p[1];
        m[2] += p[2];
    }
    let n = px.len() as f32;
    m.map(|v| v / n)
}

fn tone(c: [f32; 3], s: &Settings) -> [f32; 3] {
    match s.color_mode {
        ColorMode::Color => c,
        ColorMode::Grayscale => [luma(c); 3],
        ColorMode::Mono => scale(s.mono_color, luma(c)),
    }
}

fn char_cell(px: &[[f32; 3]; SUB_N], lum: &[f32; SUB_N], s: &Settings, atlas: &GlyphAtlas) -> Cell {
    let avg = mean(px);
    let m = lum.iter().sum::<f32>() / SUB_N as f32;

    let glyph = if s.render_mode == RenderMode::Shape && s.detail > 0.0 {
        // Local contrast decides how much shape matters: flat areas fall back to the ramp.
        let mut dev = [0f32; SUB_N];
        let mut var = 0.0;
        for i in 0..SUB_N {
            dev[i] = lum[i] - m;
            var += dev[i] * dev[i];
        }
        let std = (var / SUB_N as f32).sqrt();
        // Shape weight ramps up quickly with local contrast, so most textured cells
        // get shape-matched glyphs and only truly flat areas use the plain ramp.
        let w = s.detail * SHAPE_WEIGHT * (std / SHAPE_FULL_STD).min(1.0);
        if std < SHAPE_MIN_STD || w < 0.02 {
            atlas.lut[(m * 255.0) as usize] as usize
        } else {
            let inv = 1.0 / var.sqrt();
            let mut best = 0;
            let mut best_score = f32::MAX;
            for (gi, g) in atlas.glyphs.iter().enumerate() {
                let mut ncc = 0.0;
                for i in 0..SUB_N {
                    ncc += g.pattern[i] * dev[i];
                }
                let db = atlas.norm_coverage[gi] - m;
                let score = BRIGHTNESS_WEIGHT * db * db - w * ncc * inv;
                if score < best_score {
                    best_score = score;
                    best = gi;
                }
            }
            best
        }
    } else {
        atlas.lut[(m.clamp(0.0, 1.0) * 255.0) as usize] as usize
    };

    // Foreground: the cell colour, optionally pushed towards full brightness so thin
    // glyph strokes still show the hue.
    let fg = match s.color_mode {
        ColorMode::Color => {
            let mx = avg[0].max(avg[1]).max(avg[2]);
            let vivid = if mx > 1e-3 { avg.map(|v| v / mx) } else { avg };
            [0, 1, 2].map(|i| avg[i] + (vivid[i] - avg[i]) * s.vividness)
        }
        ColorMode::Grayscale => [m + (1.0 - m) * s.vividness; 3],
        ColorMode::Mono => scale(s.mono_color, m + (1.0 - m) * s.vividness),
    };
    let bg = match s.bg_mode {
        BgMode::Solid => scale(s.bg_color, 1.0),
        BgMode::Tinted => tone(avg, s).map(|v| v * s.bg_tint),
    };
    Cell {
        glyph: glyph as u16,
        fg: to_u8(fg),
        bg: to_u8(bg),
    }
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// Paint the grid into an RGB24 buffer of `out_w x out_h` (may be larger than the grid;
/// the padding is filled with `pad`).
pub fn render(
    grid: &CellGrid,
    atlas: &GlyphAtlas,
    out_w: usize,
    out_h: usize,
    pad: [u8; 3],
) -> Vec<u8> {
    let (cw, ch) = (atlas.cell_w, atlas.cell_h);
    let mut out = vec![0u8; out_w * out_h * 3];
    out.par_chunks_mut(out_w * 3)
        .enumerate()
        .for_each(|(y, line)| {
            let r = y / ch;
            if r >= grid.rows {
                for p in line.as_chunks_mut::<3>().0 {
                    p.copy_from_slice(&pad);
                }
                return;
            }
            let yy = y % ch;
            let cells = &grid.cells[r * grid.cols..(r + 1) * grid.cols];
            for (c, cell) in cells.iter().enumerate() {
                let dst = &mut line[c * cw * 3..(c + 1) * cw * 3];
                let mask = &atlas.glyphs[cell.glyph as usize].mask[yy * cw..(yy + 1) * cw];
                for (p, &a) in dst.as_chunks_mut::<3>().0.iter_mut().zip(mask) {
                    let a = a as u32;
                    for k in 0..3 {
                        p[k] = ((cell.bg[k] as u32 * (255 - a) + cell.fg[k] as u32 * a + 127) / 255)
                            as u8;
                    }
                }
            }
            for p in line[grid.cols * cw * 3..].as_chunks_mut::<3>().0 {
                p.copy_from_slice(&pad);
            }
        });
    out
}

/// Plain-text version of the grid (no colour).
pub fn to_text(grid: &CellGrid, atlas: &GlyphAtlas) -> String {
    let mut s = String::with_capacity((grid.cols + 1) * grid.rows);
    for r in 0..grid.rows {
        for c in 0..grid.cols {
            let cell = &grid.cells[r * grid.cols + c];
            s.push(atlas.glyphs[cell.glyph as usize].ch);
        }
        s.push('\n');
    }
    s
}

/// Convenience: full frame -> rendered RGB image at even dimensions.
pub fn frame_to_image(frame: &RgbFrame, s: &Settings, atlas: &GlyphAtlas) -> (CellGrid, RgbFrame) {
    let grid = convert(frame, s, atlas);
    let img = grid_to_image(&grid, s, atlas);
    (grid, img)
}

/// Render an already-converted grid at even dimensions.
pub fn grid_to_image(grid: &CellGrid, s: &Settings, atlas: &GlyphAtlas) -> RgbFrame {
    let (w, h) = output_size(grid.cols, grid.rows, atlas);
    let pad = if s.bg_mode == BgMode::Solid {
        s.bg_color
    } else {
        [0, 0, 0]
    };
    let data = render(grid, atlas, w, h, pad);
    RgbFrame {
        width: w,
        height: h,
        data,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aspect_crop_is_centred_and_correct() {
        assert_eq!(Aspect::Source.crop(1920, 1080), (0, 0, 1920, 1080));
        assert_eq!(Aspect::Square.crop(1920, 1080), (420, 0, 1080, 1080));
        assert_eq!(Aspect::Tall9x16.crop(1920, 1080), (656, 0, 608, 1080));
        assert_eq!(Aspect::Ultra21x9.crop(1920, 1080), (0, 128, 1920, 823));
    }

    #[test]
    fn shape_and_brightness_differ_on_edges() {
        let atlas = GlyphAtlas::new(DEFAULT_FONT, 14.0, &Charset::Full.chars("")).unwrap();
        // A diagonal edge: white above the diagonal, black below.
        let (w, h) = (400, 400);
        let mut data = vec![0u8; w * h * 3];
        for y in 0..h {
            for x in 0..w {
                if x > y {
                    data[(y * w + x) * 3..][..3].copy_from_slice(&[255, 255, 255]);
                }
            }
        }
        let frame = RgbFrame {
            width: w,
            height: h,
            data,
        };
        let mut s = Settings {
            columns: 40,
            ..Settings::default()
        };
        s.render_mode = RenderMode::Shape;
        let shape = to_text(&convert(&frame, &s, &atlas), &atlas);
        s.render_mode = RenderMode::Brightness;
        let bright = to_text(&convert(&frame, &s, &atlas), &atlas);
        assert_ne!(shape, bright);
        // Shape mode traces the edge with a few consistent glyphs; the ramp scatters letters.
        let distinct = |t: &str| t.chars().collect::<HashSet<_>>().len();
        assert!(distinct(&shape) < distinct(&bright), "{shape}\n{bright}");
    }
}
