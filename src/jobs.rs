//! Background work: video export, pre-rendering and streaming playback.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use anyhow::{Result, anyhow, bail};
use crossbeam_channel::bounded;
use eframe::egui;

use crate::ascii::{self, CellGrid, CompressedGrid, GlyphAtlas, RgbFrame, Settings};
use crate::matte::Matte;
use crate::video::{EncodeOptions, Encoder, FrameReader, VideoInfo};

/// Loads the background-removal model if the settings ask for it.
fn matte_for(s: &Settings) -> Result<Option<Arc<Matte>>> {
    s.remove_bg.then(|| Matte::shared(s.bg_model)).transpose()
}

/// Grid size and the frame size to decode at so every sample is one decoded pixel.
fn grid_and_sample_size(
    info: &VideoInfo,
    s: &Settings,
    atlas: &GlyphAtlas,
) -> ((usize, usize), (usize, usize)) {
    let (w, h) = info.decode_size();
    let (cols, rows) = ascii::grid_dims(s, w, h, atlas);
    ((cols, rows), (cols * ascii::SUB_W, rows * ascii::SUB_H))
}

/// Converts frames in batches: the matte model is single-threaded, so batches let
/// several frames run through it at once.
struct BatchConverter {
    matte: Option<Arc<Matte>>,
    batch: Vec<RgbFrame>,
    cols: usize,
    rows: usize,
}

impl BatchConverter {
    fn new(s: &Settings, cols: usize, rows: usize) -> Result<Self> {
        Ok(Self {
            matte: matte_for(s)?,
            batch: Vec::new(),
            cols,
            rows,
        })
    }

    fn batch_len(&self) -> usize {
        if self.matte.is_some() {
            rayon::current_num_threads().max(1)
        } else {
            1
        }
    }

    /// Adds a frame; returns converted grids once a batch is full (or when `flush`).
    fn push(
        &mut self,
        frame: Option<RgbFrame>,
        s: &Settings,
        atlas: &GlyphAtlas,
    ) -> Result<Vec<CellGrid>> {
        let flush = frame.is_none();
        self.batch.extend(frame);
        if self.batch.is_empty() || (!flush && self.batch.len() < self.batch_len()) {
            return Ok(Vec::new());
        }
        let mut frames = std::mem::take(&mut self.batch);
        if let Some(m) = &self.matte {
            m.apply_all(&mut frames)?;
        }
        Ok(frames
            .iter()
            .map(|f| ascii::convert_sized(f, self.cols, self.rows, s, atlas))
            .collect())
    }
}

// ---------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------

/// Already-converted frames that an export can use instead of decoding again.
#[derive(Clone)]
pub struct CachedFrames {
    pub grids: Arc<Mutex<Vec<CompressedGrid>>>,
    pub atlas: Arc<GlyphAtlas>,
}

pub struct ExportRequest {
    pub info: VideoInfo,
    pub settings: Settings,
    pub atlas: Arc<GlyphAtlas>,
    pub opts: EncodeOptions,
    pub start: f64,
    pub end: f64,
    pub out: PathBuf,
    pub cached: Option<CachedFrames>,
}

#[derive(Default)]
pub struct ExportProgress {
    pub done: AtomicU64,
    pub total: AtomicU64,
    pub finished: AtomicBool,
    pub cancel: AtomicBool,
    pub error: Mutex<Option<String>>,
    pub started: Mutex<Option<Instant>>,
    pub elapsed_secs: Mutex<f64>,
}

impl ExportProgress {
    pub fn fraction(&self) -> f32 {
        let t = self.total.load(Ordering::Relaxed).max(1);
        (self.done.load(Ordering::Relaxed) as f32 / t as f32).min(1.0)
    }
    /// Frames per second so far.
    pub fn speed(&self) -> f64 {
        let started = *self.started.lock().unwrap();
        match started {
            Some(s) => {
                self.done.load(Ordering::Relaxed) as f64 / s.elapsed().as_secs_f64().max(1e-3)
            }
            None => 0.0,
        }
    }
}

pub struct ExportJob {
    pub progress: Arc<ExportProgress>,
    pub out: PathBuf,
    _handle: JoinHandle<()>,
}

impl ExportJob {
    pub fn start(req: ExportRequest, ctx: egui::Context) -> Self {
        let progress = Arc::new(ExportProgress::default());
        let p = progress.clone();
        let out = req.out.clone();
        let handle = std::thread::spawn(move || {
            let out = req.out.clone();
            let result = run_export(req, &p, &ctx);
            *p.elapsed_secs.lock().unwrap() = p
                .started
                .lock()
                .unwrap()
                .map(|s| s.elapsed().as_secs_f64())
                .unwrap_or(0.0);
            match result {
                Ok(()) if p.cancel.load(Ordering::Relaxed) => {
                    let _ = std::fs::remove_file(&out);
                }
                Ok(()) => {}
                Err(e) => {
                    let _ = std::fs::remove_file(&out);
                    *p.error.lock().unwrap() = Some(format!("{e:#}"));
                }
            }
            p.finished.store(true, Ordering::Relaxed);
            ctx.request_repaint();
        });
        Self {
            progress,
            out,
            _handle: handle,
        }
    }

    pub fn cancel(&self) {
        self.progress.cancel.store(true, Ordering::Relaxed);
    }
}

fn run_export(req: ExportRequest, p: &ExportProgress, ctx: &egui::Context) -> Result<()> {
    let info = &req.info;
    let fps = if req.opts.custom_fps {
        req.opts.fps.clamp(1.0, 240.0)
    } else {
        info.fps
    };
    let duration = (req.end - req.start).max(1.0 / fps);
    let total = (duration * fps).round().max(1.0) as u64;
    p.total.store(total, Ordering::Relaxed);
    *p.started.lock().unwrap() = Some(Instant::now());

    let ((cols, rows), sample) = grid_and_sample_size(info, &req.settings, &req.atlas);
    let atlas = req
        .cached
        .as_ref()
        .map_or(req.atlas.clone(), |c| c.atlas.clone());
    let (out_w, out_h) = ascii::output_size(cols, rows, &req.settings, &atlas);

    let audio =
        (req.opts.audio && info.has_audio).then_some((info.path.as_path(), req.start, duration));
    let encoder = Encoder::spawn(&req.out, out_w, out_h, fps, &req.opts, audio)?;
    let encoder_kill = encoder.killer();

    // Stage 1 (this thread): produce grids, from the cache or by decoding + converting.
    // Stage 2: render to pixels. Stage 3: encode.
    let (grid_tx, grid_rx) = bounded::<CellGrid>(4);
    let (img_tx, img_rx) = bounded::<Vec<u8>>(4);

    let render_settings = req.settings.clone();
    let render_atlas = atlas.clone();
    let render = std::thread::spawn(move || -> Result<()> {
        for grid in grid_rx {
            let img = ascii::render(&grid, &render_settings, &render_atlas);
            if (img.width, img.height) != (out_w, out_h) {
                bail!("frame size changed mid-stream");
            }
            if img_tx.send(img.data).is_err() {
                break; // encoder died; its error is reported below
            }
        }
        Ok(())
    });
    let encode = std::thread::spawn(move || -> Result<()> {
        let mut encoder = encoder;
        for img in img_rx {
            encoder.write_frame(&img)?;
        }
        encoder.finish()
    });

    let send = |grid: CellGrid| -> bool {
        if grid_tx.send(grid).is_err() {
            return false;
        }
        p.done.fetch_add(1, Ordering::Relaxed);
        ctx.request_repaint();
        true
    };

    let mut produce_result = Ok(());
    let mut reader_kill = None;
    if let Some(cache) = &req.cached {
        let first = (req.start * info.fps).round() as usize;
        for i in first..first + total as usize {
            if p.cancel.load(Ordering::Relaxed) {
                break;
            }
            let grid = cache.grids.lock().unwrap().get(i).map(|g| g.decompress());
            let Some(grid) = grid else { break };
            if !send(grid) {
                break;
            }
        }
    } else {
        produce_result = (|| -> Result<()> {
            let mut reader = FrameReader::spawn(
                info,
                req.start,
                Some(duration),
                req.opts.custom_fps.then_some(fps),
                false,
                Some(sample),
            )?;
            reader_kill = Some(reader.killer());
            let mut conv = BatchConverter::new(&req.settings, cols, rows)?;
            loop {
                if p.cancel.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let frame = reader.next_frame()?;
                let end = frame.is_none();
                for g in conv.push(frame, &req.settings, &req.atlas)? {
                    if !send(g) {
                        return Ok(());
                    }
                }
                if end {
                    return Ok(());
                }
            }
        })();
    }
    drop(grid_tx);

    if p.cancel.load(Ordering::Relaxed) {
        if let Some(k) = reader_kill {
            let _ = k.lock().unwrap().kill();
        }
        let _ = encoder_kill.lock().unwrap().kill();
        let _ = render.join();
        let _ = encode.join();
        return Ok(());
    }
    let render_result = render
        .join()
        .unwrap_or_else(|_| Err(anyhow!("render thread panicked")));
    let encode_result = encode
        .join()
        .unwrap_or_else(|_| Err(anyhow!("encoder thread panicked")));
    encode_result?;
    render_result?;
    produce_result?;
    p.done.store(total, Ordering::Relaxed);
    Ok(())
}

// ---------------------------------------------------------------------------
// Streaming playback (fallback when a video is too long to pre-render)
// ---------------------------------------------------------------------------

/// Streams frames at native speed into a shared slot that the UI picks up.
pub struct Player {
    pub latest: Arc<Mutex<Option<(f64, RgbFrame)>>>,
    pub finished: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    kill: Option<Arc<Mutex<std::process::Child>>>,
}

impl Player {
    pub fn start(info: &VideoInfo, start: f64, ctx: egui::Context) -> Result<Self> {
        let mut reader = FrameReader::spawn(info, start, None, None, true, None)?;
        let kill = Some(reader.killer());
        let latest = Arc::new(Mutex::new(None));
        let finished = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (l, f, s, fps) = (latest.clone(), finished.clone(), stop.clone(), info.fps);
        std::thread::spawn(move || {
            let mut n = 0u64;
            while !s.load(Ordering::Relaxed) {
                match reader.next_frame() {
                    Ok(Some(frame)) => {
                        *l.lock().unwrap() = Some((start + n as f64 / fps, frame));
                        n += 1;
                        ctx.request_repaint();
                    }
                    _ => break,
                }
            }
            f.store(true, Ordering::Relaxed);
            ctx.request_repaint();
        });
        Ok(Self {
            latest,
            finished,
            stop,
            kill,
        })
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(k) = self.kill.take() {
            let _ = k.lock().unwrap().kill();
        }
    }
}

// ---------------------------------------------------------------------------
// Pre-rendering
// ---------------------------------------------------------------------------

/// Upper bound for the (uncompressed) cache estimate; above it playback streams instead.
/// The cache is LZ4-compressed, so real memory use is usually well under half of this.
pub const PRERENDER_LIMIT_BYTES: u64 = 2_000_000_000;

/// Uncompressed size the pre-render cache would need for `info` with `settings`.
pub fn prerender_bytes(info: &VideoInfo, settings: &Settings, atlas: &GlyphAtlas) -> u64 {
    let (w, h) = info.decode_size();
    let (cols, rows) = ascii::grid_dims(settings, w, h, atlas);
    (cols * rows * 4) as u64 * info.frame_count
}

/// Converts every frame of a video ahead of time so playback only has to paint.
/// Only glyphs and cell colours are cached: colour settings and the aspect crop are
/// applied when drawing, so changing them needs no re-render.
pub struct Prerender {
    /// The settings these grids were converted with.
    pub settings: Settings,
    /// The atlas the glyph indices refer to.
    pub atlas: Arc<GlyphAtlas>,
    grids: Arc<Mutex<Vec<CompressedGrid>>>,
    bytes: Arc<AtomicUsize>,
    pub total: u64,
    pub finished: Arc<AtomicBool>,
    pub error: Arc<Mutex<Option<String>>>,
    pub started: Instant,
    cancel: Arc<AtomicBool>,
    kill: Arc<Mutex<std::process::Child>>,
}

impl Prerender {
    pub fn start(
        info: &VideoInfo,
        settings: Settings,
        atlas: Arc<GlyphAtlas>,
        ctx: egui::Context,
    ) -> Result<Self> {
        let ((cols, rows), sample) = grid_and_sample_size(info, &settings, &atlas);
        let mut conv = BatchConverter::new(&settings, cols, rows)?;
        let mut reader = FrameReader::spawn(info, 0.0, None, None, false, Some(sample))?;
        let kill = reader.killer();
        let grids = Arc::new(Mutex::new(Vec::with_capacity(info.frame_count as usize)));
        let bytes = Arc::new(AtomicUsize::new(0));
        let finished = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));

        let (frame_tx, frame_rx) = bounded::<RgbFrame>(8);
        let c = cancel.clone();
        let decode_err = error.clone();
        std::thread::spawn(move || {
            loop {
                if c.load(Ordering::Relaxed) {
                    break;
                }
                match reader.next_frame() {
                    Ok(Some(f)) => {
                        if frame_tx.send(f).is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        if !c.load(Ordering::Relaxed) {
                            *decode_err.lock().unwrap() = Some(format!("{e:#}"));
                        }
                        break;
                    }
                }
            }
        });

        let (g, b, f, c, e, s, a) = (
            grids.clone(),
            bytes.clone(),
            finished.clone(),
            cancel.clone(),
            error.clone(),
            settings.clone(),
            atlas.clone(),
        );
        std::thread::spawn(move || {
            let mut last_repaint = Instant::now();
            let mut frames = frame_rx.iter().map(Some).chain(std::iter::once(None));
            for frame in &mut frames {
                if c.load(Ordering::Relaxed) {
                    return;
                }
                match conv.push(frame, &s, &a) {
                    Ok(done) => {
                        for grid in done {
                            let packed = grid.compress();
                            b.fetch_add(packed.bytes(), Ordering::Relaxed);
                            g.lock().unwrap().push(packed);
                        }
                    }
                    Err(err) => {
                        *e.lock().unwrap() = Some(format!("{err:#}"));
                        break;
                    }
                }
                if last_repaint.elapsed().as_millis() > 50 {
                    last_repaint = Instant::now();
                    ctx.request_repaint();
                }
            }
            f.store(true, Ordering::Relaxed);
            ctx.request_repaint();
        });

        Ok(Self {
            settings,
            atlas,
            grids,
            bytes,
            total: info.frame_count,
            finished,
            error,
            started: Instant::now(),
            cancel,
            kill,
        })
    }

    pub fn done(&self) -> usize {
        self.grids.lock().unwrap().len()
    }

    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Relaxed)
    }

    /// Memory used by the cache.
    pub fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }

    /// Frames converted per second so far.
    pub fn speed(&self) -> f64 {
        self.done() as f64 / self.started.elapsed().as_secs_f64().max(1e-3)
    }

    pub fn grid(&self, index: usize) -> Option<CellGrid> {
        self.grids
            .lock()
            .unwrap()
            .get(index)
            .map(|g| g.decompress())
    }

    pub fn frames(&self) -> CachedFrames {
        CachedFrames {
            grids: self.grids.clone(),
            atlas: self.atlas.clone(),
        }
    }
}

impl Drop for Prerender {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        let _ = self.kill.lock().unwrap().kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pre-render speed on a real file: `A2V_BENCH=video.mp4 cargo test --release -- --ignored`.
    #[test]
    #[ignore]
    fn bench_prerender() {
        let Some(path) = std::env::var_os("A2V_BENCH") else {
            return;
        };
        let info = crate::video::probe(std::path::Path::new(&path)).unwrap();
        for remove_bg in [false, true] {
            let settings = Settings {
                remove_bg,
                ..Settings::default()
            };
            if remove_bg && crate::matte::find_model(settings.bg_model).is_none() {
                continue;
            }
            let atlas = Arc::new(
                GlyphAtlas::new(
                    ascii::DEFAULT_FONT,
                    settings.font_size,
                    &settings.charset.chars(""),
                )
                .unwrap(),
            );
            let p = Prerender::start(&info, settings, atlas, egui::Context::default()).unwrap();
            let limit = if remove_bg { 120 } else { usize::MAX };
            while !p.is_finished() && p.done() < limit {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            eprintln!(
                "remove_bg={remove_bg}: {} frames, {:.0} fps, cache {:.1} MB",
                p.done(),
                p.speed(),
                p.bytes() as f64 / 1e6
            );
        }
    }
}
