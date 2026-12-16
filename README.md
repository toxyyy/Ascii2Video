# Ascii2Video

A fast desktop app that turns videos and images into **high-detail, full-colour ASCII art**. Written in Rust.

- **Shape matching:** characters are chosen by brightness *and* by how well their shape follows the edges in each cell (`/ \ | _ -` along lines), not just by a brightness ramp.
- **Pre-rendered playback:** every frame is converted once when a video opens (with a progress bar), so playback and frame-by-frame scrubbing are smooth. Colour and aspect-ratio changes apply instantly; settings that change the characters ask before re-rendering (Re-render / Revert).
- **Background removal:** runs locally with a small fast model (bundled) or a larger high-quality one (downloaded on demand).
- **Fast export:** a decode → convert → encode pipeline runs on every CPU core. The conversion itself takes a few ms per 1080p frame, and NVENC encoding is supported on NVIDIA GPUs.
- **Audio kept:** the original soundtrack is copied into the export.
- **Sharp exports:** every export uses high-quality encoder settings, and colours are kept at full resolution so small characters stay crisp.
- **Updates itself:** when a new version is out, an **Update** button appears in the top right. One click downloads it from GitHub, installs it and reopens the app.

![Example output](docs/example.png)

## Features

| | |
|---|---|
| Render modes | Shape matching (edges traced with `/ \ \| _ -`), brightness ramp |
| Character sets | All printable ASCII, 70-char detailed ramp, 10-char ramp, Unicode blocks/quadrants, binary, custom |
| Colour | Full colour (with vividness control), grayscale, single colour (e.g. matrix green) |
| Background | Solid colour, or tinted by the image; optional AI background removal (U²-Net-p fast / IS-Net high quality) |
| Adjustments | Brightness, contrast, gamma, saturation, invert |
| Aspect ratio | Source, 16:9, 9:16, 1:1, 4:3, 21:9 (centre crop, videos) |
| Presets | 4K, 1440p, 1080p, 720p, vertical 9:16, square, 4:3, ultrawide |
| Playback | Frame stepping (←/→, hold to repeat), ±5 s skips (Shift+←/→), scrub through every frame |
| Export | H.264 / H.265 on CPU (x264/x265) or NVIDIA NVENC, always high quality, sharp colour (double size or 4:4:4), custom fps, time range |
| Extras | Export image (PNG) for stills, save frame as PNG, copy frame as plain text, drag & drop, settings remembered between runs |
| Look | Borderless window with its own title bar, OLED black or frosted glass (Windows 11) with adjustable darkness, compact hex colour picker |

## Install

Download `Ascii2Video-Setup-<version>.exe` from the releases page and run it. It installs per user (no admin rights), adds Start-menu and desktop shortcuts, bundles the fast background-removal model, and installs FFmpeg with winget if it isn't already on the PC.

## Requirements

- **FFmpeg** (`ffmpeg` and `ffprobe`). The installer sets it up; otherwise the app finds it on `PATH`, in winget, Scoop or Chocolatey folders, or next to the exe, and offers an **Install FFmpeg** button when it's missing. By hand:
  ```powershell
  winget install Gyan.FFmpeg
  ```
- To build: [Rust](https://rustup.rs) 1.85+ (edition 2024).

## Build & run

```powershell
cargo run --release
```

Or open a file directly: `ascii2video.exe path\to\video.mp4`.

### Build the installer

Needs [Inno Setup 6](https://jrsoftware.org/isinfo.php) (`winget install JRSoftware.InnoSetup`):

```powershell
powershell -ExecutionPolicy Bypass -File installer\build.ps1
```

The Setup .exe is written to `dist\`.

### Headless mode

Renders with the default settings, without opening a window:

```powershell
ascii2video.exe --headless input.mp4 frame.png 12.5 brightness   # one frame at 12.5 s
ascii2video.exe --headless input.mp4 output.mp4                  # whole video (x264)
ascii2video.exe --headless input.mp4 output.mp4 h264_nvenc 444 9:16
```

Options can go in any order: a number (frame time), `shape` / `brightness`, an aspect ratio, an encoder name, `444`, `removebg` / `removebg-hq`.

## Tips

- **Columns** sets the detail and **font size** sets the pixel size of each character. Output resolution = columns × cell width, so 200 columns at 14 px gives roughly 1600×900.
- Normal (`yuv420p`) video stores colour at half resolution, which blurs coloured characters. So videos are saved at **double size** with hard pixel edges, which keeps every character's colour and plays everywhere. Tick **4:4:4 colour** for a normal-size, smaller file instead (browsers and phones may not play it).
- The app settings (gear, top right) switch between OLED black and **frosted glass**, where the blurred desktop shows through. Frosted glass needs Windows 11 22H2 or newer.
- **Vividness** pushes each character's colour to full brightness, so thin strokes still show their hue. **Tinted background** fills the gaps with a dim version of the image for a richer look.
- **Shape matching** traces outlines with line characters, while **Brightness ramp** fills everything by density. *Shape detail* controls how strongly edges win over brightness.
- H.264 NVENC is limited to 4096 px wide. Use H.265 or CPU encoding for larger outputs.

## How it works

1. `ffmpeg` decodes frames to raw RGB through a pipe. For pre-rendering and export it scales each frame straight to the 4×8-samples-per-cell grid, so the rest of the pipeline only touches the pixels it needs.
2. Optionally, a segmentation model (run on the CPU with [tract](https://github.com/sonos/tract)) produces a foreground mask; cells that are mostly background become blank.
3. **Brightness mode:** each glyph's ink coverage is measured from the actual font, and a lookup table maps cell brightness to the glyph with the closest coverage.
4. **Shape mode:** each glyph's 4×8 coverage pattern is stored zero-mean and normalised. A cell picks the glyph that minimises `20·(coverage − brightness)² − w·correlation(pattern, cell)`, where `w` grows with the cell's local contrast. Flat areas therefore behave like the ramp and edges get shape-matched characters.
5. Only the glyph and average colour of each cell are cached (LZ4-compressed). Colours, background and the aspect crop are applied when drawing, and the preview is drawn at screen size rather than full output size.
6. For export, glyph masks are blended over the background in the cell colour, and the frames are piped to a second `ffmpeg` process for encoding, with the original audio mapped in.

No FFmpeg development libraries are needed: any `ffmpeg.exe` works.

## License

MIT; see [LICENSE](LICENSE).
The background-removal models come from [rembg](https://github.com/danielgatis/rembg) (U²-Net-p and IS-Net, Apache-2.0).
The bundled [Hack](https://github.com/source-foundry/Hack) font (via `epaint_default_fonts`) is under the MIT License and the Bitstream Vera License.
