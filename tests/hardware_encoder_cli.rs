use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::tempdir;

fn required(program: &str, command: &mut Command) -> Output {
    let display = format!("{command:?}");
    let output = command.output().unwrap_or_else(|error| {
        panic!("could not start required executable `{program}` for {display}: {error}")
    });
    assert!(
        output.status.success(),
        "required command failed: {display}\nstatus: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn fixture(directory: &Path) -> PathBuf {
    let path = directory.join("hardware-fixture.mkv");
    required(
        "ffmpeg",
        Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:size=32x24:rate=2:duration=1",
                "-frames:v",
                "2",
                "-c:v",
                "ffv1",
            ])
            .arg(&path),
    );
    path
}

fn timing(output: &Output) -> String {
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    text.lines()
        .find(|line| line.starts_with("export_timing "))
        .unwrap_or_else(|| panic!("missing export timing record:\n{text}"))
        .to_owned()
}

fn field<'a>(record: &'a str, name: &str) -> &'a str {
    record
        .split_whitespace()
        .find_map(|part| part.strip_prefix(&format!("{name}=")))
        .unwrap_or_else(|| panic!("missing {name}= in {record}"))
}

fn export(input: &Path, output: &Path, encoder: &str, resolution: &str, chroma: &str) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_vid2ascii"));
    command
        .arg(input)
        .args([
            "--resolution",
            resolution,
            "--width",
            "16",
            "--fps",
            "2",
            "--encoder",
            encoder,
            "--chroma",
            chroma,
            "--output",
        ])
        .arg(output);
    command.output().expect("start vid2ascii")
}

fn nvenc_works(width: u32, height: u32, pixel_format: &str) -> bool {
    let dimensions = format!("{width}x{height}");
    Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg(format!("color=c=black:s={dimensions}:r=1"))
        .args([
            "-frames:v",
            "1",
            "-c:v",
            "h264_nvenc",
            "-pix_fmt",
            pixel_format,
        ])
        .args(["-f", "matroska", "/dev/null"])
        .status()
        .is_ok_and(|status| status.success())
}

fn ffprobe(path: &Path) -> Value {
    let mut command = Command::new("ffprobe");
    command
        .args(["-v", "error", "-show_streams", "-of", "json"])
        .arg(path);
    let output = required("ffprobe", &mut command);
    serde_json::from_slice(&output.stdout).expect("ffprobe JSON")
}

#[test]
fn hardware_encoder_initialization_is_chroma_and_dimension_aware() {
    let directory = tempdir().unwrap();
    let input = fixture(directory.path());

    let small = directory.path().join("small-auto-hardware.mp4");
    let small_result = export(&input, &small, "auto-hw", "128x128", "420");
    assert!(
        small_result.status.success(),
        "auto-hw should use a compatible fallback at small dimensions: {}",
        String::from_utf8_lossy(&small_result.stderr)
    );
    assert_ne!(
        field(&timing(&small_result), "encoder"),
        "h264_nvenc",
        "NVENC must not be selected when it cannot initialize at 128x128"
    );

    if !nvenc_works(320, 240, "yuv420p") {
        eprintln!("skipping NVENC export checks: 320x240 4:2:0 initialization failed");
        return;
    }
    for (chroma, format) in [("420", "yuv420p"), ("444", "yuv444p")] {
        if chroma == "444" && !nvenc_works(320, 240, format) {
            eprintln!("skipping NVENC 4:4:4 check: initialization failed");
            continue;
        }
        let output = directory.path().join(format!("nvenc-{chroma}.mp4"));
        let result = export(&input, &output, "nvenc", "320x240", chroma);
        assert!(
            result.status.success(),
            "NVENC should export at 320x240 {chroma}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(field(&timing(&result), "encoder"), "h264_nvenc");
        let metadata = ffprobe(&output);
        let video = metadata["streams"]
            .as_array()
            .unwrap()
            .iter()
            .find(|stream| stream["codec_type"] == "video")
            .unwrap();
        if chroma == "420" {
            assert_eq!(video["pix_fmt"].as_str(), Some(format));
        } else {
            assert!(
                video["profile"]
                    .as_str()
                    .is_some_and(|profile| profile.contains("4:4:4")),
                "NVENC 4:4:4 export should signal its profile: {video}"
            );
        }
    }

    let unsupported = directory.path().join("nvenc-too-small.mp4");
    let result = export(&input, &unsupported, "nvenc", "128x128", "420");
    assert!(
        !result.status.success(),
        "explicit NVENC must report unsupported dimensions instead of silently changing encoder"
    );
    let diagnostic = String::from_utf8_lossy(&result.stderr);
    assert!(
        diagnostic.contains("cannot initialize at 128x128"),
        "{diagnostic}"
    );
    assert!(!unsupported.exists());
}

#[test]
fn encoder_quality_override_and_lossless_mkv_reference_export_are_reported() {
    let directory = tempdir().unwrap();
    let input = fixture(directory.path());

    let quality_output = directory.path().join("manual-quality.mp4");
    let mut quality_command = Command::new(env!("CARGO_BIN_EXE_vid2ascii"));
    quality_command
        .arg(&input)
        .args([
            "--resolution",
            "source",
            "--width",
            "16",
            "--fps",
            "2",
            "--encoder",
            "cpu",
            "--encoder-quality",
            "12",
            "--output",
        ])
        .arg(&quality_output);
    let quality_result = required("vid2ascii", &mut quality_command);
    assert_eq!(field(&timing(&quality_result), "encoder_quality"), "12");

    let lossless_output = directory.path().join("reference.mkv");
    let lossless_result = export(&input, &lossless_output, "auto", "source", "420");
    assert!(
        lossless_result.status.success(),
        "FFV1 reference export should succeed: {}",
        String::from_utf8_lossy(&lossless_result.stderr)
    );
    let lossless_timing = timing(&lossless_result);
    assert_eq!(field(&lossless_timing, "encoder"), "ffv1");
    let metadata = ffprobe(&lossless_output);
    let video = metadata["streams"]
        .as_array()
        .unwrap()
        .iter()
        .find(|stream| stream["codec_type"] == "video")
        .unwrap();
    assert_eq!(video["codec_name"].as_str(), Some("ffv1"));
    assert_eq!(video["pix_fmt"].as_str(), Some("bgr0"));
}
