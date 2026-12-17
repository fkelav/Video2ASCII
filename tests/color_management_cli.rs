use std::path::Path;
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

fn chart(dir: &Path, name: &str, matrix: &str, range: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    let filter = format!(
        "format=yuv420p,setparams=colorspace={matrix}:color_primaries=bt709:color_trc=iec61966-2-1:range={range}"
    );
    required(
        Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=0x40a0d0:size=64x48:rate=2:duration=1",
                "-vf",
                &filter,
                "-frames:v",
                "2",
                "-c:v",
                "ffv1",
                "-y",
            ])
            .arg(&path),
    );
    path
}

fn untagged_chart(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("untagged.mkv");
    required(
        Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=0x40a0d0:size=64x48:rate=2:duration=1",
                "-vf",
                "format=yuv420p",
                "-frames:v",
                "2",
                "-c:v",
                "ffv1",
                "-y",
            ])
            .arg(&path),
    );
    path
}

fn benchmark(path: &Path, args: &[&str]) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_vid2ascii"));
    command
        .arg(path)
        .args(["--benchmark", "--width", "8"])
        .args(args);
    let output = required(&mut command);
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn field<'a>(record: &'a str, name: &str) -> &'a str {
    record
        .lines()
        .find(|line| line.starts_with("benchmark "))
        .and_then(|line| {
            line.split_whitespace()
                .find_map(|part| part.strip_prefix(&format!("{name}=")))
        })
        .unwrap_or_else(|| panic!("missing {name}= in benchmark record: {record}"))
}

#[test]
fn accurate_color_management_respects_metadata_overrides_and_tags_mp4() {
    let dir = tempdir().unwrap();
    let bt709 = chart(dir.path(), "bt709.mkv", "bt709", "tv");
    let bt601 = chart(dir.path(), "bt601.mkv", "smpte170m", "tv");
    let untagged = untagged_chart(dir.path());
    let report709 = benchmark(
        &bt709,
        &["--benchmark-export", "--color-management", "accurate"],
    );
    let report601 = benchmark(
        &bt601,
        &["--benchmark-export", "--color-management", "accurate"],
    );
    assert_ne!(
        field(&report709, "checksum"),
        field(&report601, "checksum"),
        "source matrix metadata should affect accurate RGB interpretation"
    );
    assert_ne!(
        field(&report709, "raster_checksum"),
        field(&report601, "raster_checksum"),
        "matrix conversion must change painted RGB samples, not only logical tone checksums"
    );

    let overridden = benchmark(
        &bt601,
        &[
            "--color-management",
            "accurate",
            "--benchmark-export",
            "--source-matrix",
            "bt709",
            "--source-range",
            "limited",
        ],
    );
    assert_eq!(
        field(&report709, "checksum"),
        field(&overridden, "checksum"),
        "explicit source overrides should match equivalent metadata"
    );
    assert_eq!(
        field(&report709, "raster_checksum"),
        field(&overridden, "raster_checksum"),
        "explicit source overrides should produce the same painted RGB bytes"
    );
    let untagged_report = benchmark(
        &untagged,
        &["--color-management", "accurate", "--benchmark-export"],
    );
    assert!(
        field(&untagged_report, "color_assumptions").contains("(assumed)"),
        "untagged source assumptions should be reported explicitly"
    );

    let output_path = dir.path().join("canonical.mp4");
    let mut export = Command::new(env!("CARGO_BIN_EXE_vid2ascii"));
    export
        .arg(&bt709)
        .args(["--width", "8", "--color-management", "accurate", "--output"])
        .arg(&output_path);
    required(&mut export);
    let legacy_path = dir.path().join("legacy.mp4");
    let mut legacy_export = Command::new(env!("CARGO_BIN_EXE_vid2ascii"));
    legacy_export
        .arg(&bt709)
        .args(["--width", "8", "--output"])
        .arg(&legacy_path);
    required(&mut legacy_export);
    let probe = required(
        Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=color_space,color_transfer,color_primaries,color_range",
                "-of",
                "default=noprint_wrappers=1",
            ])
            .arg(&output_path),
    );
    let tags = String::from_utf8_lossy(&probe.stdout);
    assert!(
        tags.contains("color_space=bt709"),
        "unexpected matrix tag: {tags}"
    );
    assert!(
        tags.contains("color_transfer=iec61966-2-1"),
        "unexpected transfer tag: {tags}"
    );
    assert!(
        tags.contains("color_primaries=bt709"),
        "unexpected primaries tag: {tags}"
    );
    assert!(
        tags.contains("color_range=tv"),
        "unexpected range tag: {tags}"
    );

    let decoded_md5 = |path: &Path| {
        let output = required(
            Command::new("ffmpeg")
                .args(["-hide_banner", "-loglevel", "error", "-i"])
                .arg(path)
                .args(["-map", "0:v:0", "-f", "framemd5", "-"]),
        );
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| !line.starts_with('#'))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert_ne!(
        decoded_md5(&output_path),
        decoded_md5(&legacy_path),
        "accurate export must transform encoded samples; metadata retagging alone is insufficient"
    );
}
