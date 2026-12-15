//! Live video playback (`ffmpeg` MJPEG pipe) and continuous Wayland desktop screen
//! streaming (`grim`) into `ratatui-image` Sixel/Kitty/iTerm2/Halfblocks viewports.

use image::{DynamicImage, ImageFormat};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tokio::task::AbortHandle;

const MAX_MJPEG_BUFFER_BYTES: usize = 16 * 1024 * 1024;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// Control request queued from TUI state to the async event loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaStreamRequest {
    Video { source: String, fps: u8 },
    LiveDesktop { fps: u8 },
    Stop,
}

/// Decoded high-resolution frame pushed by a background video or screen stream.
#[derive(Clone)]
pub struct StreamFrame {
    pub title: String,
    pub subtitle: String,
    pub is_video: bool,
    pub image: Arc<DynamicImage>,
    pub fps: u8,
    pub frame_num: u64,
}

impl std::fmt::Debug for StreamFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamFrame")
            .field("title", &self.title)
            .field("subtitle", &self.subtitle)
            .field("is_video", &self.is_video)
            .field("dims", &(self.image.width(), self.image.height()))
            .field("fps", &self.fps)
            .field("frame_num", &self.frame_num)
            .finish()
    }
}

/// Active background streamer handle; dropping it cleanly aborts tasks and kills child processes.
pub struct MediaStreamHandle {
    abort: AbortHandle,
    paused: Arc<AtomicBool>,
    pub rx: watch::Receiver<Option<StreamFrame>>,
    pub status_rx: mpsc::UnboundedReceiver<String>,
}

impl Drop for MediaStreamHandle {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

impl MediaStreamHandle {
    /// Toggle paused state cleanly without closing the underlying pipeline.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }

    /// Await the next decoded frame (`watch` automatically drops stale intermediate frames).
    pub async fn wait_frame(&mut self) -> Option<StreamFrame> {
        if self.rx.changed().await.is_err() {
            return None;
        }
        self.rx.borrow_and_update().clone()
    }

    /// Receive an informational/error status notice from the worker task.
    pub async fn recv_status(&mut self) -> Option<String> {
        self.status_rx.recv().await
    }
}

/// Find JPEG SOI (`0xFF 0xD8`) and matching EOI (`0xFF 0xD9`) in `buf`, returning one full frame.
pub fn extract_next_jpeg(buf: &mut Vec<u8>) -> Option<Vec<u8>> {
    let soi = buf.windows(2).position(|w| w == [0xFF, 0xD8])?;
    if soi > 0 {
        buf.drain(..soi);
    }
    let eoi_rel = buf[2..].windows(2).position(|w| w == [0xFF, 0xD9])?;
    let end = 2 + eoi_rel + 2;
    let frame: Vec<u8> = buf.drain(..end).collect();
    Some(frame)
}

/// Spawn a live video/stream decoder using `ffmpeg` piping MJPEG frames at `fps`.
pub fn spawn_video_stream(source: String, fps: u8) -> MediaStreamHandle {
    let fps = fps.clamp(1, 24);
    let (tx, rx) = watch::channel(None);
    let (status_tx, status_rx) = mpsc::unbounded_channel();
    let paused = Arc::new(AtomicBool::new(false));
    let paused_worker = Arc::clone(&paused);

    let title = Path::new(&source)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(&source)
        .to_owned();

    let handle = tokio::spawn(async move {
        let vf = format!("fps={fps},scale='min(960,iw)':-2");
        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-re",
            "-i",
            &source,
            "-vf",
            &vf,
            "-f",
            "image2pipe",
            "-vcodec",
            "mjpeg",
            "-q:v",
            "5",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                let _ = status_tx.send(format!("Video stream failed (ffmpeg): {err}"));
                return;
            }
        };

        let Some(mut stdout) = child.stdout.take() else {
            let _ = status_tx.send("Video stream failed: missing ffmpeg stdout".to_owned());
            return;
        };

        let mut buf = Vec::with_capacity(256 * 1024);
        let mut chunk = vec![0u8; STREAM_CHUNK_BYTES];
        let mut frame_num = 0u64;

        loop {
            match stdout.read(&mut chunk).await {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.len() > MAX_MJPEG_BUFFER_BYTES {
                        let keep_from = buf.len().saturating_sub(256 * 1024);
                        buf.drain(..keep_from);
                    }
                    while let Some(jpeg) = extract_next_jpeg(&mut buf) {
                        if paused_worker.load(Ordering::Relaxed) {
                            continue;
                        }
                        if let Ok(img) =
                            image::load_from_memory_with_format(&jpeg, ImageFormat::Jpeg)
                        {
                            frame_num = frame_num.wrapping_add(1);
                            let _ = tx.send(Some(StreamFrame {
                                title: title.clone(),
                                subtitle: format!("{source} · frame #{frame_num} · {fps}fps"),
                                is_video: true,
                                image: Arc::new(img),
                                fps,
                                frame_num,
                            }));
                        }
                    }
                }
                Err(err) => {
                    let _ = status_tx.send(format!("Video stream read error: {err}"));
                    return;
                }
            }
        }

        if let Ok(output) = child.wait_with_output().await {
            if !output.status.success() {
                let err_msg = String::from_utf8_lossy(&output.stderr);
                let msg = err_msg.trim();
                let notice = if msg.is_empty() {
                    format!("Video playback exited ({})", output.status)
                } else {
                    format!("Video playback error: {msg}")
                };
                let _ = status_tx.send(notice);
            } else {
                let _ = status_tx.send(format!("Video finished: {title}"));
            }
        }
    });

    MediaStreamHandle {
        abort: handle.abort_handle(),
        paused,
        rx,
        status_rx,
    }
}

/// Spawn a continuous Wayland desktop screen capture stream (`grim -t jpeg -q 70 -`).
pub fn spawn_desktop_stream(fps: u8) -> MediaStreamHandle {
    let fps = fps.clamp(1, 10);
    let interval_ms = (1000 / u64::from(fps)).max(100);
    let (tx, rx) = watch::channel(None);
    let (status_tx, status_rx) = mpsc::unbounded_channel();
    let paused = Arc::new(AtomicBool::new(false));
    let paused_worker = Arc::clone(&paused);

    let handle = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(interval_ms));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut frame_num = 0u64;

        loop {
            tick.tick().await;
            if paused_worker.load(Ordering::Relaxed) {
                continue;
            }
            let out = Command::new("grim")
                .args(["-t", "jpeg", "-q", "70", "-"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .output()
                .await;
            match out {
                Ok(o) if o.status.success() => {
                    if let Ok(img) =
                        image::load_from_memory_with_format(&o.stdout, ImageFormat::Jpeg)
                    {
                        frame_num = frame_num.wrapping_add(1);
                        let _ = tx.send(Some(StreamFrame {
                            title: "Live Desktop Screen".to_owned(),
                            subtitle: format!("Wayland stream · {fps}fps · frame #{frame_num}"),
                            is_video: false,
                            image: Arc::new(img),
                            fps,
                            frame_num,
                        }));
                    }
                }
                Ok(o) => {
                    let err_msg = String::from_utf8_lossy(&o.stderr);
                    let msg = err_msg.trim();
                    let notice = if msg.is_empty() {
                        format!("Desktop capture stopped ({})", o.status)
                    } else {
                        format!("Desktop capture failed (grim): {msg}")
                    };
                    let _ = status_tx.send(notice);
                    return;
                }
                Err(err) => {
                    let _ = status_tx.send(format!("Desktop capture failed (grim): {err}"));
                    return;
                }
            }
        }
    });

    MediaStreamHandle {
        abort: handle.abort_handle(),
        paused,
        rx,
        status_rx,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_next_jpeg_handles_split_chunks_garbage_and_back_to_back_frames() {
        let f1 = vec![0xFF, 0xD8, 0x01, 0x02, 0xFF, 0xD9];
        let f2 = vec![0xFF, 0xD8, 0xAA, 0xBB, 0xCC, 0xFF, 0xD9];
        let mut buf = vec![0x00, 0x11, 0x22];
        buf.extend_from_slice(&f1[..4]);
        assert!(extract_next_jpeg(&mut buf).is_none());

        buf.extend_from_slice(&f1[4..]);
        buf.extend_from_slice(&f2);
        buf.extend_from_slice(&[0xFF, 0xD8, 0x99]); // partial third frame

        assert_eq!(extract_next_jpeg(&mut buf), Some(f1));
        assert_eq!(extract_next_jpeg(&mut buf), Some(f2));
        assert!(extract_next_jpeg(&mut buf).is_none());
        assert_eq!(buf, vec![0xFF, 0xD8, 0x99]);
    }
}
