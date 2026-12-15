//! The egui front end.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossbeam_channel::{Receiver, bounded};
use eframe::egui::{self, Color32, RichText, TextureHandle, TextureOptions, Vec2};

use crate::ascii::{
    self, Aspect, BgMode, CellGrid, Charset, ColorMode, GlyphAtlas, RenderMode, RgbFrame, Settings,
};
use crate::jobs::{self, ExportJob, ExportRequest, Player, Prerender};
use crate::video::{self, EncodeOptions, VideoCodec, VideoInfo};
use crate::widgets::{self, ACCENT, Icon, IconButton};

const MEDIA_EXTS: &[&str] = &[
    "mp4", "mkv", "mov", "avi", "webm", "m4v", "wmv", "flv", "mpg", "mpeg", "ts", "gif", "png",
    "jpg", "jpeg", "webp", "bmp",
];

/// How far the skip buttons jump.
const SKIP_SECONDS: f64 = 5.0;
/// Wait this long after the last settings change before re-rendering the video.
const RERENDER_DEBOUNCE: Duration = Duration::from_millis(300);

type AtlasKey = (u32, String);

/// Playback from the pre-rendered cache.
struct CachedPlayback {
    started: Instant,
    start_time: f64,
    shown_index: Option<usize>,
}

pub struct AsciiApp {
    settings: Settings,
    encode: EncodeOptions,

    atlas: Arc<GlyphAtlas>,
    atlas_key: AtlasKey,

    video: Option<VideoInfo>,
    source: Option<RgbFrame>,
    time: f64,
    want_time: Option<f64>,
    grab_rx: Option<Receiver<(f64, Result<RgbFrame>)>>,

    /// Pre-rendered character grids for the whole video.
    prerender: Option<Prerender>,
    /// The cache would be too large: use streaming playback instead.
    prerender_too_big: bool,
    last_settings_change: Instant,
    playback: Option<CachedPlayback>,
    /// Fallback streaming player (when the video is too long to pre-render).
    player: Option<Player>,

    texture: Option<TextureHandle>,
    original_tex: Option<TextureHandle>,
    show_original: bool,
    fit: bool,
    dirty: bool,
    last_grid: Option<Arc<CellGrid>>,
    last_image: Option<RgbFrame>,
    convert_ms: f32,

    range: (f64, f64),
    export: Option<ExportJob>,
    message: Option<(String, bool)>,

    ffmpeg_ok: bool,
    /// (h264_nvenc, hevc_nvenc) once probed.
    nvenc: Arc<Mutex<Option<(bool, bool)>>>,
}

impl AsciiApp {
    pub fn new(cc: &eframe::CreationContext<'_>, initial: Option<PathBuf>) -> Self {
        let settings: Settings = cc
            .storage
            .and_then(|s| eframe::get_value(s, "settings"))
            .unwrap_or_default();
        let encode: EncodeOptions = cc
            .storage
            .and_then(|s| eframe::get_value(s, "encode"))
            .unwrap_or_default();

        widgets::apply_theme(&cc.egui_ctx);

        let nvenc = Arc::new(Mutex::new(None));
        let ffmpeg_ok = video::ffmpeg_available();
        if ffmpeg_ok {
            let n = nvenc.clone();
            let ctx = cc.egui_ctx.clone();
            std::thread::spawn(move || {
                let r = (
                    video::encoder_works("h264_nvenc"),
                    video::encoder_works("hevc_nvenc"),
                );
                *n.lock().unwrap() = Some(r);
                ctx.request_repaint();
            });
        }

        let atlas = GlyphAtlas::new(
            ascii::DEFAULT_FONT,
            settings.font_size,
            &settings.charset.chars(&settings.custom_chars),
        )
        .expect("built-in font must load");
        let mut app = Self {
            atlas_key: settings.atlas_key(),
            settings,
            encode,
            atlas: Arc::new(atlas),
            video: None,
            source: None,
            time: 0.0,
            want_time: None,
            grab_rx: None,
            prerender: None,
            prerender_too_big: false,
            last_settings_change: Instant::now(),
            playback: None,
            player: None,
            texture: None,
            original_tex: None,
            show_original: false,
            fit: true,
            dirty: true,
            last_grid: None,
            last_image: None,
            convert_ms: 0.0,
            range: (0.0, 0.0),
            export: None,
            message: None,
            ffmpeg_ok,
            nvenc,
        };
        if let Some(p) = initial {
            app.open(&p, &cc.egui_ctx);
        }
        app
    }

    // -- state helpers ------------------------------------------------------

    fn is_still(&self) -> bool {
        self.video.as_ref().is_some_and(|v| v.is_still())
    }

    fn is_video(&self) -> bool {
        self.video.as_ref().is_some_and(|v| !v.is_still())
    }

    fn is_playing(&self) -> bool {
        self.playback.is_some() || self.player.is_some()
    }

    /// Settings actually used for conversion (stills ignore the aspect option).
    fn effective_settings(&self) -> Settings {
        let mut s = self.settings.clone();
        if !self.is_video() {
            s.aspect = Aspect::Source;
        }
        s
    }

    fn rebuild_atlas(&mut self) {
        let key = self.settings.atlas_key();
        if key == self.atlas_key {
            return;
        }
        if let Ok(a) = GlyphAtlas::new(ascii::DEFAULT_FONT, self.settings.font_size, &key.1) {
            self.atlas = Arc::new(a);
        }
        self.atlas_key = key;
        self.dirty = true;
    }

    fn open(&mut self, path: &Path, ctx: &egui::Context) {
        self.stop_playback();
        self.prerender = None;
        self.prerender_too_big = false;
        match video::probe(path) {
            Ok(info) => {
                self.range = (0.0, info.duration);
                self.time = 0.0;
                self.video = Some(info);
                self.source = None;
                self.texture = None;
                self.last_grid = None;
                self.last_image = None;
                self.message = None;
                // Start pre-rendering right away (no debounce on open).
                self.last_settings_change = Instant::now() - RERENDER_DEBOUNCE;
                self.request_frame(0.0, ctx);
            }
            Err(e) => {
                self.message = Some((format!("Could not open {}: {e:#}", path.display()), true))
            }
        }
    }

    fn request_frame(&mut self, t: f64, ctx: &egui::Context) {
        self.want_time = Some(t);
        self.pump_grab(ctx);
    }

    /// Starts a frame grab if one is wanted and none is running.
    fn pump_grab(&mut self, ctx: &egui::Context) {
        if self.grab_rx.is_some() {
            return;
        }
        let (Some(t), Some(info)) = (self.want_time.take(), self.video.clone()) else {
            return;
        };
        let (tx, rx) = bounded(1);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send((t, video::grab_frame(&info, t)));
            ctx.request_repaint();
        });
        self.grab_rx = Some(rx);
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.grab_rx
            && let Ok((_, res)) = rx.try_recv()
        {
            self.grab_rx = None;
            match res {
                Ok(f) => {
                    // While playing from the cache the source frame is only kept for later edits.
                    let playing_cache = self.playback.is_some();
                    self.set_source(f, ctx);
                    if playing_cache {
                        self.dirty = false;
                    }
                }
                Err(e) => self.message = Some((format!("{e:#}"), true)),
            }
        }
        self.pump_grab(ctx);

        if let Some(p) = &self.player {
            let next = p.latest.lock().unwrap().take();
            let finished = p.finished.load(Ordering::Relaxed);
            if let Some((t, f)) = next {
                self.time = t;
                self.set_source(f, ctx);
            }
            if finished {
                self.player = None;
            }
        }

        if let Some(job) = &self.export
            && job.progress.finished.load(Ordering::Relaxed)
        {
            let p = &job.progress;
            self.message = Some(if let Some(e) = p.error.lock().unwrap().clone() {
                (format!("Export failed: {e}"), true)
            } else if p.cancel.load(Ordering::Relaxed) {
                ("Export cancelled.".into(), false)
            } else {
                (
                    format!(
                        "Exported {} in {:.1}s",
                        job.out.display(),
                        *p.elapsed_secs.lock().unwrap()
                    ),
                    false,
                )
            });
            self.export = None;
        }

        if let Some(p) = &self.prerender
            && let Some(e) = p.error.lock().unwrap().take()
        {
            self.message = Some((format!("Pre-render failed: {e}"), true));
        }
    }

    /// Keeps the pre-render cache in step with the current settings.
    fn update_prerender(&mut self, ctx: &egui::Context) {
        let Some(info) = self.video.clone() else {
            return;
        };
        if info.is_still() || !self.ffmpeg_ok || self.export.is_some() {
            return;
        }
        let eff = self.effective_settings();
        if self.prerender.as_ref().is_some_and(|p| p.settings == eff) {
            return;
        }
        // Settings changed: the old cache is useless, stop it now.
        if self.prerender.is_some() {
            self.prerender = None;
            self.playback = None;
        }
        let since = self.last_settings_change.elapsed();
        if since < RERENDER_DEBOUNCE {
            ctx.request_repaint_after(RERENDER_DEBOUNCE - since);
            return;
        }
        let bytes = jobs::prerender_bytes(&info, &eff, &self.atlas);
        self.prerender_too_big = bytes > jobs::PRERENDER_LIMIT_BYTES;
        if self.prerender_too_big {
            return;
        }
        match Prerender::start(&info, eff, self.atlas.clone(), ctx.clone()) {
            Ok(p) => self.prerender = Some(p),
            Err(e) => self.message = Some((format!("{e:#}"), true)),
        }
    }

    fn set_source(&mut self, f: RgbFrame, ctx: &egui::Context) {
        if self.show_original {
            self.original_tex = Some(ctx.load_texture(
                "original",
                egui::ColorImage::from_rgb([f.width, f.height], &f.data),
                TextureOptions::LINEAR,
            ));
        } else {
            self.original_tex = None;
        }
        self.source = Some(f);
        self.dirty = true;
    }

    fn upload(&mut self, ctx: &egui::Context, grid: Arc<CellGrid>, img: RgbFrame) {
        // Very large outputs can exceed the GPU texture limit; shrink just the preview.
        let max = ctx.input(|i| i.max_texture_side).max(2048);
        let shown = downscale_to_fit(&img, max);
        let ci = egui::ColorImage::from_rgb([shown.width, shown.height], &shown.data);
        let opts = TextureOptions {
            magnification: egui::TextureFilter::Nearest,
            minification: egui::TextureFilter::Linear,
            mipmap_mode: Some(egui::TextureFilter::Linear),
            ..TextureOptions::LINEAR
        };
        match &mut self.texture {
            Some(t) if t.resolution() == [shown.width, shown.height] => t.set(ci, opts),
            _ => self.texture = Some(ctx.load_texture("ascii", ci, opts)),
        }
        self.last_grid = Some(grid);
        self.last_image = Some(img);
    }

    /// Converts the current source frame live (used when paused and while editing).
    fn refresh_preview(&mut self, ctx: &egui::Context) {
        if !self.dirty || self.playback.is_some() {
            return;
        }
        self.dirty = false;
        let Some(src) = &self.source else { return };
        let s = self.effective_settings();
        let t0 = Instant::now();
        let (grid, img) = ascii::frame_to_image(src, &s, &self.atlas);
        self.convert_ms = t0.elapsed().as_secs_f32() * 1000.0;
        self.upload(ctx, Arc::new(grid), img);
    }

    /// Advances cached playback and paints the matching pre-rendered grid.
    fn step_playback(&mut self, ctx: &egui::Context) {
        let (Some(pb), Some(info), Some(pre)) = (&mut self.playback, &self.video, &self.prerender)
        else {
            return;
        };
        let t = pb.start_time + pb.started.elapsed().as_secs_f64();
        if t >= info.duration {
            self.time = info.duration;
            self.stop_playback();
            self.request_frame(self.time, ctx);
            return;
        }
        let index = ((t * info.fps) as usize).min(pre.total.saturating_sub(1) as usize);
        match pre.grid(index) {
            Some(grid) => {
                self.time = t;
                if pb.shown_index != Some(index) {
                    pb.shown_index = Some(index);
                    let s = pre.settings.clone();
                    let t0 = Instant::now();
                    let img = ascii::grid_to_image(&grid, &s, &self.atlas);
                    self.convert_ms = t0.elapsed().as_secs_f32() * 1000.0;
                    self.upload(ctx, grid, img);
                }
            }
            None => {
                // Not rendered yet: hold the clock until it is.
                pb.started = Instant::now();
                pb.start_time = self.time;
            }
        }
        ctx.request_repaint();
    }

    fn stop_playback(&mut self) {
        self.playback = None;
        self.player = None;
    }

    fn toggle_play(&mut self, ctx: &egui::Context) {
        if self.is_playing() {
            self.stop_playback();
            self.request_frame(self.time, ctx);
            return;
        }
        let Some(info) = &self.video else { return };
        if info.is_still() {
            return;
        }
        if self.time >= info.duration - 0.1 {
            self.time = 0.0;
        }
        if self.prerender.is_some() {
            self.playback = Some(CachedPlayback {
                started: Instant::now(),
                start_time: self.time,
                shown_index: None,
            });
        } else {
            match Player::start(info, self.time, ctx.clone()) {
                Ok(p) => self.player = Some(p),
                Err(e) => self.message = Some((format!("{e:#}"), true)),
            }
        }
    }

    fn seek(&mut self, t: f64, ctx: &egui::Context) {
        let Some(info) = &self.video else { return };
        let t = t.clamp(0.0, info.duration);
        self.time = t;
        if let Some(pb) = &mut self.playback {
            pb.started = Instant::now();
            pb.start_time = t;
            pb.shown_index = None;
            return;
        }
        if self.player.is_some() {
            self.player = None;
            self.toggle_play(ctx);
            return;
        }
        // Paused: show the cached frame instantly if we have it, then refine live.
        if let Some(pre) = &self.prerender {
            let index = (t * info.fps) as usize;
            if let Some(grid) = pre.grid(index) {
                let s = pre.settings.clone();
                let img = ascii::grid_to_image(&grid, &s, &self.atlas);
                self.upload(ctx, grid, img);
            }
        }
        self.request_frame(t, ctx);
    }

    fn output_dims(&self) -> Option<(usize, usize, usize, usize)> {
        let info = self.video.as_ref()?;
        let (w, h) = info.decode_size();
        let (cols, rows) = ascii::grid_dims(&self.effective_settings(), w, h, &self.atlas);
        let (ow, oh) = ascii::output_size(cols, rows, &self.atlas);
        Some((cols, rows, ow, oh))
    }

    fn export(&mut self, ctx: &egui::Context) {
        if self.is_still() {
            self.export_image(true);
        } else {
            self.export_video(ctx);
        }
    }

    fn export_video(&mut self, ctx: &egui::Context) {
        let Some(info) = self.video.clone() else {
            return;
        };
        let stem = info
            .path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let Some(out) = rfd::FileDialog::new()
            .set_title("Export ASCII video")
            .add_filter("MP4 video", &["mp4"])
            .add_filter("Matroska video", &["mkv"])
            .set_file_name(format!("{stem}_ascii.mp4"))
            .save_file()
        else {
            return;
        };
        if out == info.path {
            self.message = Some(("Refusing to overwrite the source file.".into(), true));
            return;
        }
        self.stop_playback();
        // Give the export all the CPU; the cache is rebuilt afterwards.
        self.prerender = None;
        self.export = Some(ExportJob::start(
            ExportRequest {
                settings: self.effective_settings(),
                info,
                atlas: self.atlas.clone(),
                opts: self.encode.clone(),
                start: self.range.0,
                end: self.range.1,
                out,
            },
            ctx.clone(),
        ));
        self.message = None;
    }

    /// Saves the current rendered frame as a PNG.
    fn export_image(&mut self, whole_image: bool) {
        let Some(img) = &self.last_image else { return };
        let stem = self
            .video
            .as_ref()
            .and_then(|v| v.path.file_stem())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "frame".into());
        let name = if whole_image {
            format!("{stem}_ascii.png")
        } else {
            format!("{stem}_frame_ascii.png")
        };
        let Some(out) = rfd::FileDialog::new()
            .set_title(if whole_image {
                "Export image"
            } else {
                "Save frame"
            })
            .add_filter("PNG image", &["png"])
            .set_file_name(name)
            .save_file()
        else {
            return;
        };
        if self.video.as_ref().is_some_and(|v| v.path == out) {
            self.message = Some(("Refusing to overwrite the source file.".into(), true));
            return;
        }
        let res = image::save_buffer(
            &out,
            &img.data,
            img.width as u32,
            img.height as u32,
            image::ColorType::Rgb8,
        );
        self.message = Some(match res {
            Ok(()) => (format!("Saved {}", out.display()), false),
            Err(e) => (format!("Could not save PNG: {e}"), true),
        });
    }

    fn pick_file(&mut self, ctx: &egui::Context) {
        if let Some(p) = rfd::FileDialog::new()
            .add_filter("Video or image", MEDIA_EXTS)
            .add_filter("All files", &["*"])
            .pick_file()
        {
            self.open(&p, ctx);
        }
    }

    // -- UI -----------------------------------------------------------------

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            let open = ui.add_enabled(
                self.export.is_none(),
                IconButton::new(Icon::Open).text("Open file…"),
            );
            if open.clicked() {
                self.pick_file(&ctx);
            }
            ui.separator();
            if let Some(info) = &self.video {
                ui.label(RichText::new(info.file_name()).strong());
                let details = if info.is_still() {
                    format!(
                        "{}×{} · {}",
                        info.width,
                        info.height,
                        info.codec.to_uppercase()
                    )
                } else {
                    format!(
                        "{}×{} · {:.2} fps · {} · {}{}",
                        info.width,
                        info.height,
                        info.fps,
                        fmt_time(info.duration),
                        info.codec,
                        if info.has_audio { " · audio" } else { "" }
                    )
                };
                ui.label(RichText::new(details).weak());
            } else {
                ui.label(RichText::new("Open a video or image, or drop one on the window.").weak());
            }
        });
    }

    fn settings_panel(&mut self, ui: &mut egui::Ui) {
        let before = self.settings.clone();
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.add_space(4.0);
            section(ui, "Grid");
            self.grid_section(ui);
            section(ui, "Characters");
            self.chars_section(ui);
            section(ui, "Colour");
            self.color_section(ui);
            section(ui, "Image adjustments");
            self.adjust_section(ui);
            if self.is_video() {
                section(ui, "Video export");
                self.export_section(ui);
            }
            ui.add_space(14.0);
            if ui.button("Reset all settings").clicked() {
                self.settings = Settings::default();
                self.encode = EncodeOptions::default();
            }
            ui.add_space(8.0);
        });
        if self.settings != before {
            self.dirty = true;
            self.last_settings_change = Instant::now();
            if self.playback.is_some() {
                // The cache is about to be rebuilt; pause on the current frame.
                self.playback = None;
            }
            self.rebuild_atlas();
        }
    }

    fn grid_section(&mut self, ui: &mut egui::Ui) {
        let is_video = self.is_video();
        let s = &mut self.settings;
        ui.add(
            egui::Slider::new(&mut s.columns, 20..=600)
                .text("columns")
                .logarithmic(true),
        );
        ui.add(
            egui::Slider::new(&mut s.font_size, 4.0..=32.0)
                .step_by(0.5)
                .text("font size (px)"),
        );
        if is_video {
            egui::ComboBox::from_label("aspect ratio")
                .selected_text(s.aspect.label())
                .show_ui(ui, |ui| {
                    for a in Aspect::ALL {
                        ui.selectable_value(&mut s.aspect, a, a.label());
                    }
                });
            if s.aspect != Aspect::Source {
                ui.label(
                    RichText::new("The source is centre-cropped to this ratio.")
                        .weak()
                        .small(),
                );
            }
        }
        if let Some((cols, rows, w, h)) = self.output_dims() {
            ui.label(RichText::new(format!("{cols}×{rows} characters → {w}×{h} px")).weak());
            if is_video && w.max(h) > self.encode.codec.max_width() {
                ui.colored_label(
                    Color32::YELLOW,
                    format!(
                        "Too large for {}: lower columns or font size.",
                        self.encode.codec.label()
                    ),
                );
            }
        }
    }

    fn chars_section(&mut self, ui: &mut egui::Ui) {
        let s = &mut self.settings;
        egui::ComboBox::from_label("mode")
            .selected_text(s.render_mode.label())
            .show_ui(ui, |ui| {
                for m in RenderMode::ALL {
                    ui.selectable_value(&mut s.render_mode, m, m.label());
                }
            });
        let hint = match s.render_mode {
            RenderMode::Shape => "Edges are traced with matching characters (/ \\ | _ -).",
            RenderMode::Brightness => "Classic ASCII art: character density follows brightness.",
        };
        ui.label(RichText::new(hint).weak().small());
        if s.render_mode == RenderMode::Shape {
            ui.add(egui::Slider::new(&mut s.detail, 0.0..=1.0).text("shape detail"));
        }
        egui::ComboBox::from_label("character set")
            .selected_text(s.charset.label())
            .show_ui(ui, |ui| {
                for c in Charset::ALL {
                    ui.selectable_value(&mut s.charset, c, c.label());
                }
            });
        if s.charset == Charset::Custom {
            ui.horizontal(|ui| {
                ui.label("chars:");
                ui.text_edit_singleline(&mut s.custom_chars);
            });
            ui.label(
                RichText::new("Order doesn't matter: characters are sorted by ink coverage.")
                    .weak()
                    .small(),
            );
        }
    }

    fn color_section(&mut self, ui: &mut egui::Ui) {
        let s = &mut self.settings;
        egui::ComboBox::from_label("colour mode")
            .selected_text(s.color_mode.label())
            .show_ui(ui, |ui| {
                for m in ColorMode::ALL {
                    ui.selectable_value(&mut s.color_mode, m, m.label());
                }
            });
        if s.color_mode == ColorMode::Mono {
            ui.horizontal(|ui| {
                widgets::color_button(ui, &mut s.mono_color);
                ui.label("character colour");
            });
        }
        ui.add(egui::Slider::new(&mut s.vividness, 0.0..=1.0).text("vividness"))
            .on_hover_text(
                "Pushes character colours towards full brightness so thin strokes still show their hue.",
            );
        ui.horizontal(|ui| {
            ui.label("background:");
            ui.selectable_value(&mut s.bg_mode, BgMode::Solid, "Solid");
            ui.selectable_value(&mut s.bg_mode, BgMode::Tinted, "Tinted by image");
        });
        match s.bg_mode {
            BgMode::Solid => {
                ui.horizontal(|ui| {
                    widgets::color_button(ui, &mut s.bg_color);
                    ui.label("background colour");
                });
            }
            BgMode::Tinted => {
                ui.add(egui::Slider::new(&mut s.bg_tint, 0.0..=1.0).text("tint strength"));
            }
        }
    }

    fn adjust_section(&mut self, ui: &mut egui::Ui) {
        let s = &mut self.settings;
        ui.add(egui::Slider::new(&mut s.brightness, -0.5..=0.5).text("brightness"));
        ui.add(egui::Slider::new(&mut s.contrast, 0.2..=3.0).text("contrast"));
        ui.add(egui::Slider::new(&mut s.gamma, 0.2..=3.0).text("gamma"));
        ui.add(egui::Slider::new(&mut s.saturation, 0.0..=3.0).text("saturation"));
        ui.checkbox(&mut s.invert, "invert");
        if ui.small_button("Reset adjustments").clicked() {
            let d = Settings::default();
            (s.brightness, s.contrast, s.gamma, s.saturation, s.invert) =
                (d.brightness, d.contrast, d.gamma, d.saturation, d.invert);
        }
    }

    fn export_section(&mut self, ui: &mut egui::Ui) {
        let nvenc = *self.nvenc.lock().unwrap();
        let e = &mut self.encode;
        egui::ComboBox::from_label("encoder")
            .selected_text(e.codec.label())
            .show_ui(ui, |ui| {
                for c in VideoCodec::ALL {
                    let available = match (c, nvenc) {
                        (VideoCodec::H264Nvenc, Some((h, _))) => h,
                        (VideoCodec::H265Nvenc, Some((_, h))) => h,
                        (VideoCodec::H264Nvenc | VideoCodec::H265Nvenc, None) => false,
                        _ => true,
                    };
                    ui.add_enabled_ui(available, |ui| {
                        ui.selectable_value(&mut e.codec, c, c.label());
                    });
                }
            });
        if nvenc.is_none() && self.ffmpeg_ok {
            ui.label(RichText::new("Checking for NVIDIA encoder…").weak().small());
        }
        let label = if e.codec.is_nvenc() {
            "quality (CQ, lower = better)"
        } else {
            "quality (CRF, lower = better)"
        };
        ui.add(egui::Slider::new(&mut e.quality, 0..=40).text(label));
        ui.checkbox(&mut e.chroma444, "4:4:4 colour (sharper colour text)")
            .on_hover_text(
                "Keeps full colour resolution. Coloured text looks much crisper, but some players (browsers, phones) can't play it.",
            );
        ui.checkbox(&mut e.audio, "include audio");
        ui.horizontal(|ui| {
            ui.checkbox(&mut e.custom_fps, "custom fps");
            ui.add_enabled(
                e.custom_fps,
                egui::DragValue::new(&mut e.fps)
                    .range(1.0..=120.0)
                    .speed(0.5),
            );
        });

        let Some(info) = self.video.clone() else {
            return;
        };
        ui.horizontal(|ui| {
            ui.label("range:");
            let d = info.duration;
            ui.add(
                egui::DragValue::new(&mut self.range.0)
                    .range(0.0..=d)
                    .speed(0.1)
                    .suffix(" s"),
            );
            ui.label("to");
            ui.add(
                egui::DragValue::new(&mut self.range.1)
                    .range(0.0..=d)
                    .speed(0.1)
                    .suffix(" s"),
            );
            if ui.small_button("all").clicked() {
                self.range = (0.0, d);
            }
        });
        ui.horizontal(|ui| {
            if ui.small_button("Set start here").clicked() {
                self.range.0 = self.time;
            }
            if ui.small_button("Set end here").clicked() {
                self.range.1 = self.time;
            }
        });
        if self.range.1 <= self.range.0 {
            self.range.1 = info.duration.max(self.range.0 + 0.1);
        }
    }

    fn timeline(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let Some(info) = self.video.clone() else {
            return;
        };
        ui.horizontal(|ui| {
            let enabled = self.export.is_none();
            ui.add_enabled_ui(enabled, |ui| {
                if self.is_playing() {
                    if ui
                        .add(IconButton::new(Icon::SkipBack))
                        .on_hover_text("Back 5 s")
                        .clicked()
                    {
                        self.seek(self.time - SKIP_SECONDS, &ctx);
                    }
                    if ui
                        .add(IconButton::new(Icon::Pause))
                        .on_hover_text("Pause (Space)")
                        .clicked()
                    {
                        self.toggle_play(&ctx);
                    }
                    if ui
                        .add(IconButton::new(Icon::SkipForward))
                        .on_hover_text("Forward 5 s")
                        .clicked()
                    {
                        self.seek(self.time + SKIP_SECONDS, &ctx);
                    }
                } else if ui
                    .add(IconButton::new(Icon::Play))
                    .on_hover_text("Play (Space)")
                    .clicked()
                {
                    self.toggle_play(&ctx);
                }
            });
            ui.label(
                RichText::new(format!(
                    "{} / {}",
                    fmt_time(self.time),
                    fmt_time(info.duration)
                ))
                .monospace(),
            );
            let mut t = self.time;
            ui.style_mut().spacing.slider_width = (ui.available_width() - 12.0).max(100.0);
            let r =
                ui.add(egui::Slider::new(&mut t, 0.0..=info.duration.max(0.01)).show_value(false));
            if r.changed() {
                self.seek(t, &ctx);
            }
        });
    }

    fn preview(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.fit, true, "Fit");
            ui.selectable_value(&mut self.fit, false, "100%");
            if ui
                .checkbox(&mut self.show_original, "show original")
                .changed()
                && let Some(f) = self.source.clone()
            {
                self.set_source(f, ui.ctx());
            }
            ui.separator();

            let has = self.last_image.is_some();
            if let Some(job) = &self.export {
                let p = &job.progress;
                let done = p.done.load(Ordering::Relaxed);
                let total = p.total.load(Ordering::Relaxed);
                let speed = p.speed();
                let eta = if speed > 0.0 {
                    total.saturating_sub(done) as f64 / speed
                } else {
                    0.0
                };
                ui.add(
                    egui::ProgressBar::new(p.fraction())
                        .desired_width(180.0)
                        .fill(ACCENT.gamma_multiply(0.8))
                        .show_percentage(),
                );
                ui.label(
                    RichText::new(format!(
                        "{done}/{total} · {speed:.0} fps · {}",
                        fmt_time(eta)
                    ))
                    .weak(),
                );
                if ui
                    .add(IconButton::new(Icon::Close).text("Cancel"))
                    .clicked()
                {
                    job.cancel();
                }
            } else {
                let still = self.is_still();
                let too_big = !still
                    && self
                        .output_dims()
                        .is_some_and(|(_, _, w, h)| w.max(h) > self.encode.codec.max_width());
                let label = if still {
                    "Export image"
                } else {
                    "Export video"
                };
                let btn = ui.add_enabled(
                    has && self.ffmpeg_ok && !too_big,
                    IconButton::new(Icon::Export).text(label).accent(),
                );
                if btn.clicked() {
                    self.export(&ctx);
                }
                if !still
                    && ui
                        .add_enabled(has, IconButton::new(Icon::Image).text("Save frame PNG"))
                        .clicked()
                {
                    self.export_image(false);
                }
            }
            if ui
                .add_enabled(has, IconButton::new(Icon::Copy).text("Copy as text"))
                .clicked()
                && let Some(g) = &self.last_grid
            {
                ui.ctx().copy_text(ascii::to_text(g, &self.atlas));
                self.message = Some(("Copied frame as plain text.".into(), false));
            }
            if let Some(img) = &self.last_image {
                ui.label(
                    RichText::new(format!(
                        "{}×{} · {:.1} ms/frame",
                        img.width, img.height, self.convert_ms
                    ))
                    .weak(),
                );
            }
        });
        ui.separator();

        let area = ui.available_rect_before_wrap();
        let tex = if self.show_original {
            self.original_tex.as_ref()
        } else {
            self.texture.as_ref()
        };
        match tex {
            None => {
                ui.centered_and_justified(|ui| {
                    if self.video.is_some() {
                        ui.spinner();
                    } else {
                        ui.label(
                            RichText::new("Drop a video or image here")
                                .size(22.0)
                                .weak(),
                        );
                    }
                });
            }
            Some(tex) => {
                let full = match (&self.last_image, self.show_original) {
                    (Some(img), false) => Vec2::new(img.width as f32, img.height as f32),
                    _ => tex.resolution_vec2(),
                };
                let ppp = ui.ctx().pixels_per_point();
                if self.fit {
                    let avail = ui.available_size();
                    let k = (avail.x / full.x).min(avail.y / full.y).min(1.0 / ppp);
                    ui.centered_and_justified(|ui| {
                        ui.add(egui::Image::from_texture((tex.id(), full * k)));
                    });
                } else {
                    egui::ScrollArea::both().show(ui, |ui| {
                        ui.add(egui::Image::from_texture((tex.id(), full / ppp)));
                    });
                }
            }
        }

        // Pre-render progress over the preview.
        if let Some(pre) = &self.prerender
            && !pre.is_finished()
        {
            let done = pre.done();
            let total = pre.total.max(1) as usize;
            widgets::progress_overlay(
                ui,
                area,
                &format!("Rendering {done} / {total} frames"),
                done as f32 / total as f32,
            );
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        } else if self.is_video()
            && self.prerender.is_none()
            && !self.prerender_too_big
            && self.export.is_none()
        {
            widgets::progress_overlay(ui, area, "Preparing render…", 0.0);
        }
    }
}

fn section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(10.0);
    ui.label(
        RichText::new(title)
            .strong()
            .size(13.5)
            .color(Color32::WHITE),
    );
    ui.add_space(3.0);
}

impl eframe::App for AsciiApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        widgets::resize_edges(&ctx);

        // Drag & drop.
        let dropped = ctx.input(|i| {
            i.raw
                .dropped_files
                .first()
                .map(|f| f.path().to_path_buf())
                .filter(|p| !p.as_os_str().is_empty())
        });
        if let Some(p) = dropped
            && self.export.is_none()
        {
            self.open(&p, &ctx);
        }
        if self.is_video()
            && ctx.input(|i| i.key_pressed(egui::Key::Space))
            && ctx.memory(|m| m.focused().is_none())
        {
            self.toggle_play(&ctx);
        }

        self.poll(&ctx);
        self.update_prerender(&ctx);
        self.step_playback(&ctx);
        self.refresh_preview(&ctx);

        let bar_frame = egui::Frame::new()
            .fill(Color32::BLACK)
            .inner_margin(egui::Margin::ZERO);
        egui::Panel::top("title_bar")
            .exact_size(widgets::TITLE_BAR_HEIGHT)
            .frame(bar_frame)
            .show_separator_line(false)
            .show(ui, widgets::title_bar);
        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.add_space(4.0);
            self.top_bar(ui);
            ui.add_space(4.0);
        });
        egui::Panel::bottom("status").show(ui, |ui| {
            if !self.ffmpeg_ok {
                ui.colored_label(
                    Color32::LIGHT_RED,
                    "FFmpeg was not found on PATH. Install it (e.g. `winget install ffmpeg`) and restart.",
                );
            }
            if self.prerender_too_big && self.is_video() {
                ui.label(
                    RichText::new(
                        "This video is too long to pre-render at these settings; playback streams instead.",
                    )
                    .weak(),
                );
            }
            if let Some((m, err)) = self.message.clone() {
                ui.horizontal(|ui| {
                    ui.colored_label(
                        if err { Color32::LIGHT_RED } else { ACCENT },
                        m,
                    );
                    if ui.small_button("✕").clicked() {
                        self.message = None;
                    }
                });
            }
            ui.add_space(2.0);
        });
        if self.is_video() {
            egui::Panel::bottom("timeline").show(ui, |ui| {
                ui.add_space(5.0);
                self.timeline(ui);
                ui.add_space(5.0);
            });
        }
        egui::Panel::left("settings")
            .resizable(true)
            .default_size(330.0)
            .min_size(270.0)
            .show(ui, |ui| self.settings_panel(ui));
        egui::CentralPanel::default().show(ui, |ui| self.preview(ui));

        // Thin window border (the native one is gone).
        if !ctx.input(|i| i.viewport().maximized.unwrap_or(false)) {
            let r = ctx.content_rect();
            ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::unique("border"),
            ))
            .rect_stroke(
                r,
                0.0,
                egui::Stroke::new(1.0, Color32::from_rgb(40, 40, 40)),
                egui::StrokeKind::Inside,
            );
        }
        widgets::drop_overlay(&ctx);
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, "settings", &self.settings);
        eframe::set_value(storage, "encode", &self.encode);
    }
}

fn fmt_time(s: f64) -> String {
    let s = s.max(0.0);
    let m = (s / 60.0).floor();
    format!("{}:{:05.2}", m as u64, s - m * 60.0)
}

/// Box-downscale by an integer factor so the image fits within `max` on both sides.
fn downscale_to_fit(img: &RgbFrame, max: usize) -> std::borrow::Cow<'_, RgbFrame> {
    let k = img.width.max(img.height).div_ceil(max);
    if k <= 1 {
        return std::borrow::Cow::Borrowed(img);
    }
    let (w, h) = (img.width / k, img.height / k);
    let mut data = vec![0u8; w * h * 3];
    for y in 0..h {
        for x in 0..w {
            let mut acc = [0u32; 3];
            for dy in 0..k {
                let row = (y * k + dy) * img.width;
                for dx in 0..k {
                    let i = (row + x * k + dx) * 3;
                    for (c, a) in acc.iter_mut().enumerate() {
                        *a += img.data[i + c] as u32;
                    }
                }
            }
            for (c, a) in acc.iter().enumerate() {
                data[(y * w + x) * 3 + c] = (a / (k * k) as u32) as u8;
            }
        }
    }
    std::borrow::Cow::Owned(RgbFrame {
        width: w,
        height: h,
        data,
    })
}
