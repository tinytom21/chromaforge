//! Memory diagnostics (debug builds of the phone app measure with these; nothing here changes behaviour).
//!
//! - upload traffic: bytes the renderer passes to `Queue::write_buffer` and through its staging buffers, as atomics
//!   that [`take_traffic`] reads and resets once per log interval;
//! - the devices to look at ([`note_device`]: the window's, which eframe/egui-wgpu draws on, the renderer's own and
//!   the second card's; `window+renderer` when the renderer adopted the window's device),
//!   and for each wgpu's internal counters (the `counters` feature) and the Vulkan allocator's report, grouped by the
//!   label of the allocation's owner ([`snapshot`]).
//!
//! Labels: egui-wgpu names its textures `egui_texid_*` / `egui_user_image_*` and its buffers `egui_*_buffer`; the
//! renderer's buffer pool `lcc_pool:<stage>` (the pipeline stage that made the buffer, see [`stage_use`]), its staging `upload`, readbacks `readback`, a view's texture `view`; `""` is an
//! allocation nobody named.

use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Mutex, PoisonError};

static WRITE_BUFFER_BYTES: AtomicU64 = AtomicU64::new(0);
static WRITE_BUFFER_CALLS: AtomicU64 = AtomicU64::new(0);
static STAGED_BYTES: AtomicU64 = AtomicU64::new(0);
static STAGED_CALLS: AtomicU64 = AtomicU64::new(0);

/// `bytes` passed to `Queue::write_buffer`.
pub(crate) fn wrote_buffer(bytes: usize) {
    WRITE_BUFFER_BYTES.fetch_add(bytes as u64, Ordering::Relaxed);
    WRITE_BUFFER_CALLS.fetch_add(1, Ordering::Relaxed);
}

/// `bytes` copied through a staging buffer (mapped, written, copied on the GPU).
pub(crate) fn staged(bytes: usize) {
    STAGED_BYTES.fetch_add(bytes as u64, Ordering::Relaxed);
    STAGED_CALLS.fetch_add(1, Ordering::Relaxed);
}

/// Upload traffic since the last call: `(write_buffer bytes, calls, staged bytes, calls)`.
pub fn take_traffic() -> [u64; 4] {
    [
        WRITE_BUFFER_BYTES.swap(0, Ordering::Relaxed),
        WRITE_BUFFER_CALLS.swap(0, Ordering::Relaxed),
        STAGED_BYTES.swap(0, Ordering::Relaxed),
        STAGED_CALLS.swap(0, Ordering::Relaxed),
    ]
}

/// The renderer's pool buffers in use by the pipeline stage they were taken for (`sample`, `wb/nr`, `colour nr`,
/// `planes`, `masks`, `finish`, `fit`, the uploaded `source`; `other` outside a photo render), now and at the peak
/// since [`crate::reset_memory_peak`]. In the allocator's report ([`snapshot`]) a pool buffer is named
/// `lcc_pool:<stage>` after the stage that made it (a recycled one keeps that name).
#[cfg(not(target_arch = "wasm32"))]
pub fn stage_use() -> crate::ctx::StageUse {
    crate::ctx::stage_use()
}

#[cfg(not(target_arch = "wasm32"))]
pub use crate::ctx::StageUse;

#[cfg(not(target_arch = "wasm32"))]
static DEVICES: Mutex<Vec<(&'static str, wgpu::Device)>> = Mutex::new(Vec::new());

/// Look at `device` (named `name`) in [`snapshot`]. The same device twice (the window's, adopted by the renderer) is
/// listed once, as `window+renderer`.
#[cfg(not(target_arch = "wasm32"))]
pub fn note_device(name: &'static str, device: wgpu::Device) {
    let mut d = DEVICES.lock().unwrap_or_else(PoisonError::into_inner);
    if !d.iter().any(|(_, x)| *x == device) {
        d.push((name, device));
    }
}

/// What one device holds: wgpu's counters and the allocator's report.
#[derive(Default, Debug, Clone)]
pub struct DeviceSnapshot {
    pub name: &'static str,
    /// wgpu-hal's counters (`counters` feature): live buffers, textures, bind groups, the memory it attributes to buffers
    /// and to textures (bytes), the number of memory allocations.
    pub buffers: i64,
    pub textures: i64,
    pub bind_groups: i64,
    pub buffer_memory: i64,
    pub texture_memory: i64,
    pub memory_allocations: i64,
    /// The allocator report (Vulkan): bytes allocated to resources, bytes reserved in blocks, number of blocks and of
    /// live allocations. `None` where the backend has no report.
    pub report: Option<(u64, u64, usize, usize)>,
    /// With `detail`: allocations grouped by label (label, bytes, count), the largest first.
    pub groups: Vec<(String, u64, usize)>,
    /// With `detail`: the largest single allocations (label, bytes).
    pub top: Vec<(String, u64)>,
}

/// The label a group is counted under: the numbered ones of egui's textures together.
fn group_of(name: &str) -> &str {
    if name.starts_with("egui_texid_") {
        "egui_texid"
    } else if name.starts_with("egui_user_image_") {
        "egui_user_image"
    } else if name.is_empty() {
        "(unlabeled)"
    } else {
        name
    }
}

/// Every noted device's counters; with `detail`, also its allocations by label and the `top` largest (this walks the
/// allocator's list: not every frame).
#[cfg(not(target_arch = "wasm32"))]
pub fn snapshot(detail: bool, top: usize) -> Vec<DeviceSnapshot> {
    // (cloned out: the lock is not held while the allocator is walked)
    let devices: Vec<_> = DEVICES.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let mut out = Vec::new();
    let mut seen: Vec<wgpu::Device> = Vec::new();
    let renderer = crate::existing_device().map(|g| g.device.clone());
    // (and the second card's, when thumbnails run there: its buffers come from the same pool)
    let helper = crate::helper::current().map(|g| g.device.clone());
    let all = devices.into_iter().chain(renderer.clone().map(|d| ("renderer", d))).chain(helper.map(|d| ("helper", d)));
    for (name, device) in all {
        if seen.contains(&device) {
            continue;
        }
        // the renderer adopted the window's device: one device, both kinds of allocation (`egui_*` and `lcc_pool:*`)
        let name = if renderer.as_ref() == Some(&device) && name != "renderer" { "window+renderer" } else { name };
        let c = device.get_internal_counters().hal;
        let mut s = DeviceSnapshot {
            name,
            buffers: c.buffers.read() as i64,
            textures: c.textures.read() as i64,
            bind_groups: c.bind_groups.read() as i64,
            buffer_memory: c.buffer_memory.read() as i64,
            texture_memory: c.texture_memory.read() as i64,
            memory_allocations: c.memory_allocations.read() as i64,
            ..Default::default()
        };
        if detail && let Some(r) = device.generate_allocator_report() {
            s.report = Some((r.total_allocated_bytes, r.total_reserved_bytes, r.blocks.len(), r.allocations.len()));
            let mut groups: std::collections::HashMap<String, (u64, usize)> = std::collections::HashMap::new();
            for a in &r.allocations {
                let e = groups.entry(group_of(&a.name).to_string()).or_default();
                e.0 += a.size;
                e.1 += 1;
            }
            let mut groups: Vec<_> = groups.into_iter().map(|(k, (b, n))| (k, b, n)).collect();
            groups.sort_by_key(|g| std::cmp::Reverse(g.1));
            s.groups = groups;
            let mut all: Vec<_> = r.allocations.iter().map(|a| (a.name.clone(), a.size)).collect();
            all.sort_by_key(|a| std::cmp::Reverse(a.1));
            all.truncate(top);
            s.top = all;
        } else if !detail && let Some(r) = device.generate_allocator_report() {
            // (cheap enough for every line: sums only)
            s.report = Some((r.total_allocated_bytes, r.total_reserved_bytes, r.blocks.len(), r.allocations.len()));
        }
        seen.push(device);
        out.push(s);
    }
    out
}

/// No devices on the web build.
#[cfg(target_arch = "wasm32")]
pub fn snapshot(_detail: bool, _top: usize) -> Vec<DeviceSnapshot> {
    Vec::new()
}
