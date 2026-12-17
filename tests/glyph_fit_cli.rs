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
    let path = dir.join("gradient-motion.mkv");
    required(
        Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=128x96:rate=3:duration=1",
                "-vf",
                "hue=h=30",
                "-frames:v",
                "3",
                "-c:v",
                "ffv1",
                "-y",
            ])
            .arg(&path),
    );
    path
}

fn record(input: &Path, fit: Option<&str>, quality: &str) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_vid2ascii"));
    command.arg(input).args([
        "--benchmark",
        "--benchmark-export",
        "--width",
        "8",
        "--glyph-search",
        "exhaustive",
        "--color-fit",
        "two-color",
        "--quality",
        quality,
    ]);
    if let Some(fit) = fit {
        command.args(["--glyph-fit", fit]);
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
fn optimized_two_color_fit_preserves_render_and_reduces_sample_terms() {
    let dir = tempdir().unwrap();
    let input = fixture(dir.path());
    let reference = record(&input, Some("reference"), "balanced");
    let optimized = record(&input, Some("optimized"), "balanced");
    let default = record(&input, None, "balanced");
    let detail_reference = record(&input, Some("reference"), "detail");
    let detail_optimized = record(&input, Some("optimized"), "detail");

    assert_eq!(field(&reference, "frames"), "3");
    assert_eq!(field(&optimized, "frames"), "3");
    assert_eq!(
        field(&reference, "candidate_evaluations"),
        field(&optimized, "candidate_evaluations")
    );
    assert_eq!(field(&reference, "checksum"), field(&optimized, "checksum"));
    assert_eq!(
        field(&reference, "raster_checksum"),
        field(&optimized, "raster_checksum")
    );
    assert_ne!(
        field(&reference, "checksum"),
        "0",
        "fixture should render nontrivial output"
    );
    assert_eq!(
        field(&default, "checksum"),
        field(&optimized, "checksum"),
        "optimized should be default"
    );
    assert_eq!(
        field(&default, "raster_checksum"),
        field(&optimized, "raster_checksum")
    );
    assert_eq!(
        field(&default, "fit_sample_terms"),
        field(&optimized, "fit_sample_terms"),
        "default should select optimized fitting"
    );
    let reference_terms: u64 = field(&reference, "fit_sample_terms").parse().unwrap();
    let optimized_terms: u64 = field(&optimized, "fit_sample_terms").parse().unwrap();
    assert!(optimized_terms * 10 < reference_terms * 7, "optimized fitting should substantially reduce sample terms: reference={reference_terms}, optimized={optimized_terms}");
    assert_eq!(
        field(&detail_reference, "checksum"),
        field(&detail_optimized, "checksum")
    );
    assert_eq!(
        field(&detail_reference, "raster_checksum"),
        field(&detail_optimized, "raster_checksum")
    );
    let detail_reference_terms: u64 = field(&detail_reference, "fit_sample_terms")
        .parse()
        .unwrap();
    let detail_optimized_terms: u64 = field(&detail_optimized, "fit_sample_terms")
        .parse()
        .unwrap();
    assert!(detail_optimized_terms * 10 < detail_reference_terms * 7, "detail fit should substantially reduce sample terms: reference={detail_reference_terms}, optimized={detail_optimized_terms}");
}
