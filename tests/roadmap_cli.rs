use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::tempdir;

fn run_required(program: &str, command: &mut Command) -> Output {
    let display = format!("{command:?}");
    let output = command.output().unwrap_or_else(|error| {
        panic!("could not start required executable `{program}` for {display}: {error}")
    });
    assert!(
        output.status.success(),
        "intended acceptance check failed: {display}\nstatus: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn ffmpeg_fixture(directory: &Path, source: &str, name: &str, frames: u32) -> PathBuf {
    let path = directory.join(name);
    run_required(
        "ffmpeg",
        Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                source,
                "-frames:v",
                &frames.to_string(),
                "-c:v",
                "ffv1",
                "-threads",
                "1",
                "-y",
            ])
            .arg(&path),
    );
    path
}

fn chart_fixture(directory: &Path) -> PathBuf {
    let ppm = directory.join("chart.ppm");
    let mut bytes = b"P6\n64 32\n255\n".to_vec();
    for _y in 0..32 {
        for x in 0..64 {
            let rgb = match x / 16 {
                0 => [0, 0, 0],
                1 => [255, 255, 255],
                2 => [255, 0, 0],
                _ => [0, 0, 255],
            };
            bytes.extend_from_slice(&rgb);
        }
    }
    fs::write(&ppm, bytes).expect("write color chart");
    let path = directory.join("chart.mkv");
    run_required(
        "ffmpeg",
        Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-loop",
                "1",
                "-framerate",
                "1",
                "-i",
            ])
            .arg(&ppm)
            .args(["-frames:v", "2", "-c:v", "ffv1", "-threads", "1", "-y"])
            .arg(&path),
    );
    path
}

fn cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_vid2ascii"))
}

fn benchmark_record(input: &Path, options: &[&str]) -> String {
    let owned: Vec<_> = options.iter().map(|option| (*option).to_owned()).collect();
    benchmark_record_owned(input, &owned)
}

fn benchmark_record_owned(input: &Path, options: &[String]) -> String {
    let output = run_required(
        "vid2ascii",
        cli().arg(input).arg("--benchmark").args(options),
    );
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let records: Vec<_> = text
        .lines()
        .filter(|line| line.starts_with("benchmark "))
        .collect();
    assert_eq!(records.len(), 1, "expected one benchmark record:\n{text}");
    records[0].to_owned()
}

fn field<'a>(record: &'a str, name: &str) -> &'a str {
    record
        .split_whitespace()
        .find_map(|part| part.strip_prefix(&format!("{name}=")))
        .unwrap_or_else(|| panic!("missing {name}= in record: {record}"))
}

fn export_html(input: &Path, output: &Path, options: &[&str]) {
    run_required(
        "vid2ascii",
        cli().arg(input).args(options).arg("--output").arg(output),
    );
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

fn html_payload(path: &Path) -> (Value, Vec<u8>) {
    let html = fs::read_to_string(path).expect("read exported HTML");
    let config = html
        .split_once("id=\"player-config\">")
        .and_then(|(_, data)| data.split_once("</script>"))
        .map(|(data, _)| serde_json::from_str(data).expect("parse player config"))
        .expect("HTML player config");
    let payload: Vec<_> = html
        .split("class=\"frame-chunk\">")
        .skip(1)
        .flat_map(|chunk| {
            decode_base64(
                chunk
                    .split_once("</script>")
                    .map(|(data, _)| data)
                    .expect("closed frame chunk"),
            )
        })
        .collect();
    (config, payload)
}

fn ffprobe(path: &Path) -> Value {
    let output = run_required(
        "ffprobe",
        Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-count_frames",
                "-show_entries",
                "stream=codec_type,width,height,nb_read_frames,avg_frame_rate",
                "-of",
                "json",
            ])
            .arg(path),
    );
    serde_json::from_slice(&output.stdout).expect("parse ffprobe JSON")
}

fn frame_timestamps(path: &Path) -> Vec<f64> {
    let output = run_required(
        "ffprobe",
        Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "frame=best_effort_timestamp_time",
                "-of",
                "json",
            ])
            .arg(path),
    );
    let metadata: Value = serde_json::from_slice(&output.stdout).expect("parse ffprobe frame JSON");
    metadata["frames"]
        .as_array()
        .expect("ffprobe JSON frames array")
        .iter()
        .enumerate()
        .map(|(index, frame)| {
            frame["best_effort_timestamp_time"]
                .as_str()
                .unwrap_or_else(|| panic!("frame {index} is missing a numeric timestamp: {frame}"))
                .parse::<f64>()
                .unwrap_or_else(|error| {
                    panic!("frame {index} has an invalid timestamp {frame:?}: {error}")
                })
        })
        .collect()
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

fn export_mp4(input: &Path, output: &Path, options: &[&str]) {
    run_required(
        "vid2ascii",
        cli()
            .arg(input)
            .args(["--fps", "2"])
            .args(options)
            .arg("--output")
            .arg(output),
    );
}

#[test]
/// Intended red: baseline CLI does not accept `--glyph-search`.
fn glyph_search_exhaustive_default_matches_explicit_exhaustive() {
    let directory = tempdir().unwrap();
    let input = ffmpeg_fixture(
        directory.path(),
        "testsrc2=size=64x48:rate=3:duration=1",
        "search.mkv",
        3,
    );
    let default = benchmark_record(&input, &["--width", "32"]);
    let exhaustive = benchmark_record(&input, &["--width", "32", "--glyph-search", "exhaustive"]);
    assert_eq!(field(&default, "checksum"), field(&exhaustive, "checksum"));
}

#[test]
/// Intended red: baseline CLI lacks adaptive search and candidate counters.
fn adaptive_glyph_search_prunes_full_charset_candidates() {
    let directory = tempdir().unwrap();
    let input = chart_fixture(directory.path());
    let full_charset: String = (b' '..=b'~').map(char::from).collect();
    let args = |search: &str| {
        [
            "--width".to_owned(),
            "32".to_owned(),
            "--color-fit".to_owned(),
            "two-color".to_owned(),
            "--charset".to_owned(),
            full_charset.clone(),
            "--glyph-search".to_owned(),
            search.to_owned(),
        ]
    };
    let exhaustive = benchmark_record_owned(&input, &args("exhaustive"));
    let adaptive = benchmark_record_owned(&input, &args("adaptive"));
    let exhaustive_count: u64 = field(&exhaustive, "candidate_evaluations").parse().unwrap();
    let adaptive_count: u64 = field(&adaptive, "candidate_evaluations").parse().unwrap();
    assert!(
        adaptive_count < exhaustive_count,
        "adaptive {adaptive_count}, exhaustive {exhaustive_count}"
    );
}

#[test]
/// Intended red: baseline CLI lacks `--reuse-static` and `reused_cells`.
fn static_sample_reuse_is_reported_without_changing_checksum() {
    let directory = tempdir().unwrap();
    let input = ffmpeg_fixture(
        directory.path(),
        "color=c=0x40a0e0:size=64x48:rate=4:duration=1",
        "static.mkv",
        4,
    );
    let plain = benchmark_record(&input, &["--width", "32"]);
    let first = benchmark_record(&input, &["--width", "32", "--reuse-static"]);
    let second = benchmark_record(&input, &["--width", "32", "--reuse-static"]);
    assert_eq!(field(&first, "checksum"), field(&plain, "checksum"));
    assert_eq!(field(&first, "checksum"), field(&second, "checksum"));
    let reused: u64 = field(&first, "reused_cells").parse().unwrap();
    assert!(reused > 0, "static fixture should reuse cells");
}

#[test]
/// Intended red: baseline CLI lacks sample reuse and its checksum counter contract.
fn changing_frame_reuse_keeps_repeatable_ordered_checksum() {
    let directory = tempdir().unwrap();
    let input = ffmpeg_fixture(
        directory.path(),
        "testsrc2=size=64x48:rate=4:duration=1",
        "changing.mkv",
        4,
    );
    let plain = benchmark_record(&input, &["--width", "32"]);
    let first = benchmark_record(&input, &["--width", "32", "--reuse-static"]);
    let second = benchmark_record(&input, &["--width", "32", "--reuse-static"]);
    assert_eq!(field(&first, "frames"), "4");
    assert_eq!(field(&first, "checksum"), field(&plain, "checksum"));
    assert_eq!(field(&first, "checksum"), field(&second, "checksum"));
    assert!(field(&first, "reused_cells").parse::<u64>().is_ok());

    let reversed = ffmpeg_fixture(
        directory.path(),
        "testsrc2=size=64x48:rate=4:duration=1,reverse",
        "changing-reversed.mkv",
        4,
    );
    let reversed_record = benchmark_record(&reversed, &["--width", "32", "--reuse-static"]);
    assert_ne!(
        field(&first, "checksum"),
        field(&reversed_record, "checksum")
    );
}

#[test]
/// Intended red: baseline CLI lacks `--scaler` choices.
fn scaler_choices_export_ordered_frames_at_requested_geometry() {
    let directory = tempdir().unwrap();
    let input = ffmpeg_fixture(
        directory.path(),
        "testsrc2=size=64x48:rate=2:duration=2",
        "scale.mkv",
        4,
    );
    for scaler in ["lanczos", "bicubic", "area", "bilinear"] {
        let output = directory.path().join(format!("{scaler}.mp4"));
        export_mp4(
            &input,
            &output,
            &[
                "--width",
                "16",
                "--resolution",
                "160x96",
                "--scaler",
                scaler,
            ],
        );
        let video = video_stream(&ffprobe(&output)).clone();
        assert_eq!(video["width"].as_u64(), Some(160), "scaler {scaler}");
        assert_eq!(video["height"].as_u64(), Some(96), "scaler {scaler}");
        assert_eq!(
            video["nb_read_frames"]
                .as_str()
                .and_then(|n| n.parse::<u64>().ok()),
            Some(4),
            "scaler {scaler}"
        );
        assert_eq!(
            video["avg_frame_rate"].as_str(),
            Some("2/1"),
            "scaler {scaler}"
        );
        let timestamps = frame_timestamps(&output);
        assert_eq!(timestamps.len(), 4, "scaler {scaler}");
        assert!(
            timestamps.windows(2).all(|pair| pair[0] < pair[1]),
            "scaler {scaler}: {timestamps:?}"
        );
    }
}

#[test]
/// Intended red: baseline CLI lacks `--encoder-preset` choices.
fn encoder_preset_choices_are_accepted_for_mp4_export() {
    let directory = tempdir().unwrap();
    let input = ffmpeg_fixture(
        directory.path(),
        "testsrc2=size=32x24:rate=1:duration=1",
        "preset.mkv",
        1,
    );
    for preset in ["fast", "balanced", "high"] {
        let output = directory.path().join(format!("preset-{preset}.mp4"));
        export_mp4(
            &input,
            &output,
            &["--width", "8", "--encoder-preset", preset],
        );
        assert_eq!(
            video_stream(&ffprobe(&output))["nb_read_frames"]
                .as_str()
                .and_then(|n| n.parse::<u64>().ok()),
            Some(1),
            "preset {preset}"
        );
    }
}

#[test]
/// Intended red: baseline CLI lacks exposure control.
fn exposure_zero_matches_default_and_nonzero_changes_chart_payload() {
    let directory = tempdir().unwrap();
    let input = chart_fixture(directory.path());
    let default_path = directory.path().join("exposure-default.html");
    let zero_path = directory.path().join("exposure-zero.html");
    let raised_path = directory.path().join("exposure-raised.html");
    export_html(&input, &default_path, &["--width", "16"]);
    export_html(&input, &zero_path, &["--width", "16", "--exposure", "0"]);
    export_html(&input, &raised_path, &["--width", "16", "--exposure", "1"]);
    let (_, default) = html_payload(&default_path);
    let (_, zero) = html_payload(&zero_path);
    let (_, raised) = html_payload(&raised_path);
    assert_eq!(zero, default, "zero EV should be the default");
    assert_ne!(
        raised, default,
        "positive exposure should alter rendered chart colors"
    );
}

#[test]
/// Intended red: baseline CLI lacks saturation control.
fn saturation_one_matches_default_and_zero_is_neutral() {
    let directory = tempdir().unwrap();
    let input = chart_fixture(directory.path());
    let default_path = directory.path().join("saturation-default.html");
    let one_path = directory.path().join("saturation-one.html");
    let zero_path = directory.path().join("saturation-zero.html");
    export_html(&input, &default_path, &["--width", "16"]);
    export_html(&input, &one_path, &["--width", "16", "--saturation", "1"]);
    export_html(&input, &zero_path, &["--width", "16", "--saturation", "0"]);
    let (config, default) = html_payload(&default_path);
    let (_, one) = html_payload(&one_path);
    let (_, zero) = html_payload(&zero_path);
    assert_eq!(one, default, "saturation 1 should be the default");
    let cells = config["cells"].as_u64().unwrap() as usize;
    for colors in [&zero[cells..cells * 4], &zero[cells * 4..cells * 7]] {
        assert!(colors
            .as_chunks::<3>()
            .0
            .iter()
            .all(|rgb| rgb[0] == rgb[1] && rgb[1] == rgb[2]));
    }
}

#[test]
/// Intended red: baseline resolution parser omits the 2160p landscape preset.
fn resolution_2160p_accepts_landscape_one_frame() {
    let directory = tempdir().unwrap();
    let input = ffmpeg_fixture(
        directory.path(),
        "color=c=white:size=16x9:rate=1:duration=1",
        "landscape.mkv",
        1,
    );
    let output = directory.path().join("landscape-2160p.mp4");
    export_mp4(&input, &output, &["--width", "1", "--resolution", "2160p"]);
    let metadata = ffprobe(&output);
    let video = video_stream(&metadata);
    assert_eq!(video["width"].as_u64(), Some(3840));
    assert_eq!(video["height"].as_u64(), Some(2160));
    assert_eq!(
        video["nb_read_frames"]
            .as_str()
            .and_then(|n| n.parse::<u64>().ok()),
        Some(1)
    );
}

#[test]
/// Intended red: baseline resolution parser omits portrait 2160p geometry.
fn resolution_2160p_accepts_portrait_one_frame() {
    let directory = tempdir().unwrap();
    let input = ffmpeg_fixture(
        directory.path(),
        "color=c=white:size=9x16:rate=1:duration=1",
        "portrait.mkv",
        1,
    );
    let output = directory.path().join("portrait-2160p.mp4");
    export_mp4(&input, &output, &["--width", "1", "--resolution", "2160p"]);
    let metadata = ffprobe(&output);
    let video = video_stream(&metadata);
    assert_eq!(video["width"].as_u64(), Some(2160));
    assert_eq!(video["height"].as_u64(), Some(3840));
    assert_eq!(
        video["nb_read_frames"]
            .as_str()
            .and_then(|n| n.parse::<u64>().ok()),
        Some(1)
    );
}

#[test]
/// Intended red: baseline CLI lacks render presets and the `--preset` charset alias contract.
fn render_preset_values_are_accepted_and_charset_preset_alias_remains_usable() {
    let directory = tempdir().unwrap();
    let input = ffmpeg_fixture(
        directory.path(),
        "testsrc2=size=32x24:rate=1:duration=1",
        "render-preset.mkv",
        1,
    );
    for preset in ["fast", "balanced", "high", "ultra"] {
        let output = directory.path().join(format!("render-{preset}.html"));
        export_html(
            &input,
            &output,
            &["--width", "8", "--render-preset", preset],
        );
        assert!(output.exists(), "render preset {preset}");
    }
    let alias = directory.path().join("charset-alias.html");
    export_html(&input, &alias, &["--width", "8", "--preset", " .:-=+*#@"]);
    assert!(
        alias.exists(),
        "legacy --preset charset alias should remain accepted"
    );
}

#[test]
/// Intended red: baseline CLI lacks temporal stability.
// First-frame invariance is deterministic on this fixture. A glyph-change reduction check is
// deferred: without an agreed ambiguity threshold, a near-static fixture would assert a
// renderer-specific transition rather than the temporal-stability contract.
fn temporal_stability_preserves_the_first_frame() {
    let directory = tempdir().unwrap();
    let input = chart_fixture(directory.path());
    let baseline_path = directory.path().join("temporal-default.html");
    let temporal_path = directory.path().join("temporal-enabled.html");
    export_html(&input, &baseline_path, &["--width", "16"]);
    export_html(
        &input,
        &temporal_path,
        &["--width", "16", "--temporal-stability"],
    );
    let (config, baseline) = html_payload(&baseline_path);
    let (_, temporal) = html_payload(&temporal_path);
    let cells = config["cells"].as_u64().unwrap() as usize;
    let frame_bytes = cells * 7 + cells.div_ceil(8);
    assert_eq!(&baseline[..frame_bytes], &temporal[..frame_bytes]);
}

#[test]
/// Intended red: baseline CLI lacks explicit CPU encoder selection.
fn cpu_encoder_explicit_control_smoke_tests_mp4_output() {
    let directory = tempdir().unwrap();
    let input = ffmpeg_fixture(
        directory.path(),
        "testsrc2=size=32x24:rate=2:duration=1",
        "cpu.mkv",
        2,
    );
    let output = directory.path().join("cpu.mp4");
    export_mp4(&input, &output, &["--width", "8", "--encoder", "cpu"]);
    let metadata = ffprobe(&output);
    let video = video_stream(&metadata);
    assert_eq!(
        video["nb_read_frames"]
            .as_str()
            .and_then(|n| n.parse::<u64>().ok()),
        Some(2)
    );
}

#[test]
/// Intended red: baseline CLI lacks the explicit software decode option.
fn hwaccel_off_explicit_control_smoke_tests_mp4_output() {
    let directory = tempdir().unwrap();
    let input = ffmpeg_fixture(
        directory.path(),
        "testsrc2=size=32x24:rate=2:duration=1",
        "software.mkv",
        2,
    );
    let output = directory.path().join("software.mp4");
    export_mp4(&input, &output, &["--width", "8", "--hwaccel", "off"]);
    let metadata = ffprobe(&output);
    let video = video_stream(&metadata);
    assert_eq!(
        video["nb_read_frames"]
            .as_str()
            .and_then(|n| n.parse::<u64>().ok()),
        Some(2)
    );
}
