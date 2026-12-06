//! Memory diagnostics for the phone app's `lcc-mem` / `lcc-thumb` logs (read by `lcc_ui_egui::memlog`). Counters
//! only: atomics bumped from the render workers, read and reset once per log interval. Nothing here changes what
//! is rendered or kept.
//!
//! A grid thumbnail's way: the quick job looks in the thumbnail cache (memory, then the library's `thumbs/` folder) for
//! the photo's thumbnail of these settings (a *hit*), then for the photo's latest thumbnail of any settings, then the
//! camera's embedded preview; the render job after it looks in the cache again and, on a *miss*, decodes a *source* (the
//! original, a stored smart preview or a synced thumbnail file, or a source already in memory) and renders it.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// How many detail lines (`lcc-thumb`) are logged for misses and stale proxies in all.
const DETAIL_LINES: usize = 20;

/// Where a decoded source for a render came from (`Source::*` of [`SourceUse`]).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    /// The photo's original file, decoded (a raw at reduced size, a JPEG whole).
    Original,
    /// A stored smart preview (the library's `Smart Previews`), decoded at the job's level's size (a grid
    /// thumbnail's 512 px; DCT-scaled, never the proxy's whole 2560 px for a thumbnail).
    SmartPreview,
    /// A synced thumbnail proxy (`Thumbnails`, `smart::THUMB`), decoded at the job's level's size.
    ThumbProxy,
    /// A decoded source already in memory (cut down, or used as it is).
    Memory,
    /// A video poster, a demo scene.
    Other,
}

/// How the photo's thumbnail was found without rendering.
#[derive(Clone, Copy)]
pub enum Hit {
    /// The cached thumbnail of exactly these settings (a render job's or a quick job's lookup).
    Stored,
    /// The photo's latest thumbnail of other settings (a stand-in).
    Latest,
    /// The camera's embedded preview, cached.
    EmbeddedCached,
    /// The cached thumbnail of exactly these settings at a larger size (a render job's lookup), fitted down: a
    /// cell that needs less than the thumbnail rendered before does not render it again.
    Larger,
}

/// Why a render job found no thumbnail.
#[derive(Clone, Copy)]
pub enum Miss {
    /// Nothing is stored for the photo.
    Missing,
    /// A thumbnail of the photo is stored, but not under this key: its settings, the renderer's version
    /// (`RENDER_CACHE_VERSION`), the camera profiles or the sensor map changed since.
    KeyChanged,
    /// A thumbnail of the photo is stored, smaller than the one asked for.
    WrongSize,
    /// Anything else.
    Other,
}

static HITS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static MISSES: [AtomicU64; 4] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
/// Per [`SourceKind`] (5): decodes, pixels, bytes (3 x f32 per pixel).
static DECODES: [[AtomicU64; 3]; 5] = [const { [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)] }; 5];
/// Camera JPEG decodes for the embedded preview: count, pixels, bytes (4 per pixel).
static EMBEDDED: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
/// The biggest single source decoded since the last read (bytes).
static BIGGEST: AtomicU64 = AtomicU64::new(0);
static DETAILS: AtomicUsize = AtomicUsize::new(0);
/// Stale proxies found by [`crate::smart::is_stale_for`]: checks, stale.
static PROXY_CHECKS: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
/// Source bytes held by jobs right now (decoded and not yet handed back or dropped), and the peak since the last read.
static INFLIGHT_SOURCE_BYTES: AtomicU64 = AtomicU64::new(0);
static INFLIGHT_PEAK: AtomicU64 = AtomicU64::new(0);
static INFLIGHT_SOURCES: AtomicU64 = AtomicU64::new(0);
/// Rendered pictures (RGBA8) a job holds while it works on a thumbnail: bytes now and the peak.
static WORK_BYTES: AtomicU64 = AtomicU64::new(0);
static WORK_PEAK: AtomicU64 = AtomicU64::new(0);

pub fn hit(h: Hit) {
    HITS[h as usize].fetch_add(1, Ordering::Relaxed);
}

pub fn miss(m: Miss) {
    MISSES[m as usize].fetch_add(1, Ordering::Relaxed);
}

/// Whether another detail line may be logged (the first [`DETAIL_LINES`] only).
pub fn detail_allowed() -> bool {
    DETAILS.fetch_add(1, Ordering::Relaxed) < DETAIL_LINES
}

/// A source of `pixels` pixels decoded from `kind` for a thumbnail.
pub fn decoded(kind: SourceKind, pixels: usize) {
    let bytes = pixels as u64 * 12;
    let d = &DECODES[kind as usize];
    d[0].fetch_add(1, Ordering::Relaxed);
    d[1].fetch_add(pixels as u64, Ordering::Relaxed);
    d[2].fetch_add(bytes, Ordering::Relaxed);
    BIGGEST.fetch_max(bytes, Ordering::Relaxed);
}

/// The camera's embedded preview decoded (`pixels`, RGBA8).
pub fn embedded_decoded(pixels: usize) {
    EMBEDDED[0].fetch_add(1, Ordering::Relaxed);
    EMBEDDED[1].fetch_add(pixels as u64, Ordering::Relaxed);
    EMBEDDED[2].fetch_add(pixels as u64 * 4, Ordering::Relaxed);
}

pub(crate) fn proxy_checked(stale: bool) {
    PROXY_CHECKS[0].fetch_add(1, Ordering::Relaxed);
    if stale {
        PROXY_CHECKS[1].fetch_add(1, Ordering::Relaxed);
    }
}

/// A job holds `bytes` of decoded source ([`hold_source`] returns the guard that lets them go).
pub struct Held(u64);

/// Count `bytes` of decoded source as held by a job until the guard drops.
pub fn hold_source(bytes: usize) -> Held {
    let b = bytes as u64;
    let now = INFLIGHT_SOURCE_BYTES.fetch_add(b, Ordering::Relaxed) + b;
    INFLIGHT_PEAK.fetch_max(now, Ordering::Relaxed);
    INFLIGHT_SOURCES.fetch_add(1, Ordering::Relaxed);
    Held(b)
}

impl Drop for Held {
    fn drop(&mut self) {
        INFLIGHT_SOURCE_BYTES.fetch_sub(self.0, Ordering::Relaxed);
        INFLIGHT_SOURCES.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A job holds `bytes` of its own working pictures (the render's output, the embedded preview's pixels) until the guard drops.
pub struct HeldWork(u64);

pub fn hold_work(bytes: usize) -> HeldWork {
    let b = bytes as u64;
    let now = WORK_BYTES.fetch_add(b, Ordering::Relaxed) + b;
    WORK_PEAK.fetch_max(now, Ordering::Relaxed);
    HeldWork(b)
}

impl Drop for HeldWork {
    fn drop(&mut self) {
        WORK_BYTES.fetch_sub(self.0, Ordering::Relaxed);
    }
}

/// What the counters say, since the last [`take`].
#[derive(Default, Debug, Clone)]
pub struct Report {
    /// Hits: stored, latest, embedded cached, stored at a larger size.
    pub hits: [u64; 4],
    /// Misses: missing, key changed, wrong size, other.
    pub misses: [u64; 4],
    /// Source decodes by kind (original, smart preview, thumb proxy, memory, other): count, pixels, bytes.
    pub decodes: [[u64; 3]; 5],
    /// Camera JPEG decodes: count, pixels, bytes.
    pub embedded: [u64; 3],
    /// The biggest source decoded in the interval (bytes).
    pub biggest: u64,
    /// Proxy file checks (`is_stale_for`) and how many were stale, in the interval.
    pub proxy_checks: [u64; 2],
    /// Source bytes jobs hold now, the peak since the last read, and the number of sources.
    pub inflight_bytes: u64,
    pub inflight_peak: u64,
    pub inflight_sources: u64,
    /// Working pictures jobs hold now and their peak.
    pub work_bytes: u64,
    pub work_peak: u64,
}

/// The counters since the last call (and reset).
pub fn take() -> Report {
    let mut r = Report::default();
    for (o, a) in r.hits.iter_mut().zip(&HITS) {
        *o = a.swap(0, Ordering::Relaxed);
    }
    for (o, a) in r.misses.iter_mut().zip(&MISSES) {
        *o = a.swap(0, Ordering::Relaxed);
    }
    for (o, a) in r.decodes.iter_mut().zip(&DECODES) {
        for (o, a) in o.iter_mut().zip(a) {
            *o = a.swap(0, Ordering::Relaxed);
        }
    }
    for (o, a) in r.embedded.iter_mut().zip(&EMBEDDED) {
        *o = a.swap(0, Ordering::Relaxed);
    }
    r.biggest = BIGGEST.swap(0, Ordering::Relaxed);
    for (o, a) in r.proxy_checks.iter_mut().zip(&PROXY_CHECKS) {
        *o = a.swap(0, Ordering::Relaxed);
    }
    r.inflight_bytes = INFLIGHT_SOURCE_BYTES.load(Ordering::Relaxed);
    r.inflight_sources = INFLIGHT_SOURCES.load(Ordering::Relaxed);
    r.inflight_peak = INFLIGHT_PEAK.swap(r.inflight_bytes, Ordering::Relaxed);
    r.work_bytes = WORK_BYTES.load(Ordering::Relaxed);
    r.work_peak = WORK_PEAK.swap(r.work_bytes, Ordering::Relaxed);
    r
}

/// The kind of a source's file: a synced thumbnail (in a `Thumbnails` folder) or a smart preview.
pub fn proxy_kind(path: &std::path::Path) -> SourceKind {
    let in_thumbnails = path.ancestors().skip(1).take(3).any(|p| p.file_name().is_some_and(|n| n == "Thumbnails"));
    if in_thumbnails { SourceKind::ThumbProxy } else { SourceKind::SmartPreview }
}
