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
}

pub fn probe(input: &Path) -> Result<VideoInfo> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,codec_name,width,height,sample_aspect_ratio,avg_frame_rate,r_frame_rate,pix_fmt,duration,nb_frames,sample_rate,channels,start_time:stream_tags=rotate,alpha_mode:stream_side_data=rotation:format=duration,start_time",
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
        .find_map(|key| stream[*key].as_str().and_then(parse_ratio))
        .filter(|fps| fps.is_finite() && (0.1..=240.0).contains(fps))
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
    })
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
