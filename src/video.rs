//! Thin wrappers around the `ffmpeg` / `ffprobe` executables.
//!
//! Frames are streamed as raw RGB24 over pipes, so no FFmpeg dev libraries are needed:
//! any `ffmpeg.exe` works, found on PATH or in the usual install folders.

use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::ascii::RgbFrame;

/// Longest side frames are decoded at. The ASCII grid is far coarser than this,
/// so going higher only costs time.
const MAX_DECODE_SIDE: f64 = 1920.0;

/// Folder holding `ffmpeg.exe` / `ffprobe.exe`, once found. `None` = use PATH as is.
static FFMPEG_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

pub fn command(program: &str) -> Command {
    let exe = match &*FFMPEG_DIR.lock().unwrap() {
        Some(dir) if program == "ffmpeg" || program == "ffprobe" => {
            dir.join(format!("{program}{}", std::env::consts::EXE_SUFFIX))
        }
        _ => PathBuf::from(program),
    };
    let mut c = Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

fn runs(exe: &Path) -> bool {
    let mut c = Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    c.arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Folders worth checking for FFmpeg besides this process's PATH, which can be stale:
/// a program started by an installer (or by Explorer before a winget install finished)
/// doesn't see PATH entries added since.
fn candidate_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(d) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(Path::to_path_buf))
    {
        dirs.push(d.join("ffmpeg"));
        dirs.push(d);
    }
    #[cfg(windows)]
    {
        // The current PATH as saved in the registry, not as inherited.
        for key in [
            r"HKCU\Environment",
            r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
        ] {
            let mut q = Command::new("reg");
            {
                use std::os::windows::process::CommandExt;
                q.creation_flags(0x0800_0000);
            }
            if let Ok(out) = q.args(["query", key, "/v", "Path"]).output() {
                let text = String::from_utf8_lossy(&out.stdout);
                if let Some(value) = text
                    .lines()
                    .find_map(|l| l.split_once("REG_").map(|(_, v)| v))
                {
                    let value = value
                        .split_once(char::is_whitespace)
                        .map_or("", |(_, v)| v.trim());
                    for part in value.split(';').filter(|p| !p.is_empty()) {
                        dirs.push(PathBuf::from(expand_env(part)));
                    }
                }
            }
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            let winget = local.join(r"Microsoft\WinGet");
            dirs.push(winget.join("Links"));
            // winget's own package folder, e.g. Gyan.FFmpeg_…\ffmpeg-8.0-full_build\bin
            if let Ok(pkgs) = std::fs::read_dir(winget.join("Packages")) {
                for pkg in pkgs.flatten().filter(|p| {
                    p.file_name()
                        .to_string_lossy()
                        .to_ascii_lowercase()
                        .contains("ffmpeg")
                }) {
                    if let Ok(inner) = std::fs::read_dir(pkg.path()) {
                        dirs.extend(inner.flatten().map(|d| d.path().join("bin")));
                    }
                }
            }
        }
        if let Some(home) = std::env::var_os("USERPROFILE").map(PathBuf::from) {
            dirs.push(home.join(r"scoop\shims"));
        }
        dirs.push(PathBuf::from(r"C:\ProgramData\chocolatey\bin"));
        dirs.push(PathBuf::from(r"C:\Program Files\ffmpeg\bin"));
        dirs.push(PathBuf::from(r"C:\ffmpeg\bin"));
    }
    dirs
}

/// Expands `%VAR%` references in a registry PATH entry.
#[cfg(windows)]
fn expand_env(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) => {
                let name = &after[..end];
                match std::env::var(name) {
                    Ok(v) => out.push_str(&v),
                    Err(_) => out.push_str(&rest[start..start + end + 2]),
                }
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// Finds a working FFmpeg (PATH first, then the usual install folders) and remembers
/// where it is for every later [`command`]. Returns whether one was found.
pub fn ffmpeg_available() -> bool {
    *FFMPEG_DIR.lock().unwrap() = None;
    if runs(Path::new("ffmpeg")) && runs(Path::new("ffprobe")) {
        return true;
    }
    let exe = |dir: &Path, name: &str| dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    for dir in candidate_dirs() {
        if exe(&dir, "ffmpeg").is_file()
            && exe(&dir, "ffprobe").is_file()
            && runs(&exe(&dir, "ffmpeg"))
        {
            *FFMPEG_DIR.lock().unwrap() = Some(dir);
            return true;
        }
    }
    false
}

/// Installs FFmpeg with winget (per user, no admin prompt) and looks for it again.
pub fn install_ffmpeg() -> Result<()> {
    let status = command("winget")
        .args([
            "install",
            "-e",
            "--id",
            "Gyan.FFmpeg",
            "--silent",
            "--accept-package-agreements",
            "--accept-source-agreements",
            "--disable-interactivity",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("could not run winget (App Installer); install FFmpeg manually")?;
    if ffmpeg_available() {
        return Ok(());
    }
    bail!("winget exited with {status}, and FFmpeg still wasn't found")
}

/// Actually tries a tiny encode, because `-encoders` lists NVENC even without a usable GPU.
pub fn encoder_works(codec: &str) -> bool {
    command("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=256x256:d=0.1",
            "-frames:v",
            "1",
            "-c:v",
            codec,
            "-f",
            "null",
            "-",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn collect_stderr(child: &mut Child) -> Arc<Mutex<String>> {
    let buf = Arc::new(Mutex::new(String::new()));
    if let Some(mut err) = child.stderr.take() {
        let b = buf.clone();
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = err.read_to_string(&mut s);
            *b.lock().unwrap() = s;
        });
    }
    buf
}

fn tail(s: &str) -> String {
    let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(6)..].join("\n")
}

// ---------------------------------------------------------------------------
// Probing
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct VideoInfo {
    pub path: PathBuf,
    /// Display size (rotation and pixel aspect applied).
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub duration: f64,
    pub frame_count: u64,
    pub has_audio: bool,
    pub codec: String,
}

impl VideoInfo {
    pub fn file_name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    pub fn is_still(&self) -> bool {
        self.frame_count <= 1
    }

    /// Size frames are decoded at: display size capped at `MAX_DECODE_SIDE`, even numbers.
    pub fn decode_size(&self) -> (usize, usize) {
        let (w, h) = (self.width as f64, self.height as f64);
        let s = (MAX_DECODE_SIDE / w.max(h)).min(1.0);
        let even = |v: f64| (((v * s) / 2.0).round() as usize * 2).max(2);
        (even(w), even(h))
    }

    /// Scale filter to `size`, or to `decode_size` when `None`.
    fn scale_filter(&self, size: Option<(usize, usize)>) -> String {
        let (w, h) = size.unwrap_or_else(|| self.decode_size());
        format!("scale={w}:{h}:flags=area,setsar=1")
    }
}

fn parse_rate(s: &str) -> Option<f64> {
    let (a, b) = s.split_once('/').unwrap_or((s, "1"));
    let (a, b): (f64, f64) = (a.parse().ok()?, b.parse().ok()?);
    (b != 0.0 && a > 0.0).then(|| a / b)
}

fn num(v: &serde_json::Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str()?.parse().ok())
}

pub fn probe(path: &Path) -> Result<VideoInfo> {
    let out = command("ffprobe")
        .args([
            "-v", "error", "-show_entries",
            "stream=codec_type,codec_name,width,height,r_frame_rate,avg_frame_rate,nb_frames,duration,sample_aspect_ratio:stream_tags=rotate:stream_side_data=rotation:format=duration",
            "-of", "json",
        ])
        .arg(path)
        .output()
        .context("could not run ffprobe — is FFmpeg installed and on PATH?")?;
    if !out.status.success() {
        bail!(
            "ffprobe failed: {}",
            tail(&String::from_utf8_lossy(&out.stderr))
        );
    }
    let json: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    let streams = json["streams"].as_array().cloned().unwrap_or_default();
    let v = streams
        .iter()
        .find(|s| s["codec_type"] == "video")
        .ok_or_else(|| anyhow!("no video stream found"))?;
    let has_audio = streams.iter().any(|s| s["codec_type"] == "audio");

    let mut width = v["width"].as_u64().unwrap_or(0) as f64;
    let height = v["height"].as_u64().unwrap_or(0) as f64;
    if width <= 0.0 || height <= 0.0 {
        bail!("video has no dimensions");
    }
    if let Some((a, b)) = v["sample_aspect_ratio"]
        .as_str()
        .and_then(|s| s.split_once(':'))
        && let (Ok(a), Ok(b)) = (a.parse::<f64>(), b.parse::<f64>())
        && a > 0.0
        && b > 0.0
    {
        width *= a / b;
    }
    let rotation = v["side_data_list"]
        .as_array()
        .and_then(|l| l.iter().find_map(|d| num(&d["rotation"])))
        .or_else(|| num(&v["tags"]["rotate"]))
        .unwrap_or(0.0);
    let (width, height) = if (rotation.abs().round() as i64) % 180 == 90 {
        (height, width)
    } else {
        (width, height)
    };

    let fps = v["avg_frame_rate"]
        .as_str()
        .and_then(parse_rate)
        .or_else(|| v["r_frame_rate"].as_str().and_then(parse_rate))
        .filter(|f| *f < 1000.0)
        .unwrap_or(25.0);
    let duration = num(&v["duration"])
        .or_else(|| num(&json["format"]["duration"]))
        .unwrap_or(0.0);
    let frame_count = num(&v["nb_frames"])
        .map(|n| n as u64)
        .unwrap_or_else(|| (duration * fps).round() as u64)
        .max(1);

    Ok(VideoInfo {
        path: path.to_path_buf(),
        width: width.round() as u32,
        height: height.round() as u32,
        fps,
        duration,
        frame_count,
        has_audio,
        codec: v["codec_name"].as_str().unwrap_or("?").to_string(),
    })
}

// ---------------------------------------------------------------------------
// Decoding
// ---------------------------------------------------------------------------

/// Grab a single frame at `time` seconds, scaled to `size` (default: `decode_size`).
pub fn grab_frame(info: &VideoInfo, time: f64, size: Option<(usize, usize)>) -> Result<RgbFrame> {
    let (w, h) = size.unwrap_or_else(|| info.decode_size());
    let mut t = time.clamp(0.0, (info.duration - 1.0 / info.fps).max(0.0));
    for _ in 0..3 {
        let mut cmd = command("ffmpeg");
        cmd.args(["-hide_banner", "-loglevel", "error"]);
        if t > 0.0 {
            cmd.args(["-ss", &format!("{t:.3}")]);
        }
        let out = cmd
            .arg("-i")
            .arg(&info.path)
            .args([
                "-frames:v",
                "1",
                "-an",
                "-sn",
                "-vf",
                &info.scale_filter(size),
            ])
            .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"])
            .output()
            .context("could not run ffmpeg")?;
        if out.stdout.len() >= w * h * 3 {
            let mut data = out.stdout;
            data.truncate(w * h * 3);
            return Ok(RgbFrame::new(w, h, data));
        }
        if t <= 0.0 {
            bail!(
                "could not decode frame: {}",
                tail(&String::from_utf8_lossy(&out.stderr))
            );
        }
        t = (t - 1.0).max(0.0); // seeking past the last frame yields nothing; back off
    }
    bail!("could not decode a frame near {time:.2}s")
}

/// Streams consecutive frames from a running ffmpeg process.
pub struct FrameReader {
    child: Arc<Mutex<Child>>,
    stdout: ChildStdout,
    stderr: Arc<Mutex<String>>,
    pub width: usize,
    pub height: usize,
}

impl FrameReader {
    /// `realtime` paces output at the video's native speed (for playback). `size` scales
    /// frames to an exact size (default: `decode_size`).
    pub fn spawn(
        info: &VideoInfo,
        start: f64,
        duration: Option<f64>,
        fps: Option<f64>,
        realtime: bool,
        size: Option<(usize, usize)>,
    ) -> Result<Self> {
        let (width, height) = size.unwrap_or_else(|| info.decode_size());
        let mut vf = String::new();
        if let Some(f) = fps {
            vf.push_str(&format!("fps={f},"));
        }
        vf.push_str(&info.scale_filter(size));

        let mut cmd = command("ffmpeg");
        cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
        if realtime {
            cmd.arg("-re");
        }
        if start > 0.0 {
            cmd.args(["-ss", &format!("{start:.3}")]);
        }
        cmd.arg("-i").arg(&info.path);
        if let Some(d) = duration {
            cmd.args(["-t", &format!("{d:.3}")]);
        }
        cmd.args([
            "-an", "-sn", "-vf", &vf, "-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1",
        ]);
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("could not start ffmpeg")?;
        let stdout = child.stdout.take().unwrap();
        let stderr = collect_stderr(&mut child);
        Ok(Self {
            child: Arc::new(Mutex::new(child)),
            stdout,
            stderr,
            width,
            height,
        })
    }

    /// Handle that can kill the process from another thread (unblocks `next_frame`).
    pub fn killer(&self) -> Arc<Mutex<Child>> {
        self.child.clone()
    }

    pub fn next_frame(&mut self) -> Result<Option<RgbFrame>> {
        let mut data = vec![0u8; self.width * self.height * 3];
        match self.stdout.read_exact(&mut data) {
            Ok(()) => Ok(Some(RgbFrame::new(self.width, self.height, data))),
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => {
                let _ = self.child.lock().unwrap().wait();
                let err = self.stderr.lock().unwrap().clone();
                if err.trim().is_empty() {
                    Ok(None)
                } else {
                    Err(anyhow!("decoder: {}", tail(&err)))
                }
            }
            Err(e) => Err(e.into()),
        }
    }
}

impl Drop for FrameReader {
    fn drop(&mut self) {
        let mut c = self.child.lock().unwrap();
        let _ = c.kill();
        let _ = c.wait();
    }
}

// ---------------------------------------------------------------------------
// Encoding
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoCodec {
    H264,
    H264Nvenc,
    H265,
    H265Nvenc,
}

impl VideoCodec {
    pub const ALL: [Self; 4] = [Self::H264, Self::H264Nvenc, Self::H265, Self::H265Nvenc];
    pub fn label(self) -> &'static str {
        match self {
            Self::H264 => "H.264 (CPU, x264)",
            Self::H264Nvenc => "H.264 (NVIDIA NVENC)",
            Self::H265 => "H.265 (CPU, x265)",
            Self::H265Nvenc => "H.265 (NVIDIA NVENC)",
        }
    }
    pub fn ffmpeg_name(self) -> &'static str {
        match self {
            Self::H264 => "libx264",
            Self::H264Nvenc => "h264_nvenc",
            Self::H265 => "libx265",
            Self::H265Nvenc => "hevc_nvenc",
        }
    }
    pub fn max_width(self) -> usize {
        match self {
            Self::H264Nvenc => 4096,
            _ => 8192,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EncodeOptions {
    pub codec: VideoCodec,
    /// No longer used (exports are always high quality); kept so old settings still load.
    pub quality: u8,
    /// Full-resolution colour. Much sharper coloured text, but some players can't play it.
    pub chroma444: bool,
    pub audio: bool,
    pub custom_fps: bool,
    pub fps: f64,
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self {
            codec: VideoCodec::H264,
            quality: 18,
            chroma444: false,
            audio: true,
            custom_fps: false,
            fps: 30.0,
        }
    }
}

/// Whether a 4:2:0 export is doubled in size to keep colour sharp (see `Encoder::spawn`).
pub fn upscale_for_420(opts: &EncodeOptions, width: usize) -> bool {
    !opts.chroma444 && width * 2 <= opts.codec.max_width()
}

pub struct Encoder {
    child: Arc<Mutex<Child>>,
    stdin: Option<ChildStdin>,
    stderr: Arc<Mutex<String>>,
}

impl Encoder {
    /// `audio_from`: (source file, start, duration) to copy the audio track from.
    pub fn spawn(
        out: &Path,
        width: usize,
        height: usize,
        fps: f64,
        opts: &EncodeOptions,
        audio_from: Option<(&Path, f64, f64)>,
    ) -> Result<Self> {
        let mut cmd = command("ffmpeg");
        cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
        cmd.args([
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "-s",
            &format!("{width}x{height}"),
        ]);
        cmd.args(["-r", &format!("{fps}"), "-i", "pipe:0"]);
        if let Some((src, start, dur)) = audio_from {
            if start > 0.0 {
                cmd.args(["-ss", &format!("{start:.3}")]);
            }
            cmd.args(["-t", &format!("{dur:.3}"), "-i"]).arg(src);
            cmd.args([
                "-map",
                "0:v",
                "-map",
                "1:a?",
                "-c:a",
                "aac",
                "-b:a",
                "192k",
                "-shortest",
            ]);
        }

        let pix = if opts.chroma444 { "yuv444p" } else { "yuv420p" };
        // Always high quality: text has hard edges that ordinary video settings smear.
        // (Measured on a coloured frame: CRF 18 / medium kept 32 dB of detail, these keep 46+.)
        cmd.args(["-c:v", opts.codec.ffmpeg_name()]);
        match opts.codec {
            VideoCodec::H264 => {
                cmd.args(["-preset", "slow", "-crf", "12", "-tune", "animation"]);
            }
            VideoCodec::H265 => {
                cmd.args(["-preset", "slow", "-crf", "14", "-tag:v", "hvc1"]);
            }
            VideoCodec::H264Nvenc | VideoCodec::H265Nvenc => {
                cmd.args([
                    "-preset", "p7", "-tune", "hq", "-rc", "vbr", "-cq", "14", "-b:v", "0",
                ]);
                if opts.codec == VideoCodec::H265Nvenc {
                    cmd.args(["-tag:v", "hvc1"]);
                } else if opts.chroma444 {
                    cmd.args(["-profile:v", "high444p"]);
                }
            }
        }
        // 4:2:0 stores colour at half resolution, which blurs the colour of small glyphs.
        // Doubling the frame with hard pixel edges first gives every character pixel its own
        // colour sample again, so the file stays playable everywhere and stays sharp.
        let double = upscale_for_420(opts, width);
        let pre = if double {
            "scale=iw*2:ih*2:flags=neighbor,"
        } else {
            ""
        };
        cmd.args([
            "-vf",
            &format!("{pre}scale=out_color_matrix=bt709:out_range=tv,format={pix}"),
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-movflags",
            "+faststart",
        ]);
        cmd.arg(out);

        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("could not start ffmpeg")?;
        let stdin = child.stdin.take();
        let stderr = collect_stderr(&mut child);
        Ok(Self {
            child: Arc::new(Mutex::new(child)),
            stdin,
            stderr,
        })
    }

    pub fn killer(&self) -> Arc<Mutex<Child>> {
        self.child.clone()
    }

    pub fn write_frame(&mut self, rgb: &[u8]) -> Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| anyhow!("encoder closed"))?;
        if let Err(e) = stdin.write_all(rgb) {
            let err = self.stderr.lock().unwrap().clone();
            bail!(
                "encoder stopped: {}",
                if err.is_empty() {
                    e.to_string()
                } else {
                    tail(&err)
                }
            );
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<()> {
        drop(self.stdin.take());
        let status = self.child.lock().unwrap().wait()?;
        // Give the stderr thread a moment to finish collecting.
        std::thread::sleep(std::time::Duration::from_millis(50));
        if !status.success() {
            bail!("encoder failed: {}", tail(&self.stderr.lock().unwrap()));
        }
        Ok(())
    }
}
