use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::tempdir;

fn run_required(program: &str, command: &mut Command) -> Output {
    let display = format!("{command:?}");
    let output = command.output().unwrap_or_else(|error| {
        if error.kind() == ErrorKind::NotFound {
            if matches!(program, "ffmpeg" | "ffprobe") {
                panic!(
                    "required executable `{program}` was not found on PATH; install FFmpeg (including ffprobe) to run CLI integration tests"
                );
            }
            panic!("required executable `{program}` was not found: {error}");
        }
        panic!("could not start required executable `{program}` for {display}: {error}");
    });
    assert!(
        output.status.success(),
        "required command failed: {display}\nstatus: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    output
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
                "stream=codec_type,codec_name,width,height,sample_aspect_ratio,nb_read_frames,duration,start_time,sample_rate,channels",
                "-of",
                "json",
            ])
            .arg(path),
    );
    serde_json::from_slice(&output.stdout).expect("ffprobe should return JSON metadata")
}

fn stream<'a>(metadata: &'a Value, stream_type: &str) -> Option<&'a Value> {
    metadata["streams"]
        .as_array()?
        .iter()
        .find(|stream| stream["codec_type"].as_str() == Some(stream_type))
}

fn frame_hashes(path: &Path) -> HashSet<String> {
    let output = run_required(
        "ffmpeg",
        Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(path)
            .args(["-map", "0:v:0", "-f", "framemd5", "-"]),
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.rsplit(',').next())
        .map(str::trim)
        .filter(|hash| !hash.is_empty())
        .map(str::to_owned)
        .collect()
}

fn aac_packet_hash(path: &Path) -> String {
    let output = run_required(
        "ffmpeg",
        Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(path)
            .args([
                "-map", "0:a:0", "-c:a", "copy", "-f", "hash", "-hash", "sha256", "-",
            ]),
    );
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .strip_prefix("SHA256=")
        .expect("FFmpeg hash muxer should print its SHA-256")
        .to_owned()
}

fn run_cli(input: &Path, output: &Path, charset: Option<&str>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_vid2ascii"));
    command
        .arg(input)
        .args(["--width", "32", "--fps", "4", "--output"])
        .arg(output);
    if let Some(charset) = charset {
        command.args(["--charset", charset]);
    }
    let cli = command.get_program().to_string_lossy().into_owned();
    run_required(&cli, &mut command)
}

#[test]
fn cli_exports_deterministic_video_to_html_mp4_and_animated_gif() {
    // Fail clearly if either FFmpeg tool is absent; these are required test dependencies on every CI OS.
    run_required("ffmpeg", Command::new("ffmpeg").arg("-version"));
    run_required("ffprobe", Command::new("ffprobe").arg("-version"));

    let temp = tempdir().expect("create temporary integration-test directory");
    let input = temp.path().join("source.mp4");
    run_required(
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
                "testsrc2=size=96x64:rate=4:duration=1.5",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=44100:duration=1.5",
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-c:v",
                "mpeg4",
                "-q:v",
                "3",
                "-threads",
                "1",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-b:a",
                "64k",
                "-shortest",
            ])
            .arg(&input),
    );

    let html = temp.path().join("animation.html");
    run_cli(&input, &html, Some("<&>"));
    let html_text = fs::read_to_string(&html).expect("HTML export should be readable");
    assert!(html_text.contains("<!doctype html>"));
    assert!(html_text.contains("id=\"frame-data\""));
    assert!(html_text.contains("requestAnimationFrame"));
    assert!(html_text.contains(r"\u003c"));
    assert!(html_text.contains(r"\u0026"));
    assert!(html_text.contains("\"backgrounds\":"));
    assert!(html_text.matches("{\"chars\":").count() >= 4);
    let frame_data = html_text
        .split_once("id=\"frame-data\">")
        .and_then(|(_, data)| data.split_once("</script>"))
        .map(|(data, _)| data)
        .expect("HTML should embed frame JSON");
    let frames: Vec<Value> = serde_json::from_str(frame_data).expect("frame JSON should parse");
    let first_frame = &frames[0];
    let chars = first_frame["chars"].as_str().unwrap();
    assert!(chars.chars().collect::<HashSet<_>>().len() > 1);
    let backgrounds = first_frame["backgrounds"].as_str().unwrap();
    let backgrounds = backgrounds.as_bytes();
    assert_eq!(backgrounds.len() % 6, 0);
    assert!(backgrounds.chunks(6).all(|color| color == b"000000"));
    let colors = first_frame["colors"].as_str().unwrap();
    let colors = colors.as_bytes();
    assert_eq!(colors.len() % 6, 0);
    assert!(colors
        .chunks(6)
        .any(|color| color[0..2] != color[2..4] || color[2..4] != color[4..6]));

    let braille_html = temp.path().join("braille.html");
    let cli = env!("CARGO_BIN_EXE_vid2ascii");
    run_required(
        cli,
        Command::new(cli)
            .arg(&input)
            .args([
                "--width",
                "32",
                "--fps",
                "4",
                "--glyph-mode",
                "braille",
                "--output",
            ])
            .arg(&braille_html),
    );
    let braille_text = fs::read_to_string(&braille_html).expect("Braille HTML should be readable");
    assert!(braille_text
        .chars()
        .any(|character| ('\u{2800}'..='\u{28ff}').contains(&character)));

    let mp4 = temp.path().join("animation.mp4");
    run_cli(&input, &mp4, None);
    let mp4_metadata = ffprobe(&mp4);
    let video = stream(&mp4_metadata, "video").expect("MP4 should contain video");
    let audio = stream(&mp4_metadata, "audio").expect("MP4 should preserve its audio");
    assert!(
        matches!(video["codec_name"].as_str(), Some("h264" | "mpeg4")),
        "MP4 should use an available MP4-compatible video codec: {video}"
    );
    assert!(
        video["nb_read_frames"]
            .as_str()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or_default()
            >= 4,
        "MP4 should contain multiple decoded video frames: {video}"
    );
    assert_eq!(audio["codec_name"].as_str(), Some("aac"));
    assert!(aac_packet_hash(&input) == aac_packet_hash(&mp4));
    assert_eq!(video["width"].as_u64(), Some(1620));
    assert_eq!(video["height"].as_u64(), Some(1080));
    assert_eq!(video["sample_aspect_ratio"].as_str(), Some("1:1"));

    let explicit = temp.path().join("explicit.mp4");
    let cli = env!("CARGO_BIN_EXE_vid2ascii");
    run_required(
        cli,
        Command::new(cli)
            .arg(&input)
            .args([
                "--width",
                "32",
                "--resolution",
                "1280x720",
                "--fps",
                "4",
                "--output",
            ])
            .arg(&explicit),
    );
    let explicit_video = stream(&ffprobe(&explicit), "video").unwrap().clone();
    assert_eq!(explicit_video["width"].as_u64(), Some(1280));
    assert_eq!(explicit_video["height"].as_u64(), Some(720));

    let gif = temp.path().join("animation.gif");
    run_cli(&input, &gif, None);
    let gif_metadata = ffprobe(&gif);
    let video =
        stream(&gif_metadata, "video").expect("GIF should contain an animated video stream");
    assert_eq!(video["codec_name"].as_str(), Some("gif"));
    assert_eq!(video["width"].as_u64(), Some(96));
    assert_eq!(video["height"].as_u64(), Some(64));
    assert!(
        video["nb_read_frames"]
            .as_str()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or_default()
            >= 4,
        "GIF should contain multiple decoded frames: {video}"
    );
    assert!(
        frame_hashes(&gif).len() > 1,
        "GIF should render at least two distinct frames"
    );
    assert!(stream(&gif_metadata, "audio").is_none());

    let fixed_gif = temp.path().join("fixed-palette.gif");
    let cli = env!("CARGO_BIN_EXE_vid2ascii");
    run_required(
        cli,
        Command::new(cli)
            .arg(&input)
            .args([
                "--width",
                "32",
                "--fps",
                "4",
                "--gif-palette",
                "fixed",
                "--output",
            ])
            .arg(&fixed_gif),
    );
    let fixed_metadata = ffprobe(&fixed_gif);
    let fixed_video = stream(&fixed_metadata, "video").unwrap();
    assert_eq!(fixed_video["codec_name"].as_str(), Some("gif"));
    assert!(frame_hashes(&fixed_gif).len() > 1);

    let braille_mp4 = temp.path().join("braille-raster.mp4");
    run_required(
        cli,
        Command::new(cli)
            .arg(&input)
            .args([
                "--width",
                "32",
                "--fps",
                "4",
                "--quality",
                "classic",
                "--glyph-mode",
                "braille",
                "--output",
            ])
            .arg(&braille_mp4),
    );
    let braille_video = ffprobe(&braille_mp4);
    assert_eq!(
        stream(&braille_video, "video").unwrap()["codec_name"].as_str(),
        Some("h264")
    );

    let letterboxed = temp.path().join("letterboxed.mp4");
    run_required(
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
                "testsrc2=size=64x48:rate=4:duration=1",
                "-vf",
                "pad=64:64:0:8:black",
                "-c:v",
                "mpeg4",
                "-threads",
                "1",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&letterboxed),
    );
    let cropped = temp.path().join("cropped.mp4");
    let cli = env!("CARGO_BIN_EXE_vid2ascii");
    run_required(
        cli,
        Command::new(cli)
            .arg(&letterboxed)
            .args([
                "--crop-bars",
                "auto",
                "--resolution",
                "source",
                "--fps",
                "4",
                "--output",
            ])
            .arg(&cropped),
    );
    let cropped_video = stream(&ffprobe(&cropped), "video").unwrap().clone();
    assert_eq!(cropped_video["width"].as_u64(), Some(64));
    assert_eq!(cropped_video["height"].as_u64(), Some(48));

    let anamorphic = temp.path().join("anamorphic.mp4");
    run_required(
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
                "testsrc2=size=64x48:rate=2:duration=1",
                "-vf",
                "setsar=2/1",
                "-c:v",
                "mpeg4",
                "-threads",
                "1",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&anamorphic),
    );
    let anamorphic_output = temp.path().join("anamorphic-output.mp4");
    run_required(
        cli,
        Command::new(cli)
            .arg(&anamorphic)
            .args(["--quality", "classic", "--resolution", "source", "--output"])
            .arg(&anamorphic_output),
    );
    let anamorphic_video = stream(&ffprobe(&anamorphic_output), "video")
        .unwrap()
        .clone();
    assert_eq!(
        (
            anamorphic_video["width"].as_u64(),
            anamorphic_video["height"].as_u64()
        ),
        (Some(128), Some(48))
    );
    assert_eq!(
        anamorphic_video["sample_aspect_ratio"].as_str(),
        Some("1:1")
    );

    let portrait = temp.path().join("portrait.mp4");
    run_required(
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
                "testsrc2=size=48x64:rate=2:duration=1",
                "-c:v",
                "mpeg4",
                "-threads",
                "1",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&portrait),
    );
    let portrait_output = temp.path().join("portrait-output.mp4");
    run_required(
        cli,
        Command::new(cli)
            .arg(&portrait)
            .args(["--quality", "classic", "--resolution", "source", "--output"])
            .arg(&portrait_output),
    );
    let portrait_video = stream(&ffprobe(&portrait_output), "video").unwrap().clone();
    assert_eq!(
        (
            portrait_video["width"].as_u64(),
            portrait_video["height"].as_u64()
        ),
        (Some(48), Some(64))
    );

    let protected = temp.path().join("protected.html");
    fs::write(&protected, "preserve this file").expect("write no-clobber sentinel");
    let failure = Command::new(env!("CARGO_BIN_EXE_vid2ascii"))
        .arg(&input)
        .args(["--output"])
        .arg(&protected)
        .output()
        .expect("start CLI no-clobber check");
    assert!(
        !failure.status.success(),
        "CLI must refuse to overwrite output"
    );
    assert_eq!(
        fs::read_to_string(protected).expect("read no-clobber sentinel"),
        "preserve this file"
    );
}
