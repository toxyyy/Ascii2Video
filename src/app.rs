//! The egui front end.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::Result;
use crossbeam_channel::{Receiver, bounded};
use eframe::egui::{self, Color32, RichText, TextureHandle, TextureOptions, Vec2};

use crate::ascii::{
    self, BgMode, CellGrid, Charset, ColorMode, GlyphAtlas, RenderMode, RgbFrame, Settings,
};
use crate::jobs::{ExportJob, ExportRequest, Player};
use crate::video::{self, EncodeOptions, VideoCodec, VideoInfo};

const VIDEO_EXTS: &[&str] = &[
    "mp4", "mkv", "mov", "avi", "webm", "m4v", "wmv", "flv", "mpg", "mpeg", "ts", "gif", "png",
    "jpg", "jpeg", "webp", "bmp",
];

type AtlasKey = (u32, Option<String>, String);

pub struct AsciiApp {
    settings: Settings,
    encode: EncodeOptions,

    atlas: Arc<GlyphAtlas>,
    atlas_key: AtlasKey,
    font_error: Option<String>,

    video: Option<VideoInfo>,
    source: Option<RgbFrame>,
    time: f64,
    want_time: Option<f64>,
    grab_rx: Option<Receiver<(f64, Result<RgbFrame>)>>,
    player: Option<Player>,

    texture: Option<TextureHandle>,
    original_tex: Option<TextureHandle>,
    show_original: bool,
    fit: bool,
    dirty: bool,
    last_grid: Option<CellGrid>,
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

        cc.egui_ctx.set_visuals(egui::Visuals::dark());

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
            &settings.charset.chars(""),
        )
        .expect("built-in font must load");
        let mut app = Self {
            settings,
            encode,
            atlas: Arc::new(atlas),
            atlas_key: (0, None, String::new()),
            font_error: None,
            video: None,
            source: None,
            time: 0.0,
            want_time: None,
            grab_rx: None,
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
        app.rebuild_atlas();
        if let Some(p) = initial {
            app.open(&p, &cc.egui_ctx);
        }
        app
    }

    // -- state helpers ------------------------------------------------------

    fn rebuild_atlas(&mut self) {
        let key = self.settings.atlas_key();
        if key == self.atlas_key {
            return;
        }
        let font_bytes = match &self.settings.font_path {
            Some(p) => match std::fs::read(p) {
                Ok(b) => Some(b),
                Err(e) => {
                    self.font_error = Some(format!("Could not read font: {e}"));
                    None
                }
            },
            None => None,
        };
        let bytes = font_bytes.as_deref().unwrap_or(ascii::DEFAULT_FONT);
        match GlyphAtlas::new(bytes, self.settings.font_size, &key.2) {
            Ok(a) => {
                self.atlas = Arc::new(a);
                if font_bytes.is_some() || self.settings.font_path.is_none() {
                    self.font_error = None;
                }
            }
            Err(e) => {
                self.font_error = Some(format!("{e:#}"));
                self.settings.font_path = None;
                if let Ok(a) = GlyphAtlas::new(ascii::DEFAULT_FONT, self.settings.font_size, &key.2)
                {
                    self.atlas = Arc::new(a);
                }
            }
        }
        self.atlas_key = self.settings.atlas_key();
        self.dirty = true;
    }

    fn open(&mut self, path: &Path, ctx: &egui::Context) {
        self.player = None;
        match video::probe(path) {
            Ok(info) => {
                self.range = (0.0, info.duration);
                self.time = 0.0;
                self.video = Some(info);
                self.source = None;
                self.last_grid = None;
                self.last_image = None;
                self.message = None;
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
            && let Ok((_, res)) = rx.try_recv() {
                self.grab_rx = None;
                match res {
                    Ok(f) => {
                        self.set_source(f, ctx);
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
            && job.progress.finished.load(Ordering::Relaxed) {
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

    fn refresh_preview(&mut self, ctx: &egui::Context) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        let Some(src) = &self.source else { return };
        let t0 = Instant::now();
        let (grid, img) = ascii::frame_to_image(src, &self.settings, &self.atlas);
        self.convert_ms = t0.elapsed().as_secs_f32() * 1000.0;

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

    fn toggle_play(&mut self, ctx: &egui::Context) {
        if self.player.is_some() {
            self.player = None;
            return;
        }
        let Some(info) = &self.video else { return };
        if info.is_still() {
            return;
        }
        let start = if self.time >= info.duration - 0.1 {
            0.0
        } else {
            self.time
        };
        match Player::start(info, start, ctx.clone()) {
            Ok(p) => self.player = Some(p),
            Err(e) => self.message = Some((format!("{e:#}"), true)),
        }
    }

    fn output_dims(&self) -> Option<(usize, usize, usize)> {
        let info = self.video.as_ref()?;
        let (w, h) = info.decode_size();
        let rows = ascii::grid_rows(self.settings.columns, w, h, &self.atlas);
        let (ow, oh) = ascii::output_size(self.settings.columns, rows, &self.atlas);
        Some((rows, ow, oh))
    }

    fn start_export(&mut self, ctx: &egui::Context) {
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
            self.message = Some(("Refusing to overwrite the source video.".into(), true));
            return;
        }
        self.player = None;
        let (start, end) = if info.is_still() {
            (0.0, 1.0 / info.fps)
        } else {
            self.range
        };
        self.export = Some(ExportJob::start(
            ExportRequest {
                info,
                settings: self.settings.clone(),
                atlas: self.atlas.clone(),
                opts: self.encode.clone(),
                start,
                end,
                out,
            },
            ctx.clone(),
        ));
        self.message = None;
    }

    fn save_png(&mut self) {
        let Some(img) = &self.last_image else { return };
        let Some(out) = rfd::FileDialog::new()
            .add_filter("PNG image", &["png"])
            .set_file_name("frame_ascii.png")
            .save_file()
        else {
            return;
        };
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

    // -- UI -----------------------------------------------------------------

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            if ui.button("📂 Open video…").clicked()
                && let Some(p) = rfd::FileDialog::new()
                    .add_filter("Video / image", VIDEO_EXTS)
                    .add_filter("All files", &["*"])
                    .pick_file()
                {
                    self.open(&p, &ctx);
                }
            ui.separator();
            if let Some(info) = &self.video {
                ui.label(RichText::new(info.file_name()).strong());
                ui.label(
                    RichText::new(format!(
                        "{}×{} · {:.2} fps · {} · {}{}",
                        info.width,
                        info.height,
                        info.fps,
                        fmt_time(info.duration),
                        info.codec,
                        if info.has_audio { " · audio" } else { "" }
                    ))
                    .weak(),
                );
            } else {
                ui.label(
                    RichText::new("No video loaded. Open one or drop a file on the window.").weak(),
                );
            }
        });
    }

    fn settings_panel(&mut self, ui: &mut egui::Ui) {
        let before = self.settings.clone();
        let ctx = ui.ctx().clone();
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.add_space(4.0);
            egui::CollapsingHeader::new(RichText::new("Grid").strong())
                .default_open(true)
                .show(ui, |ui| self.grid_section(ui));
            egui::CollapsingHeader::new(RichText::new("Characters").strong())
                .default_open(true)
                .show(ui, |ui| self.chars_section(ui));
            egui::CollapsingHeader::new(RichText::new("Colour").strong())
                .default_open(true)
                .show(ui, |ui| self.color_section(ui));
            egui::CollapsingHeader::new(RichText::new("Image adjustments").strong())
                .default_open(false)
                .show(ui, |ui| self.adjust_section(ui));
            egui::CollapsingHeader::new(RichText::new("Export").strong())
                .default_open(true)
                .show(ui, |ui| self.export_section(ui, &ctx));
            ui.add_space(8.0);
            if ui.button("Reset all settings").clicked() {
                self.settings = Settings::default();
                self.encode = EncodeOptions::default();
            }
        });
        if self.settings != before {
            self.dirty = true;
            self.rebuild_atlas();
        }
    }

    fn grid_section(&mut self, ui: &mut egui::Ui) {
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
        ui.horizontal(|ui| {
            let name = s
                .font_path
                .as_ref()
                .and_then(|p| Path::new(p).file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "Hack (built-in)".into());
            ui.label(format!("Font: {name}"));
            if ui.small_button("Change…").clicked()
                && let Some(p) = rfd::FileDialog::new()
                    .add_filter("Font", &["ttf", "otf", "ttc"])
                    .set_directory("C:\\Windows\\Fonts")
                    .pick_file()
                {
                    s.font_path = Some(p.to_string_lossy().into_owned());
                }
            if s.font_path.is_some() && ui.small_button("Reset").clicked() {
                s.font_path = None;
            }
        });
        if let Some(e) = &self.font_error {
            ui.colored_label(Color32::LIGHT_RED, e);
        }
        ui.label(
            RichText::new(format!(
                "Cell: {}×{} px",
                self.atlas.cell_w, self.atlas.cell_h
            ))
            .weak(),
        );
        if let Some((rows, w, h)) = self.output_dims() {
            ui.label(
                RichText::new(format!(
                    "Grid: {}×{} chars → output {w}×{h}",
                    self.settings.columns, rows
                ))
                .weak(),
            );
            if w > self.encode.codec.max_width() || h > self.encode.codec.max_width() {
                ui.colored_label(
                    Color32::YELLOW,
                    format!(
                        "⚠ Too large for {} — lower columns or font size.",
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
            RenderMode::Shape => "Chooses characters whose shape follows edges (/ \\ | _ etc).",
            RenderMode::Brightness => "Classic ASCII art: density by brightness only.",
            RenderMode::HalfBlock => {
                "▀ blocks with separate top/bottom colours: 2 pixels per cell."
            }
        };
        ui.label(RichText::new(hint).weak().small());
        if s.render_mode == RenderMode::HalfBlock {
            return;
        }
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
        ui.label(
            RichText::new(format!("{} usable glyphs", self.atlas.glyphs.len()))
                .weak()
                .small(),
        );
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
                ui.color_edit_button_srgb(&mut s.mono_color);
                ui.label("character colour");
            });
        }
        if s.render_mode != RenderMode::HalfBlock {
            ui.add(egui::Slider::new(&mut s.vividness, 0.0..=1.0).text("vividness"))
                .on_hover_text("Pushes character colours towards full brightness so thin strokes still show their hue.");
            ui.horizontal(|ui| {
                ui.label("background:");
                ui.selectable_value(&mut s.bg_mode, BgMode::Solid, "Solid");
                ui.selectable_value(&mut s.bg_mode, BgMode::Tinted, "Tinted by image");
            });
            match s.bg_mode {
                BgMode::Solid => {
                    ui.horizontal(|ui| {
                        ui.color_edit_button_srgb(&mut s.bg_color);
                        ui.label("background colour");
                    });
                }
                BgMode::Tinted => {
                    ui.add(egui::Slider::new(&mut s.bg_tint, 0.0..=1.0).text("tint strength"));
                }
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

    fn export_section(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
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
            .on_hover_text("Keeps full colour resolution. Coloured text looks much crisper, but some players (browsers, phones) can't play it.");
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
        if !info.is_still() {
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

        ui.add_space(6.0);
        if let Some(job) = &self.export {
            let p = &job.progress;
            let done = p.done.load(Ordering::Relaxed);
            let total = p.total.load(Ordering::Relaxed);
            let speed = p.speed();
            let eta = if speed > 0.0 {
                (total.saturating_sub(done)) as f64 / speed
            } else {
                0.0
            };
            ui.add(egui::ProgressBar::new(p.fraction()).show_percentage());
            ui.label(format!(
                "{done}/{total} frames · {speed:.1} fps · ETA {}",
                fmt_time(eta)
            ));
            if ui.button("Cancel export").clicked() {
                job.cancel();
            }
        } else {
            let too_big = self
                .output_dims()
                .is_some_and(|(_, w, h)| w.max(h) > self.encode.codec.max_width());
            let btn = ui.add_enabled(
                self.ffmpeg_ok && !too_big,
                egui::Button::new(RichText::new("🎬 Export video…").strong())
                    .min_size(Vec2::new(160.0, 28.0)),
            );
            if btn.clicked() {
                self.start_export(ctx);
            }
        }
    }

    fn timeline(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let Some(info) = self.video.clone() else {
            return;
        };
        ui.horizontal(|ui| {
            let playing = self.player.is_some();
            let enabled = !info.is_still() && self.export.is_none();
            if ui
                .add_enabled(
                    enabled,
                    egui::Button::new(if playing { "⏸ Pause" } else { "▶ Play" })
                        .min_size(Vec2::new(72.0, 0.0)),
                )
                .clicked()
            {
                self.toggle_play(&ctx);
            }
            ui.label(format!(
                "{} / {}",
                fmt_time(self.time),
                fmt_time(info.duration)
            ));
            let mut t = self.time;
            ui.style_mut().spacing.slider_width = (ui.available_width() - 20.0).max(100.0);
            let r = ui.add_enabled(
                !info.is_still(),
                egui::Slider::new(&mut t, 0.0..=info.duration.max(0.01)).show_value(false),
            );
            if r.changed() {
                self.player = None;
                self.time = t;
                self.request_frame(t, &ctx);
            }
        });
    }

    fn preview(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.fit, true, "Fit");
            ui.selectable_value(&mut self.fit, false, "100%");
            if ui
                .checkbox(&mut self.show_original, "show original")
                .changed()
                && let Some(f) = self.source.clone() {
                    self.set_source(f, ui.ctx());
                }
            ui.separator();
            let has = self.last_image.is_some();
            if ui
                .add_enabled(has, egui::Button::new("💾 Save frame PNG"))
                .clicked()
            {
                self.save_png();
            }
            if ui
                .add_enabled(has, egui::Button::new("📋 Copy as text"))
                .clicked()
                && let Some(g) = &self.last_grid {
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

        let tex = if self.show_original {
            self.original_tex.as_ref()
        } else {
            self.texture.as_ref()
        };
        let Some(tex) = tex else {
            ui.centered_and_justified(|ui| {
                if self.video.is_some() {
                    ui.spinner();
                } else {
                    ui.label(RichText::new("Drop a video here").size(22.0).weak());
                }
            });
            return;
        };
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

impl eframe::App for AsciiApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        // Drag & drop.
        let dropped = ctx.input(|i| {
            i.raw
                .dropped_files.first()
                .map(|f| f.path().to_path_buf())
                .filter(|p| !p.as_os_str().is_empty())
        });
        if let Some(p) = dropped
            && self.export.is_none() {
                self.open(&p, &ctx);
            }
        if ctx.input(|i| i.key_pressed(egui::Key::Space)) && ctx.memory(|m| m.focused().is_none()) {
            self.toggle_play(&ctx);
        }

        self.poll(&ctx);
        self.refresh_preview(&ctx);

        egui::Panel::top("top").show(ui, |ui| {
            ui.add_space(4.0);
            self.top_bar(ui);
            ui.add_space(2.0);
        });
        egui::Panel::bottom("status").show(ui, |ui| {
            if !self.ffmpeg_ok {
                ui.colored_label(
                    Color32::LIGHT_RED,
                    "FFmpeg was not found on PATH. Install it (e.g. `winget install ffmpeg`) and restart.",
                );
            }
            if let Some((m, err)) = self.message.clone() {
                let err = &err;
                ui.horizontal(|ui| {
                    ui.colored_label(if *err { Color32::LIGHT_RED } else { Color32::LIGHT_GREEN }, m);
                    if ui.small_button("✕").clicked() {
                        self.message = None;
                    }
                });
            }
            ui.add_space(2.0);
        });
        egui::Panel::bottom("timeline").show(ui, |ui| {
            ui.add_space(4.0);
            self.timeline(ui);
            ui.add_space(4.0);
        });
        egui::Panel::left("settings")
            .resizable(true)
            .default_size(330.0)
            .min_size(260.0)
            .show(ui, |ui| self.settings_panel(ui));
        egui::CentralPanel::default().show(ui, |ui| self.preview(ui));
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
                    for c in 0..3 {
                        acc[c] += img.data[i + c] as u32;
                    }
                }
            }
            for c in 0..3 {
                data[(y * w + x) * 3 + c] = (acc[c] / (k * k) as u32) as u8;
            }
        }
    }
    std::borrow::Cow::Owned(RgbFrame {
        width: w,
        height: h,
        data,
    })
}
