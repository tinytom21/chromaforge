//! What two devices say to each other over the encrypted channel.
//!
//! A session: both send [`Msg::Hello`]; then rounds in which each sends a [`Msg::Batch`] (what
//! changed, and how far it has taken in what the other sent); then the device that started the
//! session asks for files with [`Msg::Gets`], each answered by [`Msg::Blob`] and the bytes, or
//! [`Msg::NotHere`]; then roles swap; [`Msg::Bye`] ends it.

use serde::{Deserialize, Serialize};

use crate::clock::MAX_SKEW_MS;
use crate::model::Group;
use crate::pill::Depth;
use crate::replica::Item;

/// The protocol's version: devices with different versions don't exchange (each says why:
/// [`Refusal::Protocol`]). 3: depths and takes include thumbnails (`thumb`, `thumbnails`), which
/// a version 2 device can't read.
pub const VERSION: u32 = 3;
/// The most items in one batch.
pub const MAX_ITEMS: usize = 400;
/// File bytes travel in frames of this size.
pub const CHUNK: usize = 1 << 20;
/// The largest file sent (a hostile size is refused before any byte is read).
pub const MAX_BLOB: u64 = 64 << 30;
/// The largest thumbnail sent: a 512 px smart preview (its tail's decoder facts and mattes included) is
/// a small fraction of this, so a bigger one is not a thumbnail (a hostile size is refused like
/// [`MAX_BLOB`]'s, before any byte is read or any space is reserved).
pub const MAX_THUMB: u64 = 32 << 20;

/// The largest file sent at `depth`: [`MAX_THUMB`] for a thumbnail, else [`MAX_BLOB`].
pub fn max_blob(depth: Depth) -> u64 {
    match depth {
        Depth::Thumb => MAX_THUMB,
        Depth::None | Depth::Preview | Depth::Full => MAX_BLOB,
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Hello {
    pub proto: u32,
    /// The app's version: records only merge within the same release line, `year.week` (a
    /// different one could drop settings it doesn't know; patch releases don't change records).
    pub app: String,
    /// This device's name.
    pub name: String,
    /// Its wall clock (ms since 1970).
    pub now_ms: u64,
    /// The group of its open catalogue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// The open catalogue's name.
    #[serde(default)]
    pub catalogue: String,
    /// It asks the other device to join this group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invite: Option<Group>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Batch {
    #[serde(default)]
    pub items: Vec<Item>,
    /// Confirming this number confirms the items (see `Replica::outgoing`).
    #[serde(default)]
    pub upto: u64,
    /// More waits than fitted.
    #[serde(default)]
    pub more: bool,
    /// The sender took in the other side's batches up to this number of theirs.
    #[serde(default)]
    pub ack: Option<u64>,
    /// Immich connections the sender shares with the group, key and all. Only ever sent over
    /// the encrypted, authenticated peer channel, to a device of the group; never stored in the
    /// replica.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<SharedAccount>,
}

/// The most shared Immich connections one batch carries, and the longest field taken.
pub const MAX_SHARED: usize = 8;
pub const MAX_SHARED_FIELD: usize = 2048;

/// An Immich connection one device shares with the others of its group.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedAccount {
    pub url: String,
    pub user_id: String,
    #[serde(default)]
    pub user_name: String,
    /// The API key.
    pub key: String,
    /// A certificate fingerprint the sharing device confirmed (self-signed servers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned: Option<String>,
}

impl SharedAccount {
    /// Whether every field is within bounds (a hostile peer's are dropped).
    pub fn sane(&self) -> bool {
        let ok = |s: &str| s.len() <= MAX_SHARED_FIELD && !s.chars().any(char::is_control);
        !self.url.is_empty()
            && !self.user_id.is_empty()
            && self.user_id.len() <= 128
            && !self.key.is_empty()
            && ok(&self.url)
            && ok(&self.user_id)
            && ok(&self.user_name)
            && ok(&self.key)
            && self.pinned.as_deref().is_none_or(ok)
    }
}

/// Never prints the key.
impl std::fmt::Debug for SharedAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedAccount").field("url", &self.url).field("user_id", &self.user_id).field("key", &"<hidden>").finish()
    }
}

/// One file asked for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Get {
    pub key: String,
    pub depth: Depth,
    #[serde(default)]
    pub offset: u64,
}

/// The most files asked for in one message.
pub const MAX_GETS: usize = 64;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "t")]
pub enum Msg {
    Hello(Hello),
    Batch(Batch),
    /// Send me these photos' files, each from its offset on; they are answered in order.
    Gets {
        wants: Vec<Get>,
    },
    /// The file follows, `size` bytes in all, from `offset`, in raw frames.
    Blob {
        key: String,
        depth: Depth,
        size: u64,
        offset: u64,
    },
    /// Not sent: it isn't here (`later`: it is being made, ask again), or it isn't allowed.
    NotHere {
        key: String,
        depth: Depth,
        later: bool,
    },
    /// Nothing more to ask; the other side may ask now.
    Turn,
    Bye {
        reason: String,
    },
}

/// Why two devices that reached each other don't exchange.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    Protocol,
    /// The other device runs this app version.
    Version(String),
    /// The clocks differ by this many minutes.
    Clock(u64),
}

/// Whether a session with the device that sent `theirs` can go on.
pub fn check(mine: &Hello, theirs: &Hello) -> Result<(), Refusal> {
    if theirs.proto != mine.proto {
        return Err(Refusal::Protocol);
    }
    if release_line(&theirs.app) != release_line(&mine.app) {
        return Err(Refusal::Version(theirs.app.chars().take(32).collect()));
    }
    let skew = mine.now_ms.abs_diff(theirs.now_ms);
    if skew > MAX_SKEW_MS {
        return Err(Refusal::Clock(skew / 60_000));
    }
    Ok(())
}

/// The release line of an app version: its first two numbers (`26.47.2` → `26.47`). Patch
/// releases of one line sync with each other (#1294: a phone a patch behind the desktop was
/// refused); anything that isn't `a.b[.c…]` is its own line.
pub fn release_line(app: &str) -> &str {
    let mut dots = app.match_indices('.').map(|(i, _)| i);
    let _first = dots.next();
    match dots.next() {
        Some(second) => app.get(..second).unwrap_or(app),
        None => app,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello(app: &str, now_ms: u64) -> Hello {
        Hello { proto: VERSION, app: app.into(), name: "d".into(), now_ms, group: None, catalogue: String::new(), invite: None }
    }

    #[test]
    fn devices_with_other_versions_or_clocks_are_refused_with_the_reason() {
        let me = hello("26.47.0", 1_000_000_000);
        assert_eq!(check(&me, &hello("26.47.0", 1_000_060_000)), Ok(()));
        assert_eq!(check(&me, &hello("26.46.2", 1_000_000_000)), Err(Refusal::Version("26.46.2".into())));
        // patch releases of one line sync (#1294)
        assert_eq!(check(&me, &hello("26.47.3", 1_000_000_000)), Ok(()));
        assert_eq!(check(&me, &hello("26.470.0", 1_000_000_000)), Err(Refusal::Version("26.470.0".into())));
        for odd in ["", ".", "..", "26", "26.", "é.é.é", "26.47"] {
            let _ = check(&me, &hello(odd, 1_000_000_000));
            assert!(odd.starts_with(release_line(odd)));
        }
        assert_eq!(check(&me, &hello("26.47.0", 1_000_000_000 + 3_600_000)), Err(Refusal::Clock(60)));
        assert_eq!(check(&me, &Hello { proto: 1, ..hello("26.47.0", 1_000_000_000) }), Err(Refusal::Protocol));
    }

    /// A device from before thumbnails (version 2) is refused at the hello, before any message
    /// naming a thumbnail could reach it; the messages carry thumbnails both ways.
    #[test]
    fn thumbnails_need_version_3_on_both_sides() {
        assert_eq!(VERSION, 3);
        let me = hello("26.49.0", 1_000_000_000);
        assert_eq!(check(&me, &Hello { proto: 2, ..hello("26.49.0", 1_000_000_000) }), Err(Refusal::Protocol));
        assert_eq!(check(&Hello { proto: 2, ..me.clone() }, &me), Err(Refusal::Protocol), "and the other way round");
        let gets = Msg::Gets { wants: vec![Get { key: "sha1:ab".into(), depth: Depth::Thumb, offset: 0 }] };
        let text = serde_json::to_string(&gets).unwrap();
        assert!(text.contains(r#""depth":"thumb""#), "{text}");
        assert_eq!(serde_json::from_str::<Msg>(&text).unwrap(), gets);
        let blob = Msg::Blob { key: "sha1:ab".into(), depth: Depth::Thumb, size: 10, offset: 0 };
        assert_eq!(serde_json::from_str::<Msg>(&serde_json::to_string(&blob).unwrap()).unwrap(), blob);
    }

    #[test]
    fn hostile_messages_are_errors_not_panics() {
        for bad in
            ["", "{}", "[]", r#"{"t":"gets"}"#, r#"{"t":"blob","key":1}"#, r#"{"t":"batch","items":[{"photo":{}}]}"#, r#"{"t":"hello","proto":"x"}"#]
        {
            assert!(serde_json::from_str::<Msg>(bad).is_err(), "{bad}");
        }
        // unknown extra items in a batch fail the whole message (the session ends with an error)
        assert!(serde_json::from_str::<Msg>(r#"{"t":"batch","items":[{"later":{}}]}"#).is_err());
        assert!(serde_json::from_str::<Msg>(r#"{"t":"batch"}"#).is_ok());
    }

    /// The thumbnail level adds a depth name to `Get`, `Blob` and `NotHere`, and a size cap of its own:
    /// a wrong depth, a cut-off or garbage message is an error (never a panic), and a thumbnail is
    /// held to [`MAX_THUMB`] where any other file is held to [`MAX_BLOB`].
    #[test]
    fn hostile_thumbnail_messages_are_errors_not_panics() {
        for bad in [
            r#"{"t":"gets","wants":[{"key":"k","depth":"thumbs"}]}"#,
            r#"{"t":"gets","wants":[{"key":"k","depth":"Thumb"}]}"#,
            r#"{"t":"gets","wants":[{"key":"k","depth":"THUMB"}]}"#,
            r#"{"t":"gets","wants":[{"key":"k","depth":1}]}"#,
            r#"{"t":"gets","wants":[{"key":"k","depth":null}]}"#,
            r#"{"t":"gets","wants":[{"key":"k"}]}"#,
            r#"{"t":"gets","wants":[{"key":"k","depth":"thumb","offset":-1}]}"#,
            r#"{"t":"gets","wants":[{"key":"k","depth":"thumb","offset":18446744073709551616}]}"#,
            r#"{"t":"gets","wants":[{"key":"k","depth":["thumb"]}]}"#,
            r#"{"t":"blob","key":"k","depth":"tiny","size":1,"offset":0}"#,
            r#"{"t":"blob","key":"k","depth":"thumb","size":-5,"offset":0}"#,
            r#"{"t":"blob","key":"k","depth":"thumb","size":1e99,"offset":0}"#,
            r#"{"t":"blob","key":"k","depth":"thumb","size":"big","offset":0}"#,
            r#"{"t":"notHere","key":"k","depth":"thumbnail","later":false}"#,
        ] {
            assert!(serde_json::from_str::<Msg>(bad).is_err(), "{bad}");
        }
        // every prefix of a good message, and bytes that aren't text, are errors or messages, never a panic
        let good = serde_json::to_string(&Msg::Gets { wants: vec![Get { key: "sha1:ab".into(), depth: Depth::Thumb, offset: 7 }] }).unwrap();
        for n in 0..good.len() {
            assert!(serde_json::from_str::<Msg>(&good[..n]).is_err(), "{n} bytes of {good}");
        }
        for garbage in [&[0xFFu8, 0xFE, 0x00][..], b"\0\0\0", b"{\"t\":\"gets\",\"wants\":[{\"key\":\"\xFF\"}]}", &[b'['; 10_000]] {
            assert!(serde_json::from_slice::<Msg>(garbage).is_err());
        }
        // a thumbnail's size is capped well below the largest file; the other depths keep the old cap
        assert_eq!(max_blob(Depth::Thumb), MAX_THUMB);
        const { assert!(MAX_THUMB < MAX_BLOB) };
        for d in [Depth::None, Depth::Preview, Depth::Full] {
            assert_eq!(max_blob(d), MAX_BLOB);
        }
        // a hostile thumbnail's size is read as a number and then refused by the cap, not allocated
        let huge = format!(r#"{{"t":"blob","key":"k","depth":"thumb","size":{},"offset":0}}"#, u64::MAX);
        let Ok(Msg::Blob { size, depth, .. }) = serde_json::from_str::<Msg>(&huge) else { panic!("{huge}") };
        assert!(size > max_blob(depth));
    }
}
