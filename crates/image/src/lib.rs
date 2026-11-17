//! Decoding for inline images (`docs/specs/inline-images.md` section 2, ADR
//! 0129).
//!
//! The engine (vt-core) never decodes: it hands out [`DecodeJob`]s with the
//! transmitted bytes and the size it already validated. This crate turns
//! them into premultiplied sRGB RGBA pixels ([`Pixels`], an
//! [`ImagePixels`]) on its own worker threads, so the pane's parser thread
//! never waits for a decode.
//!
//! Hostile input: every job is attacker-controlled. Decompression is bounded
//! by the expected output size (a zlib stream that inflates further is
//! refused as soon as it passes it), the PNG decoder's allocations are
//! capped, a PNG whose header disagrees with the size the engine read is
//! refused, and every decoded image is charged to a process-wide [`Budget`]
//! that is released when the pixels are dropped. Malformed input never
//! panics: it is answered with a [`DecodeError`].

#![forbid(unsafe_code)]

use std::io::Cursor;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};

pub use hermitty_vt_core::graphics::{DecodeError, DecodeJob, ImageFormat, ImageKey, ImagePixels};

/// Default decoder threads (our choice: decoding is rare and bursty; two
/// threads keep one large PNG from delaying every other image).
pub const DEFAULT_THREADS: usize = 2;

/// Default process-wide budget of decoded bytes: 1 GiB (spec section 9).
pub const DEFAULT_PROCESS_BUDGET: u64 = 1 << 30;

/// Range the process budget is clamped to.
pub const PROCESS_BUDGET_RANGE: (u64, u64) = (16 << 20, 16 << 30);

/// Extra bytes the PNG decoder may allocate beyond the decoded image for its
/// own buffers (rows, palette, ancillary chunks).
const PNG_SLACK: usize = 1 << 20;

/// Decoder configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecoderOptions {
    /// Worker threads (at least 1, at most 8).
    pub threads: usize,
    /// Decoded bytes all images of the process may hold at once.
    pub process_max_bytes: u64,
}

impl Default for DecoderOptions {
    fn default() -> Self {
        Self {
            threads: DEFAULT_THREADS,
            process_max_bytes: DEFAULT_PROCESS_BUDGET,
        }
    }
}

/// Bytes of decoded pixels alive in the process, against a maximum.
#[derive(Debug)]
pub struct Budget {
    used: AtomicU64,
    max: u64,
}

impl Budget {
    /// A budget of `max` bytes (clamped to [`PROCESS_BUDGET_RANGE`]).
    pub fn new(max: u64) -> Arc<Self> {
        Arc::new(Self {
            used: AtomicU64::new(0),
            max: max.clamp(PROCESS_BUDGET_RANGE.0, PROCESS_BUDGET_RANGE.1),
        })
    }

    /// Bytes in use.
    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Acquire)
    }

    /// The maximum.
    pub fn max(&self) -> u64 {
        self.max
    }

    fn try_reserve(&self, n: u64) -> bool {
        let mut cur = self.used.load(Ordering::Acquire);
        loop {
            let Some(next) = cur.checked_add(n).filter(|&v| v <= self.max) else {
                return false;
            };
            match self
                .used
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(v) => cur = v,
            }
        }
    }

    fn release(&self, n: u64) {
        self.used.fetch_sub(n, Ordering::AcqRel);
    }
}

/// Decoded pixels: premultiplied sRGB RGBA, charged to a [`Budget`] until
/// dropped.
#[derive(Debug)]
pub struct Pixels {
    width: u32,
    height: u32,
    data: Vec<u8>,
    budget: Arc<Budget>,
}

impl ImagePixels for Pixels {
    fn width(&self) -> u32 {
        self.width
    }
    fn height(&self) -> u32 {
        self.height
    }
    fn rgba(&self) -> &[u8] {
        &self.data
    }
}

impl Drop for Pixels {
    fn drop(&mut self) {
        self.budget.release(self.data.len() as u64);
    }
}

/// `c * a / 255`, rounded to nearest (premultiplication).
#[inline]
fn premul(c: u8, a: u8) -> u8 {
    let v = u32::from(c) * u32::from(a) + 128;
    ((v + (v >> 8)) >> 8) as u8
}

/// Converts 8-bit samples of `channels` (1 grey, 2 grey+alpha, 3 RGB, 4
/// RGBA) to premultiplied RGBA, appending to `out`.
fn to_premul_rgba(src: &[u8], channels: usize, out: &mut Vec<u8>) {
    match channels {
        1 => {
            for &g in src {
                out.extend_from_slice(&[g, g, g, 255]);
            }
        }
        2 => {
            for p in src.as_chunks::<2>().0 {
                let g = premul(p[0], p[1]);
                out.extend_from_slice(&[g, g, g, p[1]]);
            }
        }
        3 => {
            for p in src.as_chunks::<3>().0 {
                out.extend_from_slice(&[p[0], p[1], p[2], 255]);
            }
        }
        _ => {
            for p in src.as_chunks::<4>().0 {
                let a = p[3];
                out.extend_from_slice(&[premul(p[0], a), premul(p[1], a), premul(p[2], a), a]);
            }
        }
    }
}

/// Decodes one job synchronously (the worker threads call this; tests and
/// tools may too). The output is charged to `budget`.
pub fn decode(job: &DecodeJob, budget: &Arc<Budget>) -> Result<Arc<Pixels>, DecodeError> {
    let (w, h) = (job.width, job.height);
    let pixels = u64::from(w) * u64::from(h);
    if w == 0 || h == 0 {
        return Err(DecodeError::Corrupt);
    }
    let out_len = pixels.checked_mul(4).ok_or(DecodeError::TooLarge)?;
    let out_usize = usize::try_from(out_len).map_err(|_| DecodeError::TooLarge)?;
    if !budget.try_reserve(out_len) {
        return Err(DecodeError::NoMemory);
    }
    // From here on the reservation is owned by `charge` until the pixels
    // take it over.
    struct Charge<'a>(&'a Budget, u64);
    impl Drop for Charge<'_> {
        fn drop(&mut self) {
            self.0.release(self.1);
        }
    }
    let charge = Charge(budget, out_len);
    let mut out = Vec::new();
    out.try_reserve_exact(out_usize)
        .map_err(|_| DecodeError::NoMemory)?;
    match job.format {
        ImageFormat::Rgb | ImageFormat::Rgba => {
            let channels = if job.format == ImageFormat::Rgb { 3 } else { 4 };
            let expected =
                usize::try_from(pixels * channels as u64).map_err(|_| DecodeError::TooLarge)?;
            let inflated;
            let raw: &[u8] = if job.zlib {
                // At most one byte more than expected: anything that
                // inflates further is a bomb (spec 4.3).
                inflated = match miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(
                    &job.data,
                    expected + 1,
                ) {
                    Ok(v) => v,
                    Err(e) if e.status == miniz_oxide::inflate::TINFLStatus::HasMoreOutput => {
                        return Err(DecodeError::Corrupt);
                    }
                    Err(_) => return Err(DecodeError::Corrupt),
                };
                if inflated.len() > expected {
                    return Err(DecodeError::Corrupt);
                }
                &inflated
            } else {
                &job.data
            };
            if raw.len() < expected {
                return Err(DecodeError::Short);
            }
            to_premul_rgba(&raw[..expected], channels, &mut out);
        }
        ImageFormat::Png => decode_png(&job.data, w, h, &mut out)?,
    }
    if out.len() != out_usize {
        return Err(DecodeError::Corrupt);
    }
    std::mem::forget(charge);
    Ok(Arc::new(Pixels {
        width: w,
        height: h,
        data: out,
        budget: budget.clone(),
    }))
}

fn decode_png(data: &[u8], w: u32, h: u32, out: &mut Vec<u8>) -> Result<(), DecodeError> {
    use png::{BitDepth, ColorType, Transformations};
    let decoded = (u64::from(w) * u64::from(h) * 8) as usize;
    let limits = png::Limits {
        bytes: decoded.saturating_add(PNG_SLACK),
    };
    let mut decoder = png::Decoder::new_with_limits(Cursor::new(data), limits);
    decoder.set_transformations(Transformations::EXPAND | Transformations::STRIP_16);
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    let map = |e: png::DecodingError| match e {
        png::DecodingError::LimitsExceeded => DecodeError::TooLarge,
        _ => DecodeError::Corrupt,
    };
    let mut reader = decoder.read_info().map_err(map)?;
    if reader.info().size() != (w, h) {
        return Err(DecodeError::Corrupt);
    }
    let (color, depth) = reader.output_color_type();
    if depth != BitDepth::Eight {
        return Err(DecodeError::Corrupt);
    }
    let channels = match color {
        ColorType::Grayscale => 1,
        ColorType::GrayscaleAlpha => 2,
        ColorType::Rgb => 3,
        ColorType::Rgba => 4,
        ColorType::Indexed => return Err(DecodeError::Corrupt),
    };
    let size = reader.output_buffer_size().ok_or(DecodeError::TooLarge)?;
    if size != (u64::from(w) * u64::from(h) * channels as u64) as usize {
        return Err(DecodeError::Corrupt);
    }
    let mut buf = Vec::new();
    buf.try_reserve_exact(size)
        .map_err(|_| DecodeError::NoMemory)?;
    buf.resize(size, 0);
    // The first frame (an animated PNG's default image); animation is not
    // supported (spec 13).
    reader.next_frame(&mut buf).map_err(map)?;
    to_premul_rgba(&buf, channels, out);
    Ok(())
}

/// What a finished decode calls: the job's key and the result.
pub type Completion = Box<dyn FnOnce(ImageKey, Result<Arc<dyn ImagePixels>, DecodeError>) + Send>;

struct Task {
    job: DecodeJob,
    done: Completion,
}

static GLOBAL: OnceLock<Decoder> = OnceLock::new();

/// A pool of decoder threads with one budget.
pub struct Decoder {
    options: DecoderOptions,
    budget: Arc<Budget>,
    queue: Mutex<Option<Sender<Task>>>,
}

impl std::fmt::Debug for Decoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Decoder")
            .field("options", &self.options)
            .field("budget_used", &self.budget.used())
            .finish_non_exhaustive()
    }
}

impl Decoder {
    /// A decoder; its threads start on the first [`Decoder::submit`].
    pub fn new(options: DecoderOptions) -> Self {
        Self {
            budget: Budget::new(options.process_max_bytes),
            options: DecoderOptions {
                threads: options.threads.clamp(1, 8),
                ..options
            },
            queue: Mutex::new(None),
        }
    }

    /// The process-wide decoder, shared by every pane of every window:
    /// default options unless [`Decoder::configure_global`] ran first.
    pub fn global() -> &'static Self {
        GLOBAL.get_or_init(|| Self::new(DecoderOptions::default()))
    }

    /// Sets the options of [`Decoder::global`] (the session daemon's
    /// `sessiond.limits.image_budget`, remote-sessions spec 4.5). Effective
    /// only before the global decoder is first used: returns whether these
    /// options are the ones in force.
    pub fn configure_global(options: DecoderOptions) -> bool {
        let wanted = Self::new(options);
        let want = (wanted.options, wanted.budget.max());
        let g = GLOBAL.get_or_init(|| wanted);
        (g.options, g.budget.max()) == want
    }

    /// The budget decoded images are charged to.
    pub fn budget(&self) -> &Arc<Budget> {
        &self.budget
    }

    /// Queues `job`; `done` runs on a decoder thread with the result. If no
    /// thread can be started, `done` runs at once with
    /// [`DecodeError::NoMemory`].
    pub fn submit(&self, job: DecodeJob, done: Completion) {
        let task = Task { job, done };
        let mut q = self.queue.lock().unwrap_or_else(|p| p.into_inner());
        if q.is_none() {
            *q = self.start();
        }
        let failed = match q.as_ref() {
            Some(tx) => tx.send(task).err().map(|e| e.0),
            None => Some(task),
        };
        drop(q);
        if let Some(t) = failed {
            (t.done)(t.job.key, Err(DecodeError::NoMemory));
        }
    }

    fn start(&self) -> Option<Sender<Task>> {
        let (tx, rx) = mpsc::channel::<Task>();
        let rx = Arc::new(Mutex::new(rx));
        let mut started = 0;
        for i in 0..self.options.threads {
            let rx: Arc<Mutex<Receiver<Task>>> = rx.clone();
            let budget = self.budget.clone();
            let ok = std::thread::Builder::new()
                .name(format!("image-decode-{i}"))
                .spawn(move || {
                    loop {
                        let task = {
                            let r = rx.lock().unwrap_or_else(|p| p.into_inner());
                            r.recv()
                        };
                        let Ok(task) = task else { break };
                        let key = task.job.key;
                        let result =
                            decode(&task.job, &budget).map(|p| -> Arc<dyn ImagePixels> { p });
                        (task.done)(key, result);
                    }
                })
                .is_ok();
            started += usize::from(ok);
        }
        (started > 0).then_some(tx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn premultiplication_rounds() {
        assert_eq!(premul(255, 255), 255);
        assert_eq!(premul(255, 0), 0);
        assert_eq!(premul(255, 128), 128);
        assert_eq!(premul(100, 128), 50);
        for c in 0..=255u8 {
            for a in [0u8, 1, 127, 128, 254, 255] {
                let exact = (f64::from(c) * f64::from(a) / 255.0).round() as u8;
                assert_eq!(premul(c, a), exact, "{c} {a}");
            }
        }
    }

    #[test]
    fn budget_clamps_and_counts() {
        let b = Budget::new(1);
        assert_eq!(b.max(), PROCESS_BUDGET_RANGE.0);
        assert!(b.try_reserve(10));
        assert!(!b.try_reserve(PROCESS_BUDGET_RANGE.0));
        b.release(10);
        assert_eq!(b.used(), 0);
    }
}
