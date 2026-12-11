# Device sync

Paired devices on the same network keep a catalog, or chosen collections of it, in step with no server in
between. This page describes what is built, how it works, and its known limits. The user's guide is the manual's
*Device sync* page (`docs/manual-site/src/content/docs/sync/devices.mdx`).

## Parts

| Part | Where |
|---|---|
| Discovery (mDNS service discovery), pairing with a six-digit code both people confirm, an encrypted mutually authenticated channel (commit-then-reveal handshake, X25519, Ed25519, ChaCha20-Poly1305) | `crates/peer` (`lcc-peer`) |
| The replicated model: group, collections, grants and takes, per-photo records, hybrid clock, pills, wire messages. Pure data and merge rules, no sockets or files | `crates/sync` (`lcc-sync`) |
| The catalog side: the replica of the open catalog, what changed here, applying what changed elsewhere, the exchange threads, files | `crates/engine/src/device_sync/` |
| `sync.*` commands (UI, CLI, MCP) | `crates/engine/src/cmd/device_sync.rs` |
| Settings ▸ Sync, the new-collection question, the top bar's waiting count | `crates/ui-egui/src/panels/peer_sync.rs` |
| The camera roll's review (in place, Keep adding new photos), the Modern library's collection picker | `crates/ui-egui/src/import_screen.rs`, `crates/ui-egui/src/modern_sources.rs` |
| Pills on grid cells and collection rows | `crates/ui-egui/src/panels/sync_pill.rs` |

## Model

- A **group** is the set of devices syncing one catalog, in one of two **modes**:
  - **Catalogue** (the whole catalog): one device's catalog is kept (the *keeper*), every other device joins with an
    empty one. Every collection is listed on every device, whether its photos travel or not.
  - **Collections**: each device keeps its own catalog and lists only the collections it was allowed.
- Every collection has one **owner** (a device; later an Immich server). The owner sets its **grant**:
  `none` (not shared), `preview` (others get previews to develop on, can't add), `serve` (originals too, can't
  add), `sync` (any device adds; originals go both ways). The photos in no collection are a collection of their
  own per device (`unfiled:<device>`).
- Every other device sets its **take**, never more than the grant allows: `none`, `thumbnails` (small previews to
  browse and develop; edits go back), `previews` (edits go back), `fullQuality` (originals; edits go back),
  `fullSync` (photos added there go to the others too). A `preview` grant allows thumbnails; an Immich album
  doesn't offer them (`Replica::set_take` refuses: the server has previews and originals only).
- A collection created while the whole catalog syncs is *undecided* until the person answers (`sync.allow` or
  `sync.skip`); the UI asks at once.
- A photo's record (develop settings, rating, flag, label, metadata) merges field by field, the later change
  winning by a hybrid logical clock.

## Photo identity

One rule names a photo on every device (`device_sync::record::key_of`):

- `sha1:<hex>`, the SHA-1 of the original's bytes, as soon as it is known. Imports hash the original, and every
  catalog back-fills the SHA-1 of older photos in the background. An Immich link-only photo, whose original isn't
  on the device, uses the checksum Immich reports for the asset, which is the same SHA-1. So a device holding the
  file and a device holding only the Immich link give the same photo the same key, and Immich and device sync
  agree on what "the same photo" is.
- Until then, the catalog's content hash of the original (older replicas used only this).
- Virtual copies, a second import of the same bytes and link-only photos without a checksum have no key.

When a photo's SHA-1 becomes known its key moves (`Replica::rekey`): its record, its places in collections and
what is queued for each device move to the new key, and if another device already told of the new key, the two
merge field by field. Opening a catalog whose replica still uses content-hash keys moves them the same way.
Each catalog keeps a table of content-hash keys of photos it knows by SHA-1, so a device that hasn't hashed a
photo yet is still understood. A photo sent under its SHA-1 key carries its content hash. A device that has
a photo with that content hash but no SHA-1 does not take the other device's word for it: it merges the record
under its own key for now, hashes that photo next, and moves to the key it computed. A wrong claim so changes
nothing; a right one ends as one photo with one key on both. A link-only photo is sent without its content hash, SHA-1 or size, which are the preview's.

A photo that arrives from another device and has a SHA-1 key is looked up on the connected Immich servers by
checksum straight away (the same lookup as for a new import), so an original Immich already has is linked, not
uploaded again. A link-only photo doesn't ask other devices for its original: it comes from Immich.

## Immich collections

- **Immich ▸ Sync Immich albums** (`immich.collections {account, on}`) on a device that holds the
  account's key: each of its albums becomes a shared collection `immich:<user id>:<album id>` inside the set
  `immich:<user id>` named "Immich", owner `immich:<user id>`, grant fixed at Sync. Every device with the account
  writes the same ids, so their copies merge and a renamed album is renamed everywhere.
- Each device takes **None**, **Previews** (link-only previews from Immich) or **Full Quality** (originals from
  Immich); Full Sync isn't offered (`Replica::set_take` refuses it). A device that takes an album lists it in the
  catalog under the album folder "Immich", created on demand.
- Which photos are in an album comes from the server, on each device that holds the key: the account's albums
  are listed on a worker about once a minute (`sync.immichRefresh` at once), and what a device takes is brought in
  with the ordinary Immich import (`link` or `copy`) and `immich.fetchOriginal`. Members of Immich collections are
  never told to another device (`Replica::tells`) and their files are never fetched from one (`may_fetch`,
  `depth_from_peers`); the collection items and the photos' records (develop settings, rating, …) travel as usual.
- A photo added to an Immich collection on any device that takes it is looked up on the server by checksum and
  linked if Immich has it (the phone's own upload, another device's), else uploaded once, then put into the album.
  A photo taken out of the collection is taken out of the album. An album removed on the server is removed from
  every device's list (its photos stay).
- An album folder named "Immich" holds the account's albums; with two accounts there are two such folders.
- **Shared or private connection.** An account is private to its device unless **Share with synced devices**
  (`immich.share {account, on}`) is on. Private: its collections and their photos' records are never told
  (`Replica::private_immich`, local state). Shared: the account (URL, user id, name, pinned certificate) and its
  API key go to each device of the group in the next exchange (`Batch::accounts`, over the encrypted,
  authenticated peer channel only, once per session per device), where the key goes into that device's key
  storage (`lcc-credentials`) and the account into its settings, shared and shown as collections. The key is
  never written to the replica, journal, logs or command results. A device that already has an account for the
  same Immich user keeps its own. Turning sharing off doesn't take the key back from devices that got it:
  revoke the key in Immich for that.
- **Account identity.** The catalog's links to Immich stay under the local `<url>#<user id>` account id. Device sync
  names the account by Immich's user id alone (a UUID), so two devices that reach one server by different URLs
  (LAN and public) share its collections.

## Camera roll

- **Settings ▸ Sync ▸ This Device ▸ Sync this device's camera roll** (`sync.cameraRoll {on, folder?}`) makes the
  collection `Camera Roll - {Device Name}` (id `roll:<device>`, kind `cameraRoll`), owned by the device and shared
  like any other collection (grant None until the person allows it). It follows the device's name.
- The folder is watched: a worker takes its stamp about every 30 s; when it changed, the folder is imported in place
  (the ordinary import, which skips what the catalog has) and the collection holds every photo whose file is in the
  folder (`sync.cameraRollScan` does it now). On a desktop the folder is chosen; on Android the app's camera-roll
  watch (MediaStore listing of DCIM/Camera through `crates/android-host`) tells the folder with
  `sync.cameraRollSeen`, so no new platform code was needed.
- No duplicates with the Immich app: a roll photo is keyed by its SHA-1, as is the Immich app's upload of it. If
  Immich has it first, the checksum lookup after import links it; if the app uploads it first (added to an Immich
  collection), the Immich app's later upload is a duplicate Immich refuses; a device that sees it only through
  Immich (link-only) and a device that gets the file from a peer hold the same key, so the photo is one photo
  everywhere, and a later import of the file onto a link-only photo makes it take the file.

## Pills

Two letters and an arrow (`RF ↓`), no colour: where the original is (**L**ocal, **R**emote, **I**mmich,
**E**qual: every device), how much of it is here (**F**ull, **P**review, **T**humbnail, **N**one), and which way changes still
travel (`↑` this device is ahead, `↓` another is, none in step). The arrow pulses while an exchange moves it.
`Session::sync_pill` and `Session::sync_collection_pill` are cached per replica generation and cheap per frame.

## Exchange in brief

1. The service starts on demand (`sync.find`, or at launch when devices are paired); a session that never asks
   opens no sockets. Only the app asks for the local network (`Reach::Lan`, set by `with_default_peers`); any other
   session listens on 127.0.0.1 only (`Reach::Loopback`), so tests never trigger a firewall prompt.
2. Each exchange with one device runs on its own thread: both sides say hello (app version, clock, the group,
   any invitation), then trade record batches until nothing moves, then each asks for the files it lacks
   (thumbnails, smart previews or originals) in 1 MiB frames into a `.part` file that a later exchange resumes.
3. The threads never touch the catalog: they ask the session, which answers from `sync.tick` (the app calls it
   once a second while sync runs, Settings open or not). The catalog keeps one writer.
4. Exchanges run about 2 s after a change here and every 20 s otherwise; **Sync Now** runs them at once.
5. What the other device sends is hostile input: a message is an error, never a panic, when it is cut short,
   names a depth that isn't `none`/`thumb`/`preview`/`full`, asks for more than `MAX_GETS` (64) files, or says a
   file is larger than `proto::max_blob(depth)` (`MAX_THUMB`, 32 MiB, for a thumbnail; `MAX_BLOB` for the rest),
   which is checked before any byte is read, and by the sender before any byte is sent.

## Thumbnails and previews

- How much of a photo a device holds is a `Depth` (`lcc_sync::pill`): `none` < `thumb` < `preview` < `full`.
  `Depth::LEVELS` lists the levels; the per-collection progress on the Sync screen ("Thumbnails 900 / 5,000 ·
  Previews …", `device_sync::progress`) counts each.
- A **thumbnail** is a small smart preview: the same `.lcsp` format (`smart::encode_as` with `smart::THUMB`:
  512 px long edge, 4:2:0 chroma, JPEG quality 80, mattes shrunk to a quarter of that), so it opens and edits like a
  smart preview, at its size. (Thumbnails made before the 512 px size were 1024 px, 4:4:4: they stay where they are. A
  proxy is current by its encoding version, not its size, so the builder does not remake them and a device that
  has one does not ask for another; they are replaced only when a thumbnail is deleted and made again.) It is kept in `<catalogue>/Thumbnails/<xx>/`, named like the smart preview, so a photo
  can hold both; a smart preview wins when there is one. A photo with only a thumbnail renders from it by the
  smart-preview path (`MediaCache::source_ref_plain`, and the render worker's fallback `smart::thumb_beside`);
  `Session::sync_thumbnail_only` tells such a photo apart.
- A device asks for the depth it takes; the device with the original serves the file it has
  (`catalog::locate`). The device holding the originals **builds ahead** (`device_sync::build`): from
  `sync.tick`, at most every 10 s and only after the replica or the catalogue changed, it queues each photo
  whose thumbnail or smart preview another device of the group takes (a device that takes the originals gets
  neither) and that it hasn't found built this session. Half the cores (at most 4, 2 on Android) build them,
  one photo per worker, each a one-thread pool at background priority (`lcc_sysmem::background_thread_priority`:
  nice 10 on Linux and Android, the lowest priority short of idle on Windows), decoding a photo once for both
  proxies. A file that is complete and of the current encoding (`smart::is_current`) is left as it is. A proxy
  asked for before it is built goes to the front of the queue and is answered "later"; one whose original
  can't be read is answered "not here" and tried again after 10 minutes.

## Opening a thumbnail-only photo

- The loupe and Develop call `Session::sync_view(id, zoomed, after, now)` for the photo on screen every frame (map
  lookups, the frame clock). Once the photo has been on screen for `after` without a break (Settings ▸ Sync ▸
  *Download full preview after*, 0–5 s, 2 s by default), or at once when it is zoomed in beyond fit, it calls
  `sync_open`; until then it says how long is left and the app draws a frame then. A photo swiped past sooner is
  never asked for, and coming back to it starts the wait again.
- `Session::sync_open(id)` asks for the photo's smart preview when this device holds only its thumbnail (`sync_thumbnail_only`). The photo goes first in
  `Lib::opened` (memory only, the latest 16, most recent first). `Lib::depth_wanted` / `Lib::depth_from_peers` raise
  an opened photo to `Depth::Preview`; the collection's take, the replica and the Sync screen's counts are not
  touched (`progress` counts by what the collections take), so the preview is an extra, not a change of level.
- `catalog::wants` puts the opened photos first (latest first), ahead of the bulk thumbnails, in the next batch of
  an exchange. `fetch` asks for files a few at a time (24 thumbnails, 3 previews or 1 original per `Gets`), and
  `sync_open` sets `Hub::replan`: before its next few the fetch asks the session for the list again (`Job::Wants`,
  which clears the flag), so the photo on screen waits behind at most the files already asked for. The other
  side sends everything a `Gets` names, so a request can't be cut short; the protocol is unchanged. `sync_open` calls `sync_now`, and `tick`
  starts an exchange with each reachable device that has not said it lacks an opened photo
  (`Lib::open_pending`; again every 5 s while one stays unanswered, `OPEN_RETRY`). A device that says "not
  here" (`Job::Missing`) is not asked again for 10 minutes or until the photo is opened again.
- The keeper sends it: `Collection::may_fetch` lets a device that takes Thumbnails be sent the preview (the owner's
  grant already allows previews); never the original. A preview not built yet is built at once (`build::urgent`).
- When it arrives (`Job::Got`) the photo is `Depth::Preview`, leaves
  `opened`, and the caches learn at once: `Availability::found` for the file's path, the decoded thumbnail source is
  dropped (`MediaCache::forget`), and `MediaCache::arrival` is part of a non-grid render's key, so the open editor
  renders again from the smart preview. Edits are stored in normalized coordinates (crop, masks, spots, gradients)
  or as fractions of the long edge, so they mean the same on the larger picture.
- `Session::sync_preview_state(id)` says what the editor's badge shows for a thumbnail-only photo
  (`PreviewFetch`): `Thumbnail` (not asked yet), `Fetching` (a device of the group is reachable and hasn't said it
  lacks the photo) or `Offline` (none is: edits go on the thumbnail and sync back as usual). `None` once the preview
  is held. The loupe draws it as a small pill at the top of the canvas.

## Previews kept on open

- A photo holding a preview (`have == Depth::Preview`) that no collection takes at a preview (`depth_wanted`), and
  that isn't a link-only Immich photo, holds it "on open" (`device_sync::kept`). Each such preview's size and when
  its photo was last on screen are in `<catalogue>/sync/previews.json` (a small file of its own: viewing a photo
  doesn't rewrite the replica; written with the replica's saves, at most every 5 s). `kept::sweep`, when the
  catalog opens, lists any on-open preview the file lacks (one held before the file existed, one a collection
  stopped taking) as viewed then, and drops entries whose photo no longer holds a preview.
- Budget: Settings ▸ Sync ▸ *Previews kept on this device* (`set_sync_preview_keep_mb`; Automatic or a size).
  Automatic (`kept::automatic_bytes`) is 1/20 of the drive's size, between 1 GB and 16 GB, and never more than
  half of (free space + what the previews take), so it scales with each device's storage and gives space back
  on a nearly full one.
- `kept::evict` runs when the catalog opens, after an on-open preview arrives and when the budget changes. Least
  recently viewed first until the previews fit: the file is deleted, `have` goes back to `Depth::Thumb` (or
  `None` when the thumbnail is gone too, which is then fetched again), `Availability::removed` and
  `MediaCache::forget` tell the caches. Never the photo on screen or two either side of it in the view's order,
  one whose edits a device hasn't confirmed (`photo_ahead`), nor one whose file is travelling (`Hub::moving`).
- An evicted photo is wanted no more than its collections take, so it is fetched again only when it is opened
  and lingered on again. Other devices don't track what this one holds (`Item::Photo::here` isn't read): one that
  asks this device for the preview is told it isn't here, as for any file it lacks.

## Files on disk

- `Chromaforge/sync/peers.json`: this device's identity and its paired devices.
- `<catalogue>/sync/replica.json`: the replica of the catalog (group, collections, records).
- `<catalogue>/sync/previews.json`: the previews kept on open, by photo key: last viewed (Unix ms) and size.
- `<catalogue>/Synced/`: originals that came from other devices.
- `<catalogue>/Smart Previews/`, `<catalogue>/Thumbnails/`: smart previews and thumbnails, made here or brought
  from another device.

## Known limits

Tracked in [gaps.md](gaps.md) (gaps 31–33).

- Virtual copies, versions and history, and keywords as a tree don't travel.
- Both devices need the same sync protocol (`lcc_sync::proto::VERSION`, 3 since thumbnails): a device on an
  older one is refused with "update the app on both devices".
- Both devices need the same release line, the version's first two numbers (`lcc_sync::proto::release_line`:
  patch releases of one line sync, #1294); the pairing handshake (`lcc-peer-v2` since 26.47.0) refuses a device
  on 26.46 or older, which shows only "connection closed" on the older side.
- Clocks must be within 5 minutes of each other, or the exchange is refused with a message.
- LAN only; mDNS is IPv4, on one interface, with no RFC 6762 probing; not tested against Apple Bonjour or
  Android NSD.
- A second import of identical bytes is the same photo, so it doesn't sync as a new one.
- Not yet tested between real devices; the tests run two devices over loopback on one machine.
