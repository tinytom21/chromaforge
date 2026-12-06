//! Memory diagnostics (a patch of this vendored copy): what egui-wgpu uploads and holds, as atomics a host reads with
//! [`take`] (the traffic since the last call) and [`gauges`] (what is held now). Nothing here changes what is drawn.

use core::sync::atomic::{AtomicU64, Ordering};

static TEX_WRITE_BYTES: AtomicU64 = AtomicU64::new(0);
static TEX_WRITE_CALLS: AtomicU64 = AtomicU64::new(0);
static TEX_CREATES: AtomicU64 = AtomicU64::new(0);
static TEX_CREATE_BYTES: AtomicU64 = AtomicU64::new(0);
static MESH_WRITE_BYTES: AtomicU64 = AtomicU64::new(0);
static UNIFORM_WRITES: AtomicU64 = AtomicU64::new(0);
static VERTEX_CAPACITY: AtomicU64 = AtomicU64::new(0);
static INDEX_CAPACITY: AtomicU64 = AtomicU64::new(0);
static BUFFER_REALLOCS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn texture_written(bytes: usize) {
    TEX_WRITE_BYTES.fetch_add(bytes as u64, Ordering::Relaxed);
    TEX_WRITE_CALLS.fetch_add(1, Ordering::Relaxed);
}
pub(crate) fn texture_created(bytes: u64) {
    TEX_CREATES.fetch_add(1, Ordering::Relaxed);
    TEX_CREATE_BYTES.fetch_add(bytes, Ordering::Relaxed);
}
pub(crate) fn mesh_written(bytes: usize) {
    MESH_WRITE_BYTES.fetch_add(bytes as u64, Ordering::Relaxed);
}
pub(crate) fn uniform_written() {
    UNIFORM_WRITES.fetch_add(1, Ordering::Relaxed);
}
pub(crate) fn vertex_capacity(bytes: u64) {
    VERTEX_CAPACITY.store(bytes, Ordering::Relaxed);
    BUFFER_REALLOCS.fetch_add(1, Ordering::Relaxed);
}
pub(crate) fn index_capacity(bytes: u64) {
    INDEX_CAPACITY.store(bytes, Ordering::Relaxed);
    BUFFER_REALLOCS.fetch_add(1, Ordering::Relaxed);
}

/// Traffic since the last call: `[texture bytes written, `write_texture` calls, textures created, bytes of the
/// textures created (RGBA8), vertex+index bytes written, uniform writes, vertex/index buffer (re)allocations]`.
pub fn take() -> [u64; 7] {
    [
        TEX_WRITE_BYTES.swap(0, Ordering::Relaxed),
        TEX_WRITE_CALLS.swap(0, Ordering::Relaxed),
        TEX_CREATES.swap(0, Ordering::Relaxed),
        TEX_CREATE_BYTES.swap(0, Ordering::Relaxed),
        MESH_WRITE_BYTES.swap(0, Ordering::Relaxed),
        UNIFORM_WRITES.swap(0, Ordering::Relaxed),
        BUFFER_REALLOCS.swap(0, Ordering::Relaxed),
    ]
}

/// What is held now: `[vertex buffer bytes, index buffer bytes]` (the buffers only grow).
pub fn gauges() -> [u64; 2] {
    [VERTEX_CAPACITY.load(Ordering::Relaxed), INDEX_CAPACITY.load(Ordering::Relaxed)]
}
