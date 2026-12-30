//! The local map behind the embedded caches, including how it recovers from a dropped connection.
//!
//! Changes made while disconnected are never streamed, and a hydration snapshot only says which keys
//! exist: a key deleted during the outage simply does not appear in it. Applying the new snapshot on
//! top of the old contents would therefore keep deleted keys forever. So on a reconnect every key held
//! is marked *unconfirmed*; the snapshot confirms the ones that still exist, and whatever is left
//! unconfirmed once it has finished is dropped. Reads keep being served from the old contents until then,
//! so a reconnect never exposes an empty cache.
//!
//! The wire has no end-of-snapshot marker, so the end is inferred: the first live update after a
//! snapshot entry (the server sends a cache's snapshot contiguously), or [`SNAPSHOT_QUIET_PERIOD`] with
//! no snapshot entry (an idle or empty cache). Finishing early is safe: an entry that arrives late just
//! puts its key back.
//!
//! A subscription that does not hydrate gets no snapshot to repair from, so its contents are cleared
//! on a reconnect: a miss is preferable to serving a value that may have changed or been deleted.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

/// How long without a snapshot entry before a post-reconnect snapshot is taken to have finished.
pub(crate) const SNAPSHOT_QUIET_PERIOD: Duration = Duration::from_secs(2);

/// Progress of the snapshot that follows a reconnect.
struct Resync {
    /// Keys held from before the drop that the snapshot has not yet confirmed.
    unconfirmed: HashSet<String>,
    snapshot_started: bool,
    quiet_deadline: Instant,
}

pub(crate) struct Mirror<V> {
    entries: HashMap<String, V>,
    resync: Option<Resync>,
}

impl<V> Mirror<V> {
    pub(crate) fn new() -> Self {
        Mirror { entries: HashMap::new(), resync: None }
    }

    /// The connection was re-established; `hydrate` is whether a new snapshot is on its way.
    pub(crate) fn on_reconnect(&mut self, hydrate: bool) {
        self.on_reconnect_at(hydrate, Instant::now());
    }

    fn on_reconnect_at(&mut self, hydrate: bool, now: Instant) {
        if !hydrate {
            self.clear();
            return;
        }
        self.resync = Some(Resync {
            unconfirmed: self.entries.keys().cloned().collect(),
            snapshot_started: false,
            quiet_deadline: now + SNAPSHOT_QUIET_PERIOD,
        });
    }

    /// Note an update that is about to be applied. Must be called before applying it, so that a live
    /// update ending the snapshot is applied to the settled contents.
    pub(crate) fn before_update(&mut self, snapshot: bool) {
        self.before_update_at(snapshot, Instant::now());
    }

    fn before_update_at(&mut self, snapshot: bool, now: Instant) {
        let Some(resync) = self.resync.as_mut() else { return };
        if snapshot {
            resync.snapshot_started = true;
            resync.quiet_deadline = now + SNAPSHOT_QUIET_PERIOD;
        } else if resync.snapshot_started {
            self.finish_resync();
        }
    }

    pub(crate) fn insert(&mut self, key: String, value: V) {
        if let Some(resync) = self.resync.as_mut() {
            resync.unconfirmed.remove(&key);
        }
        self.entries.insert(key, value);
    }

    /// Replace a value without treating the key as confirmed, for a delta applied to a base that may
    /// itself be out of date.
    pub(crate) fn update_with(&mut self, key: String, update: impl FnOnce(Option<V>) -> V) {
        let base = self.entries.remove(&key);
        self.entries.insert(key, update(base));
    }

    pub(crate) fn remove(&mut self, key: &str) {
        self.entries.remove(key);
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.resync = None;
    }

    fn quiet_period_elapsed(&self, now: Instant) -> bool {
        self.resync.as_ref().is_some_and(|r| now >= r.quiet_deadline)
    }

    fn finish_resync(&mut self) {
        if let Some(resync) = self.resync.take() {
            self.entries.retain(|key, _| !resync.unconfirmed.contains(key));
        }
    }
}

/// Read a shared mirror, first settling a snapshot whose quiet period has elapsed. Settling on read
/// needs no timer thread, and is indistinguishable to a reader from settling on time.
pub(crate) fn read<V, R: Default>(mirror: &Arc<RwLock<Mirror<V>>>, f: impl FnOnce(&HashMap<String, V>) -> R) -> R {
    read_at(mirror, Instant::now(), f)
}

fn read_at<V, R: Default>(mirror: &Arc<RwLock<Mirror<V>>>, now: Instant, f: impl FnOnce(&HashMap<String, V>) -> R) -> R {
    {
        let Ok(m) = mirror.read() else { return R::default() };
        if !m.quiet_period_elapsed(now) {
            return f(&m.entries);
        }
    }
    let Ok(mut m) = mirror.write() else { return R::default() };
    // Re-checked: another reader may have settled it, or a new reconnect begun, between the locks.
    if m.quiet_period_elapsed(now) {
        m.finish_resync();
    }
    f(&m.entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mirror(keys: &[&str]) -> Mirror<i32> {
        let mut m = Mirror::new();
        for k in keys {
            m.insert(k.to_string(), 1);
        }
        m
    }

    fn keys(m: &Mirror<i32>) -> Vec<&str> {
        let mut k: Vec<&str> = m.entries.keys().map(String::as_str).collect();
        k.sort();
        k
    }

    fn snapshot_entry(m: &mut Mirror<i32>, key: &str) {
        m.before_update(true);
        m.insert(key.to_string(), 2);
    }

    #[test]
    fn deleted_keys_are_dropped_by_the_first_live_update_after_the_snapshot() {
        let mut m = mirror(&["kept", "deleted"]);
        m.on_reconnect(true);
        snapshot_entry(&mut m, "kept");
        assert_eq!(keys(&m), ["deleted", "kept"], "old contents stay readable during the snapshot");
        m.before_update(false);
        m.insert("live".into(), 3);
        assert_eq!(keys(&m), ["kept", "live"]);
    }

    #[test]
    fn a_live_update_before_the_snapshot_does_not_end_it() {
        let mut m = mirror(&["kept", "deleted"]);
        m.on_reconnect(true);
        m.before_update(false);
        m.insert("live".into(), 3);
        assert_eq!(keys(&m), ["deleted", "kept", "live"]);
        snapshot_entry(&mut m, "kept");
        m.before_update(false);
        assert_eq!(keys(&m), ["kept", "live"]);
    }

    #[test]
    fn an_empty_snapshot_drops_everything_after_the_quiet_period() {
        let start = Instant::now();
        let mut m = mirror(&["deleted"]);
        m.on_reconnect_at(true, start);
        let shared = Arc::new(RwLock::new(m));
        assert_eq!(read_at(&shared, start, |e| e.len()), 1);
        assert_eq!(read_at(&shared, start + SNAPSHOT_QUIET_PERIOD, |e| e.len()), 0);
    }

    #[test]
    fn each_snapshot_entry_extends_the_quiet_period() {
        let start = Instant::now();
        let later = start + SNAPSHOT_QUIET_PERIOD - Duration::from_millis(1);
        let mut m = mirror(&["kept", "deleted"]);
        m.on_reconnect_at(true, start);
        m.before_update_at(true, later);
        m.insert("kept".into(), 2);
        let shared = Arc::new(RwLock::new(m));
        assert_eq!(read_at(&shared, start + SNAPSHOT_QUIET_PERIOD, |e| e.len()), 2);
        assert_eq!(read_at(&shared, later + SNAPSHOT_QUIET_PERIOD, |e| e.len()), 1);
    }

    #[test]
    fn a_second_drop_mid_snapshot_starts_over() {
        let mut m = mirror(&["a", "b"]);
        m.on_reconnect(true);
        snapshot_entry(&mut m, "a");
        m.on_reconnect(true);
        snapshot_entry(&mut m, "b");
        m.before_update(false);
        assert_eq!(keys(&m), ["b"]);
    }

    #[test]
    fn a_non_hydrating_reconnect_clears() {
        let mut m = mirror(&["a"]);
        m.on_reconnect(false);
        assert!(m.entries.is_empty());
    }
}
