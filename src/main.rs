#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod ascii;
mod glass;
mod jobs;
mod matte;
mod sound;
mod updater;
mod video;
mod widgets;

use eframe::{egui, egui_wgpu};

fn main() -> eframe::Result {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if args.first().is_some_and(|a| a == "--write-icon") {
        let Some(out) = args.get(1) else {
            eprintln!("usage: ascii2video --write-icon <file.ico>");
            std::process::exit(2);
        };
        if let Err(e) = write_icon(std::path::Path::new(out)) {
            eprintln!("error: {e:#}");
            std::process::exit(1);
        }
        return Ok(());
    }
    if args.first().is_some_and(|a| a == "--headless") {
        if let Err(e) = headless(&args[1..]) {
            eprintln!("error: {e:#}");
            std::process::exit(1);
        }
        return Ok(());
    }
    let initial = args.first().map(std::path::PathBuf::from);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Ascii2Video")
            .with_inner_size([1400.0, 900.0])
            .with_min_inner_size([900.0, 600.0])
            .with_decorations(false)
            .with_resizable(true)
            .with_icon(std::sync::Arc::new(widgets::app_icon(64)))
            .with_drag_and_drop(true)
            // Lets the frosted-glass setting show the desktop blur through the window.
            // In the solid look everything is painted opaque, so nothing changes.
            .with_transparent(true),
        // Don't block on vsync when presenting. Windows repaints the window several times per
        // mouse move while it is being dragged; waiting for a monitor refresh on each of those
        // capped window movement at about a third of the refresh rate. The app only repaints
        // when something changes (playback paces itself), so this costs nothing at idle.
        wgpu_options: egui_wgpu::WgpuConfiguration {
            surface: egui_wgpu::SurfaceConfig {
                present_mode: egui_wgpu::wgpu::PresentMode::AutoNoVsync,
                desired_maximum_frame_latency: Some(2),
            },
            wgpu_setup: egui_wgpu::WgpuSetup::CreateNew(glass_setup()),
            ..Default::default()
        },
        ..Default::default()
    };
    eframe::run_native(
        "ascii2video",
        options,
        Box::new(move |cc| Ok(Box::new(app::AsciiApp::new(cc, initial)))),
    )
}

/// Direct3D 12 with a DirectComposition swap chain: the one Windows setup where wgpu keeps
/// the window's alpha, which the frosted-glass look needs. Other systems keep the defaults.
fn glass_setup() -> egui_wgpu::WgpuSetupCreateNew {
    let mut setup = egui_wgpu::WgpuSetupCreateNew::without_display_handle();
    if cfg!(windows) && std::env::var_os("WGPU_BACKEND").is_none() {
        let d = &mut setup.instance_descriptor;
        d.backends = egui_wgpu::wgpu::Backends::DX12;
        d.backend_options.dx12.presentation_system =
            egui_wgpu::wgpu::Dx12SwapchainKind::DxgiFromVisual;
    }
    setup
}

/// `ascii2video --headless <input> <output.png|output.mp4> [options…]`
///
/// Options (any order): a number = frame time in seconds (PNG only), `shape` / `brightness`
/// = render mode, `16:9` `9:16` `1:1` `4:3` `21:9` = aspect ratio, an encoder name
/// (`libx264`, `h264_nvenc`, `libx265`, `hevc_nvenc`), `444` = 4:4:4 chroma,
/// `removebg` / `removebg-hq` = remove the background with the fast / high-quality model.
fn headless(args: &[std::ffi::OsString]) -> anyhow::Result<()> {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    let [input, output, rest @ ..] = args else {
        anyhow::bail!("usage: ascii2video --headless <input> <output.png|output.mp4> [options]");
    };
    if !video::ffmpeg_available() {
        anyhow::bail!("FFmpeg was not found; install it with `winget install Gyan.FFmpeg`");
    }
    let (input, output) = (
        std::path::Path::new(input),
        std::path::PathBuf::from(output),
    );
    let mut settings = ascii::Settings::default();
    let mut opts = video::EncodeOptions::default();
    let mut time = 0.0;
    for a in rest.iter().filter_map(|a| a.to_str()) {
        if a == "444" {
            opts.chroma444 = true;
        } else if let Ok(t) = a.parse::<f64>() {
            time = t;
        } else if a == "shape" {
            settings.render_mode = ascii::RenderMode::Shape;
        } else if a == "brightness" {
            settings.render_mode = ascii::RenderMode::Brightness;
        } else if a == "removebg" || a == "removebg-hq" {
            settings.remove_bg = true;
            settings.bg_model = if a == "removebg" {
                ascii::BgModel::Fast
            } else {
                ascii::BgModel::Quality
            };
        } else if let Some(r) = ascii::Aspect::ALL.into_iter().find(|r| r.label() == a) {
            settings.aspect = r;
        } else if let Some(c) = video::VideoCodec::ALL
            .into_iter()
            .find(|c| c.ffmpeg_name() == a)
        {
            opts.codec = c;
        } else {
            anyhow::bail!("unknown option: {a}");
        }
    }
    let atlas = Arc::new(ascii::GlyphAtlas::new(
        ascii::DEFAULT_FONT,
        settings.font_size,
        &settings.charset.chars(""),
    )?);
    let info = video::probe(input)?;
    if info.is_still() {
        settings.aspect = ascii::Aspect::Source;
    }
    let is_png = output
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("png"));
    if is_png {
        let mut frame = video::grab_frame(&info, time, None)?;
        let t0 = std::time::Instant::now();
        if settings.remove_bg {
            matte::Matte::shared(settings.bg_model)?.apply(&mut frame)?;
            eprintln!(
                "background removed in {:.1} ms",
                t0.elapsed().as_secs_f64() * 1e3
            );
        }
        let (_, img) = ascii::frame_to_image(&frame, &settings, &atlas);
        eprintln!(
            "converted in {:.1} ms -> {}x{}",
            t0.elapsed().as_secs_f64() * 1e3,
            img.width,
            img.height
        );
        image::save_buffer(
            &output,
            &img.data,
            img.width as u32,
            img.height as u32,
            image::ColorType::Rgb8,
        )?;
        return Ok(());
    }
    let job = jobs::ExportJob::start(
        jobs::ExportRequest {
            start: 0.0,
            end: info.duration,
            info,
            settings,
            atlas,
            opts,
            out: output,
            cached: None,
        },
        egui::Context::default(),
    );
    while !job.progress.finished.load(Ordering::Relaxed) {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    if let Some(e) = job.progress.error.lock().unwrap().clone() {
        anyhow::bail!(e);
    }
    let p = &job.progress;
    eprintln!(
        "exported {} frames in {:.1}s",
        p.done.load(Ordering::Relaxed),
        *p.elapsed_secs.lock().unwrap()
    );
    Ok(())
}

/// Writes the app logo as a multi-size .ico (PNG-compressed entries), for the installer
/// and the executable's embedded icon.
fn write_icon(out: &std::path::Path) -> anyhow::Result<()> {
    let sizes = [16u32, 24, 32, 48, 64, 128, 256];
    let mut pngs = Vec::new();
    for &s in &sizes {
        let icon = widgets::app_icon(s);
        let mut buf = Vec::new();
        image::ImageEncoder::write_image(
            image::codecs::png::PngEncoder::new(&mut buf),
            &icon.rgba,
            icon.width,
            icon.height,
            image::ExtendedColorType::Rgba8,
        )?;
        pngs.push((s, buf));
    }
    let mut ico = Vec::new();
    ico.extend_from_slice(&[0, 0, 1, 0]);
    ico.extend_from_slice(&(pngs.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * pngs.len() as u32;
    for (s, png) in &pngs {
        let dim = if *s >= 256 { 0 } else { *s as u8 };
        ico.extend_from_slice(&[dim, dim, 0, 0]);
        ico.extend_from_slice(&1u16.to_le_bytes());
        ico.extend_from_slice(&32u16.to_le_bytes());
        ico.extend_from_slice(&(png.len() as u32).to_le_bytes());
        ico.extend_from_slice(&offset.to_le_bytes());
        offset += png.len() as u32;
    }
    for (_, png) in &pngs {
        ico.extend_from_slice(png);
    }
    std::fs::write(out, ico)?;
    Ok(())
}
