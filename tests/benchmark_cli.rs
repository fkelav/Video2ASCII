use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::tempdir;

fn run_required(program: &str, command: &mut Command) -> Output {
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
    let path = directory.join("benchmark-fixture.mkv");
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
                "color=c=red:size=32x24:rate=3:duration=1",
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

fn benchmark(input: &Path, export: bool) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_vid2ascii"));
    command.arg(input).args(["--benchmark", "--width", "8"]);
    if export {
        command.arg("--benchmark-export");
    }
    let cli = command.get_program().to_string_lossy().into_owned();
    let output = run_required(&cli, &mut command);
    let mut report = String::from_utf8_lossy(&output.stdout).into_owned();
    report.push_str(&String::from_utf8_lossy(&output.stderr));
    report
}

fn record(report: &str) -> &str {
    let records: Vec<_> = report
        .lines()
        .filter(|line| line.starts_with("benchmark "))
        .collect();
    assert_eq!(
        records.len(),
        1,
        "expected one benchmark record, got:\n{report}"
    );
    records[0]
}

fn field<'a>(record: &'a str, name: &str) -> &'a str {
    record
        .split_whitespace()
        .find_map(|part| part.strip_prefix(&format!("{name}=")))
        .unwrap_or_else(|| panic!("missing {name}= field in benchmark record: {record}"))
}

fn number(record: &str, name: &str) -> f64 {
    field(record, name)
        .parse()
        .unwrap_or_else(|_| panic!("{name} must be a number in {record}"))
}

#[test]
fn benchmark_reports_render_percentiles_and_export_raster_metrics() {
    let directory = tempdir().expect("temporary directory");
    let input = fixture(directory.path());

    let plain = benchmark(&input, false);
    let plain_record = record(&plain);
    assert_eq!(field(plain_record, "frames"), "3");
    assert_eq!(field(plain_record, "width"), "8");
    assert!(field(plain_record, "height").parse::<u32>().unwrap() > 0);
    let checksum = field(plain_record, "checksum");
    assert!(!checksum.is_empty());
    let render_p50 = number(plain_record, "render_p50_ms");
    let render_p95 = number(plain_record, "render_p95_ms");
    let render_p99 = number(plain_record, "render_p99_ms");
    assert!(render_p50 >= 0.0 && render_p50 <= render_p95 && render_p95 <= render_p99);

    let repeated_report = benchmark(&input, false);
    let repeated = record(&repeated_report);
    assert_eq!(field(repeated, "checksum"), checksum);

    let exported = benchmark(&input, true);
    let export_record = record(&exported);
    assert_eq!(field(export_record, "frames"), "3");
    assert_eq!(field(export_record, "width"), "8");
    assert_eq!(
        field(export_record, "height"),
        field(plain_record, "height")
    );
    assert_eq!(field(export_record, "checksum"), checksum);
    let raster_ms = number(export_record, "raster_ms");
    let raster_p95 = number(export_record, "raster_p95_ms");
    assert!(raster_ms >= 0.0 && raster_p95 >= 0.0);
    assert!(export_record.contains("ansi_enabled=false"));

    let files: Vec<_> = fs::read_dir(directory.path())
        .expect("read fixture directory")
        .map(|entry| entry.expect("directory entry").file_name())
        .collect();
    assert_eq!(files, vec![input.file_name().unwrap().to_os_string()]);
}

#[test]
fn benchmark_export_requires_benchmark() {
    let directory = tempdir().expect("temporary directory");
    let input = fixture(directory.path());
    let output = Command::new(env!("CARGO_BIN_EXE_vid2ascii"))
        .arg(&input)
        .arg("--benchmark-export")
        .output()
        .expect("start CLI");
    assert!(
        !output.status.success(),
        "--benchmark-export must require --benchmark"
    );
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert!(
        diagnostic.contains("--benchmark"),
        "unexpected diagnostic: {diagnostic}"
    );
}

#[test]
fn benchmark_export_raster_checksum_tracks_grade_and_is_repeatable() {
    let directory = tempdir().expect("temporary directory");
    let input = fixture(directory.path());
    let run = |contrast: &str| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_vid2ascii"));
        command.arg(&input).args([
            "--benchmark",
            "--benchmark-export",
            "--width",
            "8",
            "--gamma",
            contrast,
        ]);
        let cli = command.get_program().to_string_lossy().into_owned();
        let output = run_required(&cli, &mut command);
        let mut report = String::from_utf8_lossy(&output.stdout).into_owned();
        report.push_str(&String::from_utf8_lossy(&output.stderr));
        field(record(&report), "raster_checksum").to_owned()
    };
    let baseline = run("1");
    let graded = run("2");
    assert_ne!(
        baseline, graded,
        "raster checksum must include painted, graded tones"
    );
    assert_eq!(
        graded,
        run("2"),
        "same raster input must have deterministic checksum"
    );
}

#[test]
fn benchmark_mp4_uses_normal_export_and_reports_timing() {
    let directory = tempdir().expect("temporary directory");
    let input = fixture(directory.path());
    let benchmark_output = directory.path().join("benchmark.mp4");
    let direct_output = directory.path().join("direct.mp4");
    let args = ["--width", "8", "--fps", "3", "--quality", "detail"];

    let mut benchmark_command = Command::new(env!("CARGO_BIN_EXE_vid2ascii"));
    benchmark_command
        .arg(&input)
        .args(["--benchmark"])
        .args(args)
        .arg("--benchmark-mp4")
        .arg(&benchmark_output);
    let cli = benchmark_command
        .get_program()
        .to_string_lossy()
        .into_owned();
    let output = run_required(&cli, &mut benchmark_command);
    let mut report = String::from_utf8_lossy(&output.stdout).into_owned();
    report.push_str(&String::from_utf8_lossy(&output.stderr));
    assert!(
        benchmark_output.is_file(),
        "benchmark MP4 should be written to requested path"
    );
    let timing = report
        .lines()
        .find(|line| line.starts_with("export_timing "))
        .unwrap_or_else(|| panic!("missing machine-readable export timing record: {report}"));
    assert_eq!(field(timing, "frames"), "3");
    assert!(
        number(timing, "elapsed_ms") > 0.0,
        "elapsed time should be positive"
    );
    assert!(
        number(timing, "effective_fps") > 0.0,
        "effective FPS should be positive"
    );
    assert_eq!(
        number(timing, "output_bytes") as u64,
        fs::metadata(&benchmark_output).unwrap().len()
    );

    let mut direct = Command::new(env!("CARGO_BIN_EXE_vid2ascii"));
    direct
        .arg(&input)
        .args(args)
        .args(["--output"])
        .arg(&direct_output);
    let cli = direct.get_program().to_string_lossy().into_owned();
    run_required(&cli, &mut direct);
    assert_eq!(
        fs::read(&benchmark_output).unwrap(),
        fs::read(&direct_output).unwrap(),
        "benchmark MP4 must match normal export"
    );
}

#[test]
fn benchmark_mp4_requires_benchmark() {
    let directory = tempdir().expect("temporary directory");
    let input = fixture(directory.path());
    let output = Command::new(env!("CARGO_BIN_EXE_vid2ascii"))
        .arg(&input)
        .arg("--benchmark-mp4")
        .arg(directory.path().join("out.mp4"))
        .output()
        .expect("start CLI");
    assert!(
        !output.status.success(),
        "--benchmark-mp4 must require --benchmark"
    );
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert!(
        diagnostic.contains("--benchmark"),
        "missing prerequisite in diagnostic: {diagnostic}"
    );
    assert!(
        diagnostic.contains("--benchmark-mp4"),
        "missing argument name in diagnostic: {diagnostic}"
    );
}
