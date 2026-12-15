use crate::config::Config;
use crate::fs_ops::MediaKind;
use fast_image_resize::images::Image as FirImage;
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use image::{ImageDecoder, ImageReader};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

pub const THUMB_MAX_EDGE: u32 = 320;
pub const STRIP_MAX_EDGE: u32 = 280;
pub const STRIP_FRAME_COUNT: usize = 6;

const HTH_MAGIC: &[u8; 4] = b"HTH1";
const HTS_MAGIC: &[u8; 4] = b"HTS1";

#[derive(Debug, Clone)]
pub struct DecodedThumb {
    pub cache_key: String,
    pub width: u32,
    pub height: u32,
    pub duration_ms: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct StripFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct DecodedStrip {
    pub cache_key: String,
    pub frames: Vec<StripFrame>,
}

struct ThumbJob {
    path: PathBuf,
    ext_lower: String,
    size: u64,
    mtime_secs: i64,
    mtime_nanos: u32,
    generation: u64,
    current_gen: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
    callback: Box<dyn FnOnce(DecodedThumb) + Send>,
}

struct StripJob {
    path: PathBuf,
    size: u64,
    mtime_secs: i64,
    mtime_nanos: u32,
    duration_ms: u32,
    cancelled: Arc<HoverCancel>,
    callback: Box<dyn FnOnce(DecodedStrip) + Send>,
}

// A strip may be seeking in a long GOP when the pointer leaves. Kill that
// process immediately, but always let the worker drain stdout and reap it.
#[derive(Default)]
pub struct HoverCancel {
    stopped: AtomicBool,
    child: Mutex<Option<std::process::Child>>,
}

impl HoverCancel {
    pub fn cancelled(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }

    pub fn cancel(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        if let Some(child) = self.child.lock().unwrap().as_mut() {
            let _ = child.kill();
        }
    }

    fn capture(&self, cmd: &mut Command) -> Option<Vec<u8>> {
        use std::io::Read;
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut pipe = child.stdout.take().unwrap();
        {
            let mut slot = self.child.lock().unwrap();
            if self.cancelled() {
                let _ = child.kill();
            }
            *slot = Some(child);
        }
        let mut data = Vec::new();
        let read = pipe.read_to_end(&mut data);
        drop(pipe);
        let mut child = self.child.lock().unwrap().take().unwrap();
        let ok = child.wait().ok()?.success();
        (ok && read.is_ok() && !self.cancelled()).then_some(data)
    }
}

struct Semaphore {
    state: Mutex<usize>,
    cvar: Condvar,
}

impl Semaphore {
    fn new(permits: usize) -> Self {
        Self {
            state: Mutex::new(permits),
            cvar: Condvar::new(),
        }
    }

    fn acquire(&self) -> SemaphoreGuard<'_> {
        let mut count = self.state.lock().unwrap();
        while *count == 0 {
            count = self.cvar.wait(count).unwrap();
        }
        *count -= 1;
        SemaphoreGuard { sem: self }
    }
}

struct SemaphoreGuard<'a> {
    sem: &'a Semaphore,
}

impl Drop for SemaphoreGuard<'_> {
    fn drop(&mut self) {
        let mut count = self.sem.state.lock().unwrap();
        *count += 1;
        self.sem.cvar.notify_one();
    }
}

pub struct ThumbEngine {
    thumb_queue: Arc<(Mutex<Vec<ThumbJob>>, Condvar)>,
    strip_queue: Arc<(Mutex<Vec<StripJob>>, Condvar)>,
}

impl ThumbEngine {
    pub fn new() -> Arc<Self> {
        let _ = Config::ensure_dirs();
        let thumb_queue: Arc<(Mutex<Vec<ThumbJob>>, Condvar)> =
            Arc::new((Mutex::new(Vec::with_capacity(128)), Condvar::new()));
        let strip_queue: Arc<(Mutex<Vec<StripJob>>, Condvar)> =
            Arc::new((Mutex::new(Vec::with_capacity(16)), Condvar::new()));
        let ffmpeg_sem = Arc::new(Semaphore::new(3));

        let worker_count = thread::available_parallelism()
            .map(|n| n.get().clamp(2, 8))
            .unwrap_or(4);

        for i in 0..worker_count {
            let q = Arc::clone(&thumb_queue);
            let sem = Arc::clone(&ffmpeg_sem);
            let _ = thread::Builder::new()
                .name(format!("hfile-thumb-{}", i))
                .spawn(move || thumb_worker_loop(q, sem));
        }

        for i in 0..2 {
            let q = Arc::clone(&strip_queue);
            let sem = Arc::clone(&ffmpeg_sem);
            let _ = thread::Builder::new()
                .name(format!("hfile-strip-{}", i))
                .spawn(move || strip_worker_loop(q, sem));
        }

        Arc::new(Self {
            thumb_queue,
            strip_queue,
        })
    }

    pub fn submit_thumb<F>(
        &self,
        path: PathBuf,
        ext_lower: String,
        size: u64,
        mtime_secs: i64,
        mtime_nanos: u32,
        current_gen: Arc<AtomicU64>,
        cancelled: Arc<AtomicBool>,
        callback: F,
    ) where
        F: FnOnce(DecodedThumb) + Send + 'static,
    {
        let (lock, cvar) = &*self.thumb_queue;
        let mut q = lock.lock().unwrap();
        // Keep queue bounded by pruning cancelled/stale entries if large
        if q.len() > 256 {
            q.retain(|j| {
                !j.cancelled.load(Ordering::Relaxed)
                    && j.generation == j.current_gen.load(Ordering::Relaxed)
            });
        }
        q.push(ThumbJob {
            path,
            ext_lower,
            size,
            mtime_secs,
            mtime_nanos,
            generation: current_gen.load(Ordering::Relaxed),
            current_gen,
            cancelled,
            callback: Box::new(callback),
        });
        cvar.notify_one();
    }

    pub fn submit_video_strip<F>(
        &self,
        path: PathBuf,
        size: u64,
        mtime_secs: i64,
        mtime_nanos: u32,
        duration_ms: u32,
        cancelled: Arc<HoverCancel>,
        callback: F,
    ) where
        F: FnOnce(DecodedStrip) + Send + 'static,
    {
        let (lock, cvar) = &*self.strip_queue;
        let mut q = lock.lock().unwrap();
        q.retain(|j| !j.cancelled.cancelled());
        q.push(StripJob {
            path,
            size,
            mtime_secs,
            mtime_nanos,
            duration_ms,
            cancelled,
            callback: Box::new(callback),
        });
        cvar.notify_one();
    }
}

pub fn make_cache_key(path: &Path, size: u64, mtime_secs: i64, mtime_nanos: u32) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(path.as_os_str().as_encoded_bytes());
    hasher.update(&size.to_le_bytes());
    hasher.update(&mtime_secs.to_le_bytes());
    hasher.update(&mtime_nanos.to_le_bytes());
    hasher.update(&THUMB_MAX_EDGE.to_le_bytes());
    hasher.finalize().to_hex()[..24].to_owned()
}

fn thumb_worker_loop(queue: Arc<(Mutex<Vec<ThumbJob>>, Condvar)>, ffmpeg_sem: Arc<Semaphore>) {
    let mut resizer = Resizer::new();
    let (lock, cvar) = &*queue;

    loop {
        let job = {
            let mut q = lock.lock().unwrap();
            loop {
                // LIFO pop: newest visible items always decode first.
                if let Some(j) = q.pop() {
                    break j;
                }
                if resizer.size_of_internal_buffers() > 0 {
                    let (guard, timeout) = cvar
                        .wait_timeout(q, std::time::Duration::from_millis(250))
                        .unwrap();
                    q = guard;
                    if timeout.timed_out() {
                        resizer.reset_internal_buffers();
                    }
                } else {
                    q = cvar.wait(q).unwrap();
                }
            }
        };

        let stale = || {
            job.cancelled.load(Ordering::Relaxed)
                || job.generation != job.current_gen.load(Ordering::Relaxed)
        };
        if stale() {
            continue;
        }

        let key = make_cache_key(&job.path, job.size, job.mtime_secs, job.mtime_nanos);
        let cache_file = Config::thumb_cache_dir().join(format!("{}.hth", key));

        let decoded = read_hth(&cache_file).or_else(|| {
            let (w, h, dur, rgba) = if MediaKind::is_video(&job.ext_lower) {
                let _guard = ffmpeg_sem.acquire();
                if stale() {
                    return None;
                }
                decode_video_thumb(&job.path)?
            } else {
                let (w, h, rgba) = decode_image_thumb(&job.path, &mut resizer)?;
                (w, h, 0, rgba)
            };
            if stale() {
                return None;
            }
            let _ = write_hth(&cache_file, w, h, dur, &rgba);
            Some((w, h, dur, rgba))
        });
        if let Some((width, height, duration_ms, rgba)) = decoded.filter(|_| !stale()) {
            (job.callback)(DecodedThumb {
                cache_key: key,
                width,
                height,
                duration_ms,
                rgba,
            });
        }
    }
}

fn strip_worker_loop(queue: Arc<(Mutex<Vec<StripJob>>, Condvar)>, ffmpeg_sem: Arc<Semaphore>) {
    let (lock, cvar) = &*queue;
    loop {
        let job = {
            let mut q = lock.lock().unwrap();
            loop {
                if let Some(j) = q.pop() {
                    break j;
                }
                q = cvar.wait(q).unwrap();
            }
        };

        if job.cancelled.cancelled() {
            continue;
        }

        let key = make_cache_key(&job.path, job.size, job.mtime_secs, job.mtime_nanos);
        let cache_file = Config::strip_cache_dir().join(format!("{}.hts", key));

        if let Some(frames) = read_hts(&cache_file) {
            if !job.cancelled.cancelled() && !frames.is_empty() {
                (job.callback)(DecodedStrip {
                    cache_key: key,
                    frames,
                });
            }
            continue;
        }

        let _guard = ffmpeg_sem.acquire();
        if job.cancelled.cancelled() {
            continue;
        }

        if let Some(frames) = extract_video_strip(&job.path, job.duration_ms, &job.cancelled) {
            if !frames.is_empty() {
                let _ = write_hts(&cache_file, &frames);
                if !job.cancelled.cancelled() {
                    (job.callback)(DecodedStrip {
                        cache_key: key,
                        frames,
                    });
                }
            }
        }
    }
}

fn decode_image_thumb(path: &Path, resizer: &mut Resizer) -> Option<(u32, u32, Vec<u8>)> {
    let reader = ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    let mut decoder = reader.into_decoder().ok()?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = image::DynamicImage::from_decoder(decoder).ok()?;
    img.apply_orientation(orientation);

    let (src_w, src_h) = (img.width(), img.height());
    if src_w == 0 || src_h == 0 {
        return None;
    }

    let rgba_img = img.into_rgba8();
    if src_w <= THUMB_MAX_EDGE && src_h <= THUMB_MAX_EDGE {
        return Some((src_w, src_h, rgba_img.into_raw()));
    }

    let scale = (THUMB_MAX_EDGE as f64 / src_w as f64).min(THUMB_MAX_EDGE as f64 / src_h as f64);
    let dst_w = ((src_w as f64 * scale).round() as u32).max(1);
    let dst_h = ((src_h as f64 * scale).round() as u32).max(1);

    let src_fir = FirImage::from_vec_u8(src_w, src_h, rgba_img.into_raw(), PixelType::U8x4).ok()?;
    let mut dst_fir = FirImage::new(dst_w, dst_h, PixelType::U8x4);
    let opts = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::CatmullRom));
    resizer.resize(&src_fir, &mut dst_fir, &opts).ok()?;

    Some((dst_w, dst_h, dst_fir.into_vec()))
}

fn decode_video_thumb(path: &Path) -> Option<(u32, u32, u32, Vec<u8>)> {
    // Fast single-process keyframe seek at 1.0s; also parses duration from stderr
    if let Some((w, h, dur, rgba)) = run_ffmpeg_single_frame(path, 1.0, THUMB_MAX_EDGE, None) {
        return Some((w, h, dur, rgba));
    }
    // Fallback for sub-1s clips
    run_ffmpeg_single_frame(path, 0.0, THUMB_MAX_EDGE, None)
}

fn run_ffmpeg_single_frame(
    path: &Path,
    seek_secs: f64,
    max_edge: u32,
    cancel: Option<&HoverCancel>,
) -> Option<(u32, u32, u32, Vec<u8>)> {
    let scale_filter = format!(
        "scale='min({},iw)':'min({},ih)':force_original_aspect_ratio=decrease",
        max_edge, max_edge
    );
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "info",
        "-threads",
        "2",
        "-filter_threads",
        "1",
        "-ss",
        &format!("{:.3}", seek_secs),
        "-i",
    ])
    .arg(path)
    .args([
        "-frames:v",
        "1",
        "-vf",
        &scale_filter,
        "-f",
        "image2pipe",
        "-vcodec",
        "ppm",
        "pipe:1",
    ]);
    if let Some(cancel) = cancel {
        let (w, h, rgba) = parse_ppm_to_rgba(&cancel.capture(&mut cmd)?)?;
        return Some((w, h, 0, rgba));
    }
    let output = cmd.stdin(Stdio::null()).output().ok()?;

    let duration_ms = parse_ffmpeg_duration_ms(&output.stderr);
    let (w, h, rgba) = parse_ppm_to_rgba(&output.stdout)?;
    Some((w, h, duration_ms, rgba))
}

fn extract_video_strip(
    path: &Path,
    known_duration_ms: u32,
    cancelled: &HoverCancel,
) -> Option<Vec<StripFrame>> {
    let duration_ms = if known_duration_ms > 0 {
        known_duration_ms
    } else {
        probe_duration_ms(path, cancelled)
    };
    let dur_secs = (duration_ms as f64) / 1000.0;
    let count = STRIP_FRAME_COUNT;

    let mut frames = Vec::with_capacity(count);
    for i in 0..count {
        if cancelled.cancelled() {
            return None;
        }
        let ts = dur_secs * (i as f64 + 0.5) / count as f64;
        if let Some((w, h, _, rgba)) =
            run_ffmpeg_single_frame(path, ts, STRIP_MAX_EDGE, Some(cancelled))
        {
            frames.push(StripFrame {
                width: w,
                height: h,
                rgba,
            });
        }
    }

    (!frames.is_empty() && !cancelled.cancelled()).then_some(frames)
}

fn probe_duration_ms(path: &Path, cancel: &HoverCancel) -> u32 {
    let out = cancel.capture(
        Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "default=noprint_wrappers=1:nokey=1",
            ])
            .arg(path),
    );
    if let Some(o) = out {
        if let Ok(s) = std::str::from_utf8(&o) {
            if let Ok(secs) = s.trim().parse::<f64>() {
                if secs.is_finite() && secs > 0.0 {
                    return (secs * 1000.0).min(u32::MAX as f64) as u32;
                }
            }
        }
    }
    0
}

fn parse_ffmpeg_duration_ms(stderr: &[u8]) -> u32 {
    let text = String::from_utf8_lossy(stderr);
    let Some(idx) = text.find("Duration:") else {
        return 0;
    };
    let rest = text[idx + 9..].trim_start();
    let token = rest.split(',').next().unwrap_or("").trim();
    let mut parts = token.split(':');
    let h: f64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0.0);
    let m: f64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0.0);
    let s: f64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0.0);
    let total = h * 3600.0 + m * 60.0 + s;
    if total.is_finite() && total > 0.0 {
        (total * 1000.0).min(u32::MAX as f64) as u32
    } else {
        0
    }
}

/// Parses binary PPM (`P6`) directly to tightly packed RGBA8.
fn parse_ppm_to_rgba(buf: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if buf.len() < 12 || &buf[..2] != b"P6" {
        return None;
    }
    let mut idx = 2usize;
    let mut tokens = Vec::with_capacity(3);
    while tokens.len() < 3 && idx < buf.len() {
        // Skip whitespace and comments
        while idx < buf.len() {
            if buf[idx] == b'#' {
                while idx < buf.len() && buf[idx] != b'\n' {
                    idx += 1;
                }
            } else if buf[idx].is_ascii_whitespace() {
                idx += 1;
            } else {
                break;
            }
        }
        let start = idx;
        while idx < buf.len() && !buf[idx].is_ascii_whitespace() && buf[idx] != b'#' {
            idx += 1;
        }
        if start == idx {
            return None;
        }
        let val: u32 = std::str::from_utf8(&buf[start..idx]).ok()?.parse().ok()?;
        tokens.push(val);
    }
    if tokens.len() < 3 || idx >= buf.len() {
        return None;
    }
    // Skip single whitespace delimiter after maxval
    if buf[idx].is_ascii_whitespace() {
        idx += 1;
    }
    let (w, h, maxval) = (tokens[0], tokens[1], tokens[2]);
    if w == 0 || h == 0 || maxval != 255 {
        return None;
    }
    let expected_rgb = (w as usize).checked_mul(h as usize)?.checked_mul(3)?;
    let rgb = buf.get(idx..idx + expected_rgb)?;
    let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
    for px in rgb.chunks_exact(3) {
        rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
    }
    Some((w, h, rgba))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffmpeg_metadata_and_ppm_binary_boundary() {
        assert_eq!(
            parse_ffmpeg_duration_ms(b"  Duration: 01:02:03.50, start: 0"),
            3_723_500
        );
        assert_eq!(parse_ffmpeg_duration_ms(b"Duration: N/A"), 0);
        // The first pixel is whitespace in ASCII, not another PPM separator.
        assert_eq!(
            parse_ppm_to_rgba(b"P6\n1 1\n255\n\x0a\x20\xff"),
            Some((1, 1, vec![10, 32, 255, 255]))
        );
        assert!(parse_ppm_to_rgba(b"P6\n2 1\n255\n\x01").is_none());
    }

    #[test]
    fn cache_round_trip_including_alpha() {
        let dir = std::env::temp_dir().join(format!("hfile-test-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let rgba = vec![255, 0, 0, 127, 0, 0, 255, 0];
        let path = dir.join("test.hth");
        write_hth(&path, 2, 1, 1234, &rgba).unwrap();
        assert_eq!(
            &fs::read(&path).unwrap()[..12],
            b"HTH1\x02\x00\x01\x00\xd2\x04\x00\x00"
        );
        assert_eq!(read_hth(&path), Some((2, 1, 1234, rgba.clone())));
        let frames = vec![
            StripFrame {
                width: 2,
                height: 1,
                rgba
            };
            STRIP_FRAME_COUNT
        ];
        let strip = dir.join("test.hts");
        write_hts(&strip, &frames).unwrap();
        let decoded = read_hts(&strip).unwrap();
        assert_eq!(decoded.len(), 6);
        assert_eq!(decoded[5].rgba, frames[5].rgba);
        fs::remove_dir_all(dir).unwrap();
    }
}

fn write_hth(path: &Path, w: u32, h: u32, duration_ms: u32, rgba: &[u8]) -> std::io::Result<()> {
    let encoded = qoi::encode_to_vec(rgba, w, h)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, format!("{:?}", e)))?;
    let mut out = Vec::with_capacity(12 + encoded.len());
    out.extend_from_slice(HTH_MAGIC);
    out.extend_from_slice(&(w as u16).to_le_bytes());
    out.extend_from_slice(&(h as u16).to_le_bytes());
    out.extend_from_slice(&duration_ms.to_le_bytes());
    out.extend_from_slice(&encoded);
    atomic_write(path, &out)
}

fn read_cache(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut file = fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    let mut data = Vec::with_capacity(meta.len() as usize);
    file.read_to_end(&mut data).ok()?;
    // Coalesce hits within the same hour to avoid writing on every bind.
    if meta
        .modified()
        .ok()?
        .elapsed()
        .is_ok_and(|d| d.as_secs() >= 3600)
    {
        let _ = file.set_modified(SystemTime::now());
    }
    Some(data)
}

fn read_hth(path: &Path) -> Option<(u32, u32, u32, Vec<u8>)> {
    let data = read_cache(path)?;
    if data.len() < 16 || &data[..4] != HTH_MAGIC {
        return None;
    }
    let w = u16::from_le_bytes([data[4], data[5]]) as u32;
    let h = u16::from_le_bytes([data[6], data[7]]) as u32;
    let duration_ms = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
    let (header, rgba) = qoi::decode_to_vec(&data[12..]).ok()?;
    if header.width != w || header.height != h {
        return None;
    }
    let rgba = if header.channels == qoi::Channels::Rgba {
        rgba
    } else {
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        for px in rgba.chunks_exact(3) {
            out.extend_from_slice(&[px[0], px[1], px[2], 255]);
        }
        out
    };
    Some((w, h, duration_ms, rgba))
}

fn write_hts(path: &Path, frames: &[StripFrame]) -> std::io::Result<()> {
    let mut out = Vec::with_capacity(64 * 1024);
    out.extend_from_slice(HTS_MAGIC);
    out.push(frames.len().min(255) as u8);
    for f in frames.iter().take(255) {
        let encoded = qoi::encode_to_vec(&f.rgba, f.width, f.height)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, format!("{:?}", e)))?;
        out.extend_from_slice(&(f.width as u16).to_le_bytes());
        out.extend_from_slice(&(f.height as u16).to_le_bytes());
        out.extend_from_slice(&(encoded.len() as u32).to_le_bytes());
        out.extend_from_slice(&encoded);
    }
    atomic_write(path, &out)
}

fn read_hts(path: &Path) -> Option<Vec<StripFrame>> {
    let data = read_cache(path)?;
    if data.len() < 6 || &data[..4] != HTS_MAGIC {
        return None;
    }
    let count = data[4] as usize;
    let mut idx = 5usize;
    let mut frames = Vec::with_capacity(count);
    for _ in 0..count {
        if idx + 8 > data.len() {
            return None;
        }
        let w = u16::from_le_bytes([data[idx], data[idx + 1]]) as u32;
        let h = u16::from_le_bytes([data[idx + 2], data[idx + 3]]) as u32;
        let len = u32::from_le_bytes([data[idx + 4], data[idx + 5], data[idx + 6], data[idx + 7]])
            as usize;
        idx += 8;
        let slice = data.get(idx..idx + len)?;
        idx += len;
        let (header, rgba) = qoi::decode_to_vec(slice).ok()?;
        if header.width != w || header.height != h || header.channels != qoi::Channels::Rgba {
            return None;
        }
        frames.push(StripFrame {
            width: w,
            height: h,
            rgba,
        });
    }
    Some(frames)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let tmp = path.with_extension(format!("tmp.{}.{}", std::process::id(), stamp));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn cache_usage_bytes() -> u64 {
    dir_size(&Config::thumb_cache_dir()) + dir_size(&Config::strip_cache_dir())
}

fn dir_size(dir: &Path) -> u64 {
    let Ok(rd) = fs::read_dir(dir) else {
        return 0;
    };
    rd.flatten()
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

pub fn clear_cache() -> u64 {
    let freed = cache_usage_bytes();
    for dir in [Config::thumb_cache_dir(), Config::strip_cache_dir()] {
        if let Ok(rd) = fs::read_dir(&dir) {
            for e in rd.flatten() {
                if e.path().is_file() {
                    let _ = fs::remove_file(e.path());
                }
            }
        }
    }
    freed
}

pub fn spawn_lazy_cache_prune(max_mb: u64) {
    let _ = thread::Builder::new()
        .name("hfile-cache-prune".into())
        .spawn(move || {
            thread::sleep(std::time::Duration::from_secs(4));
            // Linux nice values are per-thread. Do not slow down the GTK main loop.
            #[cfg(target_os = "linux")]
            unsafe {
                libc::nice(10);
            }
            let limit = max_mb.saturating_mul(1024 * 1024);
            let target = (limit as f64 * 0.8) as u64;
            let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
            let mut total = 0u64;
            for dir in [Config::thumb_cache_dir(), Config::strip_cache_dir()] {
                if let Ok(rd) = fs::read_dir(dir) {
                    for e in rd.flatten() {
                        if let Ok(m) = e.metadata() {
                            if m.is_file() {
                                let len = m.len();
                                total = total.saturating_add(len);
                                let mt = m.modified().unwrap_or(UNIX_EPOCH);
                                files.push((e.path(), len, mt));
                            }
                        }
                    }
                }
            }
            if total <= limit {
                return;
            }
            files.sort_by_key(|f| f.2);
            for (p, len, _) in files {
                if total <= target {
                    break;
                }
                if fs::remove_file(p).is_ok() {
                    total = total.saturating_sub(len);
                }
            }
        });
}
