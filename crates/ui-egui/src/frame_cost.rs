//! Where a slow UI frame spent its time: a few accumulators reset every frame, read when the
//! frame ends (`slow-frame:` log line, see `LccApp::note_slow_frame_cost`). Cheap: one `Instant`
//! pair per timed section, no allocation, nothing per item.

use std::cell::Cell;

/// A frame this long (ms of logic + layout) gets a `slow-frame:` line.
pub const LOG_FROM_MS: f64 = 40.0;

/// The suspects timed inside a frame. `Upload` is part of `Renders`, and `Request` of `Grid`.
#[derive(Clone, Copy)]
pub enum Phase {
    /// `panels::peer_sync::pump` (the sync tick).
    Sync,
    /// `Renderer::poll`: finished renders taken in (decode results, textures).
    Renders,
    /// Pixel conversion and texture `load_texture` / `set` inside the renderer poll.
    Upload,
    /// The photo grid panel's ui.
    Grid,
    /// Thumbnail requests made from the grid (embedded-preview lookups happen here).
    Request,
    /// Catalogue/session queries made by the UI (`library_changed`, the visible list).
    Query,
}

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Costs {
    sync: f64,
    renders: f64,
    upload: f64,
    grid: f64,
    request: f64,
    query: f64,
    pub textures: u32,
    pub pixels: u64,
}

thread_local! {
    static COSTS: Cell<Costs> = const { Cell::new(Costs { sync: 0.0, renders: 0.0, upload: 0.0, grid: 0.0, request: 0.0, query: 0.0, textures: 0, pixels: 0 }) };
}

fn now() -> web_time::Instant {
    web_time::Instant::now()
}

/// Runs `f`, adding its time to `phase`.
pub fn time<R>(phase: Phase, f: impl FnOnce() -> R) -> R {
    let t = now();
    let r = f();
    add(phase, t.elapsed().as_secs_f64() * 1000.0);
    r
}

pub fn add(phase: Phase, ms: f64) {
    COSTS.with(|c| {
        let mut v = c.get();
        *v.slot(phase) += ms;
        c.set(v);
    });
}

/// A texture of `pixels` pixels was uploaded.
pub fn texture(pixels: u64) {
    COSTS.with(|c| {
        let mut v = c.get();
        v.textures += 1;
        v.pixels += pixels;
        c.set(v);
    });
}

/// This frame's costs; starts the next frame from zero.
pub fn take() -> Costs {
    COSTS.with(Cell::take)
}

impl Costs {
    fn slot(&mut self, p: Phase) -> &mut f64 {
        match p {
            Phase::Sync => &mut self.sync,
            Phase::Renders => &mut self.renders,
            Phase::Upload => &mut self.upload,
            Phase::Grid => &mut self.grid,
            Phase::Request => &mut self.request,
            Phase::Query => &mut self.query,
        }
    }

    pub fn get(&self, p: Phase) -> f64 {
        let mut c = *self;
        *c.slot(p)
    }

    /// The `slow-frame:` line for a frame of `total` ms (`logic`, `layout` its two halves).
    pub fn line(&self, total: f64, logic: f64, layout: f64) -> String {
        let (sync, renders, grid, query) = (self.get(Phase::Sync), self.get(Phase::Renders), self.get(Phase::Grid), self.get(Phase::Query));
        let other = (total - sync - renders - grid - query).max(0.0);
        format!(
            "slow-frame: total_ms={total:.0} logic_ms={logic:.0} layout_ms={layout:.0} sync_pump_ms={sync:.0} renders_poll_ms={renders:.0} \
             upload_ms={:.0} textures={} texture_px={} grid_ms={grid:.0} thumb_request_ms={:.0} query_ms={query:.0} other_ms={other:.0}",
            self.get(Phase::Upload),
            self.textures,
            self.pixels,
            self.get(Phase::Request),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn costs_add_up_and_reset_on_take() {
        take();
        add(Phase::Sync, 5.0);
        let v = time(Phase::Grid, || 7);
        texture(100);
        texture(50);
        let c = take();
        assert_eq!(v, 7);
        assert_eq!(c.get(Phase::Sync), 5.0);
        assert_eq!((c.textures, c.pixels), (2, 150));
        assert!(c.line(60.0, 10.0, 50.0).starts_with("slow-frame: total_ms=60 "));
        assert_eq!(take(), Costs::default());
    }
}
