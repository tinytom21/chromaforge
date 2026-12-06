//! One exchange with one device, on its own thread.
//!
//! Both sides say hello (app version, clock, the group of the open catalogue, an invitation).
//! Then, while anything moves: rounds of record batches (each side sends what changed and
//! confirms what it took), the starter asks for the files it lacks and gets them, the other side
//! does the same. Files travel in 1 MiB frames into a `.part` file that a later exchange carries
//! on from, and are checked (an original against its key, a preview by its own header) before
//! they take their place.
//!
//! The thread never touches the catalogue: it asks the session ([`Job`]) and waits. A session
//! that doesn't answer in time ends the exchange; nothing is confirmed that wasn't taken.

use std::cell::{Cell, RefCell};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::time::{Duration, Instant};

use lcc_peer::Channel;
use lcc_sync::pill::Depth;
use lcc_sync::proto::{self, Batch, CHUNK, Get, Hello, MAX_BLOB, MAX_GETS, Msg, Refusal};
use lcc_sync::replica::Outgoing;

use super::{Hub, Job, Link, Want, lock};
use crate::activity::Cancel;

/// How long the session may take to answer (it answers once a second).
const ANSWER_WITHIN: Duration = Duration::from_secs(30);
/// The most rounds of one exchange (each moves up to a batch and some files both ways).
const MAX_CYCLES: usize = 10_000;

/// What an exchange moved.
#[derive(Default)]
struct Moved {
    sent: usize,
    received: usize,
    files: usize,
}

type Outcome = Result<Moved, String>;

/// Timing of one exchange, summed (see `sync-timing:` in the logs). Exchange threads are one per
/// exchange, so a thread-local needs no passing around.
#[derive(Default, Clone, Copy)]
struct Tally {
    /// Jobs asked of the session: round trip (queue + answering), and the session's own answering time.
    ask_ms: f64,
    handle_ms: f64,
    /// Record batches: sending, and waiting for the other side's batch.
    batch_send_ms: f64,
    batch_recv_ms: f64,
    batches: u32,
    batch_out_bytes: u64,
    batch_in_bytes: u64,
    /// Files taken in (`fetch`) and given out (`serve`).
    in_files: u32,
    in_bytes: u64,
    in_ms: f64,
    out_files: u32,
    out_bytes: u64,
    out_ms: f64,
}

thread_local! {
    static TALLY: RefCell<Tally> = RefCell::new(Tally::default());
    /// (round trip, session answering time) in ms of the last `ask`.
    static LAST_ASK: Cell<(f64, f64)> = const { Cell::new((0.0, 0.0)) };
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

fn tally(f: impl FnOnce(&mut Tally)) {
    TALLY.with(|t| f(&mut t.borrow_mut()));
}

fn ask<T>(hub: &Hub, make: impl FnOnce(Sender<T>) -> Job) -> Result<T, String> {
    let (tx, rx) = channel();
    let (t, h0) = (Instant::now(), hub.handle_us.load(Ordering::Relaxed));
    hub.ask(make(tx));
    let r = rx.recv_timeout(ANSWER_WITHIN).map_err(|_| "the app was busy; sync carries on at the next exchange".to_string());
    let (rt, handle) = (ms(t), hub.handle_us.load(Ordering::Relaxed).saturating_sub(h0) as f64 / 1000.0);
    LAST_ASK.with(|l| l.set((rt, handle)));
    tally(|t| {
        t.ask_ms += rt;
        t.handle_ms += handle;
    });
    r
}

/// One `sync-timing:` line per record batch round: items and bytes each way, and ms for the session
/// preparing and applying (`*_wait` is the part of that spent queued before `sync.tick` got to it),
/// sending, and waiting for the other side's batch (its apply and prepare time, and the network).
fn batch_line(role: &str, ch: &Channel, before: (u64, u64), items: (usize, usize), prepare: (f64, f64), wire: (f64, f64), apply: (f64, f64)) {
    let after = ch.byte_counts();
    let (out_bytes, in_bytes) = (after.0.saturating_sub(before.0), after.1.saturating_sub(before.1));
    tally(|t| {
        t.batches += 1;
        t.batch_out_bytes += out_bytes;
        t.batch_in_bytes += in_bytes;
        t.batch_send_ms += wire.0;
        t.batch_recv_ms += wire.1;
    });
    log::info!(
        "sync-timing: batch {role} out_items={} in_items={} out_bytes={out_bytes} in_bytes={in_bytes} prepare_ms={:.0} prepare_queue_ms={:.0} send_ms={:.0} wait_reply_ms={:.0} apply_ms={:.0} apply_queue_ms={:.0}",
        items.0,
        items.1,
        prepare.1,
        (prepare.0 - prepare.1).max(0.0),
        wire.0,
        wire.1,
        apply.1,
        (apply.0 - apply.1).max(0.0),
    );
}

/// The `sync-timing:` line that ends an exchange: where its time went, and the effective rate.
fn summary(role: &str, peer: &str, started: Instant) {
    let t = TALLY.with(|t| std::mem::take(&mut *t.borrow_mut()));
    let total = ms(started);
    let bytes = t.batch_out_bytes + t.batch_in_bytes + t.in_bytes + t.out_bytes;
    let mbs = bytes as f64 / 1_048_576.0 / (total / 1000.0).max(0.001);
    log::info!(
        "sync-timing: exchange {role} peer={peer} total_ms={total:.0} bytes={bytes} mb_s={mbs:.2} batches={} batch_send_ms={:.0} batch_wait_ms={:.0} \
         job_roundtrip_ms={:.0} job_session_ms={:.0} job_queue_ms={:.0} files_in={} files_in_bytes={} files_in_ms={:.0} files_out={} files_out_bytes={} files_out_ms={:.0}",
        t.batches,
        t.batch_send_ms,
        t.batch_recv_ms,
        t.ask_ms,
        t.handle_ms,
        (t.ask_ms - t.handle_ms).max(0.0),
        t.in_files,
        t.in_bytes,
        t.in_ms,
        t.out_files,
        t.out_bytes,
        t.out_ms,
    );
}

fn send(ch: &mut Channel, m: &Msg) -> Result<(), String> {
    ch.send_json(m).map_err(|e| e.to_string())
}

fn recv(ch: &mut Channel) -> Result<Msg, String> {
    ch.recv_json::<Msg>().map_err(|e| e.to_string())
}

fn refusal(r: &Refusal, name: &str) -> String {
    match r {
        Refusal::Protocol => format!("{name} runs a version of the app that syncs differently: update the app on both devices"),
        Refusal::Version(v) => {
            format!(
                "{name} runs version {v} and this device {}: update both to the same release ({}) to sync",
                lcc_catalog::APP_VERSION,
                lcc_sync::proto::release_line(lcc_catalog::APP_VERSION)
            )
        }
        Refusal::Clock(min) => format!("the clocks of this device and {name} differ by {min} minutes: set both to the right time"),
    }
}

/// Records how an exchange ended, and frees the device for the next one.
fn finish(hub: &Hub, device: &str, out: Outcome) {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    {
        let mut links = lock(&hub.links);
        let l = links.entry(device.to_string()).or_default();
        l.running = false;
        match out {
            Ok(m) => {
                l.last = now;
                l.error = None;
                if m.sent + m.received + m.files > 0 {
                    *l = Link { running: false, last: now, error: None, sent: m.sent, received: m.received, files: m.files };
                }
            }
            // (both devices started at once: one of the two exchanges goes on)
            Err(e) if e == BUSY => {}
            Err(e) => l.error = Some(e),
        }
    }
    lock(&hub.running).remove(device);
}

const BUSY: &str = "busy";

/// Both hellos. `Ok(false)`: nothing to exchange (other groups, or none).
fn hello(hub: &Hub, peer: &lcc_peer::Peer, ch: &mut Channel, theirs: Option<Hello>) -> Result<bool, String> {
    let mine = ask(hub, |reply| Job::Hello { peer: peer.device_id.clone(), reply })?;
    send(ch, &Msg::Hello(mine.clone()))?;
    let theirs = match theirs {
        Some(h) => h,
        None => match recv(ch)? {
            Msg::Hello(h) => h,
            Msg::Bye { reason } if reason == BUSY => return Err(BUSY.into()),
            Msg::Bye { reason } => return Err(reason.chars().take(300).collect()),
            _ => return Err("the other device answered out of turn".into()),
        },
    };
    if let Err(r) = proto::check(&mine, &theirs) {
        return Err(refusal(&r, &peer.name));
    }
    let same = mine.group.is_some() && mine.group == theirs.group;
    hub.ask(Job::Their { peer: peer.clone(), hello: Box::new(theirs) });
    Ok(same)
}

/// The device that starts: connects and leads the rounds.
pub(super) fn start(svc: &lcc_peer::Service, hub: &Arc<Hub>, peer: lcc_peer::Peer) {
    let started = Instant::now();
    let out = match svc.connect(&peer.device_id) {
        Ok(mut ch) => lead(hub, &peer, &mut ch),
        Err(e) => Err(e.to_string()),
    };
    summary("lead", &peer.name, started);
    finish(hub, &peer.device_id, out);
}

fn lead(hub: &Hub, peer: &lcc_peer::Peer, ch: &mut Channel) -> Outcome {
    let mut moved = Moved::default();
    if !hello(hub, peer, ch, None)? {
        let _ = send(ch, &Msg::Bye { reason: String::new() });
        return Ok(moved);
    }
    // what of theirs was taken and not yet confirmed to them
    let mut ack: Option<u64> = None;
    let mut acked: Option<u64> = None;
    for _ in 0..MAX_CYCLES {
        let mut busy = false;
        let mut any = false;
        // records, until neither side has more
        loop {
            let (mut batch, out): (Batch, Outgoing) = ask(hub, |reply| Job::Prepare { peer: peer.device_id.clone(), reply })?;
            let prepare = LAST_ASK.with(Cell::get);
            batch.ack = ack.take();
            let (sent, more) = (batch.items.len(), batch.more);
            let upto = batch.upto;
            let (b0, t) = (ch.byte_counts(), Instant::now());
            send(ch, &Msg::Batch(batch))?;
            let (send_ms, t) = (ms(t), Instant::now());
            let reply = match recv(ch)? {
                Msg::Batch(b) => b,
                Msg::Bye { reason } => return Err(reason.chars().take(300).collect()),
                _ => return Err("the other device answered out of turn".into()),
            };
            if reply.ack == Some(upto) {
                hub.ask(Job::Confirm { peer: peer.device_id.clone(), out });
                moved.sent += sent;
            } else if sent > 0 {
                // the other side couldn't take it now (a photo is being edited there): later
                busy = true;
            }
            let wait_ms = ms(t);
            let (got, their_more, their_upto) = (reply.items.len(), reply.more, reply.upto);
            let applied = ask(hub, |r| Job::Apply { peer: peer.clone(), batch: Box::new(reply), reply: r })?;
            batch_line("lead", ch, b0, (sent, got), prepare, (send_ms, wait_ms), LAST_ASK.with(Cell::get));
            match applied {
                Ok(()) => {
                    moved.received += got;
                    // (a batch of items queued to send again keeps the same `upto` round after round: each
                    // still needs its ack, or the other side never confirms it and sends it again)
                    if got > 0 || acked != Some(their_upto) {
                        ack = Some(their_upto);
                        acked = Some(their_upto);
                    }
                }
                Err(_) => busy = true,
            }
            any |= sent + got > 0;
            if busy || (sent == 0 && !more && got == 0 && !their_more && ack.is_none()) {
                break;
            }
        }
        // files: mine, then theirs
        let wants: Vec<Want> = ask(hub, |reply| Job::Wants { peer: peer.device_id.clone(), reply })?;
        let mine = fetch(hub, peer, ch, wants)?;
        send(ch, &Msg::Turn)?;
        let theirs = serve_until_turn(hub, peer, ch)?;
        moved.files += mine;
        if busy || (!any && mine + theirs == 0) {
            break;
        }
    }
    let _ = send(ch, &Msg::Bye { reason: String::new() });
    Ok(moved)
}

/// The device that was called: answers until the other says goodbye.
pub(super) fn answer(hub: &Arc<Hub>, peer: lcc_peer::Peer, mut ch: Channel) {
    // the other device started while this one was starting with it: its exchange is turned away
    // by the device with the lower id, so exactly one goes on
    let first = match recv(&mut ch) {
        Ok(Msg::Hello(h)) => h,
        _ => return,
    };
    {
        let mut running = lock(&hub.running);
        if running.contains(&peer.device_id) && hub.me < peer.device_id {
            drop(running);
            let _ = send(&mut ch, &Msg::Bye { reason: BUSY.into() });
            return;
        }
        running.insert(peer.device_id.clone());
    }
    lock(&hub.links).entry(peer.device_id.clone()).or_default().running = true;
    let started = Instant::now();
    let out = follow(hub, &peer, &mut ch, first);
    summary("follow", &peer.name, started);
    finish(hub, &peer.device_id, out);
}

fn follow(hub: &Hub, peer: &lcc_peer::Peer, ch: &mut Channel, first: Hello) -> Outcome {
    let mut moved = Moved::default();
    let same = hello(hub, peer, ch, Some(first))?;
    let mut last: Option<(Outgoing, usize)> = None;
    for _ in 0..MAX_CYCLES.saturating_mul(64) {
        let before = ch.byte_counts();
        match recv(ch) {
            Ok(Msg::Batch(b)) if same => {
                if let Some((out, n)) = last.take()
                    && b.ack == Some(out.upto)
                {
                    hub.ask(Job::Confirm { peer: peer.device_id.clone(), out });
                    moved.sent += n;
                }
                let (got, upto) = (b.items.len(), b.upto);
                let taken = ask(hub, |reply| Job::Apply { peer: peer.clone(), batch: Box::new(b), reply })?.is_ok();
                let apply = LAST_ASK.with(Cell::get);
                if taken {
                    moved.received += got;
                }
                let (mut batch, out): (Batch, Outgoing) = ask(hub, |reply| Job::Prepare { peer: peer.device_id.clone(), reply })?;
                let prepare = LAST_ASK.with(Cell::get);
                batch.ack = taken.then_some(upto);
                let n = batch.items.len();
                let t = Instant::now();
                send(ch, &Msg::Batch(batch))?;
                batch_line("follow", ch, before, (n, got), prepare, (ms(t), 0.0), apply);
                last = Some((out, n));
            }
            Ok(Msg::Gets { wants }) if same => serve(hub, peer, ch, wants)?,
            Ok(Msg::Turn) if same => {
                let wants: Vec<Want> = ask(hub, |reply| Job::Wants { peer: peer.device_id.clone(), reply })?;
                moved.files += fetch(hub, peer, ch, wants)?;
                send(ch, &Msg::Turn)?;
            }
            Ok(Msg::Bye { .. }) => return Ok(moved),
            Ok(_) => return Err("the other device spoke out of turn".into()),
            // the other side hung up after its goodbye was lost, or the network dropped
            Err(e) => return if moved.sent + moved.received + moved.files > 0 || !same { Ok(moved) } else { Err(e) },
        }
    }
    Ok(moved)
}

/// Answers the other side's requests for files until it hands the turn back. Says how many went.
fn serve_until_turn(hub: &Hub, peer: &lcc_peer::Peer, ch: &mut Channel) -> Result<usize, String> {
    let mut n = 0;
    for _ in 0..MAX_CYCLES {
        match recv(ch)? {
            Msg::Gets { wants } => {
                n += wants.len();
                serve(hub, peer, ch, wants)?;
            }
            Msg::Turn => return Ok(n),
            Msg::Bye { reason } => return Err(reason.chars().take(300).collect()),
            _ => return Err("the other device spoke out of turn".into()),
        }
    }
    Ok(n)
}

fn part_of(dest: &Path) -> PathBuf {
    let mut name = dest.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".part");
    dest.with_file_name(name)
}

/// Whether a file's bytes are the original photo `key` names (its SHA-1, or its content hash).
fn matches_key(path: &Path, key: &str) -> std::io::Result<bool> {
    match super::record::sha1_of_key(key) {
        Some(sha1) => Ok(lcc_hash::sha1_file(path)?.to_hex() == sha1),
        None => Ok(hash_file(path)? == key),
    }
}

/// The content hash of a file's bytes, as the catalogue keys photos not hashed by SHA-1 yet.
fn hash_file(path: &Path) -> std::io::Result<String> {
    let mut f = File::open(path)?;
    let mut h = lcc_preview::Hasher128::new();
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Ok(h.finish().to_string());
        }
        h.update(buf.get(..n).unwrap_or(&[]));
    }
}

/// How many of `wants` (from the front) to ask for in one go: up to 24 thumbnails, three previews, one
/// original. A photo opened meanwhile ([`Hub::replan`]) waits behind no more than that: the other side
/// sends everything a `Gets` names, so a list asked for whole can't be cut short.
fn chunk_len(wants: &[Want]) -> usize {
    const ROOM: usize = 24;
    let (mut n, mut weight) = (0, 0);
    for w in wants {
        let cost = match w.depth {
            Depth::Thumb | Depth::None => 1,
            Depth::Preview => 8,
            Depth::Full => ROOM,
        };
        if n > 0 && weight + cost > ROOM {
            break;
        }
        weight += cost;
        n += 1;
    }
    n.max(1).min(wants.len())
}

/// Asks `peer` for files and takes them in, a few at a time ([`chunk_len`]); when a photo was opened
/// since the list was made ([`Hub::replan`]), the rest is planned again before the next few, so the
/// photo on screen comes next. Says how many arrived whole.
fn fetch(hub: &Hub, peer: &lcc_peer::Peer, ch: &mut Channel, mut wants: Vec<Want>) -> Result<usize, String> {
    if wants.is_empty() {
        return Ok(0);
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let task = hub.activity.start("sync", &format!("Syncing photos with {}", peer.name), Cancel::Flag(cancel.clone()));
    let mut total = wants.len();
    task.progress(0, total as u64);
    let (started, b0) = (Instant::now(), ch.byte_counts().1);
    let mut st = FileTimes::default();
    let mut first_ms = None;
    let (mut done, mut asked, mut replans) = (0usize, 0usize, 0u32);
    while !wants.is_empty() {
        if asked > 0 && hub.replan.swap(false, Ordering::SeqCst) {
            // (the files that came are known to the session before it plans: jobs are answered in order)
            wants = ask(hub, |reply| Job::Wants { peer: peer.device_id.clone(), reply })?;
            total = asked + wants.len();
            replans += 1;
            if wants.is_empty() {
                break;
            }
        }
        let chunk: Vec<Want> = wants.drain(..chunk_len(&wants)).collect();
        let gets: Vec<Get> = chunk
            .iter()
            .map(|w| Get { key: w.key.clone(), depth: w.depth, offset: std::fs::metadata(part_of(&w.dest)).map(|m| m.len()).unwrap_or(0) })
            .collect();
        send(ch, &Msg::Gets { wants: gets.clone() })?;
        for (w, g) in chunk.iter().zip(&gets) {
            let msg = recv(ch)?;
            first_ms.get_or_insert_with(|| ms(started));
            asked += 1;
            let (size, offset) = match msg {
                Msg::NotHere { later, .. } => {
                    if !later {
                        hub.ask(Job::Missing { peer: peer.device_id.clone(), key: w.key.clone() });
                    }
                    task.progress(asked as u64, total as u64);
                    continue;
                }
                Msg::Blob { key, depth, size, offset }
                    if key == w.key && depth == w.depth && size <= MAX_BLOB && offset <= size && (offset == 0 || offset == g.offset) =>
                {
                    (size, offset)
                }
                Msg::Bye { reason } => return Err(reason.chars().take(300).collect()),
                _ => return Err("the other device sent something that wasn't asked for".into()),
            };
            lock(&hub.moving).insert(w.key.clone());
            let got = receive(ch, w, size, offset, &cancel, &mut st);
            lock(&hub.moving).remove(&w.key);
            got?;
            hub.ask(Job::Got { key: w.key.clone(), depth: w.depth });
            done += 1;
            task.progress(asked as u64, total as u64);
        }
    }
    let (total_ms, bytes) = (ms(started), ch.byte_counts().1.saturating_sub(b0));
    tally(|t| {
        t.in_files += done as u32;
        t.in_bytes += bytes;
        t.in_ms += total_ms;
    });
    log::info!(
        "sync-timing: files in asked={asked} got={done} replans={replans} bytes={bytes} total_ms={total_ms:.0} mb_s={:.2} first_reply_ms={:.0} recv_ms={:.0} write_ms={:.0} fsync_ms={:.0} verify_rename_ms={:.0}",
        bytes as f64 / 1_048_576.0 / (total_ms / 1000.0).max(0.001),
        first_ms.unwrap_or(0.0),
        st.recv,
        st.write,
        st.fsync,
        st.verify,
    );
    Ok(done)
}

/// Where the time of the files of one `fetch` went (ms).
#[derive(Default)]
struct FileTimes {
    recv: f64,
    write: f64,
    fsync: f64,
    verify: f64,
}

/// Reads one file's frames into its `.part` file, checks it and puts it in place.
fn receive(ch: &mut Channel, w: &Want, size: u64, offset: u64, cancel: &AtomicBool, st: &mut FileTimes) -> Result<(), String> {
    let name = w.dest.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let io = |e: std::io::Error| format!("couldn't write `{name}`: {e}");
    if let Some(parent) = w.dest.parent() {
        std::fs::create_dir_all(parent).map_err(io)?;
    }
    let part = part_of(&w.dest);
    let mut f = OpenOptions::new().create(true).write(true).truncate(offset == 0).open(&part).map_err(io)?;
    f.set_len(offset).map_err(io)?;
    f.seek(SeekFrom::Start(offset)).map_err(io)?;
    let mut at = offset;
    while at < size {
        if cancel.load(Ordering::Relaxed) {
            // (what arrived stays, and the next exchange carries on from there)
            return Err("syncing photos was cancelled".into());
        }
        let t = Instant::now();
        let frame = match ch.recv_frame().map_err(|e| e.to_string())? {
            lcc_peer::Frame::Bytes(b) => b,
            lcc_peer::Frame::Json(_) => return Err("the other device broke off a file".into()),
        };
        st.recv += ms(t);
        if frame.is_empty() || frame.len() > CHUNK || frame.len() as u64 > size - at {
            return Err("the other device sent a file that doesn't match its size".into());
        }
        let t = Instant::now();
        f.write_all(&frame).map_err(io)?;
        st.write += ms(t);
        at += frame.len() as u64;
    }
    let t = Instant::now();
    f.sync_all().map_err(io)?;
    st.fsync += ms(t);
    drop(f);
    let t = Instant::now();
    let good = match w.depth {
        Depth::Full => matches_key(&part, &w.key).map_err(io)?,
        Depth::Thumb | Depth::Preview => crate::smart::is_valid(&part),
        Depth::None => false,
    };
    if !good {
        let _ = std::fs::remove_file(&part);
        return Err(format!("`{name}` arrived damaged; it is fetched again at the next exchange"));
    }
    let renamed = std::fs::rename(&part, &w.dest).map_err(io);
    st.verify += ms(t);
    renamed
}

/// Sends the files `peer` asked for (those it may have and that are here), in order.
fn serve(hub: &Hub, peer: &lcc_peer::Peer, ch: &mut Channel, wants: Vec<Get>) -> Result<(), String> {
    if wants.len() > MAX_GETS {
        return Err("the other device asked for too much at once".into());
    }
    let asked: Vec<(String, Depth)> = wants.iter().map(|g| (g.key.clone(), g.depth)).collect();
    let found = ask(hub, |reply| Job::Locate { peer: peer.device_id.clone(), wants: asked, reply })?;
    let (locate, started, b0) = (LAST_ASK.with(Cell::get), Instant::now(), ch.byte_counts().0);
    let (mut read_ms, mut sent_files) = (0.0, 0u32);
    let mut buf = vec![0u8; CHUNK];
    for (i, g) in wants.iter().enumerate() {
        let not_here = |later: bool| Msg::NotHere { key: g.key.clone(), depth: g.depth, later };
        let path = match found.get(i) {
            Some(Ok(p)) => p,
            Some(Err(later)) => {
                send(ch, &not_here(*later))?;
                continue;
            }
            None => {
                send(ch, &not_here(false))?;
                continue;
            }
        };
        let opened = File::open(path).and_then(|f| f.metadata().map(|m| (f, m.len())));
        let Ok((mut f, size)) = opened else {
            // (an original on a drive that isn't connected, say)
            send(ch, &not_here(false))?;
            continue;
        };
        if size > MAX_BLOB {
            send(ch, &not_here(false))?;
            continue;
        }
        let offset = if g.offset < size { g.offset } else { 0 };
        if f.seek(SeekFrom::Start(offset)).is_err() {
            send(ch, &not_here(false))?;
            continue;
        }
        send(ch, &Msg::Blob { key: g.key.clone(), depth: g.depth, size, offset })?;
        sent_files += 1;
        let mut at = offset;
        while at < size {
            let want = (size - at).min(CHUNK as u64) as usize;
            let slice = buf.get_mut(..want).ok_or("buffer")?;
            // (a file that shrank while it was read: the exchange ends, and the next one starts it over)
            let t = Instant::now();
            f.read_exact(slice).map_err(|e| format!("couldn't read a file to send: {e}"))?;
            read_ms += ms(t);
            ch.send_bytes(slice).map_err(|e| e.to_string())?;
            at += want as u64;
        }
    }
    let (total, bytes) = (ms(started), ch.byte_counts().0.saturating_sub(b0));
    tally(|t| {
        t.out_files += sent_files;
        t.out_bytes += bytes;
        t.out_ms += total;
    });
    log::info!(
        "sync-timing: files out asked={} sent={sent_files} bytes={bytes} total_ms={total:.0} mb_s={:.2} locate_ms={:.0} locate_queue_ms={:.0} read_ms={read_ms:.0} send_ms={:.0}",
        wants.len(),
        bytes as f64 / 1_048_576.0 / (total / 1000.0).max(0.001),
        locate.1,
        (locate.0 - locate.1).max(0.0),
        (total - read_ms).max(0.0),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn want(depth: Depth) -> Want {
        Want { key: "k".into(), depth, dest: PathBuf::from("x") }
    }

    /// Files are asked for a few at a time, so a photo opened meanwhile waits behind no more than 24
    /// thumbnails, three previews or one original; a list never makes an empty request.
    #[test]
    fn files_are_asked_for_a_few_at_a_time() {
        let n = |ds: &[Depth]| chunk_len(&ds.iter().map(|d| want(*d)).collect::<Vec<_>>());
        assert_eq!(n(&[Depth::Thumb; 30]), 24);
        assert_eq!(n(&[Depth::Preview; 10]), 3);
        assert_eq!(n(&[Depth::Full; 4]), 1);
        assert_eq!(n(&[Depth::Preview, Depth::Thumb, Depth::Thumb]), 3);
        assert_eq!(n(&[Depth::Thumb, Depth::Full]), 1, "an original after a thumbnail waits for the next request");
        assert_eq!(n(&[Depth::Full, Depth::Thumb]), 1);
        assert_eq!(n(&[Depth::Thumb]), 1);
    }
}
