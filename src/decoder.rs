use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::thread::{self, JoinHandle};

use anyhow::{anyhow, bail, Context, Result};

use crate::geometry::CropRect;

const MAX_DECODE_FRAME_BYTES: usize = 512 * 1024 * 1024;
use crate::probe::VideoInfo;

/// Owns the FFmpeg subprocess and one reusable RGB/RGBA frame buffer.
pub struct FfmpegDecoder {
    child: Option<Child>,
    stdout: ChildStdout,
    stderr_reader: Option<JoinHandle<io::Result<String>>>,
    frame: Vec<u8>,
    finished: bool,
}

impl FfmpegDecoder {
    pub fn new(
        input: &Path,
        info: &VideoInfo,
        width: u16,
        height: u16,
        output_fps: Option<f64>,
        crop: Option<CropRect>,
    ) -> Result<Self> {
        let channels = if info.has_alpha { 4usize } else { 3usize };
        let frame_bytes = usize::from(width)
            .checked_mul(usize::from(height))
            .and_then(|cells| cells.checked_mul(channels))
            .filter(|bytes| *bytes <= MAX_DECODE_FRAME_BYTES)
            .ok_or_else(|| anyhow!("frame buffer size overflow"))?;
        let scale = format!("scale={width}:{height}:flags=lanczos");
        let pixel_format = if info.has_alpha { "rgba" } else { "rgb24" };
        let crop_prefix = crop
            .map(|crop| format!("{},", crop.filter()))
            .unwrap_or_default();
        let filter = if info.has_alpha {
            let prefix = output_fps
                .map(|fps| format!("fps={fps:.6},"))
                .unwrap_or_default();
            format!("{crop_prefix}{prefix}format=gbrap,premultiply=inplace=1,{scale},format=rgba")
        } else if let Some(fps) = output_fps {
            format!("{crop_prefix}fps={fps:.6},{scale},format=rgb24")
        } else {
            format!("{crop_prefix}{scale},format=rgb24")
        };

        let mut command = Command::new("ffmpeg");
        command.args(["-hide_banner", "-loglevel", "error", "-xerror", "-nostdin"]);
        if info.alpha_mode && info.codec == "vp9" {
            command.args(["-c:v", "libvpx-vp9"]);
        } else if info.alpha_mode && info.codec == "vp8" {
            command.args(["-c:v", "libvpx"]);
        }
        let mut child = command
            .args(["-i"])
            .arg(input)
            .args([
                "-map",
                "0:v:0",
                "-an",
                "-sn",
                "-dn",
                "-vf",
                &filter,
                "-fps_mode",
                "passthrough",
                "-f",
                "rawvideo",
                "-pix_fmt",
                pixel_format,
                "pipe:1",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| {
                if error.kind() == io::ErrorKind::NotFound {
                    anyhow!("ffmpeg was not found. Install FFmpeg and ensure it is on PATH.")
                } else {
                    anyhow!(error).context("could not start ffmpeg")
                }
            })?;
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            bail!("could not open FFmpeg frame pipe");
        };
        let Some(stderr) = child.stderr.take() else {
            let _ = child.kill();
            let _ = child.wait();
            bail!("could not open FFmpeg diagnostic pipe");
        };
        let stderr_reader = match thread::Builder::new()
            .name("ffmpeg-stderr".to_owned())
            .spawn(move || drain_stderr(stderr))
        {
            Ok(reader) => reader,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error).context("could not start FFmpeg diagnostic reader");
            }
        };

        Ok(Self {
            child: Some(child),
            stdout,
            stderr_reader: Some(stderr_reader),
            frame: vec![0; frame_bytes],
            finished: false,
        })
    }

    pub fn next_frame(&mut self) -> Result<Option<&[u8]>> {
        if self.finished {
            return Ok(None);
        }
        let mut filled = 0;
        while filled < self.frame.len() {
            match self.stdout.read(&mut self.frame[filled..]) {
                Ok(0) if filled == 0 => {
                    self.finish_child()?;
                    return Ok(None);
                }
                Ok(0) => {
                    let partial = filled;
                    self.finish_child()?;
                    bail!(
                        "ffmpeg ended in the middle of a frame ({partial} of {} bytes)",
                        self.frame.len()
                    );
                }
                Ok(read) => filled += read,
                Err(error) => {
                    self.stop_child();
                    return Err(error).context("failed reading a frame from ffmpeg");
                }
            }
        }
        Ok(Some(&self.frame))
    }

    fn finish_child(&mut self) -> Result<()> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        let mut child = self
            .child
            .take()
            .expect("decoder child must be active until EOF");
        let status = match child.wait() {
            Ok(status) => status,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(reader) = self.stderr_reader.take() {
                    let _ = reader.join();
                }
                return Err(error).context("could not wait for ffmpeg");
            }
        };
        let diagnostics = self
            .stderr_reader
            .take()
            .expect("FFmpeg diagnostic reader must be active until EOF")
            .join()
            .map_err(|_| anyhow!("FFmpeg diagnostic reader panicked"))??;
        check_status(status, &diagnostics)
    }

    pub fn stop_child(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(reader) = self.stderr_reader.take() {
            let _ = reader.join();
        }
        self.finished = true;
    }
}

impl Drop for FfmpegDecoder {
    fn drop(&mut self) {
        self.stop_child();
    }
}

fn drain_stderr(mut stderr: ChildStderr) -> io::Result<String> {
    const MAX_DIAGNOSTICS: usize = 8 * 1024;
    let mut diagnostics = Vec::with_capacity(MAX_DIAGNOSTICS);
    let mut buffer = [0; 4096];
    loop {
        let read = stderr.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        let remaining = MAX_DIAGNOSTICS.saturating_sub(diagnostics.len());
        diagnostics.extend_from_slice(&buffer[..read.min(remaining)]);
    }
    Ok(String::from_utf8_lossy(&diagnostics).trim().to_owned())
}

fn check_status(status: ExitStatus, diagnostics: &str) -> Result<()> {
    if status.success() {
        if diagnostics.is_empty() {
            Ok(())
        } else {
            bail!("ffmpeg reported a decode or input error: {diagnostics}")
        }
    } else {
        if diagnostics.is_empty() {
            bail!("ffmpeg decoder failed with {status}")
        }
        bail!("ffmpeg decoder failed with {status}: {diagnostics}")
    }
}
