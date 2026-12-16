//! The egui front end.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossbeam_channel::{Receiver, bounded};
use eframe::egui::{self, Color32, RichText, TextureHandle, TextureOptions, Vec2};

use crate::ascii::{
    self, Aspect, BgMode, BgModel, CellGrid, Charset, ColorMode, ConvertKey, GlyphAtlas,
    RenderMode, RgbFrame, Settings,
};
use crate::glass;
use crate::jobs::{self, ExportJob, ExportRequest, Player, Prerender};
use crate::matte::{self, Download, Matte};
use crate::sound;
use crate::updater::{self, Release};
use crate::video::{self, EncodeOptions, VideoCodec, VideoInfo};
use crate::widgets::{self, ACCENT, Appearance, Icon, IconButton, StaleAction};

const MEDIA_EXTS: &[&str] = &[
    "mp4", "mkv", "mov", "avi", "webm", "m4v", "wmv", "flv", "mpg", "mpeg", "ts", "gif", "png",
    "jpg", "jpeg", "webp", "bmp",
];

/// How far the skip buttons (and Shift+arrow) jump.
const SKIP_SECONDS: f64 = 5.0;
/// How long "Reset everything" waits for the confirming second click.
const CONFIRM_RESET: Duration = Duration::from_secs(4);

type AtlasKey = (u32, String);

struct Preset {
    name: &'static str,
    width: usize,
    height: usize,
    aspect: Aspect,
    font: f32,
}

const PRESETS: [Preset; 8] = [
    Preset {
        name: "4K UHD",
        width: 3840,
        height: 2160,
        aspect: Aspect::Wide16x9,
        font: 16.0,
    },
    Preset {
        name: "1440p QHD",
        width: 2560,
        height: 1440,
        aspect: Aspect::Wide16x9,
        font: 12.0,
    },
    Preset {
        name: "1080p Full HD",
        width: 1920,
        height: 1080,
        aspect: Aspect::Wide16x9,
        font: 10.0,
    },
    Preset {
        name: "720p HD",
        width: 1280,
        height: 720,
        aspect: Aspect::Wide16x9,
        font: 8.0,
    },
    Preset {
        name: "Vertical (Reels, TikTok, Shorts)",
        width: 1080,
        height: 1920,
        aspect: Aspect::Tall9x16,
        font: 8.0,
    },
    Preset {
        name: "Square (Instagram post)",
        width: 1080,
        height: 1080,
        aspect: Aspect::Square,
        font: 8.0,
    },
    Preset {
        name: "Classic 4:3",
        width: 1440,
        height: 1080,
        aspect: Aspect::Classic4x3,
        font: 8.0,
    },
    Preset {
        name: "Ultrawide",
        width: 2560,
        height: 1080,
        aspect: Aspect::Ultra21x9,
        font: 10.0,
    },
];

/// Playback from the pre-rendered cache.
struct CachedPlayback {
    started: Instant,
    start_time: f64,
}

/// A converted frame and the atlas its glyph indices refer to.
#[derive(Clone)]
struct Shown {
    grid: Arc<CellGrid>,
    atlas: Arc<GlyphAtlas>,
}

struct Source {
    id: u64,
    frame: RgbFrame,
}

type MaskResult = (u64, BgModel, Result<Vec<u8>>);

pub struct AsciiApp {
    settings: Settings,
    encode: EncodeOptions,

    atlas: Arc<GlyphAtlas>,
    atlas_key: AtlasKey,

    video: Option<VideoInfo>,
    source: Option<Source>,
    next_source_id: u64,
    time: f64,
    want_time: Option<f64>,
    grab_rx: Option<Receiver<(f64, Result<RgbFrame>)>>,

    /// Background mask for a source frame: (source id, model, mask).
    mask: Option<(u64, BgModel, Arc<Vec<u8>>)>,
    mask_rx: Option<Receiver<MaskResult>>,
    /// Last live conversion: (source id, settings key, masked, grid).
    live: Option<(u64, ConvertKey, bool, Arc<CellGrid>)>,

    /// Pre-rendered character grids for the whole video.
    prerender: Option<Prerender>,
    /// The cache would be too large: playback streams instead.
    prerender_too_big: bool,
    /// The cached grid currently shown: (frame index, grid).
    cached: Option<(usize, Arc<CellGrid>)>,
    playback: Option<CachedPlayback>,
    /// Fallback streaming player (when the video is too long to pre-render).
    player: Option<Player>,
    /// Playback was paused for scrubbing and resumes on release.
    scrub_resume: bool,

    texture: Option<TextureHandle>,
    original_tex: Option<TextureHandle>,
    show_original: bool,
    fit: bool,
    /// The preview needs to be drawn again.
    dirty: bool,
    shown: Option<Shown>,
    /// Full output size of the shown frame.
    full_size: Option<(usize, usize)>,
    /// Scale the preview was drawn at (1 = full output resolution).
    view_scale: f32,
    view_atlas: Option<(Arc<GlyphAtlas>, f32, Arc<GlyphAtlas>)>,
    convert_ms: f32,
    render_ms: f32,

    range: (f64, f64),
    export: Option<ExportJob>,
    message: Option<(String, bool)>,
    preset: Option<(usize, usize, u32, Aspect)>,
    confirm_reset: Option<Instant>,

    /// A newly opened video is still on its first pre-render: settings stay hidden.
    first_render: bool,
    /// A pre-render is running whose end hasn't been announced (ding) yet.
    render_watch: bool,

    ffmpeg_ok: bool,
    /// Running in-app FFmpeg install.
    ffmpeg_install: Option<Receiver<Result<()>>>,
    /// (h264_nvenc, hevc_nvenc) once probed.
    nvenc: Arc<Mutex<Option<(bool, bool)>>>,
    /// Which background-removal models are on disk, indexed like `BgModel::ALL`.
    models: [bool; 2],
    download: Option<Download>,

    /// Solid black or frosted glass.
    look: Appearance,
    /// The backdrop state last sent to Windows (`None` = not yet).
    glass_applied: Option<bool>,
    glass_supported: bool,
    /// Window size the GDI surface was last cleared at.
    glass_size: Option<egui::Vec2>,
    glass_clears: u32,
    update: UpdateState,
}

/// The auto updater, shown as a button at the right of the title bar.
enum UpdateState {
    Checking(Receiver<Result<Option<Release>>>),
    UpToDate,
    Available(Release),
    Downloading {
        release: Release,
        done: Arc<std::sync::atomic::AtomicU64>,
        rx: Receiver<Result<PathBuf>>,
    },
    Failed(Release, String),
    CheckFailed(String),
}

fn start_update_check(ctx: &egui::Context) -> UpdateState {
    let (tx, rx) = bounded(1);
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let _ = tx.send(updater::check());
        ctx.request_repaint();
    });
    UpdateState::Checking(rx)
}

impl AsciiApp {
    pub fn new(cc: &eframe::CreationContext<'_>, initial: Option<PathBuf>) -> Self {
        let mut settings: Settings = cc
            .storage
            .and_then(|s| eframe::get_value(s, "settings"))
            .unwrap_or_default();
        let encode: EncodeOptions = cc
            .storage
            .and_then(|s| eframe::get_value(s, "encode"))
            .unwrap_or_default();

        let look: Appearance = cc
            .storage
            .and_then(|s| eframe::get_value(s, "appearance"))
            .unwrap_or_default();
        widgets::apply_theme(&cc.egui_ctx, look);

        let nvenc = Arc::new(Mutex::new(None));
        let ffmpeg_ok = video::ffmpeg_available();
        if ffmpeg_ok {
            probe_nvenc(&nvenc, &cc.egui_ctx);
        }

        let models = BgModel::ALL.map(|m| matte::find_model(m).is_some());
        if settings.remove_bg && !models[settings.bg_model as usize] {
            settings.remove_bg = false;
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
            next_source_id: 0,
            time: 0.0,
            want_time: None,
            grab_rx: None,
            mask: None,
            mask_rx: None,
            live: None,
            prerender: None,
            prerender_too_big: false,
            cached: None,
            playback: None,
            player: None,
            scrub_resume: false,
            texture: None,
            original_tex: None,
            show_original: false,
            fit: true,
            dirty: true,
            shown: None,
            full_size: None,
            view_scale: 1.0,
            view_atlas: None,
            convert_ms: 0.0,
            render_ms: 0.0,
            range: (0.0, 0.0),
            export: None,
            message: None,
            preset: None,
            confirm_reset: None,
            first_render: false,
            render_watch: false,
            ffmpeg_ok,
            ffmpeg_install: None,
            nvenc,
            models,
            download: None,
            look,
            glass_applied: None,
            glass_supported: true,
            glass_size: None,
            glass_clears: 0,
            update: start_update_check(&cc.egui_ctx),
        };
        if let Some(p) = initial {
            app.open(&p, &cc.egui_ctx);
        }
        app
    }

    // -- Title bar: app settings and updates ---------------------------------

    fn poll_update(&mut self, ctx: &egui::Context) {
        match &self.update {
            UpdateState::Checking(rx) => {
                if let Ok(res) = rx.try_recv() {
                    self.update = match res {
                        Ok(Some(r)) => UpdateState::Available(r),
                        Ok(None) => UpdateState::UpToDate,
                        Err(e) => UpdateState::CheckFailed(format!("{e:#}")),
                    };
                }
            }
            UpdateState::Downloading { release, rx, .. } => {
                if let Ok(res) = rx.try_recv() {
                    let release = release.clone();
                    match res.and_then(|path| updater::install(&path)) {
                        // The installer closes us anyway; leaving now makes that instant.
                        Ok(()) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                        Err(e) => self.update = UpdateState::Failed(release, format!("{e:#}")),
                    }
                } else {
                    ctx.request_repaint_after(Duration::from_millis(100));
                }
            }
            _ => {}
        }
    }

    fn start_update(&mut self, release: Release, ctx: &egui::Context) {
        let done = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (tx, rx) = bounded(1);
        let (r, d, c) = (release.clone(), done.clone(), ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(updater::download(&r, &d));
            c.request_repaint();
        });
        self.update = UpdateState::Downloading { release, done, rx };
    }

    /// The settings gear and, when there is a new version, the Update button, placed left
    /// of the window buttons (`right` is where those start).
    fn title_extras(&mut self, ui: &mut egui::Ui, right: f32) {
        let ctx = ui.ctx().clone();
        let bar = ui.max_rect();
        let gear_rect = egui::Rect::from_min_max(
            egui::pos2(right - 42.0, bar.min.y),
            egui::pos2(right, bar.max.y),
        );
        let popup_id = egui::Id::unique("app_settings_popup");
        let open = egui::Popup::is_id_open(&ctx, popup_id);
        let gear = widgets::title_icon_button(ui, gear_rect, Icon::Settings, open, "gear")
            .on_hover_text("App settings");
        egui::Popup::from_toggle_button_response(&gear)
            .id(popup_id)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .width(260.0)
            .show(|ui| self.app_settings(ui));

        let pill = match &self.update {
            UpdateState::Available(r) => Some((format!("Update to {}", r.version), None)),
            UpdateState::Downloading { release, done, .. } => {
                let got = done.load(Ordering::Relaxed);
                let f = if release.size > 0 {
                    got as f32 / release.size as f32
                } else {
                    0.0
                };
                Some((
                    if f >= 0.999 {
                        "Installing…".to_string()
                    } else {
                        format!("Downloading {:.0}%", f * 100.0)
                    },
                    Some(f),
                ))
            }
            UpdateState::Failed(r, _) => Some((format!("Retry update to {}", r.version), None)),
            _ => None,
        };
        if let Some((label, progress)) = pill {
            let (resp, _) = widgets::update_pill(ui, gear_rect.left(), &label, progress);
            let resp = match &self.update {
                UpdateState::Failed(_, e) => {
                    resp.on_hover_text(format!("The last try failed: {e}"))
                }
                UpdateState::Available(_) => resp.on_hover_text(
                    "Downloads the new version from GitHub, installs it and reopens the app.",
                ),
                _ => resp,
            };
            if resp.clicked()
                && let UpdateState::Available(r) | UpdateState::Failed(r, _) = &self.update
            {
                let r = r.clone();
                self.start_update(r, &ctx);
            }
        }
    }

    fn app_settings(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Appearance").strong());
        let before = self.look;
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.look.glass, false, "OLED black");
            ui.selectable_value(&mut self.look.glass, true, "Frosted glass");
        });
        ui.add_enabled(
            self.look.glass,
            egui::Slider::new(&mut self.look.tint, 0.0..=0.95)
                .text("darkness")
                .show_value(false),
        );
        if self.look.glass && !self.glass_supported {
            ui.label(
                RichText::new("No blur on this version of Windows (needs Windows 11 22H2 or newer); the window is only see-through.")
                    .weak()
                    .small(),
            );
        }
        if self.look != before {
            widgets::apply_theme(ui.ctx(), self.look);
        }

        ui.add_space(8.0);
        ui.separator();
        ui.label(RichText::new("Updates").strong());
        ui.label(RichText::new(format!("Ascii2Video {}", updater::current_version())).weak());
        let status = match &self.update {
            UpdateState::Checking(_) => Some("Checking…".to_string()),
            UpdateState::UpToDate => Some("You have the latest version.".to_string()),
            UpdateState::Available(r) => Some(format!("Version {} is available.", r.version)),
            UpdateState::Downloading { .. } => Some("Downloading the update…".to_string()),
            UpdateState::Failed(_, e) => Some(format!("Update failed: {e}")),
            UpdateState::CheckFailed(e) => Some(format!("Couldn't check: {e}")),
        };
        if let Some(s) = status {
            ui.label(RichText::new(s).small());
        }
        let busy = matches!(
            self.update,
            UpdateState::Checking(_) | UpdateState::Downloading { .. }
        );
        if ui
            .add_enabled(!busy, egui::Button::new("Check for updates"))
            .clicked()
        {
            self.update = start_update_check(ui.ctx());
        }
    }

    // -- FFmpeg -------------------------------------------------------------

    fn ffmpeg_missing_bar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        if let Some(rx) = &self.ffmpeg_install {
            match rx.try_recv() {
                Ok(Ok(())) => {
                    self.ffmpeg_install = None;
                    self.ffmpeg_ok = true;
                    probe_nvenc(&self.nvenc, &ctx);
                    self.message = Some(("FFmpeg installed.".into(), false));
                    self.dirty = true;
                    return;
                }
                Ok(Err(e)) => {
                    self.ffmpeg_install = None;
                    self.message = Some((format!("{e:#}"), true));
                }
                Err(_) => {}
            }
        }
        ui.horizontal(|ui| {
            ui.colored_label(
                Color32::LIGHT_RED,
                "FFmpeg is needed to read and export videos, and it wasn't found.",
            );
            if self.ffmpeg_install.is_some() {
                ui.spinner();
                ui.label(RichText::new("Installing FFmpeg… (about a minute)").weak());
                ctx.request_repaint_after(Duration::from_millis(250));
            } else {
                if ui.button("Install FFmpeg").clicked() {
                    let (tx, rx) = bounded(1);
                    let c = ctx.clone();
                    std::thread::spawn(move || {
                        let _ = tx.send(video::install_ffmpeg());
                        c.request_repaint();
                    });
                    self.ffmpeg_install = Some(rx);
                }
                if ui.small_button("Check again").clicked() && video::ffmpeg_available() {
                    self.ffmpeg_ok = true;
                    probe_nvenc(&self.nvenc, &ctx);
                    self.dirty = true;
                }
            }
        });
    }

    // -- state helpers ------------------------------------------------------

    fn is_still(&self) -> bool {
        self.video.as_ref().is_some_and(|v| v.is_still())
    }

    fn is_video(&self) -> bool {
        self.video.as_ref().is_some_and(|v| !v.is_still())
    }

    /// Settings are shown once there is something to adjust: a still image, or a video
    /// whose first pre-render is done (or that can't be pre-rendered).
    fn settings_visible(&self) -> bool {
        if self.video.is_none() {
            return false;
        }
        let waiting = self.is_video()
            && self.first_render
            && self.ffmpeg_ok
            && !self.prerender_too_big
            && self.prerender.as_ref().is_none_or(|p| !p.is_finished());
        !waiting
    }

    fn is_playing(&self) -> bool {
        self.playback.is_some() || self.player.is_some()
    }

    fn fps(&self) -> f64 {
        self.video.as_ref().map_or(30.0, |v| v.fps.max(1.0))
    }

    fn frame_count(&self) -> usize {
        self.video
            .as_ref()
            .map_or(1, |v| v.frame_count.max(1) as usize)
    }

    fn frame_index(&self, t: f64) -> usize {
        ((t * self.fps() + 1e-6).floor().max(0.0) as usize).min(self.frame_count() - 1)
    }

    fn model_present(&self, m: BgModel) -> bool {
        self.models[m as usize]
    }

    /// Settings actually used for conversion (stills ignore the aspect option).
    fn effective_settings(&self) -> Settings {
        let mut s = self.settings.clone();
        if !self.is_video() {
            s.aspect = Aspect::Source;
        }
        s
    }

    /// The pre-render was made with different glyph settings than the current ones.
    fn is_stale(&self) -> bool {
        self.prerender
            .as_ref()
            .is_some_and(|p| p.settings.convert_key() != self.settings.convert_key())
    }

    fn prerender_fits(&self) -> bool {
        self.video.as_ref().is_some_and(|info| {
            jobs::prerender_bytes(info, &self.effective_settings(), &self.atlas)
                <= jobs::PRERENDER_LIMIT_BYTES
        })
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
        match video::probe(path) {
            Ok(info) => {
                self.prerender = None;
                self.prerender_too_big = false;
                self.cached = None;
                self.range = (0.0, info.duration);
                self.time = 0.0;
                self.first_render = !info.is_still();
                self.render_watch = false;
                self.video = Some(info);
                self.source = None;
                self.mask = None;
                self.live = None;
                self.shown = None;
                self.full_size = None;
                self.texture = None;
                self.original_tex = None;
                self.message = None;
                self.dirty = true;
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
            let _ = tx.send((t, video::grab_frame(&info, t, None)));
            ctx.request_repaint();
        });
        self.grab_rx = Some(rx);
    }

    fn request_mask(&mut self, ctx: &egui::Context) {
        if self.mask_rx.is_some() {
            return;
        }
        let Some(src) = &self.source else { return };
        let (id, frame, kind) = (src.id, src.frame.clone(), self.settings.bg_model);
        let (tx, rx) = bounded(1);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let res = Matte::shared(kind).and_then(|m| m.mask(&frame));
            let _ = tx.send((id, kind, res));
            ctx.request_repaint();
        });
        self.mask_rx = Some(rx);
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.grab_rx
            && let Ok((_, res)) = rx.try_recv()
        {
            self.grab_rx = None;
            match res {
                Ok(f) => self.set_source(f, ctx),
                Err(e) => self.message = Some((format!("{e:#}"), true)),
            }
        }
        self.pump_grab(ctx);

        if let Some(rx) = &self.mask_rx
            && let Ok((id, kind, res)) = rx.try_recv()
        {
            self.mask_rx = None;
            match res {
                Ok(m) => self.mask = Some((id, kind, Arc::new(m))),
                Err(e) => {
                    self.settings.remove_bg = false;
                    self.message = Some((format!("Background removal failed: {e:#}"), true));
                }
            }
            self.dirty = true;
        }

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
                sound::ding();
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

        if self.render_watch
            && let Some(p) = &self.prerender
            && p.is_finished()
        {
            self.render_watch = false;
            self.first_render = false;
            if p.error.lock().unwrap().is_none() {
                sound::ding();
            }
        }
        if let Some(p) = &self.prerender
            && let Some(e) = p.error.lock().unwrap().take()
        {
            self.message = Some((format!("Pre-render failed: {e}"), true));
        }

        if let Some(d) = &self.download
            && d.finished.load(Ordering::Relaxed)
        {
            if let Some(e) = d.error.lock().unwrap().clone() {
                self.message = Some((format!("Model download failed: {e}"), true));
            } else {
                self.message = Some(("Background-removal model downloaded.".into(), false));
            }
            self.download = None;
            self.models = BgModel::ALL.map(|m| matte::find_model(m).is_some());
        }
    }

    /// Starts (or restarts) the pre-render with the current settings.
    fn start_prerender(&mut self, ctx: &egui::Context) {
        let Some(info) = self.video.clone() else {
            return;
        };
        if self.settings.remove_bg && !self.model_present(self.settings.bg_model) {
            self.settings.remove_bg = false;
        }
        self.playback = None;
        self.prerender = None;
        self.cached = None;
        self.dirty = true;
        if !self.prerender_fits() {
            self.prerender_too_big = true;
            self.request_frame(self.time, ctx);
            return;
        }
        self.prerender_too_big = false;
        match Prerender::start(
            &info,
            self.effective_settings(),
            self.atlas.clone(),
            ctx.clone(),
        ) {
            Ok(p) => {
                self.prerender = Some(p);
                self.render_watch = true;
            }
            Err(e) => {
                self.prerender_too_big = true;
                self.message = Some((format!("{e:#}"), true));
            }
        }
    }

    /// Pre-renders a newly opened video. After that, re-rendering is the user's call.
    fn auto_prerender(&mut self, ctx: &egui::Context) {
        if self.is_video()
            && self.ffmpeg_ok
            && self.export.is_none()
            && self.prerender.is_none()
            && !self.prerender_too_big
        {
            self.start_prerender(ctx);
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
        self.next_source_id += 1;
        self.source = Some(Source {
            id: self.next_source_id,
            frame: f,
        });
        self.dirty = true;
    }

    /// The grid to show for the current time: from the cache if possible, else converted live.
    fn current_grid(&mut self, ctx: &egui::Context) -> Option<Shown> {
        if self.is_video()
            && let Some(pre) = &self.prerender
        {
            let idx = self.frame_index(self.time);
            if let Some((i, g)) = &self.cached
                && *i == idx
            {
                return Some(Shown {
                    grid: g.clone(),
                    atlas: pre.atlas.clone(),
                });
            }
            if let Some(g) = pre.grid(idx) {
                let g = Arc::new(g);
                self.cached = Some((idx, g.clone()));
                return Some(Shown {
                    grid: g,
                    atlas: pre.atlas.clone(),
                });
            }
        }

        let eff = self.effective_settings();
        let src_id = self.source.as_ref()?.id;
        let want_mask = eff.remove_bg && self.player.is_none() && self.model_present(eff.bg_model);
        let mask = match &self.mask {
            Some((id, m, a)) if want_mask && *id == src_id && *m == eff.bg_model => Some(a.clone()),
            _ => None,
        };
        if want_mask && mask.is_none() {
            self.request_mask(ctx);
            if self.shown.is_some() {
                return self.shown.clone(); // keep the old frame until the mask is ready
            }
        }
        let key = eff.convert_key();
        if let Some((id, k, masked, g)) = &self.live
            && *id == src_id
            && *k == key
            && *masked == mask.is_some()
        {
            return Some(Shown {
                grid: g.clone(),
                atlas: self.atlas.clone(),
            });
        }
        let src = &self.source.as_ref()?.frame;
        let t0 = Instant::now();
        let grid = Arc::new(match &mask {
            Some(m) => {
                let mut f = src.clone();
                f.alpha = Some(m.clone());
                ascii::convert(&f, &eff, &self.atlas)
            }
            None => ascii::convert(src, &eff, &self.atlas),
        });
        self.convert_ms = t0.elapsed().as_secs_f32() * 1000.0;
        self.live = Some((src_id, key, mask.is_some(), grid.clone()));
        Some(Shown {
            grid,
            atlas: self.atlas.clone(),
        })
    }

    /// `atlas` with its glyphs shrunk to `scale`, cached.
    fn scaled_atlas(&mut self, atlas: &Arc<GlyphAtlas>, scale: f32) -> Arc<GlyphAtlas> {
        if scale >= 0.999 {
            return atlas.clone();
        }
        if let Some((src, s, scaled)) = &self.view_atlas
            && Arc::ptr_eq(src, atlas)
            && *s == scale
        {
            return scaled.clone();
        }
        let scaled = Arc::new(atlas.scaled(scale));
        self.view_atlas = Some((atlas.clone(), scale, scaled.clone()));
        scaled
    }

    /// Draws the current frame into the preview texture at `scale_for(full output size)`.
    fn redraw(&mut self, ctx: &egui::Context, scale_for: impl Fn((usize, usize)) -> f32) {
        self.dirty = false;
        let Some(shown) = self.current_grid(ctx) else {
            return;
        };
        let eff = self.effective_settings();
        let full = ascii::output_size(shown.grid.cols, shown.grid.rows, &eff, &shown.atlas);
        let scale = scale_for(full);
        let atlas = self.scaled_atlas(&shown.atlas, scale);
        let t0 = Instant::now();
        let img = ascii::render(&shown.grid, &eff, &atlas);
        self.render_ms = t0.elapsed().as_secs_f32() * 1000.0;
        let ci = egui::ColorImage::from_rgb([img.width, img.height], &img.data);
        let opts = if scale >= 0.999 && !self.fit {
            TextureOptions::NEAREST
        } else {
            TextureOptions::LINEAR
        };
        match &mut self.texture {
            Some(t) if t.resolution() == [img.width, img.height] => t.set(ci, opts),
            _ => self.texture = Some(ctx.load_texture("ascii", ci, opts)),
        }
        self.full_size = Some(full);
        self.view_scale = scale;
        self.shown = Some(shown);
    }

    /// Advances cached playback.
    fn step_playback(&mut self, ctx: &egui::Context) {
        let (Some(pb), Some(pre)) = (&mut self.playback, &self.prerender) else {
            return;
        };
        let fps = self.video.as_ref().map_or(30.0, |v| v.fps.max(1.0));
        let t = pb.start_time + pb.started.elapsed().as_secs_f64();
        let index = (t * fps + 1e-6).floor() as usize;
        let done = pre.done();
        if index >= done {
            if pre.is_finished() {
                // End of the video: stay on the last frame.
                self.time = (done.saturating_sub(1)) as f64 / fps;
                self.playback = None;
                self.dirty = true;
                return;
            }
            // Not rendered yet: hold the clock until it is.
            pb.started = Instant::now();
            pb.start_time = self.time;
            ctx.request_repaint_after(Duration::from_millis(20));
            return;
        }
        if index != self.frame_index(self.time) {
            self.dirty = true;
        }
        self.time = t;
        let next = (index + 1) as f64 / fps - t;
        ctx.request_repaint_after(Duration::from_secs_f64(next.clamp(0.001, 0.1)));
    }

    fn stop_playback(&mut self) {
        self.playback = None;
        self.player = None;
    }

    fn play(&mut self, ctx: &egui::Context) {
        let Some(info) = &self.video else { return };
        if info.is_still() || self.is_playing() {
            return;
        }
        if self.frame_index(self.time) + 1 >= self.frame_count() {
            self.time = 0.0;
        }
        if self.prerender.is_some() {
            self.playback = Some(CachedPlayback {
                started: Instant::now(),
                start_time: self.time,
            });
        } else {
            match Player::start(info, self.time, ctx.clone()) {
                Ok(p) => self.player = Some(p),
                Err(e) => self.message = Some((format!("{e:#}"), true)),
            }
        }
        self.dirty = true;
    }

    fn pause(&mut self, ctx: &egui::Context) {
        if !self.is_playing() {
            return;
        }
        self.stop_playback();
        self.seek(self.time, ctx);
    }

    fn toggle_play(&mut self, ctx: &egui::Context) {
        if self.is_playing() {
            self.pause(ctx);
        } else {
            self.play(ctx);
        }
    }

    /// Jumps to `t`, snapped to the start of its frame.
    fn seek(&mut self, t: f64, ctx: &egui::Context) {
        let Some(info) = &self.video else { return };
        let fps = info.fps.max(1.0);
        let t = t.clamp(0.0, info.duration);
        let t = self.frame_index(t) as f64 / fps;
        self.time = t;
        self.dirty = true;
        if let Some(pb) = &mut self.playback {
            pb.started = Instant::now();
            pb.start_time = t;
            return;
        }
        if self.player.is_some() {
            self.player = None;
            self.play(ctx);
            return;
        }
        // Paused: the cache covers it unless this frame isn't rendered yet.
        let cached = self
            .prerender
            .as_ref()
            .is_some_and(|p| self.frame_index(t) < p.done());
        if !cached || self.show_original {
            self.request_frame(t, ctx);
        }
    }

    fn step_frames(&mut self, delta: i64, ctx: &egui::Context) {
        self.stop_playback();
        let i =
            (self.frame_index(self.time) as i64 + delta).clamp(0, self.frame_count() as i64 - 1);
        self.seek(i as f64 / self.fps(), ctx);
    }

    fn output_dims(&self) -> Option<(usize, usize, usize, usize)> {
        let info = self.video.as_ref()?;
        let (w, h) = info.decode_size();
        let eff = self.effective_settings();
        let (cols, rows) = ascii::grid_dims(&eff, w, h, &self.atlas);
        let (_, _, vc, vr) = ascii::visible_cells(cols, rows, eff.aspect, &self.atlas);
        let (ow, oh) = ascii::output_size(cols, rows, &eff, &self.atlas);
        Some((vc, vr, ow, oh))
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
        // A finished, up-to-date pre-render already holds every frame.
        let cached = self
            .prerender
            .as_ref()
            .filter(|p| p.is_finished() && !self.encode.custom_fps)
            .filter(|_| !self.is_stale())
            .map(|p| p.frames());
        if cached.is_none() && self.prerender.as_ref().is_some_and(|p| !p.is_finished()) {
            // Give the export all the CPU; the cache is rebuilt afterwards.
            self.prerender = None;
            self.cached = None;
        }
        self.export = Some(ExportJob::start(
            ExportRequest {
                settings: self.effective_settings(),
                info,
                atlas: self.atlas.clone(),
                opts: self.encode.clone(),
                start: self.range.0,
                end: self.range.1,
                out,
                cached,
            },
            ctx.clone(),
        ));
        self.message = None;
    }

    /// Saves the shown frame at full resolution as a PNG.
    fn export_image(&mut self, whole_image: bool) {
        let Some(shown) = self.shown.clone() else {
            return;
        };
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
        let img = ascii::render(&shown.grid, &self.effective_settings(), &shown.atlas);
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

    fn apply_preset(&mut self, i: usize) {
        let p = &PRESETS[i];
        let (cw, _) = ascii::cell_size(p.font);
        let visible = (p.width as f64 / cw as f64).round();
        let cols = match &self.video {
            Some(info) if !info.is_still() => {
                let (w, h) = info.decode_size();
                let src = w as f64 / h as f64;
                let target = p.width as f64 / p.height as f64;
                self.settings.aspect = p.aspect;
                // Narrower targets crop the sides, so the full grid must be wider.
                if target < src {
                    visible * src / target
                } else {
                    visible
                }
            }
            _ => visible,
        };
        self.settings.font_size = p.font;
        self.settings.columns = (cols.round() as usize).clamp(20, 1500);
        self.preset = Some((
            i,
            self.settings.columns,
            self.settings.font_size.to_bits(),
            self.settings.aspect,
        ));
    }

    fn current_preset(&self) -> Option<usize> {
        let (i, cols, font, aspect) = self.preset?;
        (cols == self.settings.columns
            && font == self.settings.font_size.to_bits()
            && (aspect == self.settings.aspect || !self.is_video()))
        .then_some(i)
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
            section(ui, "Background removal");
            self.bg_removal_section(ui);
            if section_with_reset(
                ui,
                "Image adjustments",
                "Reset brightness, contrast, gamma, saturation and invert",
            ) {
                let d = Settings::default();
                let s = &mut self.settings;
                (s.brightness, s.contrast, s.gamma, s.saturation, s.invert) =
                    (d.brightness, d.contrast, d.gamma, d.saturation, d.invert);
            }
            self.adjust_section(ui);
            if self.is_video() {
                section(ui, "Video export");
                self.export_section(ui);
            }
            self.reset_all(ui);
        });
        if self.settings != before {
            self.dirty = true;
            self.rebuild_atlas();
        }
    }

    fn reset_all(&mut self, ui: &mut egui::Ui) {
        ui.add_space(22.0);
        ui.separator();
        ui.add_space(8.0);
        let armed = self
            .confirm_reset
            .is_some_and(|t| t.elapsed() < CONFIRM_RESET);
        let label = if armed {
            "Click again to reset everything"
        } else {
            "Reset all settings…"
        };
        if ui
            .add(IconButton::new(Icon::Reset).text(label).danger())
            .clicked()
        {
            if armed {
                self.settings = Settings::default();
                self.encode = EncodeOptions::default();
                self.confirm_reset = None;
                self.message = Some(("All settings restored to their defaults.".into(), false));
            } else {
                self.confirm_reset = Some(Instant::now());
            }
        }
        if armed {
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }
        ui.label(
            RichText::new("Restores every setting in this panel, including export options.")
                .weak()
                .small(),
        );
        ui.add_space(10.0);
    }

    fn grid_section(&mut self, ui: &mut egui::Ui) {
        let is_video = self.is_video();
        let selected = self.current_preset();
        let preset_text = selected.map_or("Custom", |i| PRESETS[i].name);
        let mut chosen = None;
        egui::ComboBox::from_label("preset")
            .selected_text(preset_text)
            .width(200.0)
            .show_ui(ui, |ui| {
                ui.set_min_width(300.0);
                for (i, p) in PRESETS.iter().enumerate() {
                    let detail = if is_video {
                        format!("{}×{} · {}", p.width, p.height, p.aspect.label())
                    } else {
                        format!("{} px wide", p.width)
                    };
                    let mut job = egui::text::LayoutJob::default();
                    job.append(
                        p.name,
                        0.0,
                        egui::TextFormat::simple(egui::FontId::proportional(13.5), Color32::WHITE),
                    );
                    job.append(
                        &format!("\n{detail}"),
                        0.0,
                        egui::TextFormat::simple(
                            egui::FontId::proportional(11.5),
                            Color32::from_gray(140),
                        ),
                    );
                    if ui.selectable_label(selected == Some(i), job).clicked() {
                        chosen = Some(i);
                    }
                }
            });
        if let Some(i) = chosen {
            self.apply_preset(i);
        }

        let s = &mut self.settings;
        ui.add(
            egui::Slider::new(&mut s.columns, 20..=1500)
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
                    RichText::new(
                        "The source is centre-cropped to this ratio. No re-render needed.",
                    )
                    .weak()
                    .small(),
                );
            }
        }
        if let Some((cols, rows, w, h)) = self.output_dims() {
            ui.label(RichText::new(format!("{cols}×{rows} characters → {w}×{h} px")).weak());
            if is_video && video::upscale_for_420(&self.encode, w) {
                ui.label(
                    RichText::new(format!(
                        "Video is saved at {}×{} so colours stay sharp.",
                        w * 2,
                        h * 2
                    ))
                    .weak()
                    .small(),
                );
            }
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

    fn bg_removal_section(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let present = self.model_present(self.settings.bg_model);
        let on = self.settings.remove_bg;
        let toggle = ui
            .add_enabled(
                present,
                egui::Button::new(
                    RichText::new(if on {
                        "Background removed"
                    } else {
                        "Remove background"
                    })
                    .size(14.0)
                    .color(if on {
                        Color32::BLACK
                    } else {
                        Color32::from_gray(225)
                    }),
                )
                .fill(if on { ACCENT } else { Color32::from_gray(34) })
                .min_size(Vec2::new(ui.available_width(), 30.0)),
            )
            .on_hover_text(if on {
                "Click to bring the background back."
            } else {
                "Cut the subject out; the rest takes the background colour."
            })
            .on_disabled_hover_text("Download the model first.");
        if toggle.clicked() {
            self.settings.remove_bg = !on;
        }
        egui::ComboBox::from_label("model")
            .selected_text(self.settings.bg_model.label())
            .show_ui(ui, |ui| {
                for m in BgModel::ALL {
                    ui.selectable_value(&mut self.settings.bg_model, m, m.label());
                }
            });
        let kind = self.settings.bg_model;
        if !self.model_present(kind) {
            self.settings.remove_bg = false;
            match &self.download {
                Some(d) if d.kind == kind => {
                    ui.add(
                        egui::ProgressBar::new(d.fraction())
                            .desired_width(220.0)
                            .fill(ACCENT.gamma_multiply(0.8))
                            .text(format!("Downloading… {:.0}%", d.fraction() * 100.0)),
                    );
                    ctx.request_repaint_after(Duration::from_millis(200));
                }
                Some(_) => {
                    ui.label(
                        RichText::new("Another model is downloading…")
                            .weak()
                            .small(),
                    );
                }
                None => {
                    if ui
                        .add(IconButton::new(Icon::Download).text("Download model"))
                        .on_hover_text(format!("From {}", kind.url()))
                        .clicked()
                    {
                        match Download::start(kind, ctx.clone()) {
                            Ok(d) => self.download = Some(d),
                            Err(e) => self.message = Some((format!("{e:#}"), true)),
                        }
                    }
                }
            }
        }
        let hint = if self.is_video() {
            "Runs locally on the CPU. The removed area takes the background colour. Video renders at roughly 5 fps with the fast model."
        } else {
            "Runs locally on the CPU. The removed area takes the background colour."
        };
        ui.label(RichText::new(hint).weak().small());
        if self.mask_rx.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new("Finding the subject…").weak());
            });
        }
    }

    fn adjust_section(&mut self, ui: &mut egui::Ui) {
        let s = &mut self.settings;
        ui.add(egui::Slider::new(&mut s.brightness, -0.5..=0.5).text("brightness"));
        ui.add(egui::Slider::new(&mut s.contrast, 0.2..=3.0).text("contrast"));
        ui.add(egui::Slider::new(&mut s.gamma, 0.2..=3.0).text("gamma"));
        ui.add(egui::Slider::new(&mut s.saturation, 0.0..=3.0).text("saturation"));
        ui.checkbox(&mut s.invert, "invert");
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
        ui.checkbox(&mut e.chroma444, "4:4:4 colour (smaller file)")
            .on_hover_text(
                "Off: the video is exported at double size so colours stay sharp and it plays everywhere. \
                 On: normal size with full colour, a smaller file, but some players (browsers, phones) can't play it.",
            );
        ui.label(
            RichText::new("Always exported at the highest quality.")
                .weak()
                .small(),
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

    fn transport(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let Some(info) = self.video.clone() else {
            return;
        };
        let frame_interval = 1.0 / info.fps.max(1.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let enabled = self.export.is_none();
            ui.add_enabled_ui(enabled, |ui| {
                if self.is_playing() {
                    let back = ui
                        .add(IconButton::new(Icon::SkipBack).size(32.0))
                        .on_hover_text("Back 5 s (Shift+←)");
                    if widgets::hold_repeat(ui, &back, 0.25) {
                        self.seek(self.time - SKIP_SECONDS, &ctx);
                    }
                    if ui
                        .add(IconButton::new(Icon::Pause).size(36.0))
                        .on_hover_text("Pause (Space)")
                        .clicked()
                    {
                        self.pause(&ctx);
                    }
                    let fwd = ui
                        .add(IconButton::new(Icon::SkipForward).size(32.0))
                        .on_hover_text("Forward 5 s (Shift+→)");
                    if widgets::hold_repeat(ui, &fwd, 0.25) {
                        self.seek(self.time + SKIP_SECONDS, &ctx);
                    }
                } else {
                    let back = ui
                        .add(IconButton::new(Icon::StepBack).size(32.0))
                        .on_hover_text("Previous frame (←). Hold to play backwards.");
                    if widgets::hold_repeat(ui, &back, frame_interval) {
                        self.step_frames(-1, &ctx);
                    }
                    if ui
                        .add(IconButton::new(Icon::Play).size(36.0))
                        .on_hover_text("Play (Space)")
                        .clicked()
                    {
                        self.play(&ctx);
                    }
                    let fwd = ui
                        .add(IconButton::new(Icon::StepForward).size(32.0))
                        .on_hover_text("Next frame (→). Hold to step through.");
                    if widgets::hold_repeat(ui, &fwd, frame_interval) {
                        self.step_frames(1, &ctx);
                    }
                }
            });
            ui.add_space(6.0);
            ui.label(
                RichText::new(format!(
                    "{} / {}",
                    fmt_time(self.time),
                    fmt_time(info.duration)
                ))
                .monospace()
                .color(Color32::WHITE),
            );
            ui.label(
                RichText::new(format!(
                    "frame {} / {}",
                    self.frame_index(self.time) + 1,
                    self.frame_count()
                ))
                .monospace()
                .weak(),
            );
            ui.add_space(8.0);
            let rendered = self
                .prerender
                .as_ref()
                .map_or(0.0, |p| p.done() as f32 / p.total.max(1) as f32);
            let rendering = self.prerender.as_ref().is_some_and(|p| !p.is_finished());
            let tl = widgets::timeline(
                ui,
                self.time,
                info.duration,
                rendered,
                rendering,
                self.range,
                fmt_time,
            );
            if let Some(t) = tl.seek {
                if tl.dragging && self.is_playing() {
                    self.scrub_resume = true;
                    self.stop_playback();
                }
                self.seek(t, &ctx);
            }
            if tl.released && self.scrub_resume {
                self.scrub_resume = false;
                self.play(&ctx);
            }
        });
    }

    fn preview(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            if ui.selectable_value(&mut self.fit, true, "Fit").changed()
                | ui.selectable_value(&mut self.fit, false, "100%").changed()
            {
                self.dirty = true;
            }
            if ui
                .checkbox(&mut self.show_original, "show original")
                .changed()
            {
                match self.source.take() {
                    Some(s) => self.set_source(s.frame, ui.ctx()),
                    None => self.request_frame(self.time, ui.ctx()),
                }
                if self.show_original && self.is_video() {
                    self.request_frame(self.time, ui.ctx());
                }
            }
            ui.separator();

            let has = self.shown.is_some();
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
                && let Some(s) = &self.shown
            {
                ui.ctx().copy_text(ascii::to_text(
                    &s.grid,
                    &self.effective_settings(),
                    &s.atlas,
                ));
                self.message = Some(("Copied frame as plain text.".into(), false));
            }
            if let Some((w, h)) = self.full_size {
                let mut stats = format!("{w}×{h} · draw {:.1} ms", self.render_ms);
                if let Some(p) = &self.prerender {
                    stats += &format!(" · cache {:.0} MB", p.bytes() as f64 / 1e6);
                } else if !self.is_video() || self.player.is_some() {
                    stats += &format!(" · convert {:.1} ms", self.convert_ms);
                }
                ui.label(RichText::new(stats).weak());
            }
        });
        ui.separator();

        let area = ui.available_rect_before_wrap();
        if self.video.is_none() {
            if widgets::drop_zone(ui).clicked() {
                self.pick_file(&ctx);
            }
            return;
        }

        // Draw at the size the preview is shown at, not the full output resolution.
        let ppp = ctx.pixels_per_point();
        let avail = ui.available_size();
        let fit = self.fit;
        let max_tex = ctx.input(|i| i.max_texture_side).max(2048) as f32;
        let zoom = move |(w, h): (usize, usize)| -> f32 {
            let (w, h) = (w.max(1) as f32, h.max(1) as f32);

            if fit {
                (avail.x / w).min(avail.y / h).min(1.0 / ppp)
            } else {
                1.0 / ppp
            }
        };
        let scale_for = move |full: (usize, usize)| -> f32 {
            let s = zoom(full) * ppp;
            let s = s.min(max_tex / full.0.max(full.1) as f32);
            if s >= 0.85 {
                1.0
            } else {
                ((s * 20.0).round() / 20.0).max(0.05)
            }
        };
        if self.dirty
            || self
                .full_size
                .is_some_and(|f| scale_for(f) != self.view_scale)
        {
            let before = self.full_size;
            self.redraw(&ctx, scale_for);
            if self.full_size != before {
                ctx.request_repaint();
            }
        }

        let tex = if self.show_original {
            self.original_tex.as_ref()
        } else {
            self.texture.as_ref()
        };
        match (tex, self.full_size) {
            (Some(tex), Some(full)) => {
                let size = if self.show_original {
                    let r = tex.resolution_vec2();
                    let k = (avail.x / r.x).min(avail.y / r.y).min(1.0);
                    r * if self.fit { k } else { 1.0 / ppp }
                } else {
                    Vec2::new(full.0 as f32, full.1 as f32) * zoom(full)
                };
                if self.fit {
                    ui.centered_and_justified(|ui| {
                        ui.add(egui::Image::from_texture((tex.id(), size)));
                    });
                } else {
                    egui::ScrollArea::both().show(ui, |ui| {
                        ui.add(egui::Image::from_texture((tex.id(), size)));
                    });
                }
            }
            _ => {
                ui.centered_and_justified(|ui| ui.spinner());
            }
        }

        // Overlays.
        if self.is_video() && self.is_stale() && self.export.is_none() {
            let note = (!self.prerender_fits())
                .then_some("Too long to pre-render at these settings: playback will stream.");
            match widgets::stale_card(ui, area, note) {
                StaleAction::Rerender => self.start_prerender(&ctx),
                StaleAction::Revert => {
                    if let Some(p) = &self.prerender {
                        let old = p.settings.clone();
                        self.settings.take_convert_settings(&old);
                        self.rebuild_atlas();
                        self.dirty = true;
                    }
                }
                StaleAction::None => {}
            }
        } else if let Some(pre) = &self.prerender
            && !pre.is_finished()
        {
            let done = pre.done();
            let total = pre.total.max(1) as usize;
            let speed = pre.speed();
            let eta = if speed > 0.0 {
                total.saturating_sub(done) as f64 / speed
            } else {
                0.0
            };
            widgets::progress_overlay(
                ui,
                area,
                &format!(
                    "Rendering {done} / {total} frames · {speed:.0} fps · {} left",
                    fmt_time(eta)
                ),
                done as f32 / total as f32,
            );
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }
}

fn section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(12.0);
    ui.label(
        RichText::new(title)
            .strong()
            .size(13.5)
            .color(Color32::WHITE),
    );
    ui.add_space(3.0);
}

/// A section heading with a small, clearly labelled reset button on the right.
fn section_with_reset(ui: &mut egui::Ui, title: &str, tip: &str) -> bool {
    ui.add_space(12.0);
    let mut clicked = false;
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(title)
                .strong()
                .size(13.5)
                .color(Color32::WHITE),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            clicked = ui
                .add(IconButton::new(Icon::Reset).text("Reset").size(22.0))
                .on_hover_text(tip)
                .clicked();
        });
    });
    ui.add_space(3.0);
    clicked
}

impl eframe::App for AsciiApp {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.glass_applied != Some(self.look.glass) {
            let ok = glass::apply(frame, self.look.glass);
            if self.look.glass {
                self.glass_supported = ok;
                self.glass_clears = 30;
            }
            self.glass_applied = Some(self.look.glass);
        }
        if self.look.glass {
            let size = ctx.input(|i| i.viewport().inner_rect.map(|r| r.size()));
            // Windows can hand the window a fresh (white) surface on show and resize, so
            // keep it black for a moment after each change.
            if size != self.glass_size {
                self.glass_size = size;
                self.glass_clears = 30;
            }
            if self.glass_clears > 0 {
                self.glass_clears -= 1;
                glass::refresh(frame);
                ctx.request_repaint_after(Duration::from_millis(50));
            }
        }
        self.poll_update(&ctx);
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
        if self.is_video() && ctx.memory(|m| m.focused().is_none()) {
            let (space, left, right, shift) = ctx.input(|i| {
                (
                    i.key_pressed(egui::Key::Space),
                    i.key_pressed(egui::Key::ArrowLeft),
                    i.key_pressed(egui::Key::ArrowRight),
                    i.modifiers.shift,
                )
            });
            if space {
                self.toggle_play(&ctx);
            }
            for (pressed, dir) in [(left, -1i64), (right, 1)] {
                if !pressed {
                    continue;
                }
                if shift {
                    self.seek(self.time + dir as f64 * SKIP_SECONDS, &ctx);
                } else {
                    self.step_frames(dir, &ctx);
                }
            }
        }

        self.poll(&ctx);
        self.auto_prerender(&ctx);
        self.step_playback(&ctx);

        let bar_frame = egui::Frame::new()
            .fill(self.look.panel_fill())
            .inner_margin(egui::Margin::ZERO);
        egui::Panel::top("title_bar")
            .exact_size(widgets::TITLE_BAR_HEIGHT)
            .frame(bar_frame)
            .show_separator_line(false)
            .show(ui, |ui| {
                let right = widgets::title_bar(ui);
                self.title_extras(ui, right);
            });
        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.add_space(4.0);
            self.top_bar(ui);
            ui.add_space(4.0);
        });
        egui::Panel::bottom("status").show(ui, |ui| {
            if !self.ffmpeg_ok {
                self.ffmpeg_missing_bar(ui);
            }
            if self.prerender_too_big && self.is_video() {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(
                            "Too long to pre-render at these settings; playback streams instead.",
                        )
                        .weak(),
                    );
                    if self.prerender_fits() && ui.small_button("Pre-render now").clicked() {
                        self.start_prerender(&ctx);
                    }
                });
            }
            if let Some((m, err)) = self.message.clone() {
                ui.horizontal(|ui| {
                    ui.colored_label(if err { Color32::LIGHT_RED } else { ACCENT }, m);
                    if ui
                        .add(IconButton::new(Icon::Close).size(20.0))
                        .on_hover_text("Dismiss")
                        .clicked()
                    {
                        self.message = None;
                    }
                });
            }
            ui.add_space(2.0);
        });
        if self.is_video() {
            egui::Panel::bottom("timeline").show(ui, |ui| {
                ui.add_space(8.0);
                self.transport(ui);
                ui.add_space(8.0);
            });
        }
        // Slides in once there is something to adjust, and out while a new video renders.
        let mut show_settings = self.settings_visible();
        egui::Panel::left("settings")
            .resizable(true)
            .default_size(330.0)
            .min_size(270.0)
            .show_collapsible(ui, &mut show_settings, |ui| self.settings_panel(ui));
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
        eframe::set_value(storage, "appearance", &self.look);
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        if self.look.glass {
            [0.0; 4]
        } else {
            [0.0, 0.0, 0.0, 1.0]
        }
    }
}

/// Checks in the background which NVENC encoders actually work.
fn probe_nvenc(nvenc: &Arc<Mutex<Option<(bool, bool)>>>, ctx: &egui::Context) {
    let n = nvenc.clone();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let r = (
            video::encoder_works("h264_nvenc"),
            video::encoder_works("hevc_nvenc"),
        );
        *n.lock().unwrap() = Some(r);
        ctx.request_repaint();
    });
}

fn fmt_time(s: f64) -> String {
    let s = s.max(0.0);
    let m = (s / 60.0).floor();
    format!("{}:{:05.2}", m as u64, s - m * 60.0)
}
