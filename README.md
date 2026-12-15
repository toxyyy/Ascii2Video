# Ascii2Video

A fast desktop app that turns videos and images into **high-detail, full-colour ASCII art**. Written in Rust.

- **Shape matching:** characters are chosen by brightness *and* by how well their shape follows the edges in each cell (`/ \ | _ -` along lines), not just by a brightness ramp.
- **Pre-rendered playback:** every frame is converted once when a video opens (with a progress bar), so playback is smooth. Changing a setting re-renders automatically.
- **Fast export:** a decode → convert → encode pipeline runs on every CPU core. The conversion itself takes a few ms per 1080p frame, and NVENC encoding is supported on NVIDIA GPUs.
- **Audio kept:** the original soundtrack is copied into the export.

![Example output](docs/example.png)

## Features

| | |
|---|---|
| Render modes | Shape matching (edges traced with `/ \ \| _ -`), brightness ramp |
| Character sets | All printable ASCII, 70-char detailed ramp, 10-char ramp, Unicode blocks/quadrants, binary, custom |
| Colour | Full colour (with vividness control), grayscale, single colour (e.g. matrix green) |
| Background | Solid colour, or tinted by the image |
| Adjustments | Brightness, contrast, gamma, saturation, invert |
| Aspect ratio | Source, 16:9, 9:16, 1:1, 4:3, 21:9 (centre crop, videos) |
| Export | H.264 / H.265 on CPU (x264/x265) or NVIDIA NVENC, quality control, optional 4:4:4 chroma, custom fps, time range |
| Extras | Export image (PNG) for stills, save frame as PNG, copy frame as plain text, drag & drop, settings remembered between runs |
| Look | Borderless window with its own title bar, OLED-black theme, compact hex colour picker |

## Requirements

- **FFmpeg** (`ffmpeg` and `ffprobe`) on your `PATH`. On Windows:
  ```powershell
  winget install ffmpeg
  ```
- To build: [Rust](https://rustup.rs) 1.85+ (edition 2024).

## Build & run

```powershell
cargo run --release
```

Or open a file directly: `ascii2video.exe path\to\video.mp4`.

### Headless mode

Renders with the default settings, without opening a window:

```powershell
ascii2video.exe --headless input.mp4 frame.png 12.5 brightness   # one frame at 12.5 s
ascii2video.exe --headless input.mp4 output.mp4                  # whole video (x264)
ascii2video.exe --headless input.mp4 output.mp4 h264_nvenc 444 9:16
```

Options can go in any order: a number (frame time), `shape` / `brightness`, an aspect ratio, an encoder name, `444`.

## Tips

- **Columns** sets the detail and **font size** sets the pixel size of each character. Output resolution = columns × cell width, so 200 columns at 14 px gives roughly 1600×900.
- Coloured text loses sharpness with normal `yuv420p` video because colour is stored at half resolution. Tick **4:4:4 colour** for crisp colours (browsers and phones may not play these files).
- **Vividness** pushes each character's colour to full brightness, so thin strokes still show their hue. **Tinted background** fills the gaps with a dim version of the image for a richer look.
- **Shape matching** traces outlines with line characters, while **Brightness ramp** fills everything by density. *Shape detail* controls how strongly edges win over brightness.
- H.264 NVENC is limited to 4096 px wide. Use H.265 or CPU encoding for larger outputs.

## How it works

1. `ffmpeg` decodes frames to raw RGB through a pipe, capped at 1920 px on the long side.
2. Each frame is area-averaged into a 4×8 sample grid per character cell.
3. **Brightness mode:** each glyph's ink coverage is measured from the actual font, and a lookup table maps cell brightness to the glyph with the closest coverage.
4. **Shape mode:** each glyph's 4×8 coverage pattern is stored zero-mean and normalised. A cell picks the glyph that minimises `20·(coverage − brightness)² − w·correlation(pattern, cell)`, where `w` grows with the cell's local contrast. Flat areas therefore behave like the ramp and edges get shape-matched characters.
5. Glyph masks are blended over the background in the cell colour, and the frames are piped to a second `ffmpeg` process for encoding, with the original audio mapped in.

No FFmpeg development libraries are needed: any `ffmpeg.exe` works.

## License

MIT; see [LICENSE](LICENSE).
The bundled [Hack](https://github.com/source-foundry/Hack) font (via `epaint_default_fonts`) is under the MIT License and the Bitstream Vera License.
