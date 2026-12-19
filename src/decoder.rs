use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};

use crate::export_options::{ColorManagement, HwAccel, Scaler};
use crate::geometry::CropRect;

const MAX_DECODE_FRAME_BYTES: usize = 512 * 1024 * 1024;
use crate::probe::VideoInfo;

/// Owns the FFmpeg subprocess and one reusable RGB/RGBA frame buffer.
pub struct FfmpegDecoder {
    child: Arc<ChildControl>,
    stdout: ChildStdout,
    stderr_reader: Option<JoinHandle<io::Result<String>>>,
    frame: Vec<u8>,
    frame_bytes: usize,
    finished: bool,
}

struct ChildControl {
    child: Mutex<Option<Child>>,
    stopped: AtomicBool,
}

#[derive(Clone)]
pub struct FfmpegStopHandle(Arc<ChildControl>);

impl FfmpegStopHandle {
    pub fn stop(&self) {
        self.0.stopped.store(true, Ordering::Release);
        let mut child = self
            .0
            .child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(mut child) = child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl FfmpegDecoder {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        input: &Path,
        info: &VideoInfo,
        width: u16,
        height: u16,
        output_fps: Option<f64>,
        crop: Option<CropRect>,
        scaler: Scaler,
        hwaccel: HwAccel,
    ) -> Result<Self> {
        // The fps filter can synthesize a trailing duplicate for a one-frame
        // source. Keep that input to one decoded frame; the output container
        // still receives the requested nominal frame rate.
        let output_fps = output_fps.filter(|_| info.frame_count != Some(1));
        let channels = if info.has_alpha { 4usize } else { 3usize };
        let frame_bytes = usize::from(width)
            .checked_mul(usize::from(height))
            .and_then(|cells| cells.checked_mul(channels))
            .filter(|bytes| *bytes <= MAX_DECODE_FRAME_BYTES)
            .ok_or_else(|| anyhow!("frame buffer size overflow"))?;
        let (_, _, primaries) = info.output_color_tags();
        let accurate_input_matrix = if info.pixel_format.starts_with("rgb")
            || info.pixel_format.starts_with("bgr")
            || info.pixel_format.starts_with("gbr")
        {
            "gbr"
        } else {
            info.ffmpeg_input_matrix()
        };
        let rgb_format = if info.has_alpha { "gbrap" } else { "gbrp" };
        let scale = if info.color_management == ColorManagement::Accurate {
            format!(
                "zscale=matrixin={}:rangein={}:transferin={}:primariesin={}:matrix=gbr:range=full:transfer=iec61966-2-1:primaries=bt709,format={rgb_format},scale={width}:{height}:flags={}",
                accurate_input_matrix,
                info.ffmpeg_input_range(),
                info.effective_input_transfer(),
                info.effective_input_primaries(),
                scaler.ffmpeg_name(),
            )
        } else {
            format!(
                "scale={width}:{height}:flags={}:in_color_matrix={}:in_range={}:out_range=pc:in_primaries={primaries}:out_primaries={primaries}",
                scaler.ffmpeg_name(),
                info.ffmpeg_input_matrix(),
                info.ffmpeg_input_range(),
            )
        };
        let pixel_format = if info.has_alpha { "rgba" } else { "rgb24" };
        let crop_prefix = crop
            .map(|crop| format!("{},", crop.filter()))
            .unwrap_or_default();
        if info.is_hdr() && info.has_alpha {
            bail!("HDR conversion for alpha-bearing input is not supported");
        }
        let filter = if info.is_hdr() && info.color_management == ColorManagement::Accurate {
            require_hdr_filters()?;
            let prefix = output_fps
                .map(|fps| format!("fps={fps:.6},"))
                .unwrap_or_default();
            format!(
                "{crop_prefix}{prefix}zscale=matrixin={}:rangein={}:transferin={}:primariesin={}:matrix=gbr:range=full:transfer=linear:primaries=bt709:npl=100,format=gbrpf32le,tonemap=tonemap=mobius:desat=0,zscale=matrix=gbr:range=full:transfer=iec61966-2-1:primaries=bt709,format=gbrp,scale={width}:{height}:flags={},format=rgb24",
                accurate_input_matrix,
                info.ffmpeg_input_range(),
                info.effective_input_transfer(),
                info.effective_input_primaries(),
                scaler.ffmpeg_name(),
            )
        } else if info.is_hdr() {
            require_hdr_filters()?;
            let prefix = output_fps
                .map(|fps| format!("fps={fps:.6},"))
                .unwrap_or_default();
            format!(
                "{crop_prefix}{prefix}zscale=transfer=linear:npl=100,format=gbrpf32le,tonemap=tonemap=mobius:desat=0,zscale=transfer=bt709:primaries=bt709:matrix=bt709:range=full,scale={width}:{height}:flags={}:in_color_matrix=bt709:in_range=pc:out_range=pc:in_primaries=bt709:out_primaries=bt709,format=rgb24",
                scaler.ffmpeg_name(),
            )
        } else if info.has_alpha {
            let prefix = output_fps
                .map(|fps| format!("fps={fps:.6},"))
                .unwrap_or_default();
            if info.color_management == ColorManagement::Accurate {
                let (convert, resize) = scale
                    .split_once(",scale=")
                    .expect("accurate color conversion includes a scale stage");
                format!(
                    "{crop_prefix}{prefix}{convert},premultiply=inplace=1,scale={resize},format=rgba"
                )
            } else {
                format!(
                    "{crop_prefix}{prefix}format=gbrap,premultiply=inplace=1,{scale},format=rgba"
                )
            }
        } else if let Some(fps) = output_fps {
            format!("{crop_prefix}fps={fps:.6},{scale},format=rgb24")
        } else {
            format!("{crop_prefix}{scale},format=rgb24")
        };

        let mut command = Command::new("ffmpeg");
        command.args(["-hide_banner", "-loglevel", "error", "-xerror", "-nostdin"]);
        if let Some(accel) = hwaccel.ffmpeg_name() {
            if hwaccel != HwAccel::Auto {
                require_hwaccel(accel)?;
            }
            command.args(["-hwaccel", accel]);
        }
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
            child: Arc::new(ChildControl {
                child: Mutex::new(Some(child)),
                stopped: AtomicBool::new(false),
            }),
            stdout,
            stderr_reader: Some(stderr_reader),
            frame: vec![0; frame_bytes],
            frame_bytes,
            finished: false,
        })
    }

    pub fn stop_handle(&self) -> FfmpegStopHandle {
        FfmpegStopHandle(Arc::clone(&self.child))
    }

    pub fn next_frame(&mut self) -> Result<Option<&[u8]>> {
        let frame = std::mem::take(&mut self.frame);
        match self.read_frame_into(frame)? {
            Some(frame) => {
                self.frame = frame;
                Ok(Some(&self.frame))
            }
            None => Ok(None),
        }
    }

    fn read_frame_into(&mut self, mut frame: Vec<u8>) -> Result<Option<Vec<u8>>> {
        if self.finished {
            return Ok(None);
        }
        if frame.len() != self.frame_bytes {
            frame.resize(self.frame_bytes, 0);
        }
        let mut filled = 0;
        while filled < frame.len() {
            match self.stdout.read(&mut frame[filled..]) {
                Ok(0) if filled == 0 => {
                    self.finish_child()?;
                    return Ok(None);
                }
                Ok(0) => {
                    let partial = filled;
                    self.finish_child()?;
                    bail!(
                        "ffmpeg ended in the middle of a frame ({partial} of {} bytes)",
                        frame.len()
                    );
                }
                Ok(read) => filled += read,
                Err(error) => {
                    self.stop_child();
                    return Err(error).context("failed reading a frame from ffmpeg");
                }
            }
        }
        Ok(Some(frame))
    }

    fn frame_bytes(&self) -> usize {
        self.frame_bytes
    }

    fn finish_child(&mut self) -> Result<()> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        let status = loop {
            if self.child.stopped.load(Ordering::Acquire) {
                break None;
            }
            let mut child = self
                .child
                .child
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(process) = child.as_mut() else {
                break None;
            };
            match process.try_wait() {
                Ok(Some(status)) => {
                    child.take();
                    break Some(status);
                }
                Ok(None) => {
                    drop(child);
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => {
                    if let Some(mut process) = child.take() {
                        let _ = process.kill();
                        let _ = process.wait();
                    }
                    if let Some(reader) = self.stderr_reader.take() {
                        let _ = reader.join();
                    }
                    return Err(error).context("could not wait for ffmpeg");
                }
            }
        };
        let diagnostics = self
            .stderr_reader
            .take()
            .expect("FFmpeg diagnostic reader must be active until EOF")
            .join()
            .map_err(|_| anyhow!("FFmpeg diagnostic reader panicked"))??;
        if self.child.stopped.load(Ordering::Acquire) {
            return Ok(());
        }
        let status = status.ok_or_else(|| anyhow!("FFmpeg process stopped without a status"))?;
        check_status(status, &diagnostics)
    }

    pub fn stop_child(&mut self) {
        FfmpegStopHandle(Arc::clone(&self.child)).stop();
        if let Some(reader) = self.stderr_reader.take() {
            let _ = reader.join();
        }
        self.finished = true;
    }
}

fn require_hdr_filters() -> Result<()> {
    let output = Command::new("ffmpeg")
        .args(["-hide_banner", "-filters"])
        .output()
        .map_err(|error| anyhow!(error).context("could not inspect FFmpeg HDR filters"))?;
    if !output.status.success() {
        bail!("ffmpeg could not list filters required for HDR conversion");
    }
    let filters = String::from_utf8_lossy(&output.stdout);
    for required in ["zscale", "tonemap"] {
        if !filters
            .lines()
            .any(|line| line.split_whitespace().nth(1) == Some(required))
        {
            bail!("HDR input needs the FFmpeg `{required}` filter; install an FFmpeg build with zimg and tone-map support");
        }
    }
    Ok(())
}

fn require_hwaccel(name: &str) -> Result<()> {
    let output = Command::new("ffmpeg")
        .args(["-hide_banner", "-hwaccels"])
        .output()
        .map_err(|error| anyhow!(error).context("could not inspect FFmpeg hardware decoders"))?;
    if !output.status.success() {
        bail!("ffmpeg could not list hardware acceleration backends");
    }
    let listing = String::from_utf8_lossy(&output.stdout);
    if listing.lines().any(|line| line.trim() == name) {
        Ok(())
    } else {
        bail!("requested FFmpeg hardware decode backend `{name}` is not listed in this build")
    }
}

enum ReadAheadMessage {
    Frame(Vec<u8>, Duration),
    End,
    Error(anyhow::Error),
}

/// A bounded decoder read-ahead stage with reusable raw frame buffers.
/// Rendering remains in the caller so stateful operations stay ordered.
pub struct FrameReadAhead {
    receiver: Option<Receiver<ReadAheadMessage>>,
    recycle: Option<SyncSender<Vec<u8>>>,
    stop: FfmpegStopHandle,
    cancelled: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl FrameReadAhead {
    pub fn new(mut decoder: FfmpegDecoder) -> Result<Self> {
        let frame_bytes = decoder.frame_bytes();
        let stop = decoder.stop_handle();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        let (sender, receiver) = mpsc::sync_channel(1);
        let (recycle, recycled) = mpsc::sync_channel(2);
        let thread = thread::Builder::new()
            .name("vid2ascii-decode-ahead".to_owned())
            .spawn(move || {
                let mut free =
                    std::collections::VecDeque::from([vec![0; frame_bytes], vec![0; frame_bytes]]);
                while !worker_cancelled.load(Ordering::Acquire) {
                    if free.is_empty() {
                        match recycled.recv_timeout(Duration::from_millis(20)) {
                            Ok(frame) => free.push_back(frame),
                            Err(mpsc::RecvTimeoutError::Timeout) => continue,
                            Err(mpsc::RecvTimeoutError::Disconnected) => return,
                        }
                    }
                    let buffer = free.pop_front().expect("free frame buffer available");
                    let decode_start = Instant::now();
                    match decoder.read_frame_into(buffer) {
                        Ok(Some(frame)) => {
                            if sender
                                .send(ReadAheadMessage::Frame(frame, decode_start.elapsed()))
                                .is_err()
                            {
                                return;
                            }
                        }
                        Ok(None) => {
                            let _ = sender.send(ReadAheadMessage::End);
                            return;
                        }
                        Err(error) => {
                            let _ = sender.send(ReadAheadMessage::Error(error));
                            return;
                        }
                    }
                }
                decoder.stop_child();
            })
            .context("could not start FFmpeg read-ahead thread")?;
        Ok(Self {
            receiver: Some(receiver),
            recycle: Some(recycle),
            stop,
            cancelled,
            thread: Some(thread),
        })
    }

    pub fn next_frame(&mut self) -> Result<Option<(Vec<u8>, Duration)>> {
        match self
            .receiver
            .as_ref()
            .expect("read-ahead receiver is active")
            .recv()
        {
            Ok(ReadAheadMessage::Frame(frame, elapsed)) => Ok(Some((frame, elapsed))),
            Ok(ReadAheadMessage::End) => Ok(None),
            Ok(ReadAheadMessage::Error(error)) => Err(error),
            Err(_) => Err(anyhow!("FFmpeg read-ahead thread stopped unexpectedly")),
        }
    }

    pub fn recycle(&self, frame: Vec<u8>) -> Result<()> {
        // The producer may already have observed EOF or sent a decode error
        // while the final delivered frame is still being rendered. The next
        // `next_frame` call reports that terminal message.
        if let Some(recycle) = self.recycle.as_ref() {
            let _ = recycle.send(frame);
        }
        Ok(())
    }
}

impl Drop for FrameReadAhead {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        self.stop.stop();
        self.receiver.take();
        self.recycle.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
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

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};

    use super::{ChildControl, FfmpegStopHandle};

    #[test]
    fn stop_handle_kills_and_reaps_ffmpeg() {
        let child = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-re",
                "-f",
                "lavfi",
                "-i",
                "color=size=16x16:rate=1",
                "-f",
                "null",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("ffmpeg is required for decoder tests");
        let control = std::sync::Arc::new(ChildControl {
            child: std::sync::Mutex::new(Some(child)),
            stopped: std::sync::atomic::AtomicBool::new(false),
        });
        FfmpegStopHandle(std::sync::Arc::clone(&control)).stop();
        assert!(control.stopped.load(std::sync::atomic::Ordering::Acquire));
        assert!(control
            .child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none());
    }
}
