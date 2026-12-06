//! eMule compatibility integration for the daemon.
//!
//! This module is only compiled when the `emule-compat` feature is enabled.
//! It bridges `rucio-emule` into the daemon's download engine.

#![cfg(feature = "emule-compat")]

use anyhow::{Context, Result};
use rucio_emule::Ed2kLink;
use rucio_emule::ed2k::CHUNK_SIZE;
use rucio_emule::kad::packet::KadId;
use rucio_emule::kad::search::KadSource;
use rucio_emule::kad::task::{KadHandle, KadTaskConfig};
use rucio_emule::progress::{load_progress, save_progress};
use rucio_emule::transfer::{ActiveDownloads, DownloadEvent, DownloadOptions, UploadInfo};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use crate::config::Config;
use crate::db::Db;

/// Registry of running eMule download tasks: `download_id` → stop flag.
///
/// Unlike rucio downloads (driven synchronously by the main-loop engine), each
/// eMule download runs in its own spawned task. This registry lets the API stop
/// a running task promptly (set its flag) and lets the main loop avoid spawning
/// a duplicate task for an id that is already running.
pub type EmuleCancelRegistry = Arc<Mutex<HashMap<i64, Arc<AtomicBool>>>>;

/// Removes a download from the cancel registry when its task ends — on every
/// exit path (success, user stop, or error) via `Drop`.
struct RegistryGuard {
    registry: EmuleCancelRegistry,
    download_id: i64,
}

impl Drop for RegistryGuard {
    fn drop(&mut self) {
        if let Ok(mut reg) = self.registry.lock() {
            reg.remove(&self.download_id);
        }
    }
}

/// Priority-aware admission gate for eMule download slots — the replacement for
/// a plain `Semaphore`. When a slot frees, the waiting download with the highest
/// user priority takes it first (tie-break: earliest `added_at`, then lowest
/// id). No preemption: a slot is only handed out when one frees, never taken
/// from a running download.
///
/// Each `run_ed2k_download` task registers as a waiter and parks until it is its
/// turn, mirroring how it previously blocked on `Semaphore::acquire_owned`.
pub struct PriorityAdmission {
    inner: Mutex<AdmissionInner>,
    /// Pulsed whenever a slot frees or a waiter's priority changes, so parked
    /// acquirers re-evaluate whether it is now their turn.
    slot_freed: tokio::sync::Notify,
}

struct AdmissionInner {
    capacity: usize,
    active: usize,
    /// `download_id` → (priority, added_at) for every waiter currently parked in
    /// [`PriorityAdmission::acquire`]. The entry is removed on admission.
    waiters: HashMap<i64, (i64, i64)>,
}

/// Occupies one download slot for as long as it is held. Dropping it frees the
/// slot and wakes the parked waiters so the next-ranked one can proceed.
pub struct SlotPermit {
    gate: Arc<PriorityAdmission>,
}

impl PriorityAdmission {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(AdmissionInner {
                capacity,
                active: 0,
                waiters: HashMap::new(),
            }),
            slot_freed: tokio::sync::Notify::new(),
        }
    }

    /// Free slots right now (running downloads counted). Lets a caller report
    /// `queued` before parking — the same role `Semaphore::available_permits`
    /// played.
    pub fn available_permits(&self) -> usize {
        let g = self.inner.lock().unwrap();
        g.capacity.saturating_sub(g.active)
    }

    /// Register `download_id` as wanting a slot and wait until it is its turn,
    /// then occupy the slot. The returned [`SlotPermit`] holds it until dropped.
    pub async fn acquire(
        self: &Arc<Self>,
        download_id: i64,
        priority: i64,
        added_at: i64,
    ) -> SlotPermit {
        {
            let mut g = self.inner.lock().unwrap();
            g.waiters.insert(download_id, (priority, added_at));
        }
        loop {
            // Arm the wake-up *before* checking so a slot freed between the check
            // and the await is not missed (the documented `Notify` pattern).
            let notified = self.slot_freed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            {
                let mut g = self.inner.lock().unwrap();
                if g.active < g.capacity && g.is_next(download_id) {
                    g.waiters.remove(&download_id);
                    g.active += 1;
                    return SlotPermit {
                        gate: Arc::clone(self),
                    };
                }
            }
            notified.await;
        }
    }

    /// Re-rank a *waiting* download after a priority change so it is considered
    /// for the next free slot at its new level. No-op when the download is not
    /// currently waiting (already running or finished) — consistent with the
    /// no-preemption rule.
    pub fn set_priority(&self, download_id: i64, priority: i64) {
        {
            let mut g = self.inner.lock().unwrap();
            match g.waiters.get_mut(&download_id) {
                Some(w) => w.0 = priority,
                None => return,
            }
        }
        self.slot_freed.notify_waiters();
    }
}

impl AdmissionInner {
    /// True if `id` outranks every other waiter: higher priority, then earlier
    /// `added_at`, then lower id (a total order, so exactly one waiter is next).
    fn is_next(&self, id: i64) -> bool {
        let Some(&(p, a)) = self.waiters.get(&id) else {
            return false;
        };
        let me = (std::cmp::Reverse(p), a, id);
        self.waiters
            .iter()
            .all(|(&other, &(op, oa))| me <= (std::cmp::Reverse(op), oa, other))
    }
}

impl Drop for SlotPermit {
    fn drop(&mut self) {
        {
            let mut g = self.gate.inner.lock().unwrap();
            g.active = g.active.saturating_sub(1);
        }
        self.gate.slot_freed.notify_waiters();
    }
}

/// Load persisted eMule shared files into the upload whitelist at startup,
/// dropping any whose on-disk file has changed or vanished.
///
/// These are completed downloads we keep seeding (good-citizen policy). The
/// share lives in `emule_shared_files`, independent of the downloads list, so
/// clearing completed downloads does not stop sharing. A file is only kept if
/// its size and mtime still match what we recorded — otherwise the user has
/// modified/replaced it and we stop sharing (and forget it).
pub async fn load_shared_files(db: &Db, active_downloads: &ActiveDownloads) {
    let rows = match crate::db::emule_shared_files::list(db).await {
        Ok(r) => r,
        Err(e) => {
            warn!("Cannot list eMule shared files: {e}");
            return;
        }
    };
    let (mut loaded, mut dropped) = (0usize, 0usize);
    for row in rows {
        let path = std::path::PathBuf::from(&row.path);
        let disk_size = std::fs::metadata(&path)
            .map(|m| m.len() as i64)
            .unwrap_or(-1);
        let unchanged =
            disk_size == row.size && crate::api::shares::file_mtime_secs(&path) == row.mtime;
        if !unchanged {
            let _ = crate::db::emule_shared_files::delete_by_path(db, &row.path).await;
            dropped += 1;
            continue;
        }
        let Ok(hash) = <[u8; 16]>::try_from(row.ed2k_hash.as_slice()) else {
            continue;
        };
        let size = row.size as u64;
        let num_slices = size.div_ceil(CHUNK_SIZE as u64) as usize;
        active_downloads.write().await.insert(
            hash,
            UploadInfo {
                name: row.name,
                total_size: size,
                num_slices,
                path,
                complete: true,
                hashset: row.hashset,
            },
        );
        loaded += 1;
    }
    if loaded + dropped > 0 {
        info!(loaded, dropped, "Loaded eMule shared files for seeding");
    }
}

/// Watch the downloads directory and stop sharing any seeded eMule file the
/// moment it is modified or removed on disk.
///
/// On each filesystem event we look the path up in `emule_shared_files` and, if
/// it is one of our shares, re-validate it against the recorded size+mtime
/// (exactly as the startup reconcile does). Comparing against the stored record
/// — rather than trusting the event kind — means our own just-completed file
/// (which matches what we just stored) is never dropped, while a real
/// modification/removal is. Independent of the rucio share watcher and only
/// touches files present in `emule_shared_files`.
pub fn spawn_shared_files_watcher(
    db: Db,
    active_downloads: ActiveDownloads,
    downloads_dir: std::path::PathBuf,
) {
    use notify::{RecursiveMode, Watcher};

    // Per-path table of pending changes, coalesced by path. The intake loop only
    // writes here (no DB), so a slow DB can never stop it from draining the
    // inotify bridge; the worker task applies the DB and in-memory updates. The
    // same intake/worker split the Rucio share watcher uses, right-sized: no
    // debounce and no status counter, which eMule seeding has no use for.
    let pending: Arc<Mutex<HashMap<std::path::PathBuf, EmuleWatch>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let work_ready = Arc::new(tokio::sync::Notify::new());

    // Worker: drain the pending table one path at a time, doing the DB work.
    {
        let pending = Arc::clone(&pending);
        let work_ready = Arc::clone(&work_ready);
        let db = db.clone();
        let active_downloads = active_downloads.clone();
        tokio::spawn(async move {
            loop {
                work_ready.notified().await;
                // Drain to empty before parking again. The lock is only held to
                // pop one entry, never across the await below.
                loop {
                    let next = {
                        let mut map = pending.lock().unwrap();
                        map.keys()
                            .next()
                            .cloned()
                            .map(|k| (k.clone(), map.remove(&k).unwrap()))
                    };
                    let Some((path, op)) = next else { break };
                    match op {
                        EmuleWatch::Check => emule_recheck(&db, &active_downloads, &path).await,
                        EmuleWatch::RenamedFrom(old) => {
                            handle_emule_rename(&db, &active_downloads, &old, &path).await;
                        }
                    }
                }
            }
        });
    }

    // Intake: translate events into the pending table and wake the worker. Does
    // no I/O, so it always gets straight back to draining the bridge.
    tokio::spawn(async move {
        // Unbounded bridge: the inotify reader thread must never block (see
        // `crate::watcher::event_bridge`), or the fd stops draining and the
        // kernel queues events in unreclaimable memory.
        let (tx, mut rx) = crate::watcher::event_bridge();
        let mut watcher =
            match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                // Access/open events never change content; drop them at the source.
                if matches!(&res, Ok(ev) if ev.kind.is_access()) {
                    return;
                }
                let _ = tx.send(res);
            }) {
                Ok(w) => w,
                Err(e) => {
                    warn!("eMule share watcher: cannot create: {e}");
                    return;
                }
            };
        // Ensure the directory exists so the watch succeeds on a fresh install
        // (downloads complete into it later).
        let _ = std::fs::create_dir_all(&downloads_dir);
        if let Err(e) = watcher.watch(&downloads_dir, RecursiveMode::Recursive) {
            warn!(dir = %downloads_dir.display(), "eMule share watcher: cannot watch: {e}");
            return;
        }
        info!(dir = %downloads_dir.display(), "Watching downloads dir for eMule share changes");

        while let Some(ev) = rx.recv().await {
            let Ok(ev) = ev else { continue };
            if classify_emule_event(ev, &pending) {
                work_ready.notify_one();
            }
        }
    });
}

/// A pending change to a seeded eMule file, coalesced per path by the share
/// watcher's intake loop and applied by its worker.
#[derive(Debug, PartialEq, Eq)]
enum EmuleWatch {
    /// A create/modify/remove touched this path — re-check it against its row.
    Check,
    /// The file was renamed here from this old path — repoint (or drop) the seed.
    RenamedFrom(std::path::PathBuf),
}

/// Fold a notify event into the eMule watcher's pending table. Returns whether
/// anything was queued (so the caller wakes the worker). Does no I/O.
fn classify_emule_event(
    ev: notify::Event,
    pending: &Mutex<HashMap<std::path::PathBuf, EmuleWatch>>,
) -> bool {
    use notify::EventKind;
    use notify::event::{ModifyKind, RenameMode};

    let mut map = pending.lock().unwrap();
    match ev.kind {
        // Pure rename inside the watched tree: repoint our seeded entry instead
        // of dropping it, keeping the ed2k hash/hashset — no MD4 recompute.
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) if ev.paths.len() == 2 => {
            let mut paths = ev.paths.into_iter();
            let old = paths.next().unwrap();
            let new = paths.next().unwrap();
            // Cancel any stale check queued on the vanished source.
            map.remove(&old);
            map.insert(new, EmuleWatch::RenamedFrom(old));
            true
        }
        // Ignore the bare `From` half: the paired `Both` carries the repoint, and
        // treating `From` as a check on the now-vanished path could race it and
        // wrongly drop the seed. Mirrors the Rucio share watcher.
        EventKind::Modify(ModifyKind::Name(RenameMode::From)) => false,
        // Anything else that can change a file (create, data write, the `To`
        // half, removal) → re-check the path, without clobbering a pending
        // rename (the standalone `To` after `Both`).
        _ => {
            let mut queued = false;
            for path in ev.paths {
                map.entry(path).or_insert(EmuleWatch::Check);
                queued = true;
            }
            queued
        }
    }
}

/// Re-check a seeded eMule file against its recorded row and stop seeding it when
/// the content changed or the file is gone. A no-op for paths we don't seed, so
/// our own just-completed file (which matches what we stored) is never dropped.
async fn emule_recheck(db: &Db, active_downloads: &ActiveDownloads, path: &std::path::Path) {
    let path_str = path.to_string_lossy().into_owned();
    let row = match crate::db::emule_shared_files::get_by_path(db, &path_str).await {
        Ok(Some(r)) => r,
        _ => return, // not one of our shares (or DB error) — ignore
    };
    let disk_size = std::fs::metadata(path)
        .map(|m| m.len() as i64)
        .unwrap_or(-1);
    let unchanged = disk_size == row.size && crate::api::shares::file_mtime_secs(path) == row.mtime;
    if unchanged {
        return; // genuine no-op (or our own completion) — keep sharing
    }
    // Drop just this path; only stop serving the content if no other copy still
    // seeds it.
    let was_last = crate::db::emule_shared_files::delete_by_path(db, &path_str)
        .await
        .unwrap_or(false);
    if was_last && let Ok(hash) = <[u8; 16]>::try_from(row.ed2k_hash.as_slice()) {
        active_downloads.write().await.remove(&hash);
    }
    info!(path = %path.display(), "eMule shared file changed/removed — stopped sharing");
}

#[cfg(test)]
mod share_watcher_tests {
    use super::*;
    use notify::event::{ModifyKind, RenameMode};
    use notify::{Event, EventKind};
    use std::path::PathBuf;

    fn pending() -> Mutex<HashMap<PathBuf, EmuleWatch>> {
        Mutex::new(HashMap::new())
    }

    #[test]
    fn rename_coalesces_and_ignores_bare_from() {
        let map = pending();
        let old = PathBuf::from("/dl/old.avi");
        let new = PathBuf::from("/dl/new.avi");
        let name = |m| EventKind::Modify(ModifyKind::Name(m));

        // The paired `Both` queues a single repoint on the new path, and the
        // standalone `From`/`To` halves must not add a stale check on either.
        let both = Event::new(name(RenameMode::Both))
            .add_path(old.clone())
            .add_path(new.clone());
        assert!(classify_emule_event(both, &map));
        let from = Event::new(name(RenameMode::From)).add_path(old.clone());
        assert!(!classify_emule_event(from, &map));
        let to = Event::new(name(RenameMode::To)).add_path(new.clone());
        assert!(classify_emule_event(to, &map));

        let g = map.lock().unwrap();
        assert_eq!(g.get(&new), Some(&EmuleWatch::RenamedFrom(old)));
        assert!(!g.contains_key(&PathBuf::from("/dl/old.avi")));
        assert_eq!(g.len(), 1);
    }

    #[test]
    fn writes_and_removes_coalesce_to_one_check() {
        let map = pending();
        let p = PathBuf::from("/dl/file.bin");

        let modify = Event::new(EventKind::Modify(ModifyKind::Any)).add_path(p.clone());
        let remove =
            Event::new(EventKind::Remove(notify::event::RemoveKind::File)).add_path(p.clone());
        assert!(classify_emule_event(modify, &map));
        assert!(classify_emule_event(remove, &map));

        let g = map.lock().unwrap();
        assert_eq!(g.get(&p), Some(&EmuleWatch::Check));
        assert_eq!(g.len(), 1);
    }
}

/// Handle a rename of a seeded eMule file. When the content is unchanged (new
/// path's size + mtime match the recorded row) we repoint the share in place —
/// the ed2k hash and hashset are kept, no MD4 recompute — and update the upload
/// whitelist's serving path. If the content changed (a write around the rename),
/// fall back to dropping the share; a Rucio re-index will re-seed it.
async fn handle_emule_rename(
    db: &Db,
    active_downloads: &ActiveDownloads,
    old: &std::path::Path,
    new: &std::path::Path,
) {
    let old_str = old.to_string_lossy().into_owned();
    let row = match crate::db::emule_shared_files::get_by_path(db, &old_str).await {
        Ok(Some(r)) => r,
        _ => return, // not one of our seeded files — nothing to do
    };
    let Ok(hash) = <[u8; 16]>::try_from(row.ed2k_hash.as_slice()) else {
        return;
    };

    let disk_size = std::fs::metadata(new).map(|m| m.len() as i64).unwrap_or(-1);
    let unchanged = disk_size == row.size && crate::api::shares::file_mtime_secs(new) == row.mtime;

    if !unchanged {
        // Content changed alongside the rename → stop seeding the stale file.
        // Only forget the content if this was its last seeded copy.
        let was_last = crate::db::emule_shared_files::delete_by_path(db, &old_str)
            .await
            .unwrap_or(false);
        if was_last {
            active_downloads.write().await.remove(&hash);
        }
        info!(path = %new.display(), "eMule shared file changed on rename — stopped sharing");
        return;
    }

    let new_str = new.to_string_lossy().into_owned();
    let new_name = new
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| new_str.clone());
    if crate::db::emule_shared_files::rename_path(db, &old_str, &new_str, &new_name)
        .await
        .unwrap_or(false)
    {
        // Repoint the upload whitelist's serving path (the hash key is unchanged).
        if let Some(info) = active_downloads.write().await.get_mut(&hash) {
            info.path = new.to_path_buf();
            info.name = new_name;
        }
        debug!(from = %old.display(), to = %new.display(), "eMule seeded file renamed (repointed)");
    }
}

/// How long between rounds of re-announcing our shared files as Kad sources.
/// Hardcoded by design — eMule republishes sources roughly every 5 hours and
/// there is nothing user-tunable worth exposing here.
const SOURCE_REPUBLISH_INTERVAL: Duration = Duration::from_secs(5 * 60 * 60);
/// Shorter retry when we can't publish because the port looks firewalled, so a
/// node that becomes reachable starts seeding without waiting a full round.
const SOURCE_REPUBLISH_RETRY: Duration = Duration::from_secs(20 * 60);
/// Delay before the first round so bootstrap and the first Kad firewall checks
/// can run and the reachability verdict can settle.
const SOURCE_REPUBLISH_WARMUP: Duration = Duration::from_secs(5 * 60);
/// Spacing between individual publishes within a round, so a large share list
/// does not monopolise the single Kad search slot.
const SOURCE_PUBLISH_SPACING: Duration = Duration::from_secs(10);
/// A peer connecting to us within this window is current proof the eMule TCP
/// port is open. Mirrors the status page's "Open" verdict window.
const PUBLISH_REACHABLE_WINDOW_SECS: u64 = 20 * 60;

/// Whether the eMule TCP port looks reachable enough to publish ourselves as a
/// source. We only publish when High-ID: a recent inbound connection is direct
/// proof, and a UPnP mapping or a user-configured external IP are firm promises.
/// Publishing a firewalled source (no buddy support) would just litter the DHT
/// with an entry nobody can reach — the opposite of good citizenship.
async fn publish_reachable(
    config: &Config,
    last_inbound_at: &AtomicU64,
    upnp_external_ip: &tokio::sync::RwLock<Option<String>>,
) -> bool {
    let last = last_inbound_at.load(Ordering::Relaxed);
    if last != 0 {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if now.saturating_sub(last) <= PUBLISH_REACHABLE_WINDOW_SECS {
            return true;
        }
    }
    if config.network.upnp && upnp_external_ip.read().await.is_some() {
        return true;
    }
    config.emule.external_ip.is_some()
}

/// Periodically announce the files we seed (`emule_shared_files`) to the Kad DHT
/// as sources, so other clients can discover us by the canonical route instead
/// of only through client-to-client source exchange. Runs only while the eMule
/// TCP port looks reachable (see [`publish_reachable`]).
pub fn spawn_source_republisher(
    db: Db,
    kad: KadHandle,
    config: Arc<Config>,
    last_inbound_at: Arc<AtomicU64>,
    upnp_external_ip: Arc<tokio::sync::RwLock<Option<String>>>,
) {
    tokio::spawn(async move {
        tokio::time::sleep(SOURCE_REPUBLISH_WARMUP).await;
        loop {
            if !publish_reachable(&config, &last_inbound_at, &upnp_external_ip).await {
                debug!("Skipping eMule source publish — TCP port not reachable yet");
                tokio::time::sleep(SOURCE_REPUBLISH_RETRY).await;
                continue;
            }
            let files = match crate::db::emule_shared_files::list(&db).await {
                Ok(f) => f,
                Err(e) => {
                    warn!("Source republish: cannot list shared files: {e}");
                    Vec::new()
                }
            };
            if !files.is_empty() {
                info!(
                    count = files.len(),
                    "Republishing eMule shared files as Kad sources"
                );
                // Identical content seeded from several paths shares one hash;
                // publish each hash once per round.
                let mut published = std::collections::HashSet::new();
                for row in files {
                    let Ok(bytes) = <[u8; 16]>::try_from(row.ed2k_hash.as_slice()) else {
                        continue;
                    };
                    if !published.insert(bytes) {
                        continue;
                    }
                    let hash = rucio_emule::ed2k::Ed2kHash::from_bytes(bytes);
                    let stored = kad.publish_source(hash, row.size.max(0) as u64).await;
                    debug!(
                        hash = %hex::encode(row.ed2k_hash),
                        stored,
                        "Published eMule source to Kad"
                    );
                    tokio::time::sleep(SOURCE_PUBLISH_SPACING).await;
                }
            }
            tokio::time::sleep(SOURCE_REPUBLISH_INTERVAL).await;
        }
    });
}

/// Compute the ed2k hashes of files already shared on the Rucio network so they
/// can be seeded to the eMule Kad DHT as sources too — a one-shot catch-up for
/// files that existed before this run (they generate no filesystem event, so
/// the live channel never sees them).
///
/// Runs once at startup, gently: each file is hashed off the async runtime
/// (`spawn_blocking`) with `spacing` between files, so catching up on a large
/// pre-existing library does not monopolise disk I/O — this is best-effort
/// seeding, never urgent. `spacing` comes from `emule.backfill_spacing_secs`
/// (default 3 s); `Duration::ZERO` disables the pause. Files added or changed
/// *while running* are handled by [`spawn_ed2k_indexer`] instead (the channel
/// path is never spaced), so this is not a loop — no periodic CPU spikes.
pub fn spawn_ed2k_startup_backfill(
    db: Db,
    active_downloads: ActiveDownloads,
    pending: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    spacing: Duration,
) {
    use std::sync::atomic::Ordering;
    tokio::spawn(async move {
        // Snapshot the candidates once. Anything indexed after this point comes
        // in through the live channel, and anything that fails here is retried
        // on the next startup — we never re-poll on a timer.
        let candidates =
            match crate::db::emule_shared_files::list_backfill_candidates(&db, i64::MAX).await {
                Ok(c) => c,
                Err(e) => {
                    warn!("ed2k startup backfill: cannot list candidates: {e}");
                    return;
                }
            };
        if candidates.is_empty() {
            return;
        }
        info!(
            count = candidates.len(),
            "Computing ed2k hashes for existing Rucio shares to seed on eMule"
        );
        // Reflect the backlog in the eMule hashing gauge (shown in the UI).
        pending.fetch_add(candidates.len(), Ordering::Relaxed);
        for cand in candidates {
            backfill_path(&db, &active_downloads, std::path::PathBuf::from(cand.path)).await;
            pending.fetch_sub(1, Ordering::Relaxed);
            if !spacing.is_zero() {
                tokio::time::sleep(spacing).await;
            }
        }
    });
}

/// Consume freshly-indexed Rucio share paths and seed each on eMule, hashing it
/// the moment it becomes a share — event-driven, so no periodic rescan is ever
/// needed. The sender side is the share watcher's `on_file_upsert` (live events
/// and offline-reconcile alike) via [`crate::ed2k_index::Ed2kIndex::enqueue`],
/// which uses `try_send`, so a burst that overflows the channel simply drops the
/// surplus — recovered by the reconcile sweep. eMule seeding must never throttle
/// the Rucio share pipeline. `pending` mirrors the queue depth for the UI; each
/// finished file decrements it (the sender incremented it on enqueue).
pub fn spawn_ed2k_indexer(
    db: Db,
    active_downloads: ActiveDownloads,
    mut rx: tokio::sync::mpsc::Receiver<std::path::PathBuf>,
    pending: std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    use std::sync::atomic::Ordering;
    tokio::spawn(async move {
        while let Some(path) = rx.recv().await {
            backfill_path(&db, &active_downloads, path).await;
            pending.fetch_sub(1, Ordering::Relaxed);
        }
    });
}

/// Hash one shared file and register it for eMule source seeding. Self-contained
/// and best-effort: it stats the file itself, and any error (file vanished,
/// unreadable, or changed mid-hash) is logged at debug and skipped — a later
/// startup backfill or re-index event retries it.
async fn backfill_path(db: &Db, active_downloads: &ActiveDownloads, path: std::path::PathBuf) {
    let Ok(md) = std::fs::metadata(&path) else {
        return; // gone since it was indexed
    };
    if !md.is_file() {
        return;
    }
    let size0 = md.len() as i64;
    let mtime0 = crate::api::shares::file_mtime_secs(&path);

    // Incremental guard: if this path is already recorded with the same size
    // and mtime, the file is unchanged, so its ed2k hash and hashset are too —
    // don't re-run MD4. Mirrors index_file's native-side short-circuit and keeps
    // backfill_path cheap to call from any site that walks a whole tree (e.g.
    // re-adding an already-shared directory enqueues every file). An unchanged
    // row means startup's load_shared_files already put the file in
    // active_downloads, so there is nothing else to do here.
    if let Ok(Some(row)) =
        crate::db::emule_shared_files::get_by_path(db, &path.to_string_lossy()).await
        && row.size == size0
        && row.mtime == mtime0
    {
        return;
    }

    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    let hash_path = path.clone();
    let computed = tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(&hash_path)?;
        rucio_emule::ed2k::hash_reader_full(std::io::BufReader::new(file))
    })
    .await;
    let (hash, parts) = match computed {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            debug!(path = %path.display(), "ed2k backfill: cannot hash file: {e}");
            return;
        }
        Err(e) => {
            debug!(path = %path.display(), "ed2k backfill: hashing task failed: {e}");
            return;
        }
    };

    // Re-stat after hashing: if size or mtime moved while we were reading, the
    // file changed under us — skip; the change will re-trigger indexing and we
    // pick up the new state from there.
    let disk_size = std::fs::metadata(&path)
        .map(|m| m.len() as i64)
        .unwrap_or(-1);
    if disk_size != size0 || crate::api::shares::file_mtime_secs(&path) != mtime0 {
        debug!(path = %path.display(), "ed2k backfill: file changed mid-hash, skipping");
        return;
    }

    let size = size0.max(0) as u64;
    let hashset = rucio_emule::ed2k::finalize_hashset(&parts, size, &hash);
    let hash_bytes = *hash.as_bytes();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Err(e) = crate::db::emule_shared_files::upsert(
        db,
        &hash_bytes,
        &name,
        size,
        &path.to_string_lossy(),
        mtime0,
        &hashset,
        now,
    )
    .await
    {
        warn!(path = %path.display(), "ed2k backfill: cannot record share: {e}");
        return;
    }
    let num_slices = size.div_ceil(CHUNK_SIZE as u64) as usize;
    active_downloads.write().await.insert(
        hash_bytes,
        UploadInfo {
            name,
            total_size: size,
            num_slices,
            path,
            complete: true,
            hashset,
        },
    );
    debug!(hash = %hash, "ed2k backfill: now seeding Rucio share on eMule");
}

/// The `.part` and `.part.met` paths for an eMule download identified by its raw
/// 16-byte ed2k hash. Single source of truth for the temp-file naming, shared
/// by the download task and the API (cancel/delete cleanup).
pub fn part_paths(
    config: &Config,
    ed2k_hash: &[u8; 16],
) -> (std::path::PathBuf, std::path::PathBuf) {
    let hash = rucio_emule::ed2k::Ed2kHash::from_bytes(*ed2k_hash);
    let temp = &config.emule.temp_dir;
    (
        temp.join(format!("{hash}.part")),
        temp.join(format!("{hash}.part.met")),
    )
}

/// Bind the persistent Kad2 UDP socket on the configured port and spawn the
/// Kad2 background task.
///
/// The returned [`KadHandle`] is the only way to interact with Kad2 from the
/// rest of the daemon — it must **not** share the underlying socket.
/// Bind the eMule TCP listener on the configured port.
///
/// Returns a `TcpListener` ready to be passed to
/// [`rucio_emule::transfer::serve_incoming`] for High-ID operation.
/// Logs a warning and returns an error if the port cannot be bound (e.g. already
/// in use), but the rest of the daemon keeps running in Low-ID mode.
pub async fn start_emule_tcp_listener(config: &Config) -> Result<tokio::net::TcpListener> {
    let port = config.emule.tcp_port;
    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{port}"))
        .await
        .with_context(|| format!("bind eMule TCP socket on port {port}"))?;
    info!(port, "eMule TCP socket bound (High-ID mode)");
    Ok(listener)
}

pub async fn start_kad_task(config: &Config) -> Result<KadHandle> {
    let port = config.emule.udp_port;
    let socket = UdpSocket::bind(format!("0.0.0.0:{port}"))
        .await
        .with_context(|| format!("bind Kad2 UDP socket on port {port}"))?;
    info!(port, "Kad2 UDP socket bound");

    let our_id = KadId::random();
    // Our persistent eMule user hash: published as the Kad source owner ID so
    // downloaders can key TCP obfuscation to us (separate from the node KadId).
    let user_hash = crate::emule_identity::load_or_create(&crate::emule_identity::path(config));
    let task_cfg = KadTaskConfig {
        tcp_port: config.emule.tcp_port,
        initial_external_ip: config
            .emule
            .external_ip
            .unwrap_or(std::net::Ipv4Addr::UNSPECIFIED),
        user_hash,
        announce_hash: crate::emule_identity::announce_hash(config),
        ..KadTaskConfig::default()
    };

    let handle = rucio_emule::kad::task::spawn(Arc::new(socket), our_id, task_cfg);

    // Seed the routing table from cached/bootstrap contacts so the first
    // download does not have to wait for an on-demand bootstrap. Run it in the
    // background: the bootstrap waits on UDP replies from up to 200 peers and
    // would otherwise block startup — including the HTTP/WS server, which is
    // spawned later in `run()` — for several seconds. Downloads re-bootstrap
    // on demand if the table is still thin when they start.
    let seeds = load_kad_seeds(config, 200);
    if !seeds.is_empty() {
        let boot_handle = handle.clone();
        tokio::spawn(async move {
            info!(
                seeds = seeds.len(),
                "Bootstrapping Kad2 from cached/bootstrap contacts"
            );
            let count = boot_handle.bootstrap(seeds).await;
            info!(contacts = count, "Kad2 initial bootstrap done");
        });
    } else {
        info!("No Kad2 seeds available at startup (download nodes.dat first)");
    }

    Ok(handle)
}

/// Number of fruitless retry rounds (no sources / no progress) after which a
/// download is reported as `stalled`.  With the back-off below this is reached
/// after roughly 15 minutes.  The download keeps retrying regardless.
const STALL_AFTER_ROUNDS: u32 = 5;

/// How many times a single source is tried within one download round before it
/// is dropped from the pool. A peer that is briefly queueing us (slots full) or
/// glitches mid-transfer is returned to the back of the pool and retried this
/// many times — interleaved with other sources — instead of being lost for the
/// whole round on the first failure.
const MAX_SOURCE_ATTEMPTS: u32 = 3;

/// Floor for the dynamic endgame window (see `endgame_window` in the download
/// loop): even a low-parallelism download races at least its last few slices.
const ENDGAME_MIN_WINDOW: usize = 4;

/// Pick an unfinished slice this source can serve to race in endgame, or `None`
/// when endgame does not apply. Endgame engages only when 1..=`window` slices
/// remain unfinished, so duplicate fetches happen only on the tail. `done[i]`
/// marks completed slices; `in_flight[i]` is how many workers are already
/// fetching slice `i`; `has_part(i)` whether this source holds it.
///
/// Among the slices this source can still serve it returns the one with the
/// FEWEST workers on it, spreading the spare capacity across the whole tail — so
/// every remaining slice, including one stuck behind a slow owner, gets extra
/// help — instead of piling every racer onto the same (lowest-index) slice.
fn endgame_pick(
    done: &[bool],
    in_flight: &[u16],
    window: usize,
    has_part: impl Fn(usize) -> bool,
) -> Option<usize> {
    let unfinished = done.iter().filter(|&&d| !d).count();
    if unfinished == 0 || unfinished > window {
        return None;
    }
    (0..done.len())
        .filter(|&i| !done[i] && has_part(i))
        .min_by_key(|&i| in_flight[i])
}

/// Tracks how many workers are currently fetching each slice, so [`endgame_pick`]
/// can spread racers across the tail. Increments on creation and decrements on
/// drop, so every download exit path (success, loss, error) is covered.
struct InFlight {
    counts: Arc<Mutex<Vec<u16>>>,
    idx: usize,
}

impl InFlight {
    fn enter(counts: &Arc<Mutex<Vec<u16>>>, idx: usize) -> Self {
        counts.lock().unwrap()[idx] += 1;
        Self {
            counts: counts.clone(),
            idx,
        }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut g = self.counts.lock().unwrap();
        g[self.idx] = g[self.idx].saturating_sub(1);
    }
}

/// Pause before re-attempting a source that just refused or failed to connect,
/// when it is the only source left to try. Retrying instantly would hammer a
/// single peer in a tight loop (~60 ms per attempt), and eMule tracks rapid
/// reconnects — it can extend a refusal or drop us onto an ignore list. Only
/// connection failures wait: a mid-transfer glitch on a connection that did
/// work is still retried immediately. With several sources in the pool the
/// rotation between them already spaces out hits on any one peer, so the wait
/// is skipped there.
const CONNECT_RETRY_BACKOFF_SECS: u64 = 3;

/// Backoff before re-dialing a peer whose *cold connect* failed before any reask
/// reached it (TCP refused, handshake error, no-such-file). Nothing was asked, so
/// eMule's anti-leecher window is not in play; this only keeps us from hammering a
/// momentarily unreachable peer in a tight loop.
const RECONNECT_BACKOFF: Duration = Duration::from_secs(60);

/// Cooldown before re-asking a peer to which we actually sent `OP_STARTUPLOAD_REQ`
/// (it queued us, or went silent after the reask). This mirrors eMule's
/// `MIN_REQUESTTIME` (10 min): re-knocking the same file sooner charges a bad
/// request against us (`CUpDownClient::AddRequestCount`) and bans us at
/// `BADCLIENTBAN` (4 strikes). Warm pooled connections hold their slot and switch
/// files in place without reasking, so this gates only a *fresh reask* after we
/// abandoned a full queue — never the warm A4AF path.
const REASK_COOLDOWN: Duration = Duration::from_secs(600);

/// How long a source stays on the per-download dead list after it answered
/// `OP_FILENOTFOUND` (it does not have this file). Comfortably longer than a
/// search round (`SOURCE_CACHE_SECS`), so we skip re-dialing it for several rounds
/// instead of every round, but it expires so a long-running download eventually
/// re-checks a peer that may have since acquired the file.
const DEAD_SOURCE_TTL: Duration = Duration::from_secs(2 * 60 * 60);

/// Exponential back-off for source-search retries.
/// Sequence: 30 s, 60 s, 2 min, 4 min, 8 min, 16 min, 30 min (cap), …
fn retry_delay_secs(attempt: u32) -> u64 {
    const BASE: u64 = 30;
    const MAX: u64 = 30 * 60;
    // Cap the shift so we never overflow u64 before the min() clamps us.
    (BASE * (1_u64 << attempt.min(10))).min(MAX)
}

/// Download progress shared across all workers of a single eMule download.
///
/// `per_slice[i]` holds the bytes fetched so far for slice `i` (its full length
/// once complete, 0 while pending), and `total` is their running sum. Every
/// worker updates the slice it owns and reads `total`, so the reported byte
/// count reflects every in-flight slice at once. Without this, each worker
/// reported only its own slice added to a global baseline captured when it
/// started — and because workers emit progress events independently and
/// interleaved, the total jumped up and down as different workers reported.
struct ProgressState {
    per_slice: Vec<u64>,
    total: u64,
}

/// Run a full eMule download pipeline using the running Kad2 task.
///
/// The `download_id` is the `emule_downloads.id` row that was already created
/// by the caller (via `db::emule_downloads::create`).  This function owns the
/// lifecycle of that row from `finding_providers` through to `completed`.
///
/// This function **never returns an error due to "no sources" or "peers
/// failed"** — those are transient conditions that trigger a retry, exactly
/// as the real eMule client behaves.  The only way a download stops is:
///
/// - It completes successfully.
/// - The user cancels it (detected by polling the DB status).
/// - A hard infrastructure error occurs (cannot read nodes.dat, cannot create
///   temp directory, I/O error on the completed file, etc.).
// Every log line in this function carries `dl = download_id` so it is clear
// which download it belongs to; the "Starting eMule download" line additionally
// logs the name + hash, so `dl` can be mapped to a file from a single line.
#[allow(clippy::too_many_arguments)]
pub async fn run_ed2k_download(
    link_str: &str,
    download_id: i64,
    config: &Arc<Config>,
    db: &Db,
    kad: &KadHandle,
    active_downloads: &ActiveDownloads,
    download_slots: &Arc<PriorityAdmission>,
    conn_pool: &Arc<rucio_emule::pool::PeerConnPool>,
    live_stats: &crate::live_stats::LiveStatsMap,
    metrics: &crate::metrics::MetricsSink,
    download_throttle: &Arc<crate::throttle::TokenBucket>,
    notifier: &crate::notifier::Notifier,
    node_tx: tokio::sync::mpsc::Sender<crate::node::messages::NodeCmd>,
    cancel: Arc<AtomicBool>,
    cancel_registry: EmuleCancelRegistry,
    auto_clear: Arc<AtomicBool>,
    // True only on the ADD path: when a `.part` already sits in the temp dir but
    // its `.part.met` progress sidecar is missing/incoherent, re-validate the
    // on-disk data against the (peer-provided, root-verified) hashset and adopt
    // the slices that check out — instead of re-downloading them. A normal
    // resume passes `false` and trusts the sidecar as before.
    adopt_from_disk: bool,
    // Marks the finished file's path while we index it so the filesystem watcher
    // skips it — the completed download is hashed once here, not again by inotify.
    index_guard: crate::index_guard::IndexGuard,
) -> Result<()> {
    // Deregister from the cancel registry on every exit path (the flag was
    // inserted by the spawn site before this task started).
    let _registry_guard = RegistryGuard {
        registry: cancel_registry,
        download_id,
    };

    // 1. Parse the link.
    let link = Ed2kLink::parse(link_str).with_context(|| format!("parse ed2k link: {link_str}"))?;
    info!(dl = download_id, name = %link.name, size = link.size, hash = %link.hash, "Starting eMule download");

    // 2. Bootstrap if the routing table is thin.
    let contact_count = kad.contact_count().await;
    if contact_count < 4 {
        info!(
            dl = download_id,
            contact_count, "Routing table thin — re-bootstrapping from cached/bootstrap contacts"
        );
        let seeds = load_kad_seeds(config, 200);
        if seeds.is_empty() {
            let msg = "No Kad2 seeds available (download nodes.dat first)";
            let _ =
                crate::db::emule_downloads::set_status(db, download_id, "error", Some(msg)).await;
            anyhow::bail!("{msg}");
        }
        let after = kad.bootstrap(seeds).await;
        info!(dl = download_id, contacts = after, "Kad2 re-bootstrap done");
    } else {
        // Per-download check of the shared routing table — at info this prints
        // once per concurrent download (all identical). The single
        // "Kad2 initial bootstrap done" already reports readiness.
        debug!(
            dl = download_id,
            contact_count, "Kad2 routing table ready, skipping bootstrap"
        );
    }

    // Create the temp directory and paths once — they never change.
    let emule_temp = &config.emule.temp_dir;
    std::fs::create_dir_all(emule_temp)
        .with_context(|| format!("create emule temp dir: {}", emule_temp.display()))?;
    let (part_path, met_path) = part_paths(config, link.hash.as_bytes());

    // Number of ed2k slices (one per CHUNK_SIZE block).
    let num_slices = link.size.div_ceil(CHUNK_SIZE as u64) as usize;
    // A single-part file (file_size <= CHUNK_SIZE) has no hashset: its ed2k hash
    // IS the MD4 of that one part, so we can verify directly without asking a
    // peer. Multi-part files must obtain (and verify) the hashset from a source
    // before any data is accepted.
    let single_part = num_slices <= 1;

    // Per-part MD4 hashes used to verify each downloaded slice. For a
    // single-part file the ed2k hash itself is the only part hash; for a
    // multi-part file we start empty and the first source that returns a
    // hashset reproducing the ed2k root (verified with `verify_part_hashes`)
    // fills it. Held for the whole download — not per round — so once any
    // source has provided it we never ask again, even across reconnects and
    // fresh source searches. Shared so every worker verifies against the same
    // trusted set.
    let part_hashes: Arc<Mutex<Option<Vec<[u8; 16]>>>> = Arc::new(Mutex::new(if single_part {
        Some(vec![*link.hash.as_bytes()])
    } else {
        None
    }));

    // Live-stats map key: eMule downloads use negative ids (see the API).
    let live_key = -download_id;

    // Register this file for partial upload serving so eMule peers can fetch
    // already-completed slices from us, building credit on the network.
    let hash_key = *link.hash.as_bytes();
    active_downloads.write().await.insert(
        hash_key,
        UploadInfo {
            name: link.name.clone(),
            total_size: link.size,
            num_slices,
            // While downloading we serve the partial slices from the .part file.
            path: part_path.clone(),
            complete: false,
            // No hashset yet — we serve it only once the file is complete.
            hashset: Vec::new(),
        },
    );

    // A download slot (`max_concurrent_downloads`) represents *actively
    // downloading*, not merely being in this loop. We claim it only once we
    // have sources and are about to transfer (see below), so downloads stuck in
    // `finding_providers` never starve ones that do have sources. It is held
    // with hysteresis: kept across short re-search rounds and released only when
    // the download falls back to `stalled` (or pauses / finishes, when this
    // function returns and the permit drops).
    let mut slot: Option<SlotPermit> = None;

    // How long to reuse a source cache before querying Kad2 again.
    // eMule's own re-ask interval is 30 minutes; we match it to avoid
    // hammering the network with repeated source requests for the same hash.
    const SOURCE_CACHE_SECS: u64 = 30 * 60;

    // 3 + 4. Main retry loop: search → try peers → if all fail, search again.
    let mut cached_sources: Vec<KadSource> = Vec::new();
    let mut last_search_at: Option<Instant> = None;
    let mut retry_count: u32 = 0;

    // Our persistent eMule user hash, advertised in the download HELLO so a peer
    // sees the same identity whether it uploads to or downloads from us. Stored
    // on disk next to identity.key (see crate::emule_identity), not in the DB.
    let our_user_hash = crate::emule_identity::load_or_create(&crate::emule_identity::path(config));
    let our_nick = config.emule.nick.clone();

    // ADD path: rebuild a missing/incoherent `.part.met` from the bytes on disk
    // once we hold a root-verified hashset. Latched so it runs at most once for
    // the whole download (across re-search rounds), never on a normal resume.
    let reconciled = Arc::new(AtomicBool::new(false));

    // Per-peer cooldown deadline, keyed by address: the instant a peer becomes
    // askable again after a failed attempt. A peer we actually reasked (sent
    // STARTUPLOAD_REQ) waits `REASK_COOLDOWN` (eMule's reask window) so we never
    // re-knock it inside `MIN_REQUESTTIME` and trip its anti-leecher ban; a peer
    // whose cold connect failed before any reask waits only `RECONNECT_BACKOFF`.
    // Held for the whole download — not per round — so the pacing survives
    // re-search rounds that re-add the same sources with a fresh attempt count.
    let peer_cooldown: Arc<Mutex<HashMap<std::net::SocketAddrV4, Instant>>> =
        Arc::new(Mutex::new(HashMap::new()));

    // Dead-source list: peers that answered OP_FILENOTFOUND, keyed by address →
    // expiry deadline. We drop them from the source cache and skip re-adding them
    // until the deadline so a peer that said "I don't have this file" is not
    // re-dialed every search round. Pruned each round so the map stays bounded.
    let dead_sources: Arc<Mutex<HashMap<std::net::SocketAddrV4, Instant>>> =
        Arc::new(Mutex::new(HashMap::new()));

    loop {
        // Check for user-requested stop (cancel / pause) before doing any work.
        // The in-memory `cancel` flag makes the round abort promptly; the DB
        // status tells us *why* (pause keeps the partial file, cancel discards
        // it). Re-read the DB even when only the flag is set, to classify.
        if cancel.load(Ordering::Relaxed) || stop_reason(db, download_id).await.is_some() {
            let reason = stop_reason(db, download_id)
                .await
                .unwrap_or_else(|| "cancelled".to_string());
            info!(dl = download_id, status = %reason, "eMule download stopped by user");
            cleanup_on_stop(
                &reason,
                &part_path,
                &met_path,
                active_downloads,
                &hash_key,
                live_stats,
                live_key,
            )
            .await;
            return Ok(());
        }

        // Determine which slices have already been downloaded by consulting
        // the .part.met progress file.  Completed slices are skipped.
        let done_slices = load_progress(&met_path, num_slices);
        let done_count = done_slices.iter().filter(|&&d| d).count();
        let bytes_done: u64 = done_slices
            .iter()
            .enumerate()
            .filter(|&(_, &d)| d)
            .map(|(i, _)| {
                let start = i as u64 * CHUNK_SIZE as u64;
                (start + CHUNK_SIZE as u64).min(link.size) - start
            })
            .sum();

        if bytes_done > 0 {
            info!(
                dl = download_id,
                bytes_done, "Resuming from previous progress"
            );
            let _ = crate::db::emule_downloads::set_bytes_done(db, download_id, bytes_done).await;
        }

        // Reconcile only makes sense when the sidecar reported nothing yet a
        // `.part` with bytes exists on disk — i.e. the user re-added a link over
        // a moved `.part` whose `.part.met` is missing/incoherent. A consistent
        // sidecar (done_count > 0) is trusted as-is. Latched once per download.
        let round_needs_reconcile = adopt_from_disk
            && !reconciled.load(Ordering::Relaxed)
            && done_count == 0
            && std::fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0) > 0;

        // --- Search for sources (skip if cache is still fresh) ---
        let cache_age_secs = last_search_at.map_or(u64::MAX, |t| t.elapsed().as_secs());
        let needs_search = cached_sources.is_empty() || cache_age_secs >= SOURCE_CACHE_SECS;

        if needs_search {
            let _ = crate::db::emule_downloads::set_status_if_running(
                db,
                download_id,
                "finding_providers",
            )
            .await;
            info!(dl = download_id, "Searching Kad2 for sources");
            // Race the search against a pause/cancel: if the user stops the
            // download while it's queued for or running a Kad search, abandon
            // the search (dropping the future leaves the gate's queue / releases
            // its turn) instead of blocking until the lookup finishes.
            let fresh = tokio::select! {
                res = kad.search_sources(link.hash, link.size) => res,
                reason = wait_for_stop(db, download_id) => {
                    info!(dl = download_id, status = %reason, "stopped while searching for sources");
                    cleanup_on_stop(&reason, &part_path, &met_path, active_downloads, &hash_key, live_stats, live_key).await;
                    return Ok(());
                }
            };
            // Merge new peers into the cache — deduplicate by (IP, tcp_port).
            for s in fresh {
                // §14 bridge: if this eD2K source also speaks ed3k (its user hash
                // is a §14.2 derived hash), remember its ed3k endpoint so a
                // multi-network download can pull from it over ed3k too.
                #[cfg(feature = "ed3k")]
                crate::ed3k::note_ed2k_source(&s.user_hash, std::net::IpAddr::V4(s.ip), s.tcp_port);
                if !cached_sources
                    .iter()
                    .any(|c| c.ip == s.ip && c.tcp_port == s.tcp_port)
                {
                    cached_sources.push(s);
                }
            }
            last_search_at = Some(Instant::now());
        } else {
            info!(
                dl = download_id,
                count = cached_sources.len(),
                cache_age_secs,
                "Reusing cached sources from previous round"
            );
        }

        // Prune the dead-source list (drop expired entries so it stays bounded),
        // then evict any still-dead peers from the source cache. A peer that told
        // us it does not have the file is skipped until its TTL lapses, instead of
        // being re-dialed on every round.
        {
            let now = Instant::now();
            let mut dead = dead_sources.lock().unwrap();
            dead.retain(|_, until| *until > now);
            if !dead.is_empty() {
                cached_sources
                    .retain(|s| !dead.contains_key(&std::net::SocketAddrV4::new(s.ip, s.tcp_port)));
            }
        }

        if cached_sources.is_empty() {
            // After several empty rounds, surface the download as `stalled` so
            // the user can tell it is stuck (no sources) rather than just
            // starting up.  Keep retrying regardless.
            let status = if retry_count >= STALL_AFTER_ROUNDS {
                "stalled"
            } else {
                "finding_providers"
            };
            // Release the slot once stalled so a download with sources can take
            // it; within the hysteresis window we keep it across empty rounds.
            if status == "stalled" {
                slot = None;
            }
            let _ =
                crate::db::emule_downloads::set_status_if_running(db, download_id, status).await;
            {
                let mut s = live_stats.write().await;
                let e = s.entry(live_key).or_default();
                e.sources_total = cached_sources.len() as u32;
                e.sources_active = 0;
                e.pieces_in_flight = 0;
            }
            let delay = retry_delay_secs(retry_count);
            retry_count += 1;
            info!(dl = download_id,
                hash = %link.hash,
                retry_in_secs = delay,
                status,
                "No Kad2 sources found — will retry"
            );
            sleep_or_cancel(delay, &cancel).await;
            continue;
        }
        info!(
            dl = download_id,
            count = cached_sources.len(),
            "Proceeding with eMule sources"
        );

        let sources = cached_sources.clone();

        // We have sources and are about to transfer — claim a download slot now
        // (not earlier, so searching never consumes one). If all slots are busy,
        // park as `queued` with the sources cached until one frees up.
        if slot.is_none() {
            if download_slots.available_permits() == 0 {
                info!(
                    dl = download_id,
                    "Have sources — waiting for a download slot (queued)"
                );
                let _ =
                    crate::db::emule_downloads::set_status_if_running(db, download_id, "queued")
                        .await;
            }
            // Admission order is by user priority (then added_at). Re-read them
            // now so a priority change made while searching is honoured at the
            // next free slot. Fall back to medium (1) if the row has vanished.
            let (want_priority, want_added_at) =
                match crate::db::emule_downloads::get(db, download_id).await {
                    Ok(Some(r)) => (r.priority, r.added_at),
                    _ => (1, 0),
                };
            slot = Some(
                download_slots
                    .acquire(download_id, want_priority, want_added_at)
                    .await,
            );
            // The user may have paused/cancelled while we waited for the slot.
            if let Some(reason) = stop_reason(db, download_id).await {
                info!(dl = download_id, status = %reason, "stopped while waiting for a slot");
                cleanup_on_stop(
                    &reason,
                    &part_path,
                    &met_path,
                    active_downloads,
                    &hash_key,
                    live_stats,
                    live_key,
                )
                .await;
                return Ok(());
            }
        }

        // --- Attempt parallel download from discovered sources ---
        let _ =
            crate::db::emule_downloads::set_status_if_running(db, download_id, "downloading").await;

        // All slices complete already (shouldn't happen since the file would
        // have been renamed, but be robust).
        if done_count == num_slices {
            info!(dl = download_id, "All slices already complete");
            break;
        }

        // Build work queue from incomplete slices.
        let remaining: VecDeque<(usize, u64, u64)> = done_slices
            .iter()
            .enumerate()
            .filter(|&(_, &d)| !d)
            .map(|(i, _)| {
                let start = i as u64 * CHUNK_SIZE as u64;
                let end = (start + CHUNK_SIZE as u64).min(link.size);
                (i, start, end)
            })
            .collect();
        let num_remaining = remaining.len();

        let work_queue = Arc::new(Mutex::new(remaining));
        let done_vec = Arc::new(Mutex::new(done_slices));
        // Per-slice count of workers currently fetching it, so endgame can spread
        // racers across the tail rather than pile onto one slice (see InFlight).
        let in_flight = Arc::new(Mutex::new(vec![0u16; num_slices]));

        // Coherent, shared progress across workers (see ProgressState). Seeded
        // from the slices already on disk so the running total starts correct.
        let progress = {
            let mut st = ProgressState {
                per_slice: vec![0u64; num_slices],
                total: 0,
            };
            for (i, &done_flag) in done_vec.lock().unwrap().iter().enumerate() {
                if done_flag {
                    let s = i as u64 * CHUNK_SIZE as u64;
                    let len = (s + CHUNK_SIZE as u64).min(link.size) - s;
                    st.per_slice[i] = len;
                    st.total += len;
                }
            }
            Arc::new(Mutex::new(st))
        };

        // Filter out sources with unusable addresses.
        let valid_sources: Vec<_> = sources
            .iter()
            .filter(|s| s.tcp_port != 0 && !s.ip.is_unspecified())
            .cloned()
            .collect();

        let max_workers = config
            .emule
            .download_slots_per_file
            .clamp(1, 50)
            .min(valid_sources.len())
            .min(num_remaining);

        // Race the tail once idle capacity appears: with N parallel workers, once
        // N or fewer slices remain some workers have nothing fresh to pull, so
        // they race outstanding slices instead of leaving. Scaling the window with
        // the download's parallelism (rather than a fixed 4) is what keeps a
        // big-fan-out download's tail fast; floored so small downloads still race.
        let endgame_window = max_workers.max(ENDGAME_MIN_WINDOW);

        info!(
            dl = download_id,
            workers = max_workers,
            remaining_slices = num_remaining,
            sources = valid_sources.len(),
            endgame_window,
            "Starting parallel eMule download"
        );

        // Publish live stats for this round: each worker pulls one slice at a
        // time, so active sources ≈ pieces in flight ≈ worker count.
        {
            let mut s = live_stats.write().await;
            let e = s.entry(live_key).or_default();
            e.sources_total = valid_sources.len() as u32;
            e.sources_active = max_workers as u32;
            e.pieces_in_flight = max_workers as u32;
        }

        // Sources that currently have us waiting in their upload queue, keyed by
        // peer address → queue rank. A worker inserts its rank on OP_QUEUE_RANK
        // and clears it once the connect attempt resolves (slot granted or moved
        // on). The in-flight publisher folds this into live stats so the UI can
        // explain a download that keeps trying but isn't transferring.
        let queue_ranks: Arc<Mutex<HashMap<std::net::SocketAddrV4, u32>>> =
            Arc::new(Mutex::new(HashMap::new()));

        // Publisher task: derive the in-flight slice indices for this round as
        // (all slices) − (done) − (still queued). A worker only ever holds one
        // slice outside the queue at a time, so anything neither done nor queued
        // is being fetched right now. This avoids instrumenting every worker
        // exit path. Aborted once the round's workers finish.
        let in_flight_publisher = {
            let pub_work = work_queue.clone();
            let pub_done = done_vec.clone();
            let pub_ls = live_stats.clone();
            let pub_qranks = queue_ranks.clone();
            let pub_progress = progress.clone();
            let pub_key = live_key;
            let total = num_slices;
            let pub_file_size = link.size;
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let queued: std::collections::HashSet<usize> = pub_work
                        .lock()
                        .unwrap()
                        .iter()
                        .map(|(i, _, _)| *i)
                        .collect();
                    let done = pub_done.lock().unwrap().clone();
                    let in_flight: Vec<u32> = (0..total)
                        .filter(|i| !done.get(*i).copied().unwrap_or(false) && !queued.contains(i))
                        .map(|i| i as u32)
                        .collect();
                    // Progress is the sum of *confirmed* slices (those written to
                    // .part.met), not in-flight partials. This keeps the bar
                    // monotonic: a slice in flight that fails and is re-fetched
                    // never makes the percentage go backwards. Live speed is
                    // tracked separately, and in-flight pieces are shown above.
                    let confirmed_bytes: u64 = done
                        .iter()
                        .enumerate()
                        .filter(|&(_, &d)| d)
                        .map(|(i, _)| {
                            let s = i as u64 * CHUNK_SIZE as u64;
                            (s + CHUNK_SIZE as u64).min(pub_file_size) - s
                        })
                        .sum();
                    // Partial-aware live byte count (confirmed slices + in-flight
                    // partials) — used only to derive a smooth speed, never for
                    // the progress bar.
                    let received_live = pub_progress.lock().unwrap().total;
                    let (queued_sources, best_rank) = {
                        let qr = pub_qranks.lock().unwrap();
                        (qr.len() as u32, qr.values().copied().min())
                    };
                    let mut s = pub_ls.write().await;
                    match s.get_mut(&pub_key) {
                        Some(e) => {
                            e.in_flight_pieces = in_flight;
                            // Confirmed-slice progress (monotonic), not in-flight
                            // partials — so the bar never retreats when a slice
                            // fails and is retried.
                            e.bytes_done = Some(confirmed_bytes);
                            // Speed is derived from this partial-aware figure so it
                            // stays smooth instead of lurching one slice at a time.
                            e.received_live = Some(received_live);
                            e.queued_sources = queued_sources;
                            e.best_queue_rank = best_rank;
                        }
                        // Entry gone — download finished/cancelled, stop.
                        None => break,
                    }
                }
            })
        };

        let mut join_set: JoinSet<()> = JoinSet::new();

        let our_tcp_port = config.emule.tcp_port;
        let our_kad_udp_port = config.emule.udp_port;

        // Minimum sustained per-source speed (bytes/sec). Only enforced when
        // there is more than one source: dropping a slow peer only helps if
        // another can pick up its slices, so with a single source we keep it
        // (a slow transfer beats none) by leaving the check disabled.
        let min_speed_bytes: u64 = if valid_sources.len() > 1 {
            config.emule.min_source_speed_kib_s as u64 * 1024
        } else {
            0
        };

        // Shared pool of every usable source, each paired with a per-round
        // failure count. Workers are NOT pinned to a single peer: a worker keeps
        // its source while it keeps serving slices, but the moment that peer
        // fails to connect or queues us past patience, the worker returns it to
        // the back of the pool (until MAX_SOURCE_ATTEMPTS) and pulls the next
        // one. This cycles through all discovered sources — and keeps knocking
        // on peers that are momentarily full — instead of freezing a worker on,
        // or permanently dropping, the first few sources.
        let source_pool: Arc<Mutex<VecDeque<(KadSource, u32)>>> = Arc::new(Mutex::new(
            valid_sources.into_iter().map(|s| (s, 0)).collect(),
        ));

        // Pre-create the part file once, before spawning workers, so a worker
        // never needs `create(true)`. tokio runs each file open/write on a
        // blocking thread that `abort_all` cannot cancel, so a worker's open
        // could otherwise complete *after* a cancel cleanup unlinked the file
        // and recreate it as an orphan. With no `create` in the workers, a late
        // open simply fails (ENOENT) instead of resurrecting the .part.
        if let Some(parent) = part_path.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        if let Err(e) = tokio::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&part_path)
            .await
        {
            warn!(dl = download_id, error = %e, "Failed to pre-create part file");
        }

        for _ in 0..max_workers {
            let work = work_queue.clone();
            let done = done_vec.clone();
            let in_flight_w = in_flight.clone();
            let endgame_window_w = endgame_window;
            let met = met_path.clone();
            let part = part_path.clone();
            let db_w = db.clone();
            let hash = link.hash;
            let file_size = link.size;
            let metrics_w = metrics.clone();
            let progress_w = progress.clone();
            let throttle_w = download_throttle.clone();
            let cancel_w = cancel.clone();
            let pool = source_pool.clone();
            let conn_pool_w = conn_pool.clone();
            let qranks = queue_ranks.clone();
            let peer_cooldown_w = peer_cooldown.clone();
            let dead_sources_w = dead_sources.clone();
            let nick_w = our_nick.clone();
            let min_speed = min_speed_bytes;
            let part_hashes_w = part_hashes.clone();
            let reconciled_w = reconciled.clone();
            let needs_reconcile = round_needs_reconcile;
            let num_slices_w = num_slices;

            join_set.spawn(async move {
                // Work one source at a time: connect once, then download as many
                // slices as it will serve over that single connection before
                // moving on. The connection (and its granted upload slot) is
                // reused across slices instead of reconnecting per slice.
                'sources: loop {
                    if cancel_w.load(Ordering::Relaxed) {
                        break;
                    }
                    // Take the next source from the shared pool, skipping any peer
                    // still inside its reconnect backoff (it just refused us) or
                    // currently held by another download's worker (the shared
                    // connection pool serialises per peer). On a free, ready peer
                    // we check out its warm/cold connection here. If every source
                    // is cooling or busy, sleep briefly rather than busy-spin.
                    let (source, attempts, mut lease) = 'pick: loop {
                        if cancel_w.load(Ordering::Relaxed) {
                            break 'sources;
                        }
                        let mut min_wait: Option<Duration> = None;
                        {
                            let mut p = pool.lock().unwrap();
                            let n = p.len();
                            if n == 0 {
                                break 'sources; // no sources left — worker done
                            }
                            for _ in 0..n {
                                let (s, a) = p.pop_front().unwrap();
                                let addr = std::net::SocketAddrV4::new(s.ip, s.tcp_port);
                                let rem = peer_cooldown_w
                                    .lock()
                                    .unwrap()
                                    .get(&addr)
                                    .map(|until| until.saturating_duration_since(Instant::now()))
                                    .unwrap_or(Duration::ZERO);
                                if !rem.is_zero() {
                                    min_wait = Some(min_wait.map_or(rem, |m| m.min(rem)));
                                    p.push_back((s, a));
                                    continue;
                                }
                                // Ready to ask. Grab an exclusive lease on this
                                // peer's shared connection; if another worker holds
                                // it, skip to the next source.
                                match conn_pool_w.try_checkout(addr) {
                                    Some(lease) => break 'pick (s, a, lease),
                                    None => p.push_back((s, a)),
                                }
                            }
                        }
                        // All sources cooling or busy: wait the shortest cooling
                        // window, or a short beat if they were merely all busy.
                        let secs = min_wait.map(|w| w.as_secs().max(1)).unwrap_or(1);
                        debug!(
                            dl = download_id, secs,
                            "All eMule sources cooling or busy — waiting"
                        );
                        sleep_or_cancel(secs, &cancel_w).await;
                    };
                    let peer = std::net::SocketAddrV4::new(source.ip, source.tcp_port);
                    let opts = DownloadOptions {
                        timeout: Duration::from_secs(3600),
                        op_timeout: Duration::from_secs(30),
                        // Knock and move on: tolerate a couple of queue-rank
                        // updates, then leave to try another source. We never
                        // re-send the request on the connection (that trips the
                        // reask ban); a re-knock via the pool is gated by
                        // REASK_COOLDOWN so the same queued peer is not hit again
                        // sooner than eMule's reask window.
                        max_queue_waits: 2,
                        file_size,
                        hash,
                        start_offset: 0,
                        peer_hash: Some(source.user_hash),
                        our_tcp_port,
                        our_kad_udp_port,
                        our_user_hash,
                        our_nick: nick_w.clone(),
                        min_speed_bytes_per_sec: min_speed,
                        download_id,
                    };

                    // Connect once: HELLO + file request + upload-slot wait.
                    // Connected and Queued are transient (Connected even fires
                    // twice per attempt — plain then the obfuscated retry), so
                    // they stay at debug; only an actual transfer start is info.
                    let qr_cb = qranks.clone();
                    // Did this attempt actually put a reask (STARTUPLOAD_REQ) on the
                    // wire? If so, a failure must cool the peer for the full reask
                    // window, not the short cold-connect backoff. Set by the
                    // `RequestSent` event, read on the error path below.
                    let reask_sent = Arc::new(AtomicBool::new(false));
                    let reask_sent_cb = reask_sent.clone();
                    // Did the peer answer OP_FILENOTFOUND? If so, it does not have
                    // the file — park it on the dead-source list instead of cooling
                    // it for a retry. Set by `FileNotFound`, read on the error path.
                    let not_found = Arc::new(AtomicBool::new(false));
                    let not_found_cb = not_found.clone();
                    // Separate handle for the handshake hashset event: the closure
                    // is `move`, but `part_hashes_w` is still needed by the
                    // post-slot fallback below.
                    let ph_cb = part_hashes_w.clone();
                    let mut on_connect = move |ev: DownloadEvent| match ev {
                        DownloadEvent::Connected => {
                            debug!(dl = download_id, %peer, "Connected to eMule peer")
                        }
                        DownloadEvent::RequestSent => {
                            reask_sent_cb.store(true, Ordering::Relaxed);
                        }
                        DownloadEvent::FileNotFound => {
                            not_found_cb.store(true, Ordering::Relaxed);
                        }
                        DownloadEvent::Queued { rank } => {
                            // Record our queue position at this peer so the UI can
                            // show "queued at N sources (best rank M)". The cooldown
                            // is stamped on the error path below: REASK_COOLDOWN once
                            // a reask was sent (this path), RECONNECT_BACKOFF for a
                            // bare cold-connect failure.
                            qr_cb.lock().unwrap().insert(peer, rank);
                            debug!(dl = download_id, %peer, rank, "Queued at eMule peer")
                        }
                        DownloadEvent::Started => {
                            qr_cb.lock().unwrap().remove(&peer);
                            debug!(dl = download_id, %peer, "Peer granted upload slot")
                        }
                        DownloadEvent::Hashset(hs) => {
                            if hs.len() >= num_slices
                                && rucio_emule::ed2k::verify_part_hashes(&hs, &hash)
                            {
                                let mut g = ph_cb.lock().unwrap();
                                if g.is_none() {
                                    *g = Some(hs);
                                    info!(dl = download_id, %peer, "Obtained and verified ed2k hashset (handshake)");
                                }
                            } else {
                                debug!(dl = download_id, %peer, got = hs.len(), need = num_slices, "Handshake hashset short or failed verification");
                            }
                        }
                        _ => {}
                    };
                    // Ready the peer's connection for our file: reuse the warm one
                    // (A4AF switch_file, granting an instant slot) or connect cold.
                    let acq = lease.acquire_for_file(&opts, &mut on_connect).await;
                    // The attempt resolved (slot granted or giving up): we are no
                    // longer waiting in this peer's queue either way.
                    qranks.lock().unwrap().remove(&peer);
                    if let Err(e) = acq {
                        debug!(dl = download_id, %peer, error = %e,
                            "Peer unavailable — trying another source");
                        if not_found.load(Ordering::Relaxed) {
                            // The peer answered OP_FILENOTFOUND: it does not have
                            // this file. Park it on the dead-source list and drop it
                            // from the round (do not re-queue) so we stop re-dialing
                            // it every search round; next round's prune evicts it
                            // from the cache. Supersedes the reconnect cooldown.
                            dead_sources_w
                                .lock()
                                .unwrap()
                                .insert(peer, Instant::now() + DEAD_SOURCE_TTL);
                            debug!(dl = download_id, %peer,
                                "Peer does not have the file — dead-listing");
                            drop(lease);
                            continue 'sources;
                        }
                        // Cool this peer before re-dialing. If we actually reasked
                        // it (STARTUPLOAD_REQ went out — queued, or silent after the
                        // ask), hold off for the full REASK_COOLDOWN so the re-knock
                        // never lands inside eMule's MIN_REQUESTTIME ban window; a
                        // bare cold-connect failure (nothing asked) waits only the
                        // short RECONNECT_BACKOFF.
                        let backoff = if reask_sent.load(Ordering::Relaxed) {
                            REASK_COOLDOWN
                        } else {
                            RECONNECT_BACKOFF
                        };
                        peer_cooldown_w
                            .lock()
                            .unwrap()
                            .insert(peer, Instant::now() + backoff);
                        // It may be momentarily full — retry later unless exhausted.
                        // If it is the only source left, pace ourselves before
                        // looping so we don't hammer a peer that just refused us.
                        let retry_alone = if attempts + 1 < MAX_SOURCE_ATTEMPTS {
                            let mut p = pool.lock().unwrap();
                            p.push_back((source, attempts + 1));
                            p.len() <= 1
                        } else {
                            false
                        };
                        // Drop the lease so the (cold) connection isn't parked; the
                        // peer's slot in the pool is freed for another attempt.
                        drop(lease);
                        if retry_alone {
                            sleep_or_cancel(CONNECT_RETRY_BACKOFF_SECS, &cancel_w).await;
                        }
                        continue 'sources;
                    }
                    // Log whether this is a partial source (and how many parts it
                    // holds) so a peer serving only some parts is visible — we will
                    // request only the parts it has.
                    let (avail, obf) = {
                        let s = lease.session_ref();
                        (s.part_availability(), s.is_obfuscated())
                    };
                    match avail {
                        Some((have, total)) => info!(
                            dl = download_id, %peer, obfuscated = obf, have, total,
                            "Peer granted upload slot — partial source ({have}/{total} parts)"
                        ),
                        None => info!(
                            dl = download_id, %peer, obfuscated = obf,
                            "Peer granted upload slot — transfer starting"
                        ),
                    }

                    // Multi-part files: before accepting any data we need the
                    // verified per-part hashset. If nobody has it yet, ask this
                    // peer. We only accept a hashset that reproduces the file's
                    // ed2k root hash (verify_part_hashes), so a lying peer cannot
                    // poison verification for the whole round.
                    if !single_part && part_hashes_w.lock().unwrap().is_none() {
                        match lease.session().request_hashset().await {
                            Ok(hs)
                                if hs.len() >= num_slices
                                    && rucio_emule::ed2k::verify_part_hashes(&hs, &hash) =>
                            {
                                let mut g = part_hashes_w.lock().unwrap();
                                if g.is_none() {
                                    *g = Some(hs);
                                }
                                info!(dl = download_id, %peer, "Obtained and verified ed2k hashset");
                            }
                            Ok(hs) if hs.len() < num_slices => {
                                debug!(dl = download_id, %peer, got = hs.len(), need = num_slices, "Peer returned a short hashset")
                            }
                            Ok(_) => {
                                debug!(dl = download_id, %peer, "Peer's hashset failed ed2k verification")
                            }
                            Err(e) => {
                                debug!(dl = download_id, %peer, error = %e, "Hashset request failed")
                            }
                        }
                    }
                    // Still no verified hashset (this peer did not provide one and
                    // no other worker has yet): we cannot verify integrity against
                    // this peer, so return it to the pool and try another source
                    // rather than download unverifiable data.
                    if !single_part && part_hashes_w.lock().unwrap().is_none() {
                        if attempts + 1 < MAX_SOURCE_ATTEMPTS {
                            pool.lock().unwrap().push_back((source, attempts + 1));
                        }
                        continue 'sources;
                    }

                    // ADD path: now that we hold a root-verified hashset, rebuild
                    // `.part.met` from the bytes already on disk so present slices
                    // are adopted (skipped) instead of re-downloaded. Runs once
                    // per download; the first worker to win the latch does it.
                    if needs_reconcile && !reconciled_w.swap(true, Ordering::SeqCst) {
                        let hs = part_hashes_w.lock().unwrap().clone();
                        if let Some(hs) = hs {
                            let part_c = part.clone();
                            let verified = tokio::task::spawn_blocking(move || {
                                rucio_emule::ed2k::verify_part_against_hashset(
                                    &part_c,
                                    &hs,
                                    num_slices_w,
                                    file_size,
                                )
                            })
                            .await
                            .ok();
                            if let Some(verified) = verified {
                                let adopted = verified.iter().filter(|&&d| d).count();
                                if adopted > 0 {
                                    let bytes_done: u64 = verified
                                        .iter()
                                        .enumerate()
                                        .filter(|&(_, &d)| d)
                                        .map(|(i, _)| {
                                            let s = i as u64 * CHUNK_SIZE as u64;
                                            (s + CHUNK_SIZE as u64).min(file_size) - s
                                        })
                                        .sum();
                                    // Publish the rebuilt progress: persist the
                                    // sidecar, drop present slices from the shared
                                    // queue, and reseed the byte counters.
                                    *done.lock().unwrap() = verified.clone();
                                    save_progress(&met, &verified);
                                    work.lock().unwrap().retain(|(i, _, _)| !verified[*i]);
                                    {
                                        let mut pr = progress_w.lock().unwrap();
                                        pr.per_slice = vec![0u64; num_slices_w];
                                        pr.total = bytes_done;
                                        for (i, &d) in verified.iter().enumerate() {
                                            if d {
                                                let s = i as u64 * CHUNK_SIZE as u64;
                                                pr.per_slice[i] =
                                                    (s + CHUNK_SIZE as u64).min(file_size) - s;
                                            }
                                        }
                                    }
                                    let _ = crate::db::emule_downloads::set_bytes_done(
                                        &db_w,
                                        download_id,
                                        bytes_done,
                                    )
                                    .await;
                                    info!(
                                        dl = download_id,
                                        adopted, "Adopted slices from existing .part"
                                    );
                                }
                            }
                        }
                    }

                    // Download slices over this one connection until the queue is
                    // empty, we're cancelled, or the session breaks.
                    loop {
                        if cancel_w.load(Ordering::Relaxed) {
                            break 'sources;
                        }
                        // Take the first pending slice this source actually holds.
                        // A complete source holds every part, so this is just
                        // pop_front; a partial source skips the parts it lacks,
                        // leaving them in the queue for a source that has them
                        // (eMule silently ignores requests for parts a peer does
                        // not have, which would otherwise stall us for 30 s).
                        let fresh = {
                            let mut q = work.lock().unwrap();
                            q.iter()
                                .position(|&(idx, _, _)| lease.session_ref().has_part(idx))
                                .map(|pos| q.remove(pos).unwrap())
                        };
                        let (slice_idx, slice_start, slice_end, is_race) = match fresh {
                            Some((i, s, e)) => (i, s, e, false),
                            // Nothing fresh in the queue for this source. Endgame: if
                            // only a few slices remain (all in-flight, maybe on a slow
                            // source), race one this source holds so the fastest source
                            // finishes the tail. Otherwise move on.
                            None => {
                                let race = {
                                    let d = done.lock().unwrap();
                                    let f = in_flight_w.lock().unwrap();
                                    endgame_pick(&d, &f, endgame_window_w, |i| {
                                        lease.session_ref().has_part(i)
                                    })
                                };
                                match race {
                                    Some(i) => {
                                        let s = i as u64 * CHUNK_SIZE as u64;
                                        let e = (s + CHUNK_SIZE as u64).min(file_size);
                                        (i, s, e, true)
                                    }
                                    None => break 'sources,
                                }
                            }
                        };
                        // Count this worker against the slice while we fetch it, so
                        // endgame spreads other idle workers onto less-covered
                        // slices. Decrements on every exit path (Drop).
                        let _flight = InFlight::enter(&in_flight_w, slice_idx);

                        // Open the part file for writing. It is pre-created once
                        // before workers spawn, so we deliberately do NOT pass
                        // `create(true)`: if a cancel cleanup has unlinked it,
                        // this open fails instead of resurrecting an orphan .part
                        // from a blocking op that outlived `abort_all`.
                        // `download_range` seeks to each block's absolute offset
                        // as it writes, so no initial positioning is needed here.
                        let mut file = match tokio::fs::OpenOptions::new()
                            .write(true)
                            .open(&part)
                            .await
                        {
                            Ok(f) => f,
                            Err(e) => {
                                // File gone (cancelled) or a real FS error — either
                                // way return the slice and stop this worker.
                                warn!(dl = download_id, %peer, slice = slice_idx, error = %e, "Failed to open part file");
                                work.lock().unwrap().push_front((slice_idx, slice_start, slice_end));
                                break 'sources;
                            }
                        };

                        // Update the shared ProgressState so every in-flight slice
                        // is reflected at once. The in-flight publisher mirrors the
                        // running total into live_stats once a second, and the main
                        // loop's ws_tick is the sole emitter of DownloadProgress —
                        // keeping a single, monotonic source of the byte count
                        // instead of competing with the persisted (DB) figure.
                        let metrics_cb = metrics_w.clone();
                        let progress_cb = progress_w.clone();
                        let done_cb = done.clone();
                        let mut on_progress = move |ev: DownloadEvent| match ev {
                            DownloadEvent::Progress { bytes_received, .. } => {
                                // Endgame racers don't own the slice's progress and
                                // their bytes are discarded if they lose, so they touch
                                // neither the shared total nor the session rate. The
                                // owner also stops the moment any worker completes the
                                // slice (a racer won), so its final reconcile to
                                // slice_len can't be undone by a late Progress event.
                                if is_race || done_cb.lock().unwrap()[slice_idx] {
                                    return;
                                }
                                // bytes_received is an absolute file offset; subtract
                                // slice_start for the bytes fetched within this slice.
                                let cur = bytes_received.saturating_sub(slice_start);
                                let delta = {
                                    let mut p = progress_cb.lock().unwrap();
                                    let prev = p.per_slice[slice_idx];
                                    let d = if cur >= prev {
                                        let d = cur - prev;
                                        p.total += d;
                                        d
                                    } else {
                                        p.total -= prev - cur;
                                        0
                                    };
                                    p.per_slice[slice_idx] = cur;
                                    d
                                };
                                // Feed the speed window incrementally so the session
                                // rate stays live instead of spiking once per slice.
                                metrics_cb.record_download_bytes(delta);
                            }
                            DownloadEvent::ChunkFailed { part_index } => {
                                warn!(dl = download_id, part_index, "eMule chunk verification failed");
                                metrics_cb.record_rejected();
                            }
                            _ => {}
                        };

                        // Expected MD4 for this slice. For single-part this is the
                        // ed2k hash; for multi-part it is the verified part hash
                        // (always Some here — we bailed above without a hashset).
                        let expected = part_hashes_w
                            .lock()
                            .unwrap()
                            .as_ref()
                            .and_then(|h| h.get(slice_idx).copied());

                        // Stop this download the moment another worker completes the
                        // slice (endgame): a racer that has lost, or a slow owner a
                        // racer has overtaken. Checked only at request-window
                        // boundaries, so the session stays reusable for the next slice.
                        let done_sup = done.clone();
                        let superseded = move || done_sup.lock().unwrap()[slice_idx];

                        match lease
                            .session()
                            .download_range(
                                slice_start,
                                slice_end,
                                expected,
                                &mut file,
                                &mut on_progress,
                                superseded,
                            )
                            .await
                        {
                            Ok(_) => {
                                info!(dl = download_id, %peer, slice = slice_idx, "Slice downloaded successfully");
                                // Mark the slice done via compare-and-set: in endgame
                                // several workers may finish the same slice, but only
                                // the first finalises it (progress, sidecar, DB). A
                                // loser discards its identical copy without
                                // double-counting and grabs the next slice.
                                let snapshot = {
                                    let mut d = done.lock().unwrap();
                                    if d[slice_idx] {
                                        None
                                    } else {
                                        d[slice_idx] = true;
                                        Some(d.clone())
                                    }
                                };
                                let Some(snapshot) = snapshot else {
                                    debug!(dl = download_id, %peer, slice = slice_idx,
                                        "Endgame: slice already completed by a faster source — discarding");
                                    continue;
                                };
                                // Reconcile the shared total to the exact slice
                                // length — the last Progress event may have stopped
                                // short of the slice end — and account that tail in
                                // the session metrics plus the completed chunk.
                                let remainder = {
                                    let slice_len = slice_end - slice_start;
                                    let mut p = progress_w.lock().unwrap();
                                    let prev = p.per_slice[slice_idx];
                                    let rem = slice_len - prev;
                                    p.total += rem;
                                    p.per_slice[slice_idx] = slice_len;
                                    rem
                                };
                                metrics_w.record_download_bytes(remainder);
                                metrics_w.record_download_chunk();
                                // Charge this slice against the download cap. With
                                // the cap off this is instant; otherwise the worker
                                // waits here before fetching its next slice, which
                                // bounds the aggregate download rate. Low priority:
                                // Rucio downloads win the shared cap over eMule.
                                throttle_w
                                    .acquire(
                                        slice_end - slice_start,
                                        crate::throttle::TrafficClass::Low,
                                    )
                                    .await;
                                save_progress(&met, &snapshot);
                                // Update DB with the true cumulative total so it
                                // never regresses when slices are downloaded out of
                                // file order.
                                let cumulative: u64 = snapshot
                                    .iter()
                                    .enumerate()
                                    .filter(|&(_, &d)| d)
                                    .map(|(i, _)| {
                                        let s = i as u64 * CHUNK_SIZE as u64;
                                        (s + CHUNK_SIZE as u64).min(file_size) - s
                                    })
                                    .sum();
                                let db_upd = db_w.clone();
                                tokio::spawn(async move {
                                    let _ = crate::db::emule_downloads::set_bytes_done(
                                        &db_upd,
                                        download_id,
                                        cumulative,
                                    )
                                    .await;
                                });
                                // Keep the session; fetch the next slice over it.
                            }
                            Err(e) if e.is::<rucio_emule::transfer::Superseded>() => {
                                // Endgame: another (faster) source finished this slice
                                // first. We stopped at a clean window boundary, so the
                                // connection is intact — keep it and grab the next
                                // slice. Progress/queue untouched (we never owned this
                                // slice's completion).
                                debug!(dl = download_id, %peer, slice = slice_idx,
                                    "Endgame: slice completed elsewhere — cancelled, reusing session");
                                continue;
                            }
                            Err(e) if e.is::<rucio_emule::transfer::ChunkHashMismatch>() => {
                                // A completed part whose MD4 doesn't match the
                                // hashset — corrupt data (bad disk on the peer, a
                                // malicious peer, or a rare glitch). Treat it as a
                                // recoverable failure rather than dropping the
                                // source outright: roll back the slice, requeue it,
                                // and give the source another chance (attempts+1).
                                // A source that keeps serving corrupt parts exhausts
                                // MAX_SOURCE_ATTEMPTS and is then dropped on its own.
                                warn!(dl = download_id, %peer, slice = slice_idx,
                                    attempt = attempts + 1,
                                    "Part failed MD4 verification — corrupt data, will retry");
                                // An endgame racer's copy owns neither the slice's
                                // progress nor its queue slot — just drop this source.
                                if is_race {
                                    continue 'sources;
                                }
                                {
                                    let mut p = progress_w.lock().unwrap();
                                    let prev = p.per_slice[slice_idx];
                                    p.total -= prev;
                                    p.per_slice[slice_idx] = 0;
                                }
                                work.lock().unwrap().push_front((slice_idx, slice_start, slice_end));
                                if attempts + 1 < MAX_SOURCE_ATTEMPTS {
                                    pool.lock().unwrap().push_back((source, attempts + 1));
                                }
                                continue 'sources;
                            }
                            Err(e) => {
                                let too_slow =
                                    e.is::<rucio_emule::transfer::SlowPeer>();
                                // An endgame racer owns neither the slice's progress
                                // nor its queue slot: drop it without re-queuing (the
                                // owner still holds it, or another racer will win).
                                if is_race {
                                    debug!(dl = download_id, %peer, slice = slice_idx, too_slow,
                                        "Endgame racer failed/slow — dropping");
                                    continue 'sources;
                                }
                                // Roll back this slice's partial progress: it will
                                // be re-fetched from the start, so its bytes must
                                // not linger in the shared total.
                                {
                                    let mut p = progress_w.lock().unwrap();
                                    let prev = p.per_slice[slice_idx];
                                    p.total -= prev;
                                    p.per_slice[slice_idx] = 0;
                                }
                                // Return the slice for any worker to pick up.
                                work.lock().unwrap().push_front((slice_idx, slice_start, slice_end));
                                if too_slow {
                                    // Deliberately drop this source: another one
                                    // will serve the slice faster. (Only reached
                                    // when >1 source exists — see `min_speed_bytes`.)
                                    // Log `obfuscated` so a systematic obfuscated-vs-plain
                                    // transfer difference is measurable in the field.
                                    // The TCP is fine and still holds the slot — leave
                                    // it warm so another download can A4AF-switch to it.
                                    info!(dl = download_id, %peer, error = %e,
                                        obfuscated = lease.session_ref().is_obfuscated(),
                                        "Source too slow — dropped in favour of another");
                                } else {
                                    debug!(dl = download_id, %peer, slice = slice_idx, error = %e,
                                        obfuscated = lease.session_ref().is_obfuscated(),
                                        "Slice download failed — dropping connection, will retry");
                                    // A real transport failure: the connection is
                                    // broken, so discard it (don't park a dead socket
                                    // in the pool) and let a later attempt reconnect.
                                    lease.discard();
                                    if attempts + 1 < MAX_SOURCE_ATTEMPTS {
                                        pool.lock().unwrap().push_back((source, attempts + 1));
                                    }
                                }
                                continue 'sources;
                            }
                        }
                    }
                }
            });
        }

        // Wait for all workers to finish, but abort them promptly on two events:
        // the user pauses/cancels, OR every slice is now done. Without the latter,
        // a worker still parked in a peer's upload queue (`wait_requeued_slot`, up
        // to MAX_WAIT) or grinding a slow transfer would keep the round — and thus
        // finalisation — waiting for minutes even though the file is already 100%
        // on disk. Aborting mid-slice is safe: a slice is marked done in .part.met
        // only once fully verified, so anything unfinished is simply re-fetched.
        loop {
            tokio::select! {
                res = join_set.join_next() => {
                    if res.is_none() {
                        break;
                    }
                }
                _ = async {
                    loop {
                        let stop = cancel.load(Ordering::Relaxed)
                            || done_vec.lock().unwrap().iter().all(|&d| d);
                        if stop {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                } => {
                    join_set.abort_all();
                    while join_set.join_next().await.is_some() {}
                    break;
                }
            }
        }
        // Round over: stop deriving in-flight indices and clear the stale set.
        in_flight_publisher.abort();
        {
            let mut s = live_stats.write().await;
            if let Some(e) = s.get_mut(&live_key) {
                e.in_flight_pieces = Vec::new();
            }
        }

        // If we aborted due to a pause/cancel, go straight back to the top so
        // the stop is handled (and partial files cleaned, on cancel) now —
        // don't fall through into the retry/backoff sleep first.
        if cancel.load(Ordering::Relaxed) {
            continue;
        }

        // Multi-part file and no source in the whole round provided a hashset
        // that reproduces the ed2k root hash: we can't verify integrity yet, so
        // we can't accept any data. Failing the download here is too harsh —
        // re-adding it is costly for the user, and the usual cause is simply
        // that none of the current sources hold the file. Fall through to the
        // retry path below, which clears the source cache, triggers a fresh Kad
        // search and tries again with backoff, exactly like a download that
        // hasn't found sources yet. (`done_count` is 0 in this case, so the
        // `!all_done` branch handles it; the loop is bounded only by the user
        // pausing or cancelling.)
        if !single_part && part_hashes.lock().unwrap().is_none() {
            info!(
                dl = download_id,
                "No source provided a valid ed2k hashset yet — searching for more sources and retrying"
            );
        }

        // Check if all slices are now done (drop guard before any await).
        let (done_count_after, all_done) = {
            let g = done_vec.lock().unwrap();
            (g.iter().filter(|&&d| d).count(), g.iter().all(|&d| d))
        };

        if !all_done {
            let new_slices = done_count_after.saturating_sub(done_count);
            if new_slices > 0 {
                // Progress made — sources are reachable; reset backoff and
                // keep the cache so the next round skips the 60 s Kad search.
                retry_count = 0;
            } else {
                // No progress at all — cached sources are likely all dead.
                // Clear them so the next round triggers a fresh Kad2 search.
                cached_sources.clear();
                last_search_at = None;
            }
            // Mark as stalled once enough rounds pass without progress.
            let status = if retry_count >= STALL_AFTER_ROUNDS {
                "stalled"
            } else {
                "finding_providers"
            };
            // Release the slot once stalled (hysteresis: kept during the window).
            if status == "stalled" {
                slot = None;
            }
            let _ =
                crate::db::emule_downloads::set_status_if_running(db, download_id, status).await;
            let delay = retry_delay_secs(retry_count);
            retry_count += 1;
            info!(dl = download_id,
                hash = %link.hash,
                new_slices,
                retry_in_secs = delay,
                status,
                "Not all slices complete — retrying"
            );
            sleep_or_cancel(delay, &cancel).await;
            continue;
        }

        break; // all slices done, proceed to finalise
    }

    // --- Download succeeded: move to final destination and compute BLAKE3 ---
    // Re-read the (possibly renamed) name from the DB so a rename applied while
    // the download was in progress takes effect; fall back to the link name.
    let final_name = match crate::db::emule_downloads::get(db, download_id).await {
        Ok(Some(r)) if !r.name.trim().is_empty() => r.name,
        _ => link.name.clone(),
    };
    // Resolve where this download lands: its category's pinned dir if it has one,
    // else the global download_dir. Resolved now (not at start) so a category
    // edited/deleted mid-download is honoured.
    let cat_id = crate::db::emule_downloads::get_category_id(db, download_id)
        .await
        .ok()
        .flatten();
    let dest_dir =
        crate::db::categories::resolve_dir(db, &config.storage.download_dir, cat_id).await;
    let final_path = dest_dir.join(&final_name);
    // Persist the finished .part into the download dir. The user may have deleted
    // that dir or revoked write access while we downloaded, so recreate it first
    // and treat any remaining failure as recoverable: keep the .part + .part.met
    // intact, mark the download errored (never a phantom "complete"), notify, and
    // bail so it can be retried once the folder is fixed.
    let saved = async {
        std::fs::create_dir_all(&dest_dir)?;
        crate::fsutil::move_file(&part_path, &final_path).await
    }
    .await;
    if let Err(e) = saved {
        let reason = format!("Couldn't save to {}: {e}", dest_dir.display());
        warn!(
            dl = download_id,
            part = %part_path.display(),
            "eMule download finished but could not be saved (keeping .part): {e}"
        );
        let _ =
            crate::db::emule_downloads::set_status(db, download_id, "error", Some(&reason)).await;
        notifier
            .notify(
                rucio_core::api::notifications::NotificationKind::Download,
                "download_save_failed",
                &[("name", final_name.as_str())],
                "Couldn't save download",
                format!(
                    "{final_name}: the download folder is missing or not writable — fix it and retry"
                ),
                None,
            )
            .await;
        anyhow::bail!("save completed eMule download: {e}");
    }
    // Clean up progress file.
    let _ = tokio::fs::remove_file(&met_path).await;

    // The per-chunk MD4 hashset we serve to eMule peers is exactly the hashset we
    // already obtained from a source and verified against the ed2k root during the
    // download (and checked every slice against). No need to re-read the whole
    // (often multi-GB) file to recompute it. `part_hashes` is guaranteed present:
    // a multi-part round bails without a verified hashset, and a single-part
    // download seeds it with the ed2k hash itself.
    let chunk_hashes = part_hashes.lock().unwrap().clone().unwrap_or_default();

    // ed2k hashset to serve on OP_HASHSETREQUEST (empty for single-part files or
    // if no convention reproduces the known ed2k hash — then we serve none).
    let hashset = rucio_emule::ed2k::finalize_hashset(&chunk_hashes, link.size, &link.hash);

    let _ = crate::db::emule_downloads::set_completed(
        db,
        download_id,
        final_path.to_string_lossy().as_ref(),
    )
    .await;

    // Auto-clear: drop the history row *now*, before the slow post-processing
    // below (indexing re-hashes the whole file — seconds for a large download).
    // If we deferred this to the end, the WS active→idle edge would fire during
    // indexing while the row still exists as "completed"; the panel would show
    // Completed, and by the time the row was finally deleted there would be no
    // further edge to announce the removal — so with a single download (nothing
    // else keeping the stream busy) the entry stayed stuck. Seeding is decoupled
    // (emule_shared_files, registered below), so the file keeps being served.
    if auto_clear.load(Ordering::Relaxed) {
        let _ = crate::db::emule_downloads::delete(db, download_id).await;
    }

    // Index the finished file into the Rucio share so it is announced to the
    // libp2p DHT immediately (rather than only after a restart's reconcile sees
    // it as "added"). This re-reads the file to compute the canonical BLAKE3
    // root hash — the real Rucio id — which we then report. eMule downloads are
    // often large, so persist the outboard eagerly (Some outboard_dir). Mark the
    // path first so the watcher (inotify saw the file land in a watched dir)
    // skips it: it is hashed once here, not a second time by the watcher.
    let _index_mark = index_guard.marking(&final_path);
    let rucio_root_hex =
        match crate::api::shares::index_file(db, &final_path, Some(&config.storage.outboard_dir))
            .await
        {
            Ok(root_hash) => {
                // Announce to the DHT so the file is shared in real time.
                let _ = node_tx
                    .send(crate::node::messages::NodeCmd::StartProviding(
                        root_hash.to_vec(),
                    ))
                    .await;
                let hex = hex::encode(root_hash);
                info!(
                    dl = download_id,
                    root_hash = %hex,
                    "eMule download complete — indexed and sharing on Rucio"
                );
                Some(hex)
            }
            Err(e) => {
                warn!(
                    dl = download_id,
                    error = %e,
                    "Failed to index completed download into Rucio share"
                );
                None
            }
        };

    notifier
        .notify(
            rucio_core::api::notifications::NotificationKind::Download,
            "download_complete",
            &[("name", final_name.as_str())],
            "Download complete",
            final_name.clone(),
            rucio_root_hex,
        )
        .await;

    // Keep seeding the finished file to the Kad network (good-citizen policy),
    // decoupled from the downloads list: record it as a shared file and repoint
    // the upload whitelist entry at the final file instead of removing it. It is
    // served until the file is modified/removed on disk (checked at startup and
    // by the filesystem watcher).
    let mtime = crate::api::shares::file_mtime_secs(&final_path);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Err(e) = crate::db::emule_shared_files::upsert(
        db,
        link.hash.as_bytes(),
        &final_name,
        link.size,
        final_path.to_string_lossy().as_ref(),
        mtime,
        &hashset,
        now,
    )
    .await
    {
        warn!(
            dl = download_id,
            "Failed to register completed file for sharing: {e}"
        );
    }
    if let Some(info) = active_downloads.write().await.get_mut(&hash_key) {
        info.name = final_name.clone();
        info.path = final_path.clone();
        info.complete = true;
        info.hashset = hashset;
    }
    live_stats.write().await.remove(&live_key);

    Ok(())
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Returns the user-requested stop status (`"cancelled"` or `"paused"`) if the
/// download has been marked to stop in the DB, or `None` if it should keep
/// running.  The download loop checks this once per round and exits cleanly,
/// leaving the status untouched (it was set by the API handler).
async fn stop_reason(db: &Db, download_id: i64) -> Option<String> {
    match crate::db::emule_downloads::get_status(db, download_id).await {
        Ok(Some(s)) if s == "cancelled" || s == "paused" => Some(s),
        _ => None,
    }
}

/// Sleep for `secs`, returning early if the cancel flag is raised, so a
/// pause/cancel during the retry backoff is acted on promptly (the caller loops
/// back to its stop check) instead of after the full delay.
async fn sleep_or_cancel(secs: u64, cancel: &AtomicBool) {
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_secs(secs)) => {}
        _ = async {
            while !cancel.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        } => {}
    }
}

/// Tear down a download that is stopping. Drops the upload-whitelist and
/// live-stats entries, and — only on `"cancelled"` (not a pause or a shutdown) —
/// deletes the partial files so a later re-add starts clean. Called from every
/// stop/return path so the `.part` cleanup can never be missed.
async fn cleanup_on_stop(
    reason: &str,
    part_path: &std::path::Path,
    met_path: &std::path::Path,
    active_downloads: &ActiveDownloads,
    hash_key: &[u8; 16],
    live_stats: &crate::live_stats::LiveStatsMap,
    live_key: i64,
) {
    if reason == "cancelled" {
        let _ = tokio::fs::remove_file(part_path).await;
        let _ = tokio::fs::remove_file(met_path).await;
    }
    active_downloads.write().await.remove(hash_key);
    live_stats.write().await.remove(&live_key);
}

/// Resolve once the download is paused/cancelled. Used to race against a Kad
/// source search (`select!`) so pausing abandons the search immediately — a
/// queued search leaves the gate's queue, an active one releases its turn (the
/// in-flight Kad lookup then expires on its own). Polls because stop is a DB
/// status change, not a push signal.
async fn wait_for_stop(db: &Db, download_id: i64) -> String {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if let Some(reason) = stop_reason(db, download_id).await {
            return reason;
        }
    }
}

/// Resolve the effective `nodes.dat` path: the configured value when present,
/// otherwise the platform default (`$XDG_CACHE_HOME/rucio/kad/nodes.dat`).
pub fn effective_nodes_dat_path(config: &crate::config::Config) -> std::path::PathBuf {
    config
        .storage
        .nodes_dat_path
        .clone()
        .unwrap_or_else(|| crate::config::default_kad_dir().join("nodes.dat"))
}

/// Resolve the effective `nodes.dat` download URL: the configured value when
/// present, otherwise the built-in default mirror. This is the fallback used
/// when no explicit URL is passed to `rucio node emule bootstrap`.
pub fn effective_nodes_dat_url(config: &crate::config::Config) -> String {
    config
        .emule
        .nodes_dat_url
        .clone()
        .unwrap_or_else(|| rucio_core::api::emule::DEFAULT_NODES_DAT_URL.to_string())
}

/// Path of the routing-table cache written by the daemon itself.
pub fn kad_cache_path(config: &crate::config::Config) -> std::path::PathBuf {
    effective_nodes_dat_path(config).with_file_name("kad_cache.dat")
}

/// Save the current Kad2 routing table to `kad_cache.dat`.
pub async fn save_kad_cache(config: &crate::config::Config, kad: &KadHandle) {
    let bytes = kad.dump_nodes_dat().await;
    if bytes.is_empty() {
        return;
    }
    let path = kad_cache_path(config);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::write(&path, &bytes) {
        Ok(()) => info!(path = %path.display(), "Saved Kad2 routing table cache"),
        Err(e) => {
            warn!(path = %path.display(), error = %e, "Failed to save Kad2 routing table cache")
        }
    }
}

/// Load seeds from `kad_cache.dat` and from `nodes.dat`, deduplicated.
pub fn load_kad_seeds(
    config: &crate::config::Config,
    limit: usize,
) -> Vec<rucio_emule::kad::packet::Contact> {
    use rucio_emule::kad::routing::parse_nodes_dat;
    use std::collections::HashSet;

    let mut seen: HashSet<std::net::SocketAddrV4> = HashSet::new();
    let mut contacts: Vec<rucio_emule::kad::packet::Contact> = Vec::new();

    let cache_path = kad_cache_path(config);
    if let Ok(bytes) = std::fs::read(&cache_path) {
        match parse_nodes_dat(&bytes) {
            Ok(cs) => {
                info!(count = cs.len(), path = %cache_path.display(), "Loaded Kad2 routing cache");
                for c in cs {
                    if seen.insert(c.socket_addr_udp()) {
                        contacts.push(c);
                    }
                }
            }
            Err(e) => {
                warn!(path = %cache_path.display(), error = %e, "Failed to parse kad_cache.dat")
            }
        }
    }

    if contacts.len() < limit {
        let nodes_dat_path = effective_nodes_dat_path(config);
        if let Ok(bytes) = std::fs::read(&nodes_dat_path) {
            match parse_nodes_dat(&bytes) {
                Ok(cs) => {
                    for c in cs {
                        if contacts.len() >= limit {
                            break;
                        }
                        if seen.insert(c.socket_addr_udp()) {
                            contacts.push(c);
                        }
                    }
                }
                Err(e) => {
                    warn!(path = %nodes_dat_path.display(), error = %e, "Failed to parse nodes.dat")
                }
            }
        }
    }

    contacts.truncate(limit);
    contacts
}

/// Download a fresh `nodes.dat` from `url` and save it to `path`.
pub async fn bootstrap_nodes_dat(path: &std::path::Path, url: &str) -> Result<usize> {
    use rucio_core::api::emule::EMULE_USER_AGENT;

    // reqwest applies no timeout by default, so a server that stalls mid-body
    // (or never answers the SYN, capped only by the OS at ~2 min) could hang
    // this task indefinitely. Bound both the connect phase and the whole
    // request so a cold-start download fails loudly instead of hanging.
    crate::ensure_crypto_provider();
    let client = reqwest::Client::builder()
        .user_agent(EMULE_USER_AGENT)
        .connect_timeout(std::time::Duration::from_secs(30))
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .context("building HTTP client")?;

    let bytes = client
        .get(url)
        .send()
        .await
        .context("HTTP GET nodes.dat")?
        .error_for_status()
        .context("nodes.dat server returned error status")?
        .bytes()
        .await
        .context("reading nodes.dat response body")?;

    let contacts =
        rucio_emule::kad::routing::parse_nodes_dat(&bytes).context("parsing nodes.dat")?;

    if contacts.is_empty() {
        anyhow::bail!("downloaded nodes.dat contains no Kad2 contacts");
    }

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating directory {}", parent.display()))?;
    }
    std::fs::write(path, &bytes)
        .with_context(|| format!("writing nodes.dat to {}", path.display()))?;

    Ok(contacts.len())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod endgame_tests {
    use super::{ENDGAME_MIN_WINDOW, endgame_pick};

    // No worker in flight anywhere — the common "just started racing" state.
    fn idle(n: usize) -> Vec<u16> {
        vec![0u16; n]
    }

    #[test]
    fn no_endgame_when_more_than_window_remain() {
        // More than the window left → work the queue normally, don't race.
        let done = vec![false; ENDGAME_MIN_WINDOW + 2];
        let f = idle(done.len());
        assert_eq!(endgame_pick(&done, &f, ENDGAME_MIN_WINDOW, |_| true), None);
    }

    #[test]
    fn none_when_all_done() {
        assert_eq!(
            endgame_pick(&[true, true, true], &idle(3), ENDGAME_MIN_WINDOW, |_| true),
            None
        );
    }

    #[test]
    fn boundary_exactly_window_engages() {
        // Exactly `window` unfinished still engages (inclusive bound).
        let done = vec![false; ENDGAME_MIN_WINDOW];
        let f = idle(done.len());
        assert_eq!(
            endgame_pick(&done, &f, ENDGAME_MIN_WINDOW, |_| true),
            Some(0)
        );
    }

    #[test]
    fn skips_unfinished_slices_the_source_lacks() {
        // Slice 1 is unfinished but not held; slice 3 is held → pick 3.
        let done = vec![true, false, true, false];
        assert_eq!(
            endgame_pick(&done, &idle(4), ENDGAME_MIN_WINDOW, |i| i == 3),
            Some(3)
        );
    }

    #[test]
    fn none_when_source_holds_no_unfinished_slice() {
        let done = vec![true, false, true, false];
        assert_eq!(
            endgame_pick(&done, &idle(4), ENDGAME_MIN_WINDOW, |i| i == 0 || i == 2),
            None
        );
    }

    #[test]
    fn spreads_to_the_least_covered_slice() {
        // Two unfinished slices (1 and 3); slice 1 already has a racer, slice 3
        // has none → a free worker should join slice 3, not pile onto slice 1.
        let done = vec![true, false, true, false];
        let in_flight = vec![0u16, 1, 0, 0];
        assert_eq!(
            endgame_pick(&done, &in_flight, ENDGAME_MIN_WINDOW, |_| true),
            Some(3)
        );
    }

    #[test]
    fn ties_break_to_lowest_index() {
        // Equal coverage → deterministic lowest index.
        let done = vec![false, false, false];
        let in_flight = vec![1u16, 1, 1];
        assert_eq!(
            endgame_pick(&done, &in_flight, ENDGAME_MIN_WINDOW, |_| true),
            Some(0)
        );
    }
}

#[cfg(test)]
mod nodes_dat_url_tests {
    use super::effective_nodes_dat_url;
    use crate::config::Config;

    #[test]
    fn falls_back_to_default_mirror() {
        let cfg = Config::default();
        assert_eq!(
            effective_nodes_dat_url(&cfg),
            rucio_core::api::emule::DEFAULT_NODES_DAT_URL
        );
    }

    #[test]
    fn configured_url_wins() {
        let mut cfg = Config::default();
        cfg.emule.nodes_dat_url = Some("http://mirror.example/nodes.dat".to_string());
        assert_eq!(
            effective_nodes_dat_url(&cfg),
            "http://mirror.example/nodes.dat"
        );
    }
}

#[cfg(test)]
mod admission_tests {
    use super::PriorityAdmission;
    use std::sync::Arc;
    use std::time::Duration;

    /// Let spawned acquirers run so they register as waiters before we act.
    async fn settle() {
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    #[tokio::test]
    async fn respects_capacity() {
        let gate = Arc::new(PriorityAdmission::new(2));
        assert_eq!(gate.available_permits(), 2);
        let p1 = gate.acquire(1, 1, 1).await;
        let p2 = gate.acquire(2, 1, 2).await;
        assert_eq!(gate.available_permits(), 0);
        drop(p1);
        assert_eq!(gate.available_permits(), 1);
        drop(p2);
        assert_eq!(gate.available_permits(), 2);
    }

    #[tokio::test]
    async fn higher_priority_admitted_first() {
        let gate = Arc::new(PriorityAdmission::new(1));
        let hold = gate.acquire(0, 1, 0).await; // occupy the only slot

        let g_low = Arc::clone(&gate);
        let mut low = tokio::spawn(async move { g_low.acquire(1, 0, 1).await });
        let g_high = Arc::clone(&gate);
        let high = tokio::spawn(async move { g_high.acquire(2, 2, 2).await });
        settle().await;

        drop(hold); // frees the slot — the high-priority waiter must win it

        let permit = tokio::time::timeout(Duration::from_millis(500), high)
            .await
            .expect("high-priority acquire timed out")
            .unwrap();
        // The low-priority waiter is still parked while the slot is taken.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut low)
                .await
                .is_err(),
            "low-priority download should still be waiting for a slot"
        );
        assert_eq!(gate.available_permits(), 0);
        drop(permit); // now the low-priority one can proceed
        let _ = tokio::time::timeout(Duration::from_millis(500), low)
            .await
            .expect("low-priority acquire timed out")
            .unwrap();
    }

    #[tokio::test]
    async fn set_priority_reranks_waiter() {
        let gate = Arc::new(PriorityAdmission::new(1));
        let hold = gate.acquire(0, 1, 0).await;

        // Two medium waiters; by tie-break id 1 (earlier added_at) would win.
        let g1 = Arc::clone(&gate);
        let first = tokio::spawn(async move { g1.acquire(1, 1, 1).await });
        let g2 = Arc::clone(&gate);
        let second = tokio::spawn(async move { g2.acquire(2, 1, 2).await });
        settle().await;

        // Bump id 2 to high so it now outranks id 1.
        gate.set_priority(2, 2);
        drop(hold);

        let permit = tokio::time::timeout(Duration::from_millis(500), second)
            .await
            .expect("bumped waiter should be admitted first")
            .unwrap();
        drop(permit);
        let _ = tokio::time::timeout(Duration::from_millis(500), first)
            .await
            .expect("first waiter timed out")
            .unwrap();
    }
}

#[cfg(test)]
mod backfill_tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;
    use std::collections::HashMap;
    use std::io::Write;
    use std::sync::Arc;
    use tokio::sync::RwLock;

    async fn test_db() -> (Db, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("test.db").display());
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect(&url)
            .await
            .unwrap();
        crate::db::apply_schema(&pool).await.unwrap();
        (pool, dir)
    }

    fn write_file(path: &std::path::Path) {
        std::fs::File::create(path)
            .unwrap()
            .write_all(&vec![0x5Au8; 4096])
            .unwrap();
    }

    /// An unchanged file that is already recorded must NOT be re-hashed. This is
    /// the re-add regression: re-adding a shared directory walks every file and
    /// enqueues them all, but backfill_path should short-circuit the unchanged
    /// ones instead of recomputing MD4 for the whole tree.
    #[tokio::test]
    async fn backfill_skips_unchanged_recorded_file() {
        let (db, dir) = test_db().await;
        let path = dir.path().join("payload.bin");
        write_file(&path);
        let ad: ActiveDownloads = Arc::new(RwLock::new(HashMap::new()));

        // First pass: hashes the file and records it for seeding.
        backfill_path(&db, &ad, path.clone()).await;
        let row = crate::db::emule_shared_files::get_by_path(&db, &path.to_string_lossy())
            .await
            .unwrap()
            .expect("file recorded on first backfill");
        assert_eq!(ad.read().await.len(), 1, "file is now being seeded");

        // Plant a sentinel hash (same size+mtime) so a re-hash would be visible:
        // backfill_path would overwrite it with the real MD4.
        let sentinel = vec![0xABu8; 16];
        crate::db::emule_shared_files::upsert(
            &db,
            &sentinel.clone().try_into().unwrap(),
            &row.name,
            row.size as u64,
            &row.path,
            row.mtime,
            &row.hashset,
            1,
        )
        .await
        .unwrap();

        // Second pass on the unchanged file: must short-circuit (sentinel kept).
        backfill_path(&db, &ad, path.clone()).await;
        let after = crate::db::emule_shared_files::get_by_path(&db, &path.to_string_lossy())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.ed2k_hash, sentinel, "unchanged file was re-hashed");
    }

    /// A changed file (its row's mtime no longer matches disk) is NOT skipped —
    /// the guard only fires on an exact size+mtime match, so a real edit still
    /// refreshes the ed2k hash.
    #[tokio::test]
    async fn backfill_rehashes_when_mtime_differs() {
        let (db, dir) = test_db().await;
        let path = dir.path().join("payload.bin");
        write_file(&path);
        let ad: ActiveDownloads = Arc::new(RwLock::new(HashMap::new()));

        backfill_path(&db, &ad, path.clone()).await;
        let row = crate::db::emule_shared_files::get_by_path(&db, &path.to_string_lossy())
            .await
            .unwrap()
            .unwrap();

        // Sentinel hash with a STALE mtime: the row now looks out of date versus
        // the on-disk file, so the guard must not fire.
        let sentinel = vec![0xABu8; 16];
        crate::db::emule_shared_files::upsert(
            &db,
            &sentinel.clone().try_into().unwrap(),
            &row.name,
            row.size as u64,
            &row.path,
            row.mtime - 1,
            &row.hashset,
            1,
        )
        .await
        .unwrap();

        backfill_path(&db, &ad, path.clone()).await;
        let after = crate::db::emule_shared_files::get_by_path(&db, &path.to_string_lossy())
            .await
            .unwrap()
            .unwrap();
        assert_ne!(after.ed2k_hash, sentinel, "changed file must be re-hashed");
        assert_eq!(after.mtime, row.mtime, "mtime refreshed to the disk value");
    }
}
