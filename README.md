# vid2ascii

Convert video into colored ASCII art for the terminal, or export a self-contained HTML animation, an animated GIF, or an MP4.

![Animated vid2ascii demo](assets/demo.gif)

## Requirements and installation

The installer scripts install the missing prerequisites and then install `vid2ascii` from the checked-out source using the repository lockfile. They support Linux (Debian/Ubuntu with `apt`, Fedora with `dnf`, and Arch with `pacman`), macOS, and Windows PowerShell with WinGet. Internet access is needed to download packages and Rust crates.

From the repository directory, run the matching script:

```sh
# Linux or macOS
bash ./install.sh
```

```powershell
# Windows PowerShell (no administrator shell required; package installers may request UAC)
.\install.ps1
```

On Linux, installing system packages may request your `sudo` password. On macOS, the script uses Homebrew if it is already installed; if Xcode Command Line Tools are missing, macOS displays Apple's install dialog. Install Homebrew yourself before rerunning if FFmpeg is missing and Homebrew is not present. On Windows, WinGet installs Rustup, FFmpeg, and (when needed) Visual Studio 2022 C++ Build Tools; Windows or the package installers may show UAC prompts. The script does not change PowerShell execution policy. If script execution is blocked, use your normal PowerShell policy or run `Set-ExecutionPolicy -Scope Process -ExecutionPolicy RemoteSigned` for this session only, then rerun it.

Both scripts skip dependencies already usable on `PATH`. Rustup installs the stable minimal Rust toolchain if Cargo is missing. FFmpeg and `ffprobe` are both required; the installed FFmpeg build also needs AAC encoding for audio fallback and one of `libx264`, `libopenh264`, or `mpeg4` for MP4 video. The `vid2ascii` executable is placed in Cargo's install bin directory (by default `~/.cargo/bin` on Unix or `%USERPROFILE%\.cargo\bin` on Windows). Add that directory to your `PATH` if your shell does not already include it. You can avoid changing your shell configuration by invoking the executable via its full path.

To install manually instead, install Rust stable/Cargo and FFmpeg with `ffmpeg` and `ffprobe` on `PATH`, then run `cargo install --locked --path .`. The integration tests also need FFmpeg's `lavfi` test source and sine filters.

## Build and run

```sh
cargo build --release
cargo install --path .
cargo run --release -- path/to/video.mp4
cargo run --release -- path/to/video.mp4 --width 100 --fps 24
cargo run --release -- path/to/video.mp4 --gray --charset simple --invert
cargo run --release -- path/to/video.mp4 --charset ' .:-=+*#%@'
cargo run --release -- path/to/video.mp4 --output output.mp4 --resolution 1280x720 --quality detail
```

Without `--output`, the program plays in the terminal. Press `q` or Ctrl-C to stop. Playback fits the terminal by default and drops frames that are too late to display.

## Export

The output extension selects the format:

```sh
cargo run --release -- path/to/video.mp4 --output video.html
cargo run --release -- path/to/video.mp4 --output video.gif
cargo run --release -- path/to/video.mp4 --output video.mp4
cargo run --release -- path/to/video.mp4 --output video.gif --resolution source --quality balanced
```

HTML contains its frame data, styles, and animation controls in one file and works offline. GIF contains the animated video without audio. MP4 contains rasterized glyph frames and preserves the first compatible audio stream as encoded; unsupported audio such as Opus is converted to AAC. Silent sources remain silent. Existing output paths are never overwritten.

## Options

| Option | Behavior |
| --- | --- |
| `--output PATH`, `-o PATH` | Export `.html`, `.htm`, `.gif`, or `.mp4`; the extension selects the format. Existing files are preserved. |
| `--width N` | Output columns (and a cap for terminal playback). Raster exports default to about 8 pixels per cell across fitted content (about 240 columns at 1080p and 320 at 1440p); HTML exports and benchmarks default to 80. |
| `--resolution source\|720p\|1024p\|1080p\|1440p\|WIDTHxHEIGHT` | MP4/GIF raster canvas. Presets set the short edge and preserve source aspect, including portrait. By default, MP4 uses at least 1080p and keeps larger source dimensions; GIF keeps source dimensions. `source` opts back into source sizing for MP4. Explicit dimensions are rounded to even codec-safe values. |
| `--quality classic\|balanced\|detail` | Raster export mode. `balanced` is the default and samples 2×4 points per cell; `classic` keeps 1×1 sampling, and `detail` samples 4×8 points per cell. `two-color` mode fits cached glyph coverage; `foreground` mode maps sampled luma through the charset ramp. |
| `--contrast stable\|adaptive\|none` | Contrast handling. `foreground` defaults to legacy per-frame stretching; `two-color` defaults to `stable` fixed-range tone for balanced/detail and legacy stretch for classic. `adaptive` uses visible-content 2nd/98th percentiles with smoothing and scene-cut reset; `none` bypasses range normalization. An explicit choice applies to every quality mode. |
| `--color-fit foreground\|two-color` | Quality-mode color fit. `foreground` is the default: ASCII chooses a ramp glyph from cell luma and colors its strokes with sampled source RGB, with no cell background. `two-color` fits glyph foreground and background from cached mask coverage. Braille uses the colors of lit and unlit subcells for `two-color`. |
| `--crop-bars auto` | Sample the clip at 4 fps with FFmpeg crop detection, group rectangles within 2 pixels, and crop only when a stable 68% clip-wide consensus exists. |
| `--dither none\|bayer` | Apply an ordered 4×4 Bayer threshold before subcell glyph scoring. `none` is the default. |
| `--glyph-mode ascii\|braille` | Render cached ASCII glyphs or 2×4 Unicode Braille cells with deterministic raster dots. |
| `--gif-palette streaming\|fixed` | GIF palette mode. `streaming` is the default; `fixed` builds a clip-wide palette using a bounded RGB spool. |
| `--cell-aspect RATIO` | Terminal cell display aspect ratio, default `0.5`. HTML uses a `2ch` line height so the source framing remains proportional. |
| `--fps N` | Playback/export frame rate, defaulting to the source nominal rate. Must be between 0.1 and 240. Benchmarks process every source frame and do not accept this option. |
| `--color` | Use source colors in terminal playback. This is the default. |
| `--gray` | Use grayscale instead of source colors. |
| `--charset TEXT` | Use `classic`, `simple`, `binary`, or `full`, or provide literal printable ASCII ordered from dark to light. `--preset` is an alias. `full` contains all 95 printable ASCII characters ordered by measured coverage in the bundled font. When omitted, balanced/detail `two-color` uses `full`; other modes keep `classic`. |
| `--invert` | Reverse brightness mapping. Fully transparent pixels remain blank. |
| `--no-contrast-stretch` | Alias for `--contrast none`. |
| `--benchmark` | Decode and render every source frame without playback delays or terminal output; reports decode and render timing. Cannot be combined with `--fps` or `--output`. |
| `--help`, `--version` | Show CLI help or version. |

The renderer uses weighted luma (0.299 red, 0.587 green, 0.114 blue). The `classic`, `simple`, and `binary` ramps keep their explicit historical order. `full` sorts every printable ASCII glyph by measured bundled-font coverage, sparse to dense. Custom ramps keep their supplied dark-to-light order; `--invert` reverses either mapping. Transparent pixels are excluded from adaptive percentiles and render as spaces. In the default `foreground` mode, balanced/detail ASCII maps cell luma through the ramp and colors glyph strokes with the sampled RGB; classic uses its 1×1 sample and the same ramp. `--color-fit two-color` fits cached glyph masks to samples and supplies foreground/background colors in linear-light RGB, including accurate flat-color fits. Balanced/detail `two-color` considers the full printable set by default; `--charset` can select a smaller or custom set. Export glyphs use antialiased font masks rasterized at the destination cell scale; a bounded cache falls back to bilinear scaling for unusually large cells. Braille mode maps 2×4 samples to Unicode dot bits and paints deterministic dot coverage without requiring a Braille font; two-color Braille takes foreground/background colors from lit/unlit subcells. Adaptive contrast uses smoothed visible-content 2nd/98th percentile bounds and resets on detected scene cuts. Video dimensions account for sample aspect ratio and rotation. Raster exports keep the resolved cell grid and physical canvas separate, use font bearings/advance and a shared baseline, and fit glyph masks into the canvas with centered padding when target aspect differs. `--crop-bars auto` applies one consensus crop for the entire clip, keeping frame pacing and audio mapping unchanged. Alpha-bearing video is premultiplied before resizing to avoid colored fringes.

In `two-color` mode, color-aware glyph matching is used for opaque color input with stable, uninverted, non-dithered tones. Other settings, including grayscale, alpha, contrast stretching, inversion, and dithering, use the existing luma-based glyph matcher.

When FFmpeg only provides OpenH264, the requested bitrate scales with output pixel rate and frame rate, retaining the existing classic/balanced/detail minimums and capping the result at 20 Mb/s. In a local three-second 1820×1024 colored-glyph comparison against a lossless YUV420 reference, the balanced setting measured luma SSIM 0.935 at 1.8 Mb/s, 0.969 at 7.2 Mb/s, and 0.974 at 14.56 Mb/s. The scale preserves substantially more HD glyph detail while avoiding the highest tested rate when it adds little measured quality.

MP4 export stream-copies compatible audio codecs, preserving the encoded audio packets and their offset. Other audio codecs are encoded as AAC. The video encoder uses `libx264`, then `libopenh264`, then FFmpeg's `mpeg4` encoder when available; `--quality` selects the corresponding compression setting. GIF uses a streaming per-frame palette by default. `--gif-palette fixed` makes a two-pass clip palette using at most 512 MiB of RGB spool and reports an actionable error if the cap is exceeded. Exports print decode, render, raster and encode stage timings. HTML and media files are written to a temporary sibling and published without replacing an existing path.

A focused raster test encodes a rendered glyph frame to H.264, decodes it, and measures mean absolute RGB error against the raw raster. On the local libopenh264 build it measured 1.590/255; rerun with `cargo test --bin vid2ascii h264_encoding_error -- --nocapture` to measure the available H.264 encoder.

## Architecture and dependencies

- `probe` reads stream metadata from `ffprobe`, including frame rate, duration, rotation, sample aspect ratio, alpha, and audio codec.
- `decoder` owns an FFmpeg process, reads resized RGB/RGBA frames, and drains diagnostics so a full stderr pipe cannot block decoding.
- `render` maps weighted luma into reusable ASCII and shared tone cells, handles alpha and smoothed contrast normalization, and uses Rayon for large frames.
- `playback` handles terminal sizing, frame pacing, late-frame drops, keyboard input, and terminal restoration.
- `html` writes an offline animation with safely encoded glyph, foreground and background JSON frame data and text-node rendering.
- `geometry` resolves display aspect, cell grid, crop consensus and codec-safe raster dimensions. `raster` maps foreground-mode ASCII cell luma to the charset ramp and uses color-aware cached mask matching for eligible two-color samples, with luma-based matching otherwise. `media` rasterizes tone cells and pipes frames to FFmpeg for GIF or MP4 encoding. `output_file` protects existing paths when publishing temporary output; `progress` reports export progress.

| Dependency | Use |
| --- | --- |
| `anyhow` | Add context to errors from the CLI, FFmpeg processes, and file handling. |
| `clap` | Define and validate CLI arguments and generate help text. |
| `crossterm` | Read terminal input and manage raw mode, cursor visibility, and the alternate screen. |
| `fontdue` | Rasterize cached glyph masks for GIF/MP4 output. |
| `indicatif` | Show progress while exporting frames. |
| `rayon` | Parallelize brightness and cell mapping for large frames. |
| `serde_json` | Parse `ffprobe` metadata and serialize safe embedded HTML frame data. |
| `tempfile` | Create temporary output beside its destination before no-clobber publication. |

FFmpeg and `ffprobe` are external runtime tools. The bundled `assets/fonts/LiberationMono-Regular.ttf` is Liberation Mono Regular, licensed under the SIL Open Font License; see [`assets/licenses/Liberation-Mono-OFL.txt`](assets/licenses/Liberation-Mono-OFL.txt).

## Tests and troubleshooting

```sh
cargo fmt --all -- --check
cargo test --all-targets
cargo clippy --all-targets -- -D warnings
```

The CLI integration test creates a short video with FFmpeg and exercises HTML, GIF, and MP4 exports. It requires `ffmpeg` and `ffprobe` on `PATH`; missing tools produce a direct error. GitHub Actions installs FFmpeg on Linux, Windows, and macOS before running the checks.

- If `ffmpeg` or `ffprobe` is not found, install FFmpeg and ensure both executables are on `PATH`.
- If MP4 export reports that no video encoder is available, install an FFmpeg build with `libx264`, `libopenh264`, or `mpeg4`.
- AAC fallback requires an FFmpeg build with an AAC encoder. Compatible AAC audio is copied without re-encoding.
- WebM alpha decoding depends on FFmpeg's libvpx support. If an alpha stream fails to decode, check the installed FFmpeg build.
- The program refuses to overwrite output. Choose a new path or move the existing file yourself.
