use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::tempdir;

fn command(program: &str, args: &[&str], output: &Path) -> Output {
    let mut cmd = Command::new(program);
    cmd.args(args).arg(output);
    let display = format!("{cmd:?}");
    let result = cmd
        .output()
        .unwrap_or_else(|error| panic!("could not start {display}: {error}"));
    assert!(
        result.status.success(),
        "intended acceptance check failed: {display}\nstatus: {}\nstderr: {}",
        result.status,
        String::from_utf8_lossy(&result.stderr)
    );
    result
}

fn ffmpeg(args: &[&str], output: &Path) -> Output {
    command("ffmpeg", args, output)
}

fn ppm(
    directory: &Path,
    name: &str,
    width: usize,
    height: usize,
    pixel: impl Fn(usize, usize) -> [u8; 3],
) -> PathBuf {
    let path = directory.join(name);
    let mut bytes = format!("P6\n{width} {height}\n255\n").into_bytes();
    for y in 0..height {
        for x in 0..width {
            bytes.extend_from_slice(&pixel(x, y));
        }
    }
    fs::write(&path, bytes).expect("write deterministic PPM fixture");
    path
}

fn encode_ppm(path: &Path, output: &Path, frames: usize) {
    let input = path.to_string_lossy();
    let count = frames.to_string();
    ffmpeg(
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-loop",
            "1",
            "-framerate",
            "4",
            "-i",
            input.as_ref(),
            "-frames:v",
            &count,
            "-c:v",
            "ffv1",
            "-threads",
            "1",
        ],
        output,
    );
}

fn run_fixture(input: &Path, output: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_vid2ascii"));
    cmd.arg(input).args(args).arg("--output").arg(output);
    let display = format!("{cmd:?}");
    let result = cmd
        .output()
        .unwrap_or_else(|error| panic!("could not start {display}: {error}"));
    assert!(
        result.status.success(),
        "intended acceptance check failed: {display}\nstatus: {}\nstderr: {}",
        result.status,
        String::from_utf8_lossy(&result.stderr)
    );
    result
}

fn decode_base64(encoded: &str) -> Vec<u8> {
    fn value(byte: u8) -> u8 {
        match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => panic!("invalid base64 payload"),
        }
    }
    let mut decoded = Vec::new();
    for block in encoded.trim().as_bytes().as_chunks::<4>().0 {
        let a = value(block[0]);
        let b = value(block[1]);
        let c = if block[2] == b'=' { 0 } else { value(block[2]) };
        let d = if block[3] == b'=' { 0 } else { value(block[3]) };
        decoded.push((a << 2) | (b >> 4));
        if block[2] != b'=' {
            decoded.push((b << 4) | (c >> 2));
        }
        if block[3] != b'=' {
            decoded.push((c << 6) | d);
        }
    }
    decoded
}

fn html_frames(path: &Path) -> (Value, Vec<Vec<u8>>) {
    let html = fs::read_to_string(path).expect("read HTML export");
    let config: Value = html
        .split_once("id=\"player-config\">")
        .and_then(|(_, data)| data.split_once("</script>"))
        .map(|(data, _)| serde_json::from_str(data).expect("parse player config"))
        .expect("HTML player config");
    let frames = html
        .split("class=\"frame-chunk\">")
        .skip(1)
        .map(|chunk| {
            decode_base64(
                chunk
                    .split_once("</script>")
                    .map(|(payload, _)| payload)
                    .expect("closed frame chunk"),
            )
        })
        .collect();
    (config, frames)
}

fn logical_html_frames(path: &Path) -> (Value, Vec<Vec<u8>>) {
    let (config, chunks) = html_frames(path);
    let cells = config["cells"].as_u64().expect("cell count") as usize;
    let frame_count = config["frames"].as_u64().expect("frame count") as usize;
    let frame_bytes = cells * 7 + cells.div_ceil(8);
    let raw: Vec<u8> = chunks.into_iter().flatten().collect();
    assert_eq!(
        raw.len(),
        frame_count * frame_bytes,
        "HTML payload must contain exactly {frame_count} complete frames"
    );
    let frames: Vec<_> = raw.chunks_exact(frame_bytes).map(<[u8]>::to_vec).collect();
    assert_eq!(frames.len(), frame_count, "decoded logical frame count");
    (config, frames)
}

fn glyph_frames(path: &Path) -> (usize, Vec<Vec<u8>>) {
    let (config, raw_frames) = html_frames(path);
    let cells = config["cells"].as_u64().expect("cell count") as usize;
    let frame_count = config["frames"].as_u64().expect("frame count") as usize;
    let frame_bytes = cells * 7 + cells.div_ceil(8);
    let glyphs: Vec<_> = raw_frames
        .into_iter()
        .flat_map(|chunk| {
            chunk
                .chunks_exact(frame_bytes)
                .map(|frame| frame[..cells].to_vec())
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(glyphs.len(), frame_count);
    (cells, glyphs)
}

fn ffprobe(path: &Path) -> Value {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-count_frames",
            "-show_entries",
            "stream=codec_type,codec_name,width,height,nb_read_frames,pix_fmt",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .expect("start ffprobe");
    assert!(
        output.status.success(),
        "ffprobe failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("parse ffprobe JSON")
}

fn video_stream(metadata: &Value) -> &Value {
    metadata["streams"]
        .as_array()
        .and_then(|streams| {
            streams
                .iter()
                .find(|stream| stream["codec_type"] == "video")
        })
        .expect("video stream")
}

fn temporal_video(directory: &Path, values: &[u8], cut_after: Option<usize>) -> PathBuf {
    let frames_dir = directory.join("temporal-frames");
    fs::create_dir_all(&frames_dir).expect("create fixture directory");
    for (frame_number, value) in values.iter().copied().enumerate() {
        let cut = cut_after.is_some_and(|first_cut| frame_number >= first_cut);
        let path = frames_dir.join(format!("frame{frame_number:02}.ppm"));
        let mut bytes = b"P6\n96 48\n255\n".to_vec();
        for y in 0..48 {
            for x in 0..96 {
                let column = x / 3;
                let row = y / 6;
                let mut gray = 32 + ((column * 7 + row * 3) % 10) as u8 * 22;
                if column == 16 && row == 4 {
                    gray = value;
                }
                if cut {
                    gray = 255 - gray;
                }
                bytes.extend_from_slice(&[gray, gray, gray]);
            }
        }
        fs::write(path, bytes).expect("write temporal frame");
    }
    let input = directory.join("temporal.mkv");
    let pattern = frames_dir.join("frame%02d.ppm");
    let count = values.len().to_string();
    ffmpeg(
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-framerate",
            "10",
            "-i",
            pattern.to_str().expect("fixture path"),
            "-frames:v",
            &count,
            "-c:v",
            "ffv1",
            "-threads",
            "1",
        ],
        &input,
    );
    input
}

#[test]
fn mp4_chroma_defaults_to_420_and_444_preserves_canvas() {
    let directory = tempdir().unwrap();
    let encoders = Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .output()
        .expect("ffmpeg encoders");
    assert!(encoders.status.success(), "could not query FFmpeg encoders");
    if !String::from_utf8_lossy(&encoders.stdout).contains("libx264") {
        eprintln!("skipping chroma 444 check: FFmpeg was built without libx264");
        return;
    }
    let input = directory.path().join("libx264-input.mp4");
    ffmpeg(
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=96x64:rate=2:duration=1",
            "-frames:v",
            "2",
            "-c:v",
            "libx264",
            "-threads",
            "1",
            "-pix_fmt",
            "yuv420p",
        ],
        &input,
    );

    let default_output = directory.path().join("default-chroma.mp4");
    run_fixture(
        &input,
        &default_output,
        &[
            "--width",
            "24",
            "--resolution",
            "160x96",
            "--fps",
            "2",
            "--encoder",
            "cpu",
        ],
    );
    let default_metadata = ffprobe(&default_output);
    let default_video = video_stream(&default_metadata);
    assert_eq!(
        default_video["pix_fmt"].as_str(),
        Some("yuv420p"),
        "MP4 chroma default should be 4:2:0"
    );

    let output_444 = directory.path().join("chroma-444.mp4");
    run_fixture(
        &input,
        &output_444,
        &[
            "--width",
            "24",
            "--resolution",
            "160x96",
            "--fps",
            "2",
            "--encoder",
            "cpu",
            "--chroma",
            "444",
        ],
    );
    let metadata_444 = ffprobe(&output_444);
    let video_444 = video_stream(&metadata_444);
    assert_eq!(video_444["pix_fmt"].as_str(), Some("yuv444p"));
    assert_eq!(video_444["width"], default_video["width"]);
    assert_eq!(video_444["height"], default_video["height"]);
}

#[test]
fn gamma_identity_and_midtones_preserve_endpoints_in_html_payload() {
    let directory = tempdir().unwrap();
    let chart = ppm(directory.path(), "gamma-chart.ppm", 96, 48, |x, _| {
        match x / 32 {
            0 => [0, 0, 0],
            1 => [128, 128, 128],
            _ => [255, 255, 255],
        }
    });
    let input = directory.path().join("gamma-chart.mkv");
    encode_ppm(&chart, &input, 1);
    let default = directory.path().join("gamma-default.html");
    let identity = directory.path().join("gamma-one.html");
    let raised = directory.path().join("gamma-two.html");
    run_fixture(&input, &default, &["--width", "24"]);
    run_fixture(&input, &identity, &["--width", "24", "--gamma", "1"]);
    run_fixture(&input, &raised, &["--width", "24", "--gamma", "2"]);
    let (_, default_frames) = html_frames(&default);
    let (_, identity_frames) = html_frames(&identity);
    let (_, raised_frames) = html_frames(&raised);
    let (config, _) = html_frames(&default);
    assert_eq!(
        identity_frames[0], default_frames[0],
        "gamma 1 should be identity"
    );
    let cells = config["cells"].as_u64().unwrap() as usize;
    let cols = 24usize;
    let rgb = |frame: &[u8], column: usize| {
        let cell = 3 * cols + column;
        [
            frame[cells + cell * 3],
            frame[cells + cell * 3 + 1],
            frame[cells + cell * 3 + 2],
        ]
    };
    let black_before = rgb(&default_frames[0], 4);
    let black_after = rgb(&raised_frames[0], 4);
    let mid_before = rgb(&default_frames[0], 12);
    let mid_after = rgb(&raised_frames[0], 12);
    let white_before = rgb(&default_frames[0], 20);
    let white_after = rgb(&raised_frames[0], 20);
    assert_eq!(
        black_after, black_before,
        "gamma must preserve black endpoint"
    );
    assert_eq!(
        white_after, white_before,
        "gamma must preserve white endpoint"
    );
    assert!(
        mid_after[0] > mid_before[0],
        "gamma > 1 should raise midtone payload: {mid_before:?} -> {mid_after:?}"
    );
}

#[test]
fn blue_noise_dither_is_repeatable_and_differs_from_disabled() {
    let directory = tempdir().unwrap();
    let gradient = ppm(directory.path(), "gradient.ppm", 96, 48, |x, _| {
        let gray = (x * 255 / 95) as u8;
        [gray, gray, gray]
    });
    let input = directory.path().join("gradient.mkv");
    encode_ppm(&gradient, &input, 2);
    let disabled = directory.path().join("dither-none.html");
    let blue_one = directory.path().join("dither-blue-one.html");
    let blue_two = directory.path().join("dither-blue-two.html");
    run_fixture(&input, &disabled, &["--width", "32", "--dither", "none"]);
    run_fixture(
        &input,
        &blue_one,
        &["--width", "32", "--dither", "blue-noise"],
    );
    run_fixture(
        &input,
        &blue_two,
        &["--width", "32", "--dither", "blue-noise"],
    );
    let (_, disabled_frames) = logical_html_frames(&disabled);
    let (_, first_run) = logical_html_frames(&blue_one);
    let (_, second_run) = logical_html_frames(&blue_two);
    assert_eq!(
        first_run, second_run,
        "blue-noise output should repeat deterministically"
    );
    assert_eq!(
        first_run[0], first_run[1],
        "identical consecutive inputs should produce identical blue-noise output"
    );
    assert_ne!(
        first_run[0], disabled_frames[0],
        "blue-noise should differ from disabled dithering"
    );
}

#[test]
fn export_cell_aspect_changes_reported_rows_without_changing_mp4_canvas() {
    let directory = tempdir().unwrap();
    let input = directory.path().join("aspect-input.mkv");
    ffmpeg(
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=96x64:rate=1:duration=1",
            "-frames:v",
            "1",
            "-c:v",
            "ffv1",
            "-threads",
            "1",
        ],
        &input,
    );
    let narrow = directory.path().join("aspect-half.mp4");
    let square = directory.path().join("aspect-one.mp4");
    let narrow_result = run_fixture(
        &input,
        &narrow,
        &[
            "--width",
            "24",
            "--resolution",
            "160x96",
            "--export-cell-aspect",
            "0.5",
        ],
    );
    let square_result = run_fixture(
        &input,
        &square,
        &[
            "--width",
            "24",
            "--resolution",
            "160x96",
            "--export-cell-aspect",
            "1",
        ],
    );
    let row_count = |result: &Output| {
        let stderr = String::from_utf8_lossy(&result.stderr);
        let token = stderr
            .split_whitespace()
            .find(|word| word.starts_with("rows="));
        token
            .and_then(|word| {
                word.trim_matches(|c: char| !c.is_ascii_digit())
                    .parse::<u32>()
                    .ok()
            })
            .unwrap_or_else(|| {
                panic!("normal stderr should expose character rows as rows=: {stderr}")
            })
    };
    let narrow_rows = row_count(&narrow_result);
    let square_rows = row_count(&square_result);
    assert_ne!(
        narrow_rows, square_rows,
        "cell aspect should change the character-row count"
    );
    assert!(String::from_utf8_lossy(&narrow_result.stderr).contains("160x96"));
    assert!(String::from_utf8_lossy(&square_result.stderr).contains("160x96"));
    for output in [&narrow, &square] {
        let metadata = ffprobe(output);
        let video = video_stream(&metadata);
        assert_eq!(video["width"].as_u64(), Some(160));
        assert_eq!(video["height"].as_u64(), Some(96));
    }
}

fn temporal_exports(
    directory: &Path,
    values: &[u8],
    cut_after: Option<usize>,
) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let input = temporal_video(directory, values, cut_after);
    let plain = directory.join("temporal-plain.html");
    let stable = directory.join("temporal-stable.html");
    run_fixture(&input, &plain, &["--width", "32"]);
    run_fixture(&input, &stable, &["--width", "32", "--temporal-stability"]);
    let (_, plain_frames) = glyph_frames(&plain);
    let (_, stable_frames) = glyph_frames(&stable);
    (plain_frames, stable_frames)
}

#[test]
fn temporal_stability_reduces_one_level_boundary_oscillation() {
    let directory = tempdir().unwrap();
    // A fixed gray cell grid keeps frame contrast stable; only cell (column 16, row 4)
    // alternates between adjacent values at an empirically observed glyph boundary.
    let values = [144, 145, 144, 145, 144, 145, 144, 145];
    let (plain, stable) = temporal_exports(directory.path(), &values, None);
    let target = 4 * 32 + 16;
    let flips = |frames: &[Vec<u8>]| {
        frames
            .windows(2)
            .filter(|pair| pair[0][target] != pair[1][target])
            .count()
    };
    let baseline_flips = flips(&plain);
    let stable_flips = flips(&stable);
    assert!(
        baseline_flips > 0,
        "fixture should exercise the target glyph boundary"
    );
    assert!(
        stable_flips < baseline_flips,
        "expected temporal suppression, baseline={baseline_flips}, stable={stable_flips}"
    );
}

#[test]
fn temporal_stability_adopts_a_clear_scene_cut_immediately() {
    let directory = tempdir().unwrap();
    let values = [144, 145, 144, 145, 144, 145, 144, 145, 144, 144];
    let (plain, stable) = temporal_exports(directory.path(), &values, Some(8));
    let changes_at_cut = plain[7]
        .iter()
        .zip(&plain[8])
        .filter(|(before, after)| before != after)
        .count();
    assert!(
        changes_at_cut > plain[7].len() / 2,
        "fixture must contain a clear cut"
    );
    assert_eq!(
        stable[8], plain[8],
        "temporal rendering should adopt the cut frame immediately"
    );
    assert_eq!(
        stable[9], plain[9],
        "subsequent cut-scene frame should remain adopted"
    );
}
