#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod ascii;
mod jobs;
mod video;
mod widgets;

use eframe::egui;

fn main() -> eframe::Result {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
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
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        "ascii2video",
        options,
        Box::new(move |cc| Ok(Box::new(app::AsciiApp::new(cc, initial)))),
    )
}

/// `ascii2video --headless <input> <output.png|output.mp4> [options…]`
///
/// Options (any order): a number = frame time in seconds (PNG only), `shape` / `brightness`
/// = render mode, `16:9` `9:16` `1:1` `4:3` `21:9` = aspect ratio, an encoder name
/// (`libx264`, `h264_nvenc`, `libx265`, `hevc_nvenc`), `444` = 4:4:4 chroma.
fn headless(args: &[std::ffi::OsString]) -> anyhow::Result<()> {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    let [input, output, rest @ ..] = args else {
        anyhow::bail!("usage: ascii2video --headless <input> <output.png|output.mp4> [options]");
    };
    let (input, output) = (
        std::path::Path::new(input),
        std::path::PathBuf::from(output),
    );
    let mut settings = ascii::Settings::default();
    let mut opts = video::EncodeOptions::default();
    let mut time = 0.0;
    for a in rest.iter().filter_map(|a| a.to_str()) {
        if let Ok(t) = a.parse::<f64>() {
            time = t;
        } else if a == "shape" {
            settings.render_mode = ascii::RenderMode::Shape;
        } else if a == "brightness" {
            settings.render_mode = ascii::RenderMode::Brightness;
        } else if a == "444" {
            opts.chroma444 = true;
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
        let frame = video::grab_frame(&info, time)?;
        let t0 = std::time::Instant::now();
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
