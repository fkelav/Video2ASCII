use std::path::Path;
use std::process::Command;

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;

#[derive(Debug)]
pub struct VideoInfo {
    pub width: u32,
    pub height: u32,
    pub display_width: u32,
    pub display_height: u32,
    pub raw_oriented_width: u32,
    pub raw_oriented_height: u32,
    pub display_aspect: f64,
    pub nominal_fps: f64,
    pub duration_seconds: Option<f64>,
    pub format_start_time: Option<f64>,
    pub frame_count: Option<u64>,
    pub video_start_time: Option<f64>,
    pub has_alpha: bool,
    pub alpha_mode: bool,
    pub audio_codec: Option<String>,
    pub codec: String,
    pub pixel_format: String,
    pub color_range: Option<String>,
    pub color_space: Option<String>,
    pub color_transfer: Option<String>,
    pub color_primaries: Option<String>,
    pub color_management: crate::export_options::ColorManagement,
    pub source_matrix: crate::export_options::SourceMatrix,
    pub source_range: crate::export_options::SourceRange,
    pub source_transfer: crate::export_options::SourceTransfer,
    pub source_primaries: crate::export_options::SourcePrimaries,
}

pub fn probe(input: &Path) -> Result<VideoInfo> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,codec_name,width,height,sample_aspect_ratio,avg_frame_rate,r_frame_rate,pix_fmt,duration,nb_frames,sample_rate,channels,start_time,color_range,color_space,color_transfer,color_primaries:stream_tags=rotate,alpha_mode:stream_side_data=rotation:format=duration,start_time",
            "-of",
            "json",
        ])
        .arg(input)
        .output()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                anyhow!("ffprobe was not found. Install FFmpeg (including ffprobe) and ensure it is on PATH.")
            } else {
                anyhow!(error).context("could not start ffprobe")
            }
        })?;
    if !output.status.success() {
        let details = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if details.is_empty() {
            bail!("ffprobe exited with status {}", output.status);
        }
        bail!("ffprobe failed: {details}");
    }
    let data: Value =
        serde_json::from_slice(&output.stdout).context("ffprobe returned invalid JSON")?;
    let streams = data["streams"]
        .as_array()
        .ok_or_else(|| anyhow!("input has no video stream"))?;
    let stream = streams
        .iter()
        .find(|stream| stream["codec_type"].as_str() == Some("video"))
        .ok_or_else(|| anyhow!("input has no video stream"))?;
    let audio_codec = streams
        .iter()
        .find(|stream| stream["codec_type"].as_str() == Some("audio"))
        .and_then(|stream| stream["codec_name"].as_str())
        .map(str::to_owned);

    let width = stream["width"]
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .filter(|v| *v > 0)
        .ok_or_else(|| anyhow!("ffprobe did not report a valid video width"))?;
    let height = stream["height"]
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .filter(|v| *v > 0)
        .ok_or_else(|| anyhow!("ffprobe did not report a valid video height"))?;
    let codec = stream["codec_name"]
        .as_str()
        .unwrap_or("unknown")
        .to_owned();
    let pixel_format = stream["pix_fmt"].as_str().unwrap_or("");
    let metadata_value = |key: &str| {
        stream[key]
            .as_str()
            .filter(|value| !value.is_empty() && *value != "unknown")
            .map(str::to_owned)
    };
    let tags = &stream["tags"];
    let alpha_mode = tags["alpha_mode"].as_str() == Some("1");
    let has_alpha = has_alpha_pixel_format(pixel_format) || alpha_mode;

    let sample_aspect = stream["sample_aspect_ratio"]
        .as_str()
        .and_then(parse_ratio)
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(1.0);
    let rotation = stream["side_data_list"]
        .as_array()
        .and_then(|items| items.iter().find_map(|item| item["rotation"].as_f64()))
        .or_else(|| tags["rotate"].as_str().and_then(|v| v.parse().ok()))
        .unwrap_or(0.0);
    let rotated = (rotation.round() as i32).rem_euclid(180) == 90;
    let raw_aspect = width as f64 * sample_aspect / height as f64;
    let display_aspect = if rotated {
        1.0 / raw_aspect
    } else {
        raw_aspect
    };
    let (display_width, display_height) =
        square_pixel_dimensions(width, height, sample_aspect, rotated);
    let (raw_oriented_width, raw_oriented_height) = if rotated {
        (height, width)
    } else {
        (width, height)
    };

    let nominal_fps = ["r_frame_rate", "avg_frame_rate"]
        .iter()
        .find_map(|key| {
            stream[*key]
                .as_str()
                .and_then(parse_ratio)
                .filter(|fps| fps.is_finite() && (0.1..=240.0).contains(fps))
        })
        .unwrap_or(24.0);
    let duration_seconds = stream["duration"]
        .as_str()
        .and_then(|value| value.parse::<f64>().ok())
        .or_else(|| {
            data["format"]["duration"]
                .as_str()
                .and_then(|value| value.parse().ok())
        })
        .filter(|duration| duration.is_finite() && *duration > 0.0);
    let format_start_time = data["format"]["start_time"]
        .as_str()
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|time| time.is_finite());
    let frame_count = stream["nb_frames"]
        .as_str()
        .and_then(|value| value.parse().ok())
        .or_else(|| {
            stream["nb_frames"].as_u64().or_else(|| {
                duration_seconds.map(|duration| (duration * nominal_fps).round() as u64)
            })
        })
        .filter(|count| *count > 0);
    let video_start_time = stream["start_time"]
        .as_str()
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|time| time.is_finite());

    Ok(VideoInfo {
        width,
        height,
        display_width,
        display_height,
        raw_oriented_width,
        raw_oriented_height,
        display_aspect,
        nominal_fps,
        duration_seconds,
        format_start_time,
        frame_count,
        video_start_time,
        has_alpha,
        alpha_mode,
        audio_codec,
        codec,
        pixel_format: pixel_format.to_owned(),
        color_range: metadata_value("color_range"),
        color_space: metadata_value("color_space"),
        color_transfer: metadata_value("color_transfer"),
        color_primaries: metadata_value("color_primaries"),
        color_management: crate::export_options::ColorManagement::Legacy,
        source_matrix: crate::export_options::SourceMatrix::Auto,
        source_range: crate::export_options::SourceRange::Auto,
        source_transfer: crate::export_options::SourceTransfer::Auto,
        source_primaries: crate::export_options::SourcePrimaries::Auto,
    })
}

impl VideoInfo {
    pub fn render_color_assumptions(&self) -> String {
        let is_rgb = self.pixel_format.starts_with("rgb")
            || self.pixel_format.starts_with("bgr")
            || self.pixel_format.starts_with("gbr");
        let matrix_assumed = !is_rgb
            && self.color_space.is_none()
            && self.source_matrix == crate::export_options::SourceMatrix::Auto;
        let range_assumed = self.color_range.is_none()
            && self.source_range == crate::export_options::SourceRange::Auto;
        let transfer_assumed = self.color_transfer.is_none()
            && self.source_transfer == crate::export_options::SourceTransfer::Auto;
        let primaries_assumed = self.color_primaries.is_none()
            && self.source_primaries == crate::export_options::SourcePrimaries::Auto;
        format!(
            "matrix:{}{},range:{}{},transfer:{}{},primaries:{}{}",
            if is_rgb {
                "gbr"
            } else {
                self.ffmpeg_input_matrix()
            },
            if matrix_assumed { "(assumed)" } else { "" },
            self.ffmpeg_input_range(),
            if range_assumed { "(assumed)" } else { "" },
            self.effective_input_transfer(),
            if transfer_assumed { "(assumed)" } else { "" },
            self.effective_input_primaries(),
            if primaries_assumed { "(assumed)" } else { "" },
        )
    }

    pub fn effective_input_transfer(&self) -> &'static str {
        use crate::export_options::SourceTransfer as Transfer;
        match self.source_transfer {
            Transfer::Bt709 => "bt709",
            Transfer::Srgb => "iec61966-2-1",
            Transfer::Bt2020_10 => "bt2020-10",
            Transfer::Bt2020_12 => "bt2020-12",
            Transfer::Smpte2084 => "smpte2084",
            Transfer::Hlg => "arib-std-b67",
            Transfer::Linear => "linear",
            Transfer::Auto => match self.color_transfer.as_deref() {
                Some("iec61966-2-1") => "iec61966-2-1",
                Some("bt709") => "bt709",
                Some("smpte170m" | "bt470bg") => "smpte170m",
                Some("bt2020-10") => "bt2020-10",
                Some("bt2020-12") => "bt2020-12",
                Some("smpte2084") => "smpte2084",
                Some("arib-std-b67") => "arib-std-b67",
                Some("gamma22") => "gamma22",
                Some("gamma28") => "gamma28",
                Some("linear") => "linear",
                _ => "bt709",
            },
        }
    }

    pub fn effective_input_primaries(&self) -> &'static str {
        use crate::export_options::SourcePrimaries as Primaries;
        match self.source_primaries {
            Primaries::Bt601 => "smpte170m",
            Primaries::Bt709 => "bt709",
            Primaries::Bt2020 => "bt2020",
            Primaries::Auto => match self.color_primaries.as_deref() {
                Some("smpte170m" | "bt470bg") => "smpte170m",
                Some("bt2020") => "bt2020",
                _ if self.height < 720 => "smpte170m",
                _ => "bt709",
            },
        }
    }

    pub fn effective_output_color_tags(&self) -> (&'static str, &'static str, &'static str) {
        if self.color_management == crate::export_options::ColorManagement::Accurate {
            ("bt709", "iec61966-2-1", "bt709")
        } else {
            self.output_color_tags()
        }
    }

    pub fn render_color_transfer(&self) -> crate::render::ColorTransfer {
        if self.color_management == crate::export_options::ColorManagement::Accurate {
            return crate::render::ColorTransfer::Srgb;
        }
        if self.is_hdr() {
            return crate::render::ColorTransfer::Bt709;
        }
        match self.effective_input_transfer() {
            "iec61966-2-1" => crate::render::ColorTransfer::Srgb,
            "bt709" | "bt2020-10" | "bt2020-12" => crate::render::ColorTransfer::Bt709,
            "smpte170m" | "bt470bg" => crate::render::ColorTransfer::Smpte170m,
            "gamma22" => crate::render::ColorTransfer::Gamma22,
            "gamma28" => crate::render::ColorTransfer::Gamma28,
            "linear" => crate::render::ColorTransfer::Linear,
            _ => crate::render::ColorTransfer::Bt709,
        }
    }

    pub fn render_color_primaries(&self) -> crate::render::ColorPrimaries {
        if self.color_management == crate::export_options::ColorManagement::Accurate {
            return crate::render::ColorPrimaries::Bt709;
        }
        if self.is_hdr() {
            return crate::render::ColorPrimaries::Bt709;
        }
        match self.effective_input_primaries() {
            "smpte170m" | "bt470bg" => crate::render::ColorPrimaries::Smpte170m,
            "bt2020" => crate::render::ColorPrimaries::Bt2020,
            _ => crate::render::ColorPrimaries::Bt709,
        }
    }

    pub fn is_hdr(&self) -> bool {
        matches!(
            self.effective_input_transfer(),
            "smpte2084" | "arib-std-b67"
        )
    }

    pub fn ffmpeg_input_matrix(&self) -> &'static str {
        use crate::export_options::SourceMatrix as Matrix;
        match self.source_matrix {
            Matrix::Bt601 => return "smpte170m",
            Matrix::Bt709 => return "bt709",
            Matrix::Bt2020 => return "bt2020nc",
            Matrix::Auto => {}
        }
        match self.color_space.as_deref() {
            Some("bt709") => "bt709",
            Some("fcc") => "fcc",
            Some("bt470bg") => "bt470bg",
            Some("smpte170m") => "smpte170m",
            Some("smpte240m") => "smpte240m",
            Some("bt2020nc") => "bt2020nc",
            Some("bt2020c") => "bt2020",
            _ if self.height >= 720 => "bt709",
            _ => "smpte170m",
        }
    }

    pub fn ffmpeg_input_range(&self) -> &'static str {
        match self.source_range {
            crate::export_options::SourceRange::Limited => return "tv",
            crate::export_options::SourceRange::Full => return "pc",
            crate::export_options::SourceRange::Auto => {}
        }
        match self.color_range.as_deref() {
            Some("pc" | "jpeg") => "pc",
            Some("tv" | "mpeg") => "tv",
            _ if self.pixel_format.starts_with("rgb")
                || self.pixel_format.starts_with("bgr")
                || self.pixel_format.starts_with("gbr") =>
            {
                "pc"
            }
            _ => "tv",
        }
    }

    pub fn output_color_tags(&self) -> (&'static str, &'static str, &'static str) {
        if self.is_hdr() {
            return ("bt709", "bt709", "bt709");
        }
        let matrix = match self.color_space.as_deref() {
            Some("bt709") => "bt709",
            Some("fcc") => "fcc",
            Some("bt470bg") => "bt470bg",
            Some("smpte170m") => "smpte170m",
            Some("smpte240m") => "smpte240m",
            Some("bt2020nc") => "bt2020nc",
            Some("bt2020c") => "bt2020c",
            _ if self.height >= 720 => "bt709",
            _ => "smpte170m",
        };
        let transfer = match self.color_transfer.as_deref() {
            Some("bt709") => "bt709",
            Some("smpte170m") => "smpte170m",
            Some("bt470bg") => "bt470bg",
            Some("iec61966-2-1") => "iec61966-2-1",
            Some("gamma22") => "gamma22",
            Some("gamma28") => "gamma28",
            Some("linear") => "linear",
            _ => "bt709",
        };
        let primaries = match self.color_primaries.as_deref() {
            Some("bt709") => "bt709",
            Some("bt470m") => "bt470m",
            Some("bt470bg") => "bt470bg",
            Some("smpte170m") => "smpte170m",
            Some("smpte240m") => "smpte240m",
            Some("film") => "film",
            Some("bt2020") => "bt2020",
            Some("smpte431") => "smpte431",
            Some("smpte432") => "smpte432",
            Some("ebu3213") => "ebu3213",
            _ if self.height >= 720 => "bt709",
            _ => "smpte170m",
        };
        (matrix, transfer, primaries)
    }
}

fn square_pixel_dimensions(
    width: u32,
    height: u32,
    sample_aspect: f64,
    rotated: bool,
) -> (u32, u32) {
    let adjusted_width = ((f64::from(width) * sample_aspect).round() as u32).max(1);
    if rotated {
        (height, adjusted_width)
    } else {
        (adjusted_width, height)
    }
}

fn has_alpha_pixel_format(pixel_format: &str) -> bool {
    pixel_format.starts_with("yuva")
        || pixel_format.starts_with("gbrap")
        || pixel_format.starts_with("rgba")
        || pixel_format.starts_with("bgra")
        || pixel_format.starts_with("argb")
        || pixel_format.starts_with("abgr")
        || pixel_format.starts_with("ya")
        || pixel_format.starts_with("pal8")
}

fn parse_ratio(value: &str) -> Option<f64> {
    let (numerator, denominator) = value.split_once('/').or_else(|| value.split_once(':'))?;
    let numerator: f64 = numerator.parse().ok()?;
    let denominator: f64 = denominator.parse().ok()?;
    (denominator != 0.0).then_some(numerator / denominator)
}

#[cfg(test)]
mod tests {
    use super::square_pixel_dimensions;

    #[test]
    fn square_pixel_dimensions_apply_sar_before_quarter_rotation() {
        assert_eq!(square_pixel_dimensions(640, 360, 1.0, false), (640, 360));
        assert_eq!(
            square_pixel_dimensions(720, 576, 16.0 / 15.0, false),
            (768, 576)
        );
        assert_eq!(
            square_pixel_dimensions(720, 576, 16.0 / 15.0, true),
            (576, 768)
        );
    }
}
