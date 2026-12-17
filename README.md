# vid2ascii

Convert video into colored ASCII art for the terminal, or export HTML, GIF, MP4, or lossless MKV.

## Install, then run

From the checkout, run the matching installer, then invoke the command from any directory:

```sh
bash ./install.sh
```

```powershell
.\install.ps1
```

```sh
vid2ascii --help
vid2ascii path/to/video.mp4
vid2ascii path/to/video.mp4 --output result.html
```

If the command is not found, use the installed executable directly without changing shell settings: on Linux/macOS, `"${CARGO_INSTALL_ROOT:-${CARGO_HOME:-$HOME/.cargo}}/bin/vid2ascii" --help`; in PowerShell, `& "$(if ($env:CARGO_INSTALL_ROOT) {$env:CARGO_INSTALL_ROOT} elseif ($env:CARGO_HOME) {$env:CARGO_HOME} else {Join-Path $env:USERPROFILE '.cargo'})\bin\vid2ascii.exe" --help`. Run the exact bare command `vid2ascii build` from this source checkout to rebuild a locked release binary. The default executable path is `target/release/vid2ascii` (`target/release/vid2ascii.exe` on Windows); if Cargo uses a custom target directory, look under its `release/` subdirectory. `build` followed by any other argument is handled by normal CLI parsing and never starts Cargo. To run the rebuilt binary, invoke its path and quote it if it contains spaces. To update the installed command, rerun the matching installer above, or run `cargo install --locked --path .` from the checkout. A video file actually named `build` remains usable as `vid2ascii ./build` or `vid2ascii -- build`.

If `vid2ascii` is not on `PATH`, temporarily add the installed bin directory for this terminal only, then use the bare command. Use the first example on Linux/macOS and the second in Windows PowerShell:

```sh
export PATH="${CARGO_INSTALL_ROOT:-${CARGO_HOME:-$HOME/.cargo}}/bin:$PATH"
vid2ascii --help
```

```powershell
$installRoot = if ($env:CARGO_INSTALL_ROOT) { $env:CARGO_INSTALL_ROOT } elseif ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$env:Path = "$installRoot\bin;$env:Path"
vid2ascii --help
```

![Animated vid2ascii demo](assets/demo.gif)

## Requirements and installation

The installer scripts install the missing prerequisites and then install `vid2ascii` from the checked-out source using the repository lockfile. They support Linux (Debian/Ubuntu with `apt`, Fedora with `dnf`, and Arch with `pacman`), macOS, and Windows PowerShell with WinGet. Internet access is needed to download packages and Rust crates.

On Linux, installing system packages may request your `sudo` password. On macOS, the script uses Homebrew if it is already installed; if Xcode Command Line Tools are missing, macOS displays Apple's install dialog. Install Homebrew yourself before rerunning if FFmpeg is missing and Homebrew is not present. On Windows, WinGet installs Rustup, FFmpeg, and (when needed) Visual Studio 2022 C++ Build Tools; Windows or the package installers may show UAC prompts. The script does not change PowerShell execution policy. If script execution is blocked, use your normal PowerShell policy or run `Set-ExecutionPolicy -Scope Process -ExecutionPolicy RemoteSigned` for this session only, then rerun it.

Both scripts skip dependencies already usable on `PATH`. Rustup installs the stable minimal Rust toolchain if Cargo is missing. FFmpeg and `ffprobe` are both required; the installed FFmpeg build also needs AAC encoding for audio fallback and one of `libx264`, `libopenh264`, or `mpeg4` for MP4 video. The `vid2ascii` executable is placed in Cargo's install bin directory (by default `~/.cargo/bin` on Unix or `%USERPROFILE%\.cargo\bin` on Windows). Add that directory to your `PATH` if your shell does not already include it. You can avoid changing your shell configuration by invoking the executable via its full path.

To install manually instead, install Rust stable/Cargo and FFmpeg with `ffmpeg` and `ffprobe` on `PATH`, then run `cargo install --locked --path .`. The integration tests also need FFmpeg's `lavfi` test source and sine filters.

## Build and run

```sh
vid2ascii INPUT [OPTIONS]
vid2ascii --help
vid2ascii build
vid2ascii path/to/video.mp4
vid2ascii path/to/video.mp4 --width 100 --fps 24
vid2ascii path/to/video.mp4 --gray --charset simple --invert
vid2ascii path/to/video.mp4 --charset ' .:-=+*#%@'
vid2ascii path/to/video.mp4 --output rendered.mp4 --resolution 1280x720 --quality detail
```

Choose `--render-preset fast` for quick previews (`vid2ascii clip.mp4 --render-preset fast`), `balanced` for general use, `high` for more complete two-color glyph fits, and `ultra` for denser, slower detail sampling. For coordinated exports, use `vid2ascii clip.mp4 --output quick.mp4 --export-profile fast` for turnaround, or `vid2ascii clip.mp4 --output faithful.mp4 --export-profile faithful` for perceptual two-color reconstruction and accurate color conversion when FFmpeg supports it. Export to `--output result.mkv` for lossless FFV1, or use `.html`, `.gif`, or `.mp4`. The encoder preset controls compression speed/size separately from renderer quality. Presets supply defaults only: explicit individual options override their corresponding preset values. `--export-profile` supplies renderer and export defaults; an explicit `--render-preset` then replaces its renderer defaults, and explicit options such as `--quality`, `--color-fit`, `--encoder`, `--resolution`, and `--color-management` take precedence. `--preset` remains an alias for `--charset` (charset ramp), not a render preset.

Use `-h` for help and `-V` for the version (also available as `--help` and `--version`). Use `--` to end option parsing, for example `vid2ascii -- -video-starts-with-dash.mp4`.

Without `--output`, the program plays in the terminal. Press Space or `p` to pause/resume; press `q` or Ctrl-C to stop. Playback fits a fixed cell grid to the terminal when it starts and drops frames that are too late to display. If the terminal shrinks below that grid, playback pauses, clears the display, and shows the minimum size needed; when the grid fits again, the current frame is redrawn and playback resumes unless it was manually paused. It redraws only changed cell runs when that produces fewer bytes than a full frame and prints requested/effective frame rates, submitted/dropped frames, output bytes and render p95 on exit.

Playback and exports resample variable-frame-rate input to a uniform cadence based on the source's nominal frame rate by default. `--fps` selects a different uniform output cadence.

## Export

The output extension selects the format:

```sh
vid2ascii path/to/video.mp4 --output video.html
vid2ascii path/to/video.mp4 --output video.gif
vid2ascii path/to/video.mp4 --output video.mp4
vid2ascii path/to/video.mp4 --output reference.mkv
vid2ascii path/to/video.mp4 --output video.gif --resolution source --quality balanced
```

HTML stores compact, lossless glyph and color data as frame-aligned chunks in one offline file. It renders to Canvas and includes pause/play, seek, and frame-step controls. GIF contains the animated video without audio. MP4 contains rasterized glyph frames and preserves the first compatible audio stream as encoded; unsupported audio such as Opus is converted to AAC. `.mkv` writes the raster frames losslessly with FFV1 and stream-copies audio. Silent sources remain silent. Existing output paths are never overwritten.

## Options

| Option | Behavior |
| --- | --- |
| `--output PATH`, `-o PATH` | Export `.html`, `.htm`, `.gif`, `.mp4`, or lossless FFV1 `.mkv`; the extension selects the format. Existing files are preserved. |
| `--width N` | Output columns (and a cap for terminal playback). Raster exports default to about 8 pixels per cell across fitted content (about 240 columns at 1080p and 320 at 1440p); HTML exports and benchmarks default to 80. |
| `--resolution source\|720p\|1024p\|1080p\|1440p\|2160p\|WIDTHxHEIGHT` | MP4/GIF/MKV raster canvas. Presets set the short edge and preserve source aspect, including portrait (2160p is 3840×2160 landscape or 2160×3840 portrait at 16:9). By default, MP4 and MKV use at least 1080p and keep larger source dimensions; GIF keeps source dimensions. `source` opts back into source sizing for MP4/MKV. Explicit dimensions are rounded to even codec-safe values. |
| `--export-profile fast\|faithful` | Opt-in coordinated defaults. `fast` uses the source canvas for small MP4 inputs, fast renderer/encoder presets, and hardware-first encoding with CPU fallback. `faithful` uses two-color perceptual reconstruction, accurate color conversion when FFmpeg has `zscale`, and hardware-first encoding with standard 4:2:0 CPU fallback. Explicit resolution, renderer preset, encoder, chroma, and color-management options take precedence. Without this option, existing defaults remain unchanged. |
| `--scaler lanczos\|bicubic\|area\|bilinear` | Source sampling scaler, default `lanczos`; applies to terminal, benchmark, HTML, GIF, and MP4 frame decoding. |
| `--encoder-preset fast\|balanced\|high` | MP4 encoder speed/compression setting, default `balanced` (the legacy `veryfast` preset for libx264). Fallback encoders use corresponding bitrate or quantizer choices. Independent of renderer `--quality`. |
| `--encoder-quality 0..51` | Optional encoder quality control, independent of renderer `--quality` and `--encoder-preset`. Lower values request higher quality; FFmpeg maps this to CRF, CQ/QP, or a bitrate target according to the encoder. |
| `--encoder auto\|auto-hw\|cpu\|nvenc\|qsv\|vaapi\|amf\|videotoolbox` | MP4 encoder backend. `auto` (default) retains the existing CPU order: libx264, libopenh264, then mpeg4. `auto-hw` probes each available hardware encoder at the actual output size/chroma and falls back to CPU if initialization fails. Explicit hardware choices are probed at the requested dimensions and fail clearly when unsupported. |
| `--export-pipeline auto\|serial\|async` | Raster-to-encoder path, default `auto`. `serial` is the synchronous reference; `async` transfers completed RGB buffers to a bounded writer pool without full-frame copies, within a 64 MiB pool limit. `auto` uses async below one million pixels when buffer and CPU limits permit; larger canvases remain serial pending repeatable evidence of a throughput gain. |
| `--chroma 420\|444` | MP4 output chroma format, default `420` (`yuv420p`). `444` requests `yuv444p` and is supported with libx264 and NVENC; it errors if the selected backend cannot encode it. |
| `--hwaccel off\|auto\|cuda\|qsv\|vaapi\|videotoolbox` | Decode acceleration, default `off` for the established software path. `auto` or a named backend opts into FFmpeg hardware decode; named backends must appear in `ffmpeg -hwaccels`, and FFmpeg reports runtime device failures. |
| `--color-management legacy\|accurate` | Color conversion path, default `legacy`. `accurate` converts source matrix/range/transfer/primaries into full-range sRGB RGB with BT.709 primaries, then converts pixels to limited-range BT.709 for MP4. Requires FFmpeg `zscale` (libzimg). |
| `--source-matrix auto\|bt601\|bt709\|bt2020` | Override the source matrix assumption; `auto` uses stream metadata and falls back by source dimensions. |
| `--source-range auto\|limited\|full` | Override the source range assumption; `auto` uses stream metadata and pixel format. |
| `--source-transfer auto\|bt709\|srgb\|bt2020-10\|bt2020-12\|smpte2084\|hlg\|linear` | Override the source transfer function used during color conversion. |
| `--source-primaries auto\|bt601\|bt709\|bt2020` | Override the source color primaries used during conversion. |
| `--exposure EV` | Exposure adjustment from -4 to +4 EV. Default `0` is byte-identical to ungraded output. |
| `--saturation N` | Saturation multiplier from 0 to 2. Default `1` preserves source colors; `0` produces grayscale. |
| `--gamma N` | Linear-light tone curve from 0.25 to 4. Default `1` is byte-identical to ungraded output; black and white endpoints stay fixed. Values above 1 brighten midtones. |
| `--quality classic\|balanced\|detail` | Raster export mode. `balanced` is the default and samples 2×4 points per cell; `classic` keeps 1×1 sampling, and `detail` samples 4×8 points per cell. `two-color` mode fits cached glyph coverage; `foreground` mode maps sampled luma through the charset ramp. |
| `--render-preset fast\|balanced\|high\|ultra` | Selects renderer defaults: `fast` uses classic/foreground, `balanced` uses balanced/foreground, `high` uses balanced/two-color, and `ultra` uses detail/two-color. Explicit `--quality` and `--color-fit` values override the preset. With no preset, the existing balanced/foreground defaults apply. |
| `--contrast stable\|adaptive\|none` | Contrast handling. `foreground` defaults to legacy per-frame stretching; `two-color` defaults to `stable` fixed-range tone for balanced/detail and legacy stretch for classic. `adaptive` uses visible-content 2nd/98th percentiles with smoothing and scene-cut reset; `none` bypasses range normalization. An explicit choice applies to every quality mode. |
| `--color-fit foreground\|two-color` | Quality-mode color fit. `foreground` is the default: ASCII chooses a ramp glyph from cell luma and colors its strokes with sampled source RGB, with no cell background. `two-color` fits glyph foreground and background from cached mask coverage. Braille uses the colors of lit and unlit subcells for `two-color`. |
| `--color-reconstruction legacy\|perceptual` | Two-color reconstruction, default `legacy`. `perceptual` corrects fitted foreground/background colors against the selected glyph's actual native ink coverage while preserving their solved color contrast direction. |
| `--ascii-readability 0..1` | In perceptual two-color mode, gradually boosts foreground/background contrast while preserving the cell's mean linear RGB when gamut allows. `0` favors photographic color similarity; `1` favors readable glyphs. Default `0.5`. |
| `--glyph-search exhaustive\|adaptive` | Choose exhaustive or adaptive glyph candidate search. Exhaustive is the default and remains the exact full-character reference. |
| `--glyph-fit reference\|optimized` | Two-color fit implementation. `optimized` is the default; it uses cached sparse coverage and stops exact score accumulation once a candidate cannot beat the current winner. `reference` evaluates every sample term. |
| `--raster-paint reference\|optimized` | Raster painter, default `optimized`. It reuses per-canvas cell state to repaint changed regions while retaining exact RGB output; buffer transfers invalidate that state and force a full repaint. |
| `--color-style natural\|vivid` | Foreground color profile, default `natural`. `vivid` brightens strokes with a bounded, hue-preserving gain based on measured glyph ink coverage and a small saturation increase. It applies to terminal, HTML, and raster output, including grayscale; `two-color` retains its fitted background and enhances its foreground. GIF output uses the selected palette workflow with the resulting colors. |
| `--crop-bars auto` | Sample up to nine timestamp windows across the clip, group detected rectangles within 2 pixels, and crop only when at least 68% of successful samples agree. |
| `--dither none\|bayer\|blue-noise` | Apply a threshold before subcell glyph scoring. `bayer` uses an ordered 4×4 matrix; `blue-noise` uses a fixed screen-anchored 8×8 tile, repeatable across frames and shared by ASCII and Braille. `none` is the default. |
| `--glyph-mode ascii\|braille` | Render cached ASCII glyphs or 2×4 Unicode Braille cells with deterministic raster dots. |
| `--braille-threshold fixed\|adaptive` | Braille dot cutoff, default `fixed` at mid-gray. `adaptive` uses a frame-wide Otsu luminance split, shared by playback, HTML, and media; lit and unlit colors use the resulting same dot groups. |
| `--gif-palette streaming\|fixed` | GIF palette mode. `streaming` is the default; `fixed` builds a clip-wide palette using a bounded RGB spool. |
| `--cell-aspect RATIO` | Terminal cell display aspect ratio, default `0.5`. HTML uses a `2ch` line height so the source framing remains proportional. |
| `--export-cell-aspect RATIO` | Raster and HTML cell display aspect ratio, default `0.5`, range `0.1` to `4`. Changes the exported character row count while keeping an explicit MP4/GIF canvas size fixed. |
| `--fps N` | Uniform playback/export frame rate, defaulting to the source nominal rate. Must be between 0.1 and 240. Benchmarks process every source frame and do not accept this option. |
| `--temporal-stability` | Hold a cell's glyph through slight sample drift while refitting its colors from every current frame. Chroma-aware change detection accepts meaningful color shifts and resets held state on scene cuts. The first frame is unchanged. |
| `--reuse-static` | Reuse exact unchanged cell samples from the previous frame to reduce repeat rendering work; output remains exact. Off by default. |
| `--color` | Use source colors in terminal playback. This is the default. |
| `--gray` | Use grayscale instead of source colors. |
| `--charset TEXT` | Use `classic`, `simple`, `binary`, or `full`, or provide literal printable ASCII ordered from dark to light. `--preset` is an alias. `full` contains all 95 printable ASCII characters ordered by measured coverage in the bundled font. When omitted, balanced/detail `two-color` uses `full`; other modes keep `classic`. |
| `--invert` | Reverse brightness mapping. Fully transparent pixels remain blank. |
| `--no-contrast-stretch` | Alias for `--contrast none`. |
| `--benchmark` | Decode and render every source frame without playback delays or terminal output; reports selected render modes, decode/render timing, throughput and p95 render latency. With `--benchmark-export`, paints the full 8×16-pixel cell grid and reports its RGB checksum. Cannot be combined with `--output`; plain benchmarking cannot use `--fps`. |
| `--benchmark-ansi` | With `--benchmark`, also serialize each frame using the playback ANSI renderer and report serialization time and byte count. |
| `--benchmark-export` | With `--benchmark`, also paint raster frames and report raster timing and canvas dimensions. |
| `--benchmark-mp4 PATH` | With `--benchmark`, run the normal MP4 export pipeline, publish the MP4, and report export timing including elapsed time, effective FPS, and output size. Export options such as `--fps` apply. |
| `--help`, `--version` | Show CLI help or version. |

The renderer uses weighted luma (0.299 red, 0.587 green, 0.114 blue). The `classic`, `simple`, and `binary` ramps keep their explicit historical order. `full` sorts every printable ASCII glyph by measured bundled-font coverage, sparse to dense. Custom ramps keep their supplied dark-to-light order; `--invert` reverses either mapping. Transparent pixels are excluded from adaptive percentiles and render as spaces. In the default `foreground` mode, balanced ASCII keeps the ramp's original glyph in flat cells and custom ramps; for strong single-axis edges on the default ramp, it considers nearby glyph masks only when they materially improve shape error without changing mask density substantially. Classic and detail keep direct ramp mapping. `--color-fit two-color` fits cached glyph masks to samples and supplies foreground/background colors in linear-light RGB, including accurate flat-color fits. Balanced/detail `two-color` considers the full printable set by default; `--charset` can select a smaller or custom set. Export glyphs use antialiased font masks rasterized at the destination cell scale; a bounded cache falls back to bilinear scaling for unusually large cells. Braille mode maps 2×4 samples to Unicode dot bits and paints deterministic dot coverage without requiring a Braille font; two-color Braille takes the colors of lit and unlit subcells. `--color-style natural` retains the established encoded-RGB averaging and alpha treatment. `vivid` uses linear-light, alpha-weighted averaging of the reduced-grid samples after FFmpeg resizes the source, then adjusts foreground colors using measured glyph ink coverage. Adaptive contrast uses smoothed visible-content 2nd/98th percentile bounds and resets on detected scene cuts. Video dimensions account for sample aspect ratio and rotation. Raster exports keep the resolved cell grid and physical canvas separate, use font bearings/advance and a shared baseline, and fit glyph masks into the canvas with centered padding when target aspect differs. `--crop-bars auto` applies one consensus crop for the entire clip, keeping frame pacing and audio mapping unchanged. Alpha-bearing video is premultiplied before resizing to avoid colored fringes.

Color metadata is read from the source stream and used for FFmpeg's YUV-to-RGB matrix/range conversion and MP4 output tags. Missing SDR metadata falls back to BT.709 for HD and SMPTE 170M for SD, with limited-range YUV and BT.709 transfer defaults. PQ and HLG HDR input is converted to SDR with FFmpeg's `zscale` and `tonemap` filters using a fixed Mobius curve and BT.709 output tags; this needs a build with zimg and tone-map filters. HDR input with alpha is not supported.

`--color-management accurate` applies the configured source matrix, range, transfer, and primaries to decoded samples, converts them to full-range sRGB RGB with BT.709 primaries, and encodes MP4 pixels as limited-range BT.709 YUV tagged with the matching output metadata. `auto` source settings use stream metadata where present and established dimension/pixel-format fallbacks where metadata is absent; `--benchmark` reports these effective values in `color_assumptions`. The accurate path requires FFmpeg's `zscale` filter (a build with libzimg). HDR inputs use the existing Mobius tone map before sRGB conversion; HDR input with alpha remains unsupported.

In `two-color` mode, color-aware glyph matching is used for opaque color input with stable, uninverted, non-dithered tones. Other settings, including grayscale, alpha, contrast stretching, inversion, and dithering, use the existing luma-based glyph matcher.

When FFmpeg only provides OpenH264, the requested bitrate scales with output pixel rate and frame rate, retaining the existing classic/balanced/detail minimums and capping the result at 20 Mb/s. In a local three-second 1820×1024 colored-glyph comparison against a lossless YUV420 reference, the balanced setting measured luma SSIM 0.935 at 1.8 Mb/s, 0.969 at 7.2 Mb/s, and 0.974 at 14.56 Mb/s. The scale preserves substantially more HD glyph detail while avoiding the highest tested rate when it adds little measured quality.

MP4 export stream-copies compatible audio codecs, preserving the encoded audio packets and their offset. Other audio codecs are encoded as AAC. Renderer `--quality` controls sampling and glyph fitting; `--encoder-quality` controls compression, and `--encoder-preset` controls speed. Lossless `.mkv` reference exports use FFV1 with RGB pixels. GIF uses a streaming per-frame palette by default. `--gif-palette fixed` makes a two-pass clip palette using at most 512 MiB of RGB spool; when duration is known, the estimated spool size is checked before decoding, and the exact running limit remains enforced. Exports print decode, render, raster, encode, and total timing. Async export timing also reports queue depth, total RGB buffers, and full-frame copy count. Frame decode uses bounded read-ahead and recycled buffers; HTML chunks are written through a bounded ordered queue and each HTML frame is uploaded to Canvas once. Terminal playback chooses between sparse changed-cell output and a full frame using a streaming size bound, without building both serialized forms on every update. HTML and media files are written to a temporary sibling and published without replacing an existing path.

A focused raster test encodes a rendered glyph frame to H.264, decodes it, and measures mean absolute RGB error against the raw raster. On the local libopenh264 build it measured 1.590/255; rerun with `cargo test --bin vid2ascii h264_encoding_error -- --nocapture` to measure the available H.264 encoder.

## Architecture and dependencies

- `probe` reads stream metadata from `ffprobe`, including frame rate, duration, rotation, sample aspect ratio, alpha, and audio codec.
- `decoder` owns an FFmpeg process, reads resized RGB/RGBA frames, and drains diagnostics so a full stderr pipe cannot block decoding.
- `render` maps weighted luma into reusable ASCII and shared tone cells, handles alpha and smoothed contrast normalization, and uses Rayon for large frames.
- `playback` handles terminal sizing, frame pacing, late-frame drops, keyboard input, and prepares frames on a worker with a bounded two-frame queue. Shutdown cancels and joins the worker and restores terminal state.
- `html` writes a standalone offline animation with bounded binary frame chunks, a Canvas glyph-mask cache, and pause, seek, and frame-step controls.
- `geometry` resolves display aspect, cell grid, crop consensus and codec-safe raster dimensions. `raster` maps foreground-mode ASCII cell luma to the charset ramp and uses color-aware cached mask matching for eligible two-color samples, with luma-based matching otherwise. `media` rasterizes tone cells and pipes frames to FFmpeg for GIF or MP4 encoding. `output_file` protects existing paths when publishing temporary output; `progress` reports export progress.

| Dependency | Use |
| --- | --- |
| `anyhow` | Add context to errors from the CLI, FFmpeg processes, and file handling. |
| `clap` | Define and validate CLI arguments and generate help text. |
| `crossterm` | Read terminal input and manage raw mode, cursor visibility, and the alternate screen. |
| `fontdue` | Rasterize cached glyph masks for GIF/MP4 output. |
| `indicatif` | Show progress while exporting frames. |
| `rayon` | Parallelize brightness and cell mapping for large frames. |
| `serde_json` | Parse `ffprobe` metadata and encode the small inline HTML player configuration. |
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
