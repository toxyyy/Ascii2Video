//! Background work: video export, pre-rendering and streaming playback.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use anyhow::Result;
use crossbeam_channel::bounded;
use eframe::egui;

use crate::ascii::{self, CellGrid, GlyphAtlas, RgbFrame, Settings};
use crate::video::{EncodeOptions, Encoder, FrameReader, VideoInfo};

// ---------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------

pub struct ExportRequest {
    pub info: VideoInfo,
    pub settings: Settings,
    pub atlas: Arc<GlyphAtlas>,
    pub opts: EncodeOptions,
    pub start: f64,
    pub end: f64,
    pub out: PathBuf,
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
    let total = if info.is_still() {
        1
    } else {
        (duration * fps).round().max(1.0) as u64
    };
    p.total.store(total, Ordering::Relaxed);
    *p.started.lock().unwrap() = Some(Instant::now());

    let mut reader = FrameReader::spawn(
        info,
        req.start,
        Some(duration),
        req.opts.custom_fps.then_some(fps),
        false,
    )?;
    let (cols, rows) = ascii::grid_dims(&req.settings, reader.width, reader.height, &req.atlas);
    let (out_w, out_h) = ascii::output_size(cols, rows, &req.atlas);

    let audio =
        (req.opts.audio && info.has_audio).then_some((info.path.as_path(), req.start, duration));
    let encoder = Encoder::spawn(&req.out, out_w, out_h, fps, &req.opts, audio)?;
    let reader_kill = reader.killer();
    let encoder_kill = encoder.killer();

    // Three-stage pipeline: decode thread -> convert (this thread, parallel inside) -> encode thread.
    let (frame_tx, frame_rx) = bounded::<RgbFrame>(4);
    let (img_tx, img_rx) = bounded::<Vec<u8>>(4);

    let decode = std::thread::spawn(move || -> Result<()> {
        while let Some(f) = reader.next_frame()? {
            if frame_tx.send(f).is_err() {
                break;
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

    let mut convert_result = Ok(());
    for frame in frame_rx.iter() {
        if p.cancel.load(Ordering::Relaxed) {
            break;
        }
        let (_, img) = ascii::frame_to_image(&frame, &req.settings, &req.atlas);
        if img.width != out_w || img.height != out_h {
            convert_result = Err(anyhow::anyhow!("frame size changed mid-stream"));
            break;
        }
        if img_tx.send(img.data).is_err() {
            break; // encoder died; its error is reported below
        }
        p.done.fetch_add(1, Ordering::Relaxed);
        ctx.request_repaint();
    }
    drop(frame_rx);
    drop(img_tx);

    if p.cancel.load(Ordering::Relaxed) {
        let _ = reader_kill.lock().unwrap().kill();
        let _ = encoder_kill.lock().unwrap().kill();
        let _ = decode.join();
        let _ = encode.join();
        return Ok(());
    }
    let decode_result = decode
        .join()
        .unwrap_or_else(|_| Err(anyhow::anyhow!("decoder thread panicked")));
    let encode_result = encode
        .join()
        .unwrap_or_else(|_| Err(anyhow::anyhow!("encoder thread panicked")));
    encode_result?;
    decode_result?;
    convert_result?;
    p.done.store(total, Ordering::Relaxed);
    Ok(())
}

// ---------------------------------------------------------------------------
// Playback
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
        let mut reader = FrameReader::spawn(info, start, None, None, true)?;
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

/// Cached character grids are capped at this many bytes; above it the app falls
/// back to streaming playback.
pub const PRERENDER_LIMIT_BYTES: u64 = 1_500_000_000;

/// Estimated memory the pre-render cache would need for `info` with `settings`.
pub fn prerender_bytes(info: &VideoInfo, settings: &Settings, atlas: &GlyphAtlas) -> u64 {
    let (w, h) = info.decode_size();
    let (cols, rows) = ascii::grid_dims(settings, w, h, atlas);
    (cols * rows * std::mem::size_of::<ascii::Cell>()) as u64 * info.frame_count
}

/// Converts every frame of a video ahead of time so playback only has to paint.
pub struct Prerender {
    /// The settings these grids were rendered with.
    pub settings: Settings,
    pub grids: Arc<Mutex<Vec<Arc<CellGrid>>>>,
    pub total: u64,
    pub finished: Arc<AtomicBool>,
    pub error: Arc<Mutex<Option<String>>>,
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
        let mut reader = FrameReader::spawn(info, 0.0, None, None, false)?;
        let kill = reader.killer();
        let grids = Arc::new(Mutex::new(Vec::with_capacity(info.frame_count as usize)));
        let finished = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));

        let (frame_tx, frame_rx) = bounded::<RgbFrame>(4);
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

        let (g, f, c, s) = (
            grids.clone(),
            finished.clone(),
            cancel.clone(),
            settings.clone(),
        );
        std::thread::spawn(move || {
            let mut last_repaint = Instant::now();
            for frame in frame_rx {
                if c.load(Ordering::Relaxed) {
                    return;
                }
                let grid = Arc::new(ascii::convert(&frame, &s, &atlas));
                g.lock().unwrap().push(grid);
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
            grids,
            total: info.frame_count,
            finished,
            error,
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

    pub fn grid(&self, index: usize) -> Option<Arc<CellGrid>> {
        self.grids.lock().unwrap().get(index).cloned()
    }
}

impl Drop for Prerender {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        let _ = self.kill.lock().unwrap().kill();
    }
}
