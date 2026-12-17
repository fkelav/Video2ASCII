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

fn record(input: &Path, mode: Option<&str>) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_vid2ascii"));
    command.arg(input).args([
        "--benchmark",
        "--benchmark-export",
        "--width",
        "24",
        "--quality",
        "balanced",
        "--color-fit",
        "two-color",
        "--glyph-search",
        "exhaustive",
    ]);
    if let Some(mode) = mode {
        command.args(["--raster-paint", mode]);
    }
    let output = required(&mut command);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    text.lines()
        .find(|line| line.starts_with("benchmark "))
        .unwrap_or_else(|| panic!("missing benchmark record: {text}"))
        .to_owned()
}

fn field<'a>(record: &'a str, key: &str) -> &'a str {
    record
        .split_whitespace()
        .find_map(|part| part.strip_prefix(&format!("{key}=")))
        .unwrap_or_else(|| panic!("missing {key}= in benchmark record: {record}"))
}

#[test]
fn optimized_raster_paint_matches_reference_and_reduces_work_by_default() {
    let dir = tempdir().unwrap();
    let input = dir.path().join("regions-motion.mkv");
    required(
        Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=128x96:rate=4:duration=1",
                "-vf",
                "hue=h=45",
                "-frames:v",
                "4",
                "-c:v",
                "ffv1",
                "-y",
            ])
            .arg(&input),
    );

    let reference = record(&input, Some("reference"));
    let optimized = record(&input, Some("optimized"));
    let default = record(&input, None);
    assert_eq!(field(&reference, "frames"), "4");
    assert_eq!(field(&optimized, "frames"), "4");
    assert_eq!(field(&reference, "checksum"), field(&optimized, "checksum"));
    assert_eq!(
        field(&reference, "raster_checksum"),
        field(&optimized, "raster_checksum")
    );
    assert_eq!(
        field(&default, "raster_checksum"),
        field(&optimized, "raster_checksum")
    );
    for metric in ["raster_cells_painted", "raster_cleared_bytes"] {
        let old: u64 = field(&reference, metric).parse().unwrap();
        let new: u64 = field(&optimized, metric).parse().unwrap();
        assert!(
            new < old,
            "optimized should reduce {metric}: reference={old}, optimized={new}"
        );
        assert_eq!(
            field(&default, metric),
            field(&optimized, metric),
            "optimized should be default for {metric}"
        );
    }
}
