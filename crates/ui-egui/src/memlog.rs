//! The memory diagnostic log: one `lcc-mem` line every 2 s (and at once when the process's resident size moves by
//! 100 MB or more since the last line) saying where the process's memory is, to find what takes 2-4 GB on a phone.
//! It measures; it changes nothing.
//!
//! On by default on Android (logcat tag `lcc-mem`: `adb logcat -s lcc-mem`); elsewhere when `{ENV_PREFIX}_MEMLOG=1`
//! (`{ENV_PREFIX}_MEMLOG=0` turns it off on Android). Sizes are in MB (1 MB = 2^20 bytes).
//!
//! The line, in groups:
//! - `proc`: `rss`, `anon`, `file`, `swap` from `/proc/self/status` (`VmRSS`, `RssAnon`, `RssFile`, `VmSwap`);
//! - `heap`: the allocator's `mallinfo` (`used` = uordblks in use by the program, `free` = fordblks the allocator keeps),
//!   Android only;
//! - `dev`: the device's `ram` (`MemTotal`) and `avail` (`MemAvailable`);
//! - `eng`: the engine's memory budget and its pools: `cache` (the share of the budget for decoded sources and
//!   renders) against what `thumbsrc`, `prevsrc`, `fullsrc` (decoded sources, count/MB) and `rendered` (8-bit renders)
//!   hold; `big` the largest decoded source (`WxH/MB`); `gate` the decodes' working memory in flight/limit, `export`
//!   the export gate's; `gpu` the GPU renderer's buffers allocated/pooled/retired; `build` 1 while the preview build runs;
//! - `tex`: the renderer's textures by kind, `count/MB` of RGBA8 (`+NMB` when it also keeps a CPU copy of the
//!   pixels), `tiles` the zoomed views' tiles; `tilecache` its bytes/budget; `stage` the stage caches
//!   (count, CPU MB, GPU MB); `egui` the texture manager's count/MB (all textures egui holds, `w*h*bytes`);
//! - `lim`: the limits the budget gives the parts ([`lcc_engine::memory::Shares`]): the GPU pool's (`pool`, in force on
//!   the editing card), the stage caches' (`stage` MB x the factor for the open photo's views), the tiles' bytes and
//!   most per view, the grid's kept thumbnails, the render workers and the idle trim's delay;
//! - `jobs`: render jobs queued, in flight (queued or running), running on a worker, workers alive;
//! - `ui`: the view, the zoom in percent and the active photo's pixels.

use std::fmt::Write as _;
use web_time::Instant;

use crate::LccApp;

/// How often a line is logged.
const EVERY_S: f32 = 2.0;
/// How often the resident size is looked at between lines.
const PEEK_S: f32 = 0.5;
/// A change of the resident size (bytes) since the last line that logs one at once.
const JUMP: u64 = 100 << 20;
/// The log's target (the Android app gives it a logcat tag of its own).
pub const TARGET: &str = "lcc-mem";

/// When the next line is due.
pub struct MemLog {
    enabled: bool,
    start: Instant,
    last_line: Option<Instant>,
    last_peek: Option<Instant>,
    last_rss: u64,
}

impl Default for MemLog {
    fn default() -> Self {
        let env = lcc_brand::env("MEMLOG");
        let enabled = match env.as_deref().map(str::trim) {
            Some("0" | "false" | "off") => false,
            Some(_) => true,
            None => cfg!(target_os = "android"),
        };
        MemLog { enabled, start: Instant::now(), last_line: None, last_peek: None, last_rss: 0 }
    }
}

/// The MB of `bytes`.
fn mb(bytes: impl TryInto<u64>) -> u64 {
    bytes.try_into().unwrap_or(u64::MAX) >> 20
}

/// A `Key:  123 kB` line of a `/proc` file, in bytes.
fn kb_field(text: &str, key: &str) -> Option<u64> {
    lcc_sysmem::limits::meminfo_bytes(text, key)
}

/// The process's resident size now (bytes), from `/proc/self/statm` (one small read).
fn rss_now() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    Some(pages * 4096)
}

impl LccApp {
    /// Once a frame: log a memory line when one is due ([`crate::memlog`]).
    pub(crate) fn memlog_tick(&mut self, ctx: &egui::Context) {
        if !self.memlog.enabled {
            return;
        }
        // (frames stop when nothing changes; a diagnostic still wants its lines)
        ctx.request_repaint_after(std::time::Duration::from_secs_f32(PEEK_S));
        let now = Instant::now();
        if self.memlog.last_peek.is_some_and(|t| now.duration_since(t).as_secs_f32() < PEEK_S) {
            return;
        }
        self.memlog.last_peek = Some(now);
        let rss = rss_now().unwrap_or(0);
        let due = self.memlog.last_line.is_none_or(|t| now.duration_since(t).as_secs_f32() >= EVERY_S);
        if !due && rss.abs_diff(self.memlog.last_rss) < JUMP {
            return;
        }
        self.memlog.last_line = Some(now);
        self.memlog.last_rss = rss;
        let line = self.memlog_line(ctx);
        log::info!(target: TARGET, "{TARGET} {line}");
    }

    /// The line itself (see the module's docs).
    pub(crate) fn memlog_line(&self, ctx: &egui::Context) -> String {
        let mut o = String::with_capacity(900);
        let t = self.memlog.start.elapsed().as_secs();
        let _ = write!(o, "t={t}s ");
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        let f = |k: &str| kb_field(&status, k).map_or(0, mb);
        let _ = write!(o, "proc[rss={} anon={} file={} swap={}] ", f("VmRSS"), f("RssAnon"), f("RssFile"), f("VmSwap"));
        if let Some((used, free)) = lcc_sysmem::malloc_usage() {
            let _ = write!(o, "heap[used={} free={}] ", mb(used), mb(free));
        }
        let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let _ = write!(o, "dev[ram={} avail={}] ", kb_field(&meminfo, "MemTotal").map_or(0, mb), kb_field(&meminfo, "MemAvailable").map_or(0, mb));

        let m = self.session.memory_report();
        let u = |u: lcc_engine::memory::Usage| format!("{}/{}", u.count, mb(u.bytes));
        let big = self.session.largest_source().map_or("-".to_string(), |(w, h, b)| format!("{w}x{h}/{}", mb(b)));
        let export = lcc_engine::memory::export_gate().usage();
        let _ = write!(
            o,
            "eng[budget={} cache={}/{} thumbsrc={} prevsrc={} fullsrc={} rendered={} big={} gate={}/{} export={}/{} gpu={}/{}/{} sharedsrc={} build={}] ",
            mb(m.budget),
            mb(m.engine_bytes),
            mb(m.cache_budget),
            u(m.thumb_sources),
            u(m.preview_sources),
            u(m.full_source),
            u(m.rendered),
            big,
            mb(m.work_bytes),
            mb(m.work_limit),
            mb(export.0),
            mb(export.1),
            mb(m.gpu.allocated),
            mb(m.gpu.pooled),
            mb(m.gpu.retired),
            mb(lcc_engine::gpu::shared_source_bytes()),
            u8::from(self.session.preview_build_running()),
        );

        let r = self.renderer.memlog_stats();
        o.push_str("tex[");
        for (name, [n, bytes, cpu]) in crate::render::MEMLOG_KINDS.iter().zip(r.kinds) {
            if n == 0 {
                continue;
            }
            let _ = write!(o, "{name}={n}/{}", mb(bytes));
            if cpu > 0 {
                let _ = write!(o, "+{}", mb(cpu));
            }
            o.push(' ');
        }
        let _ = write!(
            o,
            "tilecache={}/{} stage={}/{}/{} egui={}] ",
            mb(r.tile_cache.1),
            mb(r.tile_cache.2),
            r.stages.0,
            mb(r.stages.1),
            mb(r.stages.2),
            {
                let tm = ctx.tex_manager();
                let tm = tm.read();
                let (n, bytes) = tm.allocated().fold((0usize, 0usize), |(n, b), (_, meta)| (n + 1, b + meta.bytes_used()));
                format!("{n}/{}", mb(bytes))
            },
        );
        let l = lcc_engine::memory::limits();
        let _ = write!(
            o,
            "lim[pool={} stage={}x{} tiles={}/{} thumbs={} workers={} idle={}ms] ",
            mb(lcc_engine::gpu::pool_limit()),
            mb(self.renderer.stage_budget()),
            l.stage_hard_factor,
            mb(self.renderer.tiles.budget()),
            l.max_tiles,
            l.kept_thumbs,
            l.workers,
            crate::render::idle_trim().as_millis()
        );
        let _ = write!(o, "jobs[queued={} inflight={} running={} workers={}] ", r.queued, r.in_flight, r.running, r.workers);

        let photo =
            self.session.active().and_then(|id| self.session.catalog.photo(id)).map_or("-".to_string(), |p| format!("{}x{}", p.width, p.height));
        let _ = write!(
            o,
            "ui[view={:?}{} zoom={:.0}% photo={photo}]",
            self.ui.view,
            if self.ui.fullscreen { "+full" } else { "" },
            crate::surface::zoom_percent(self)
        );
        o
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use crate::headless::Headless;
    use crate::render::Slot;
    use crate::{LccApp, Services};

    /// The line names every group, with numbers, for an app showing a photo.
    #[test]
    fn the_line_has_every_group() {
        let app = LccApp::new(lcc_engine::Session::with_demo(), Services { png: None, ..Default::default() });
        let mut h = Headless::new(app, [900.0, 700.0], 1.0);
        let t = Duration::from_secs(20);
        let r = h.request("ui.set", json!({"module": "develop", "view": "detail"}), t);
        assert_eq!(r["ok"], true, "{r}");
        assert!(
            h.step_until(Duration::from_secs(30), |h| h.app.renderer.textures.contains_key(&Slot::Main) && !h.app.renderer.is_pending(Slot::Main))
        );
        let line = h.app.memlog_line(&h.view.ctx);
        eprintln!("MEMLOG {line}");
        for key in
            ["proc[rss=", "dev[ram=", "eng[budget=", "big=", "tex[", "main=1/", "tilecache=", "stage=", "egui=", "jobs[queued=", "ui[view=Detail"]
        {
            assert!(line.contains(key), "{key} in {line}");
        }
    }
}
