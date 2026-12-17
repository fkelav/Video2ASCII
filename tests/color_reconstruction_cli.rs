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

fn benchmark_args(input: &Path, args: &[&str]) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_vid2ascii"));
    command
        .arg(input)
        .args(["--benchmark", "--benchmark-export", "--width", "24"])
        .args(args);
    let output = required(&mut command);
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn benchmark(input: &Path, readability: &str) -> String {
    benchmark_args(
        input,
        &[
            "--color-fit",
            "two-color",
            "--color-reconstruction",
            "perceptual",
            "--ascii-readability",
            readability,
        ],
    )
}

fn field<'a>(report: &'a str, key: &str) -> &'a str {
    report
        .lines()
        .find(|line| line.starts_with("benchmark "))
        .and_then(|line| {
            line.split_whitespace()
                .find_map(|part| part.strip_prefix(&format!("{key}=")))
        })
        .unwrap_or_else(|| panic!("missing {key}= in benchmark report: {report}"))
}

#[test]
fn perceptual_reconstruction_exposes_readability_tradeoff_on_color_edges() {
    let dir = tempdir().unwrap();
    let input = dir.path().join("chromatic-edges.mkv");
    required(Command::new("ffmpeg").args([
        "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i",
        "testsrc2=size=128x96:rate=3:duration=1", "-vf",
        "drawbox=x=0:y=0:w=iw/3:h=ih:color=red:t=fill,drawbox=x=iw/3:y=0:w=iw/3:h=ih:color=blue:t=fill,drawbox=x=2*iw/3:y=0:w=iw/3:h=ih:color=gray:t=fill",
        "-frames:v", "3", "-c:v", "ffv1", "-y",
    ]).arg(&input));

    let legacy_default = benchmark_args(&input, &["--color-fit", "two-color"]);
    let legacy_explicit = benchmark_args(
        &input,
        &[
            "--color-fit",
            "two-color",
            "--color-reconstruction",
            "legacy",
            "--ascii-readability",
            "1",
        ],
    );
    assert_eq!(
        field(&legacy_default, "checksum"),
        field(&legacy_explicit, "checksum"),
        "legacy must remain the exact default and ignore readability"
    );
    assert_eq!(
        field(&legacy_default, "raster_checksum"),
        field(&legacy_explicit, "raster_checksum"),
        "legacy output bytes must remain unchanged"
    );

    let photographic = benchmark(&input, "0");
    let readable = benchmark(&input, "1");
    assert_eq!(field(&photographic, "frames"), "3");
    assert_eq!(field(&readable, "frames"), "3");
    assert_eq!(field(&photographic, "color_reconstruction"), "Perceptual");
    assert_eq!(field(&photographic, "ascii_readability"), "0.000");
    assert_eq!(field(&readable, "ascii_readability"), "1.000");
    assert_ne!(
        field(&photographic, "checksum"),
        field(&readable, "checksum"),
        "readability should change fitted glyph/color choices"
    );
    assert_ne!(
        field(&photographic, "raster_checksum"),
        field(&readable, "raster_checksum"),
        "readability should change painted output"
    );
}
