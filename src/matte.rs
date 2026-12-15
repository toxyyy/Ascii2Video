//! Local background removal with salient-object segmentation models (from the rembg
//! project), run on the CPU with tract. Models are looked up next to the executable
//! (`models/`) or in `%LOCALAPPDATA%\Ascii2Video\models`, and downloaded there on demand.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result, bail};
use rayon::prelude::*;
use tract_onnx::prelude::*;

use crate::ascii::{BgModel, RgbFrame};
use crate::video::command;

type Plan = Arc<TypedRunnableModel>;

pub struct Matte {
    plan: Plan,
    size: usize,
    mean: [f32; 3],
    std: [f32; 3],
}

fn user_models_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("Ascii2Video").join("models"))
}

fn model_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(exe_dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
    {
        dirs.push(exe_dir.join("models"));
    }
    dirs.extend(user_models_dir());
    dirs
}

/// Path of an already-present model file.
pub fn find_model(kind: BgModel) -> Option<PathBuf> {
    model_dirs()
        .into_iter()
        .map(|d| d.join(kind.file_name()))
        .find(|p| p.metadata().is_ok_and(|m| m.len() == kind.size_bytes()))
}

/// A model download running in the background. `downloaded()` reads the partial file size.
pub struct Download {
    pub kind: BgModel,
    partial: PathBuf,
    pub finished: Arc<AtomicBool>,
    pub error: Arc<Mutex<Option<String>>>,
}

impl Download {
    pub fn start(kind: BgModel, ctx: eframe::egui::Context) -> Result<Self> {
        let dir = user_models_dir().context("LOCALAPPDATA is not set")?;
        std::fs::create_dir_all(&dir)?;
        let partial = dir.join(format!("{}.part", kind.file_name()));
        let target = dir.join(kind.file_name());
        let finished = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let (f, e, part) = (finished.clone(), error.clone(), partial.clone());
        std::thread::spawn(move || {
            // curl ships with Windows 10 and later.
            let res = command("curl")
                .args(["-sSL", "--fail", "-o"])
                .arg(&part)
                .arg(kind.url())
                .output();
            let outcome = match res {
                Ok(o) if o.status.success() => match part.metadata().map(|m| m.len()) {
                    Ok(n) if n == kind.size_bytes() => {
                        std::fs::rename(&part, &target).map_err(|e| e.to_string())
                    }
                    Ok(n) => Err(format!("download incomplete ({n} bytes)")),
                    Err(err) => Err(err.to_string()),
                },
                Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
                Err(err) => Err(format!("could not run curl: {err}")),
            };
            if let Err(msg) = outcome {
                let _ = std::fs::remove_file(&part);
                *e.lock().unwrap() = Some(msg);
            }
            f.store(true, Ordering::Relaxed);
            ctx.request_repaint();
        });
        Ok(Self {
            kind,
            partial,
            finished,
            error,
        })
    }

    pub fn fraction(&self) -> f32 {
        let n = self.partial.metadata().map(|m| m.len()).unwrap_or(0);
        (n as f32 / self.kind.size_bytes() as f32).min(1.0)
    }
}

static LOADED: Mutex<Vec<(BgModel, Arc<Matte>)>> = Mutex::new(Vec::new());

impl Matte {
    /// Loads (once) and returns the model, or an error if it hasn't been downloaded.
    pub fn shared(kind: BgModel) -> Result<Arc<Matte>> {
        if let Some((_, m)) = LOADED.lock().unwrap().iter().find(|(k, _)| *k == kind) {
            return Ok(m.clone());
        }
        let path = find_model(kind)
            .with_context(|| format!("the {} model has not been downloaded", kind.file_name()))?;
        let (size, mean, std) = match kind {
            BgModel::Fast => (320, [0.485, 0.456, 0.406], [0.229, 0.224, 0.225]),
            BgModel::Quality => (1024, [0.5, 0.5, 0.5], [1.0, 1.0, 1.0]),
        };
        let plan = tract_onnx::onnx()
            .model_for_path(&path)?
            .with_input_fact(0, f32::fact([1, 3, size, size]).into())?
            .into_optimized()?
            .into_runnable()?;
        let m = Arc::new(Matte {
            plan,
            size,
            mean,
            std,
        });
        LOADED.lock().unwrap().push((kind, m.clone()));
        Ok(m)
    }

    /// Foreground alpha (0..255) at the frame's size.
    pub fn mask(&self, frame: &RgbFrame) -> Result<Vec<u8>> {
        let s = self.size;
        let (w, h) = (frame.width, frame.height);
        if w == 0 || h == 0 {
            bail!("empty frame");
        }
        let max = frame.data.iter().copied().max().unwrap_or(1).max(1) as f32;
        let mut input = vec![0f32; 3 * s * s];
        for y in 0..s {
            let fy = ((y as f32 + 0.5) * h as f32 / s as f32 - 0.5).clamp(0.0, (h - 1) as f32);
            for x in 0..s {
                let fx = ((x as f32 + 0.5) * w as f32 / s as f32 - 0.5).clamp(0.0, (w - 1) as f32);
                let px = bilinear_rgb(frame, fx, fy);
                for c in 0..3 {
                    input[c * s * s + y * s + x] = (px[c] / max - self.mean[c]) / self.std[c];
                }
            }
        }
        let tensor: Tensor = tract_ndarray::Array4::from_shape_vec((1, 3, s, s), input)?.into();
        let out = self.plan.run(tvec!(tensor.into()))?;
        let pred = out[0].to_plain_array_view::<f32>()?;
        let pred: Vec<f32> = pred.iter().copied().collect();
        if pred.len() != s * s {
            bail!("unexpected model output size {}", pred.len());
        }
        let (lo, hi) = pred
            .iter()
            .fold((f32::MAX, f32::MIN), |(a, b), &v| (a.min(v), b.max(v)));
        let range = (hi - lo).max(1e-6);
        let mut mask = vec![0u8; w * h];
        mask.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
            let fy = ((y as f32 + 0.5) * s as f32 / h as f32 - 0.5).clamp(0.0, (s - 1) as f32);
            for (x, m) in row.iter_mut().enumerate() {
                let fx = ((x as f32 + 0.5) * s as f32 / w as f32 - 0.5).clamp(0.0, (s - 1) as f32);
                let v = (bilinear(&pred, s, fx, fy) - lo) / range;
                *m = (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            }
        });
        Ok(mask)
    }

    /// Attaches the foreground mask to `frame`.
    pub fn apply(&self, frame: &mut RgbFrame) -> Result<()> {
        frame.alpha = Some(Arc::new(self.mask(frame)?));
        Ok(())
    }

    /// Masks a batch of frames in parallel (the model itself runs single-threaded).
    pub fn apply_all(&self, frames: &mut [RgbFrame]) -> Result<()> {
        frames.par_iter_mut().try_for_each(|f| self.apply(f))
    }
}

fn bilinear(v: &[f32], s: usize, x: f32, y: f32) -> f32 {
    let (x0, y0) = (x as usize, y as usize);
    let (x1, y1) = ((x0 + 1).min(s - 1), (y0 + 1).min(s - 1));
    let (tx, ty) = (x - x0 as f32, y - y0 as f32);
    let a = v[y0 * s + x0] * (1.0 - tx) + v[y0 * s + x1] * tx;
    let b = v[y1 * s + x0] * (1.0 - tx) + v[y1 * s + x1] * tx;
    a * (1.0 - ty) + b * ty
}

fn bilinear_rgb(f: &RgbFrame, x: f32, y: f32) -> [f32; 3] {
    let (w, h) = (f.width, f.height);
    let (x0, y0) = (x as usize, y as usize);
    let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
    let (tx, ty) = (x - x0 as f32, y - y0 as f32);
    let p = |xx: usize, yy: usize, c: usize| f.data[(yy * w + xx) * 3 + c] as f32;
    [0, 1, 2].map(|c| {
        let a = p(x0, y0, c) * (1.0 - tx) + p(x1, y0, c) * tx;
        let b = p(x0, y1, c) * (1.0 - tx) + p(x1, y1, c) * tx;
        a * (1.0 - ty) + b * ty
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `cargo test --release bench_matte -- --ignored --nocapture` (model must be present).
    #[test]
    #[ignore]
    fn bench_matte() {
        let t0 = std::time::Instant::now();
        let m = Matte::shared(BgModel::Fast).unwrap();
        eprintln!("load {:?}", t0.elapsed());
        let f = RgbFrame::new(800, 424, vec![128; 800 * 424 * 3]);
        for _ in 0..3 {
            let t = std::time::Instant::now();
            m.mask(&f).unwrap();
            eprintln!("single {:?}", t.elapsed());
        }
        let mut frames = vec![f; rayon::current_num_threads()];
        let t = std::time::Instant::now();
        m.apply_all(&mut frames).unwrap();
        eprintln!("batch of {} {:?}", frames.len(), t.elapsed());
    }
}
