use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::tempdir;

fn fixture(directory: &Path) -> PathBuf {
    let path = directory.join("profile-fixture.mkv");
    let output = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=32x24:rate=2:duration=1",
            "-c:v",
            "ffv1",
        ])
        .arg(&path)
        .output()
        .expect("start FFmpeg");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    path
}

fn cli(input: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_vid2ascii"))
        .arg(input)
        .args(args)
        .output()
        .expect("start vid2ascii")
}

fn export(input: &Path, path: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_vid2ascii"));
    command.arg(input).args(args).arg("--output").arg(path);
    command.output().expect("start vid2ascii")
}

fn ffprobe(path: &Path) -> Value {
    let output = Command::new("ffprobe")
        .args(["-v", "error", "-show_streams", "-of", "json"])
        .arg(path)
        .output()
        .expect("start ffprobe");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("ffprobe JSON")
}

fn video(path: &Path) -> Value {
    ffprobe(path)["streams"]
        .as_array()
        .unwrap()
        .iter()
        .find(|stream| stream["codec_type"] == "video")
        .unwrap()
        .clone()
}

fn available_encoders() -> String {
    let output = Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .output()
        .expect("list FFmpeg encoders");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn has_encoder(listing: &str, name: &str) -> bool {
    listing
        .lines()
        .any(|line| line.split_whitespace().any(|field| field == name))
}

#[test]
fn fast_profile_uses_native_small_canvas_and_explicit_resolution_wins() {
    let directory = tempdir().unwrap();
    let input = fixture(directory.path());
    let fast = directory.path().join("fast.mp4");
    let result = export(
        &input,
        &fast,
        &[
            "--export-profile",
            "fast",
            "--encoder",
            "cpu",
            "--width",
            "16",
        ],
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let fast_video = video(&fast);
    assert_eq!(fast_video["width"].as_u64(), Some(32));
    assert_eq!(fast_video["height"].as_u64(), Some(24));

    let explicit = directory.path().join("explicit-resolution.mp4");
    let result = export(
        &input,
        &explicit,
        &[
            "--export-profile",
            "fast",
            "--resolution",
            "160x96",
            "--encoder",
            "cpu",
            "--width",
            "16",
        ],
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let explicit_video = video(&explicit);
    assert_eq!(explicit_video["width"].as_u64(), Some(160));
    assert_eq!(explicit_video["height"].as_u64(), Some(96));
}

#[test]
fn faithful_profile_works_with_cpu_encoder_and_explicit_flags_win() {
    let directory = tempdir().unwrap();
    let input = fixture(directory.path());
    let encoders = available_encoders();
    let cpu_encoder = if has_encoder(&encoders, "libx264") {
        "libx264"
    } else if has_encoder(&encoders, "libopenh264") {
        "libopenh264"
    } else if has_encoder(&encoders, "mpeg4") {
        "mpeg4"
    } else {
        panic!("FFmpeg needs libx264, libopenh264, or mpeg4 for CPU encoding");
    };
    let output_path = directory.path().join("faithful.mp4");
    let result = export(
        &input,
        &output_path,
        &[
            "--export-profile",
            "faithful",
            "--encoder",
            "cpu",
            "--resolution",
            "source",
            "--width",
            "16",
        ],
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let stream = video(&output_path);
    assert_eq!(stream["pix_fmt"].as_str(), Some("yuv420p"));
    assert_eq!(stream["width"].as_u64(), Some(32));
    assert_eq!(stream["height"].as_u64(), Some(24));
    let timing = String::from_utf8_lossy(&result.stderr);
    assert!(
        timing.contains(&format!("encoder={cpu_encoder}")),
        "expected CPU encoder {cpu_encoder}: {timing}"
    );

    let output_path = directory.path().join("faithful-explicit-444.mp4");
    let result = export(
        &input,
        &output_path,
        &[
            "--export-profile",
            "faithful",
            "--encoder",
            "cpu",
            "--resolution",
            "source",
            "--chroma",
            "444",
            "--width",
            "16",
        ],
    );
    if cpu_encoder == "libx264" {
        assert!(
            result.status.success(),
            "libx264 should preserve explicit 4:4:4: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(video(&output_path)["pix_fmt"].as_str(), Some("yuv444p"));
    } else {
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(
            !result.status.success(),
            "{cpu_encoder} does not support 4:4:4 output"
        );
        assert!(
            error.contains("--chroma 444 requires libx264 or h264_nvenc"),
            "expected unsupported-chroma diagnostic, got: {error}"
        );
    }

    let output_path = directory.path().join("faithful-auto-fallback.mp4");
    let result = export(
        &input,
        &output_path,
        &[
            "--export-profile",
            "faithful",
            "--resolution",
            "source",
            "--width",
            "16",
        ],
    );
    assert!(
        result.status.success(),
        "faithful profile should use an available hardware encoder or fall back to CPU: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(video(&output_path)["pix_fmt"].as_str(), Some("yuv420p"));
}

#[test]
fn render_defaults_are_profiled_but_explicit_preset_and_color_management_win() {
    let directory = tempdir().unwrap();
    let input = fixture(directory.path());
    let result = cli(&input, &["--export-profile", "faithful", "--benchmark"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let output = String::from_utf8_lossy(&result.stdout);
    assert!(output.contains("quality=Balanced"), "{output}");
    assert!(output.contains("color_fit=TwoColor"), "{output}");
    assert!(
        output.contains("color_reconstruction=Perceptual"),
        "{output}"
    );
    assert!(output.contains("color_management=Accurate"), "{output}");

    let result = cli(
        &input,
        &[
            "--export-profile",
            "faithful",
            "--render-preset",
            "fast",
            "--color-management",
            "legacy",
            "--benchmark",
        ],
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let output = String::from_utf8_lossy(&result.stdout);
    assert!(output.contains("quality=Classic"), "{output}");
    assert!(output.contains("color_fit=Foreground"), "{output}");
    assert!(output.contains("color_management=Legacy"), "{output}");
}

#[test]
fn no_profile_keeps_the_legacy_small_mp4_upscale_and_balanced_rendering() {
    let directory = tempdir().unwrap();
    let input = fixture(directory.path());
    let output_path = directory.path().join("legacy.mp4");
    let result = export(&input, &output_path, &["--encoder", "cpu", "--width", "16"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let stream = video(&output_path);
    assert_eq!(stream["height"].as_u64(), Some(1080));

    let result = cli(&input, &["--benchmark"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let output = String::from_utf8_lossy(&result.stdout);
    assert!(output.contains("quality=Balanced"), "{output}");
    assert!(output.contains("color_management=Legacy"), "{output}");
}
