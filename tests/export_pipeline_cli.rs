use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::tempdir;

fn required(command: &mut Command) -> Output {
    let display = format!("{command:?}");
    let output = command
        .output()
        .unwrap_or_else(|e| panic!("could not start {display}: {e}"));
    assert!(
        output.status.success(),
        "{display} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn fixture(dir: &Path) -> PathBuf {
    let path = dir.join("motion-audio.mkv");
    required(
        Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=3:duration=1",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=44100:duration=1",
                "-frames:v",
                "3",
                "-c:v",
                "ffv1",
                "-c:a",
                "aac",
                "-shortest",
                "-y",
            ])
            .arg(&path),
    );
    path
}

fn export(input: &Path, output: &Path, pipeline: &str, resolution: &str) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_vid2ascii"));
    command
        .arg(input)
        .args(["--resolution", resolution, "--output"])
        .arg(output)
        .args(["--export-pipeline", pipeline, "--encoder", "cpu"]);
    required(&mut command)
}

fn timing(output: &Output) -> String {
    let text = String::from_utf8_lossy(&output.stderr);
    text.lines()
        .find(|line| line.starts_with("export_timing "))
        .unwrap_or_else(|| panic!("missing export_timing line: {text}"))
        .to_owned()
}

fn value<'a>(line: &'a str, key: &str) -> &'a str {
    line.split_whitespace()
        .find_map(|part| part.strip_prefix(&format!("{key}=")))
        .unwrap_or_else(|| panic!("missing {key}= in {line}"))
}

#[test]
fn explicit_async_matches_serial_with_bounded_in_flight_buffers_at_full_sizes() {
    let dir = tempdir().unwrap();
    let input = fixture(dir.path());
    for (name, resolution, width, height) in [
        ("1080", "1080p", 1920u64, 1080u64),
        ("2160", "2160p", 3840, 2160),
    ] {
        let serial = dir.path().join(format!("{name}-serial.mp4"));
        let asynchronous = dir.path().join(format!("{name}-async.mp4"));
        let serial_out = export(&input, &serial, "serial", resolution);
        let async_out = export(&input, &asynchronous, "async", resolution);
        let report = timing(&async_out);
        assert_eq!(value(&report, "frames"), "3");
        assert_eq!(
            fs::read(&serial).unwrap(),
            fs::read(&asynchronous).unwrap(),
            "async output differs at {resolution}"
        );
        assert!(fs::metadata(&asynchronous).unwrap().len() > 0);
        let buffers: u64 = value(&report, "rgb_buffers").parse().unwrap();
        let depth: u64 = value(&report, "rgb_queue_depth").parse().unwrap();
        let copies: u64 = value(&report, "rgb_buffer_copies").parse().unwrap();
        assert!(
            buffers >= 1 && depth >= 1,
            "async route not exercised: {report}"
        );
        assert_eq!(copies, 0, "completed RGB frame copies remain: {report}");
        assert!(
            buffers * width * height * 3 <= 64 * 1024 * 1024,
            "RGB budget exceeded: {report}"
        );
        let serial_report = timing(&serial_out);
        assert_eq!(value(&serial_report, "frames"), "3");
        assert_eq!(value(&serial_report, "rgb_queue_depth"), "0");
        assert_eq!(value(&serial_report, "rgb_buffers"), "0");
        assert_eq!(value(&serial_report, "rgb_buffer_copies"), "0");
        let probe = required(
            Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-count_frames",
                    "-show_entries",
                    "stream=codec_type,width,height,nb_read_frames",
                    "-of",
                    "compact=p=0:nk=0",
                ])
                .arg(&asynchronous),
        );
        let streams = String::from_utf8_lossy(&probe.stdout);
        assert!(
            streams.lines().any(|line| line.contains("codec_type=video")
                && line.contains(&format!("width={width}"))
                && line.contains(&format!("height={height}"))
                && line.contains("nb_read_frames=3")),
            "unexpected video stream: {streams}"
        );
        assert!(
            streams
                .lines()
                .any(|line| line.contains("codec_type=audio")),
            "audio stream missing: {streams}"
        );
    }
}

#[test]
fn export_pipeline_rejects_unknown_mode() {
    let dir = tempdir().unwrap();
    let input = fixture(dir.path());
    let output = Command::new(env!("CARGO_BIN_EXE_vid2ascii"))
        .arg(input)
        .args(["--export-pipeline", "parallel", "--output"])
        .arg(dir.path().join("invalid.mp4"))
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "unknown export pipeline should be rejected"
    );
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert!(
        diagnostic.contains("serial") && diagnostic.contains("async"),
        "option must be recognized and reject the invalid value: {diagnostic}"
    );
}
