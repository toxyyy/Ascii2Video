//! The conversion engine: glyph atlas, frame sampling, character selection and rendering.
//!
//! Pipeline for one frame:
//! 1. `sample_grid` area-averages the source frame down to `SUB_W x SUB_H` samples per cell.
//! 2. `convert` picks a glyph per cell and stores the cell's (adjusted) average colour.
//!    This is the expensive step, and the only one that is cached for playback.
//! 3. `render` crops the grid to the output aspect ratio, derives foreground/background
//!    colours from the colour settings, and paints the glyph masks. Colour and aspect
//!    changes therefore never need a re-render.

use std::collections::HashSet;
use std::sync::Arc;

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
/// Cells with less mean opacity than this become empty when the background is removed.
const ALPHA_CUTOFF: f32 = 0.35;

/// A packed RGB24 image, optionally with an alpha mask (from background removal).
#[derive(Clone)]
pub struct RgbFrame {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
    pub alpha: Option<Arc<Vec<u8>>>,
}

impl RgbFrame {
    pub fn new(width: usize, height: usize, data: Vec<u8>) -> Self {
        Self {
            width,
            height,
            data,
            alpha: None,
        }
    }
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
    pub fn ratio(self) -> Option<f64> {
        match self {
            Self::Source => None,
            Self::Wide16x9 => Some(16.0 / 9.0),
            Self::Tall9x16 => Some(9.0 / 16.0),
            Self::Square => Some(1.0),
            Self::Classic4x3 => Some(4.0 / 3.0),
            Self::Ultra21x9 => Some(21.0 / 9.0),
        }
    }
    /// Centred crop `(x, y, w, h)` of a `w x h` area that has this aspect ratio.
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BgModel {
    /// U²-Net-p: small and fast.
    Fast,
    /// IS-Net general use: large, slow, clean edges.
    Quality,
}

impl BgModel {
    pub const ALL: [Self; 2] = [Self::Fast, Self::Quality];
    pub fn label(self) -> &'static str {
        match self {
            Self::Fast => "Fast (U²-Net-p, 4.6 MB)",
            Self::Quality => "High quality (IS-Net, 179 MB, slow)",
        }
    }
    pub fn file_name(self) -> &'static str {
        match self {
            Self::Fast => "u2netp.onnx",
            Self::Quality => "isnet-general-use.onnx",
        }
    }
    pub fn url(self) -> String {
        format!(
            "https://github.com/danielgatis/rembg/releases/download/v0.0.0/{}",
            self.file_name()
        )
    }
    pub fn size_bytes(self) -> u64 {
        match self {
            Self::Fast => 4_574_861,
            Self::Quality => 178_648_008,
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
    pub remove_bg: bool,
    pub bg_model: BgModel,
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
            remove_bg: false,
            bg_model: BgModel::Fast,
        }
    }
}

/// The settings that change which glyphs are chosen. Only these need a re-render;
/// everything else (colours, background, aspect) is applied when drawing.
#[derive(Clone, Debug, PartialEq)]
pub struct ConvertKey {
    columns: usize,
    font_size: u32,
    render_mode: RenderMode,
    chars: String,
    detail: u32,
    adjust: [u32; 4],
    invert: bool,
    remove_bg: Option<BgModel>,
}

impl Settings {
    /// Anything that requires the glyph atlas to be rebuilt.
    pub fn atlas_key(&self) -> (u32, String) {
        (
            self.font_size.to_bits(),
            self.charset.chars(&self.custom_chars),
        )
    }

    pub fn convert_key(&self) -> ConvertKey {
        ConvertKey {
            columns: self.columns,
            font_size: self.font_size.to_bits(),
            render_mode: self.render_mode,
            chars: self.charset.chars(&self.custom_chars),
            detail: if self.render_mode == RenderMode::Shape {
                self.detail.to_bits()
            } else {
                0
            },
            adjust: [self.brightness, self.contrast, self.gamma, self.saturation].map(f32::to_bits),
            invert: self.invert,
            remove_bg: self.remove_bg.then_some(self.bg_model),
        }
    }

    /// Copies the glyph-affecting settings from `other`, keeping this one's colours/aspect.
    pub fn take_convert_settings(&mut self, other: &Settings) {
        self.columns = other.columns;
        self.font_size = other.font_size;
        self.render_mode = other.render_mode;
        self.charset = other.charset;
        self.custom_chars = other.custom_chars.clone();
        self.detail = other.detail;
        self.brightness = other.brightness;
        self.contrast = other.contrast;
        self.gamma = other.gamma;
        self.saturation = other.saturation;
        self.invert = other.invert;
        self.remove_bg = other.remove_bg;
        self.bg_model = other.bg_model;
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
    lut: Vec<u8>,
    /// Index of the space glyph, used for removed background.
    space: u8,
}

pub const DEFAULT_FONT: &[u8] = epaint_default_fonts::HACK_REGULAR;
/// Cells store the glyph index in a byte.
const MAX_GLYPHS: usize = 255;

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
        // Always include a space so removed background has somewhere to go.
        for ch in chars.chars().chain(std::iter::once(' ')) {
            if glyphs.len() >= MAX_GLYPHS {
                break;
            }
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
        let space = glyphs.iter().position(|g| g.ch == ' ').unwrap_or(0) as u8;
        Ok(Self::finish(cell_w, cell_h, glyphs, space))
    }

    fn finish(cell_w: usize, cell_h: usize, glyphs: Vec<Glyph>, space: u8) -> Self {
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
                best as u8
            })
            .collect();
        Self {
            cell_w,
            cell_h,
            glyphs,
            norm_coverage,
            lut,
            space,
        }
    }

    /// A copy with every glyph mask area-resampled by `scale` (< 1), for drawing previews
    /// at screen size instead of full output resolution.
    pub fn scaled(&self, scale: f32) -> Self {
        let cw = ((self.cell_w as f32 * scale).round() as usize).max(1);
        let ch = ((self.cell_h as f32 * scale).round() as usize).max(1);
        let glyphs = self
            .glyphs
            .iter()
            .map(|g| Glyph {
                ch: g.ch,
                mask: resample_mask(&g.mask, self.cell_w, self.cell_h, cw, ch),
                coverage: g.coverage,
                pattern: g.pattern,
            })
            .collect();
        Self {
            cell_w: cw,
            cell_h: ch,
            glyphs,
            norm_coverage: self.norm_coverage.clone(),
            lut: self.lut.clone(),
            space: self.space,
        }
    }
}

/// Character cell size `(w, h)` in pixels for the built-in font at `px`.
pub fn cell_size(px: f32) -> (usize, usize) {
    GlyphAtlas::new(DEFAULT_FONT, px, " ").map_or((8, 16), |a| (a.cell_w, a.cell_h))
}

/// Area-average resample of a coverage mask.
fn resample_mask(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
    let mut out = vec![0u8; dw * dh];
    for y in 0..dh {
        let (y0, y1) = (
            y * sh / dh,
            ((y + 1) * sh / dh).max(y * sh / dh + 1).min(sh),
        );
        for x in 0..dw {
            let (x0, x1) = (
                x * sw / dw,
                ((x + 1) * sw / dw).max(x * sw / dw + 1).min(sw),
            );
            let mut sum = 0u32;
            for yy in y0..y1 {
                for xx in x0..x1 {
                    sum += src[yy * sw + xx] as u32;
                }
            }
            out[y * dw + x] = (sum / ((y1 - y0) * (x1 - x0)) as u32) as u8;
        }
    }
    out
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
    let mut out = v.map(|x| x - mean);
    let norm = out.iter().map(|x| x * x).sum::<f32>().sqrt();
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

/// One character cell: glyph index and the cell's average (adjusted) colour.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Cell {
    pub glyph: u8,
    pub color: [u8; 3],
}

#[derive(Clone)]
pub struct CellGrid {
    pub cols: usize,
    pub rows: usize,
    pub cells: Vec<Cell>,
}

impl CellGrid {
    /// LZ4-compressed form for the playback cache.
    pub fn compress(&self) -> CompressedGrid {
        let mut raw = Vec::with_capacity(self.cells.len() * 4);
        for c in &self.cells {
            raw.extend_from_slice(&[c.glyph, c.color[0], c.color[1], c.color[2]]);
        }
        CompressedGrid {
            cols: self.cols,
            rows: self.rows,
            data: lz4_flex::compress_prepend_size(&raw),
        }
    }
}

pub struct CompressedGrid {
    cols: usize,
    rows: usize,
    data: Vec<u8>,
}

impl CompressedGrid {
    pub fn bytes(&self) -> usize {
        self.data.len()
    }
    pub fn decompress(&self) -> CellGrid {
        let raw = lz4_flex::decompress_size_prepended(&self.data).unwrap_or_default();
        let cells = raw
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| Cell {
                glyph: c[0],
                color: [c[1], c[2], c[3]],
            })
            .collect();
        CellGrid {
            cols: self.cols,
            rows: self.rows,
            cells,
        }
    }
}

/// Number of rows that keeps the source aspect ratio for a given column count.
pub fn grid_rows(cols: usize, src_w: usize, src_h: usize, atlas: &GlyphAtlas) -> usize {
    let r = cols as f64 * src_h as f64 / src_w.max(1) as f64 * atlas.cell_w as f64
        / atlas.cell_h as f64;
    (r.round() as usize).max(1)
}

/// Full (uncropped) grid size `(cols, rows)` for a source of `src_w x src_h`.
pub fn grid_dims(s: &Settings, src_w: usize, src_h: usize, atlas: &GlyphAtlas) -> (usize, usize) {
    let cols = s.columns.max(1);
    (cols, grid_rows(cols, src_w, src_h, atlas))
}

/// The cells `(col, row, cols, rows)` that remain after cropping a grid to `aspect`.
pub fn visible_cells(
    cols: usize,
    rows: usize,
    aspect: Aspect,
    atlas: &GlyphAtlas,
) -> (usize, usize, usize, usize) {
    let (cw, ch) = (atlas.cell_w, atlas.cell_h);
    let (x, y, w, h) = aspect.crop(cols * cw, rows * ch);
    let vc = ((w as f64 / cw as f64).round() as usize).clamp(1, cols);
    let vr = ((h as f64 / ch as f64).round() as usize).clamp(1, rows);
    let c0 = ((x as f64 / cw as f64).round() as usize).min(cols - vc);
    let r0 = ((y as f64 / ch as f64).round() as usize).min(rows - vr);
    (c0, r0, vc, vr)
}

/// Output image size for a grid with `s`'s aspect crop, rounded up to even numbers.
pub fn output_size(cols: usize, rows: usize, s: &Settings, atlas: &GlyphAtlas) -> (usize, usize) {
    let (_, _, vc, vr) = visible_cells(cols, rows, s.aspect, atlas);
    let w = vc * atlas.cell_w;
    let h = vr * atlas.cell_h;
    (w + (w & 1), h + (h & 1))
}

/// Area-average `frame` into an `out_w x out_h` grid of 0..1 RGBA (alpha = 1 without a mask).
fn sample_grid(frame: &RgbFrame, out_w: usize, out_h: usize) -> Vec<[f32; 4]> {
    let (sw, sh) = (frame.width, frame.height);
    let alpha = frame.alpha.as_deref();
    // Fast path: the decoder already scaled the frame to the sample grid.
    if (sw, sh) == (out_w, out_h) {
        return (0..out_w * out_h)
            .into_par_iter()
            .map(|i| {
                let p = &frame.data[i * 3..i * 3 + 3];
                let a = alpha.map_or(1.0, |a| a[i] as f32 / 255.0);
                [
                    p[0] as f32 / 255.0,
                    p[1] as f32 / 255.0,
                    p[2] as f32 / 255.0,
                    a,
                ]
            })
            .collect();
    }
    let span = |i: usize, src: usize, out: usize| {
        let a = i * src / out;
        let b = ((i + 1) * src / out).max(a + 1).min(src);
        (a, b)
    };
    let xs: Vec<(usize, usize)> = (0..out_w).map(|i| span(i, sw, out_w)).collect();
    let mut out = vec![[0f32; 4]; out_w * out_h];
    out.par_chunks_mut(out_w).enumerate().for_each(|(oy, row)| {
        let (y0, y1) = span(oy, sh, out_h);
        let mut acc = vec![[0u32; 4]; out_w];
        for y in y0..y1 {
            let src = &frame.data[y * sw * 3..(y + 1) * sw * 3];
            let arow = alpha.map(|a| &a[y * sw..(y + 1) * sw]);
            for (ox, &(x0, x1)) in xs.iter().enumerate() {
                let a = &mut acc[ox];
                for p in src[x0 * 3..x1 * 3].as_chunks::<3>().0 {
                    a[0] += p[0] as u32;
                    a[1] += p[1] as u32;
                    a[2] += p[2] as u32;
                }
                a[3] += match arow {
                    Some(r) => r[x0..x1].iter().map(|&v| v as u32).sum(),
                    None => 255 * (x1 - x0) as u32,
                };
            }
        }
        let rows = (y1 - y0) as f32;
        for (ox, o) in row.iter_mut().enumerate() {
            let n = rows * (xs[ox].1 - xs[ox].0) as f32 * 255.0;
            *o = acc[ox].map(|v| v as f32 / n);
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

/// Convert a source frame into a (full, uncropped) grid of glyphs + colours.
pub fn convert(frame: &RgbFrame, s: &Settings, atlas: &GlyphAtlas) -> CellGrid {
    let (cols, rows) = grid_dims(s, frame.width, frame.height, atlas);
    convert_sized(frame, cols, rows, s, atlas)
}

/// Like `convert`, with an explicit grid size. Frames decoded at `sample_size` use this,
/// since their pixel aspect no longer matches the source.
pub fn convert_sized(
    frame: &RgbFrame,
    cols: usize,
    rows: usize,
    s: &Settings,
    atlas: &GlyphAtlas,
) -> CellGrid {
    let gw = cols * SUB_W;
    let samples = sample_grid(frame, gw, rows * SUB_H);
    let adj = Adjust::new(s);

    let mut cells = vec![Cell::default(); cols * rows];
    cells.par_chunks_mut(cols).enumerate().for_each(|(r, row)| {
        let mut px = [[0f32; 3]; SUB_N];
        let mut lum = [0f32; SUB_N];
        for (c, cell) in row.iter_mut().enumerate() {
            let mut alpha = 0.0;
            for sy in 0..SUB_H {
                let base = (r * SUB_H + sy) * gw + c * SUB_W;
                for sx in 0..SUB_W {
                    let i = sy * SUB_W + sx;
                    let [cr, cg, cb, a] = samples[base + sx];
                    // Removed background fades to black after the adjustments,
                    // so "invert" can't turn it white.
                    px[i] = adj.apply([cr, cg, cb]).map(|v| v * a);
                    lum[i] = luma(px[i]);
                    alpha += a;
                }
            }
            *cell = if alpha / (SUB_N as f32) < ALPHA_CUTOFF {
                Cell {
                    glyph: atlas.space,
                    color: [0, 0, 0],
                }
            } else {
                char_cell(&px, &lum, s, atlas)
            };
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

fn char_cell(px: &[[f32; 3]; SUB_N], lum: &[f32; SUB_N], s: &Settings, atlas: &GlyphAtlas) -> Cell {
    let avg = mean(px);
    let m = lum.iter().sum::<f32>() / SUB_N as f32;

    let glyph = if s.render_mode == RenderMode::Shape && s.detail > 0.0 {
        // Local contrast decides how much shape matters: flat areas fall back to the ramp.
        let dev = lum.map(|l| l - m);
        let var: f32 = dev.iter().map(|d| d * d).sum();
        let std = (var / SUB_N as f32).sqrt();
        let w = s.detail * SHAPE_WEIGHT * (std / SHAPE_FULL_STD).min(1.0);
        if std < SHAPE_MIN_STD || w < 0.02 {
            atlas.lut[(m.clamp(0.0, 1.0) * 255.0) as usize]
        } else {
            let inv = 1.0 / var.sqrt();
            let mut best = 0;
            let mut best_score = f32::MAX;
            for (gi, g) in atlas.glyphs.iter().enumerate() {
                let ncc: f32 = g.pattern.iter().zip(&dev).map(|(p, d)| p * d).sum();
                let db = atlas.norm_coverage[gi] - m;
                let score = BRIGHTNESS_WEIGHT * db * db - w * ncc * inv;
                if score < best_score {
                    best_score = score;
                    best = gi;
                }
            }
            best as u8
        }
    } else {
        atlas.lut[(m.clamp(0.0, 1.0) * 255.0) as usize]
    };
    Cell {
        glyph,
        color: to_u8(avg),
    }
}

/// Foreground and background colour for a cell, from the colour settings.
#[inline]
fn cell_colors(c: [u8; 3], s: &Settings) -> ([u8; 3], [u8; 3]) {
    let avg = scale(c, 1.0);
    let m = luma(avg);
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
        BgMode::Tinted => match s.color_mode {
            ColorMode::Color => avg,
            ColorMode::Grayscale => [m; 3],
            ColorMode::Mono => scale(s.mono_color, m),
        }
        .map(|v| v * s.bg_tint),
    };
    (to_u8(fg), to_u8(bg))
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// Paint the aspect-cropped grid into an RGB24 image (even dimensions).
pub fn render(grid: &CellGrid, s: &Settings, atlas: &GlyphAtlas) -> RgbFrame {
    let (c0, r0, vc, vr) = visible_cells(grid.cols, grid.rows, s.aspect, atlas);
    let (cw, ch) = (atlas.cell_w, atlas.cell_h);
    let (w, h) = (vc * cw, vr * ch);
    let (out_w, out_h) = (w + (w & 1), h + (h & 1));
    let pad = if s.bg_mode == BgMode::Solid {
        s.bg_color
    } else {
        [0, 0, 0]
    };
    let mut out = vec![0u8; out_w * out_h * 3];
    out.par_chunks_mut(out_w * 3)
        .enumerate()
        .for_each(|(y, line)| {
            let r = y / ch;
            if r >= vr {
                for p in line.as_chunks_mut::<3>().0 {
                    p.copy_from_slice(&pad);
                }
                return;
            }
            let yy = y % ch;
            let start = (r0 + r) * grid.cols + c0;
            for (c, cell) in grid.cells[start..start + vc].iter().enumerate() {
                let (fg, bg) = cell_colors(cell.color, s);
                let dst = &mut line[c * cw * 3..(c + 1) * cw * 3];
                let mask = &atlas.glyphs[cell.glyph as usize].mask[yy * cw..(yy + 1) * cw];
                for (p, &a) in dst.as_chunks_mut::<3>().0.iter_mut().zip(mask) {
                    let a = a as u32;
                    *p = [0, 1, 2]
                        .map(|k| ((bg[k] as u32 * (255 - a) + fg[k] as u32 * a + 127) / 255) as u8);
                }
            }
            for p in line[vc * cw * 3..].as_chunks_mut::<3>().0 {
                p.copy_from_slice(&pad);
            }
        });
    RgbFrame::new(out_w, out_h, out)
}

/// Plain-text version of the (aspect-cropped) grid, without colour.
pub fn to_text(grid: &CellGrid, s: &Settings, atlas: &GlyphAtlas) -> String {
    let (c0, r0, vc, vr) = visible_cells(grid.cols, grid.rows, s.aspect, atlas);
    let mut out = String::with_capacity((vc + 1) * vr);
    for r in r0..r0 + vr {
        for c in c0..c0 + vc {
            out.push(atlas.glyphs[grid.cells[r * grid.cols + c].glyph as usize].ch);
        }
        out.push('\n');
    }
    out
}

/// Convenience: full frame -> grid + rendered RGB image.
pub fn frame_to_image(frame: &RgbFrame, s: &Settings, atlas: &GlyphAtlas) -> (CellGrid, RgbFrame) {
    let grid = convert(frame, s, atlas);
    let img = render(&grid, s, atlas);
    (grid, img)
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

    fn diagonal_frame() -> RgbFrame {
        let (w, h) = (400, 400);
        let mut data = vec![0u8; w * h * 3];
        for y in 0..h {
            for x in 0..w {
                if x > y {
                    data[(y * w + x) * 3..][..3].copy_from_slice(&[255, 255, 255]);
                }
            }
        }
        RgbFrame::new(w, h, data)
    }

    #[test]
    fn shape_and_brightness_differ_on_edges() {
        let atlas = GlyphAtlas::new(DEFAULT_FONT, 14.0, &Charset::Full.chars("")).unwrap();
        let frame = diagonal_frame();
        let mut s = Settings {
            columns: 40,
            ..Settings::default()
        };
        s.render_mode = RenderMode::Shape;
        let shape = to_text(&convert(&frame, &s, &atlas), &s, &atlas);
        s.render_mode = RenderMode::Brightness;
        let bright = to_text(&convert(&frame, &s, &atlas), &s, &atlas);
        assert_ne!(shape, bright);
        // Shape mode traces the edge with a few consistent glyphs; the ramp scatters letters.
        let distinct = |t: &str| t.chars().collect::<HashSet<_>>().len();
        assert!(distinct(&shape) < distinct(&bright), "{shape}\n{bright}");
    }

    #[test]
    fn compression_round_trips() {
        let atlas = GlyphAtlas::new(DEFAULT_FONT, 14.0, &Charset::Full.chars("")).unwrap();
        let grid = convert(&diagonal_frame(), &Settings::default(), &atlas);
        let packed = grid.compress();
        assert!(packed.bytes() < grid.cells.len() * 4);
        assert_eq!(packed.decompress().cells, grid.cells);
    }

    #[test]
    fn aspect_crop_on_grid() {
        let atlas = GlyphAtlas::new(DEFAULT_FONT, 14.0, &Charset::Full.chars("")).unwrap();
        let (_, _, vc, vr) = visible_cells(200, 53, Aspect::Square, &atlas);
        let (w, h) = (vc * atlas.cell_w, vr * atlas.cell_h);
        assert!((w as f64 / h as f64 - 1.0).abs() < 0.05, "{w}x{h}");
    }

    #[test]
    fn removed_background_is_blank() {
        let atlas = GlyphAtlas::new(DEFAULT_FONT, 14.0, &Charset::Full.chars("")).unwrap();
        let mut frame = RgbFrame::new(80, 80, vec![200; 80 * 80 * 3]);
        frame.alpha = Some(Arc::new(vec![0; 80 * 80]));
        let s = Settings {
            columns: 10,
            invert: true,
            ..Settings::default()
        };
        let text = to_text(&convert(&frame, &s, &atlas), &s, &atlas);
        assert!(text.chars().all(|c| c == ' ' || c == '\n'));
    }

    #[test]
    fn scaled_atlas_keeps_glyph_order() {
        let atlas = GlyphAtlas::new(DEFAULT_FONT, 14.0, &Charset::Full.chars("")).unwrap();
        let small = atlas.scaled(0.5);
        assert_eq!(small.glyphs.len(), atlas.glyphs.len());
        assert_eq!(small.cell_w, (atlas.cell_w as f32 * 0.5).round() as usize);
    }
}
