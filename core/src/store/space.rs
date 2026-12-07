//! Keeping the store's volume from filling up (28 Sep).
//!
//! A redb commit that meets ENOSPC — any failed write of its file — leaves the database refusing
//! every later transaction until it is reopened ("Previous I/O error"): on a full volume unlink,
//! mkdir and create then all fail, and space cannot even be freed through the disk (found by
//! bench/kfs_async.sh on a 3 GB image). Three layers:
//!
//! 1. **Floors.** With less than `client_floor()` free (`META_FLOOR` + `CLIENT_MARGIN` + the
//!    staging ring, whose accepted bytes must still reach the disk), WRITEs are refused with
//!    ENOSPC; below `META_FLOOR / 2` so are the namespace-growing operations (create, mkdir,
//!    symlink, link, setxattr); below `META_FLOOR` segment appends (sealing, compaction,
//!    recompression, media) are refused — the data stays where it is (hot files, the ring, old
//!    segments) and the next pass retries. Deletes, renames, truncations and attribute changes
//!    are never refused: they are how space comes back (compaction reclaims dead segments
//!    without appending).
//! 2. **A reserve the store owns**: `<store>/space-reserve`, `RESERVE_BYTES` preallocated. When
//!    another program leaves less than `RESERVE_RELEASE_BELOW` free, it is deleted, so metadata
//!    commits keep working; it is made again once `RESERVE_RESTORE_ABOVE` are free.
//! 3. **A poisoned database** is noticed (`note_error`); `Store::poisoned()` turns true, the
//!    daemon releases the reserve and exits, and the supervisor restarts it: the next open
//!    replays the intent log, exactly as after a kill -9.
//!
//! Free space is `statvfs(root).f_bavail`, looked up at most every 100 ms or 32 MiB of growth;
//! in between, growth is subtracted from the last value.

use anyhow::Result;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Kept free for metadata (redb commits, the intent log's pwritten tail, status files) and for
/// the transactions of deletes.
pub const META_FLOOR: u64 = 256 << 20;
/// On top of `META_FLOOR` for client data: room for sealing what was accepted (hot files are
/// sealed into segments before they are deleted).
pub const CLIENT_MARGIN: u64 = 512 << 20;
pub const RESERVE_FILE: &str = "space-reserve";
pub const RESERVE_BYTES: u64 = 256 << 20;
pub const RESERVE_RELEASE_BELOW: u64 = 128 << 20;
pub const RESERVE_RESTORE_ABOVE: u64 = 4 << 30;
const CHECK_MS: u64 = 100;
const CHECK_BYTES: u64 = 32 << 20;

/// Legacy process-wide poison flag, kept only for external callers (e.g. test hooks calling the
/// free function `space::note_error`). Normal store I/O errors poison only that store's `Space`.
static POISONED: AtomicBool = AtomicBool::new(false);

pub struct Space {
    root: PathBuf,
    t0: Instant,
    checked_ms: AtomicU64,
    free: AtomicU64,
    /// Bytes grown since the last lookup (subtracted from `free`).
    since: AtomicU64,
    ring_bytes: AtomicU64,
    /// `KRAKEN_SPACE_FLOOR_MB` / `set_meta_floor`: META_FLOOR for tests on small volumes
    /// (CLIENT_MARGIN scales with it).
    meta_floor: AtomicU64,
    /// Tests: a fixed free-space value instead of statvfs (u64::MAX = none).
    fake_free: AtomicU64,
    reserve: Arc<Mutex<()>>,
    /// Guard so at most one background thread builds the 256 MiB reserve file at a time.
    reserve_building: Arc<AtomicBool>,
    /// The reserve file is kept only where the daemon asked for it (`Store::enable_space_reserve`).
    reserve_on: AtomicBool,
    /// `RESERVE_RESTORE_ABOVE`, or `KRAKEN_SPACE_RESERVE_ABOVE_MB` (tests on small volumes).
    restore_above: u64,
    warned: AtomicU64,
    /// Set once a redb transaction on THIS store failed on I/O.
    poisoned: AtomicBool,
}

fn enospc(what: String) -> anyhow::Error {
    anyhow::Error::new(std::io::Error::from_raw_os_error(libc::ENOSPC)).context(what)
}

impl Space {
    pub fn new(root: &Path) -> Space {
        let meta_floor = std::env::var("KRAKEN_SPACE_FLOOR_MB").ok().and_then(|v| v.parse::<u64>().ok()).map(|m| m << 20).unwrap_or(META_FLOOR);
        Space {
            root: root.to_path_buf(),
            t0: Instant::now(),
            checked_ms: AtomicU64::new(0),
            free: AtomicU64::new(u64::MAX),
            since: AtomicU64::new(0),
            ring_bytes: AtomicU64::new(0),
            meta_floor: AtomicU64::new(meta_floor),
            fake_free: AtomicU64::new(u64::MAX),
            reserve: Arc::new(Mutex::new(())),
            reserve_building: Arc::new(AtomicBool::new(false)),
            reserve_on: AtomicBool::new(false),
            restore_above: std::env::var("KRAKEN_SPACE_RESERVE_ABOVE_MB").ok().and_then(|v| v.parse::<u64>().ok()).map(|m| m << 20).unwrap_or(RESERVE_RESTORE_ABOVE),
            warned: AtomicU64::new(0),
            poisoned: AtomicBool::new(false),
        }
    }

    fn statvfs(&self) -> Option<u64> {
        let fake = self.fake_free.load(SeqCst);
        if fake != u64::MAX {
            return Some(fake);
        }
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(self.root.as_os_str().as_bytes()).ok()?;
        let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
        (unsafe { libc::statvfs(c.as_ptr(), &mut s) } == 0).then(|| s.f_bavail as u64 * s.f_frsize)
    }

    /// Free bytes on the store's volume after `grow` more bytes (see the module doc).
    pub fn free(&self, grow: u64) -> u64 {
        let now = self.t0.elapsed().as_millis() as u64 + 1;
        let since = self.since.fetch_add(grow, SeqCst).saturating_add(grow);
        if now.saturating_sub(self.checked_ms.load(SeqCst)) >= CHECK_MS || since >= CHECK_BYTES {
            self.refresh();
        }
        self.free.load(SeqCst).saturating_sub(self.since.load(SeqCst))
    }

    fn sub_since(&self, bytes: u64) {
        let _ = self.since.try_update(SeqCst, SeqCst, |cur| Some(cur.saturating_sub(bytes)));
    }

    /// Looks the free space up now (and keeps the reserve file in step with it without blocking
    /// client writes on 256 MiB preallocation + sync).
    pub fn refresh(&self) -> u64 {
        self.refresh_with_reserve(false)
    }

    /// Looks the free space up now; when `sync_reserve` is true, creates the reserve synchronously
    /// (explicit startup / test calls), otherwise delegates creation to a guarded background thread.
    fn refresh_with_reserve(&self, sync_reserve: bool) -> u64 {
        let f = self.statvfs().unwrap_or(u64::MAX);
        self.free.store(f, SeqCst);
        self.since.store(0, SeqCst);
        self.checked_ms.store(self.t0.elapsed().as_millis() as u64 + 1, SeqCst);
        self.reserve_upkeep(f, sync_reserve);
        f
    }

    pub fn set_ring_bytes(&self, b: u64) {
        self.ring_bytes.store(b, SeqCst);
    }

    pub fn meta_floor(&self) -> u64 {
        self.meta_floor.load(SeqCst)
    }

    /// Tests on small volumes: another metadata floor.
    pub fn set_meta_floor(&self, b: u64) {
        self.meta_floor.store(b, SeqCst);
    }

    /// Below this, client WRITEs get ENOSPC.
    pub fn client_floor(&self) -> u64 {
        let m = self.meta_floor();
        m + CLIENT_MARGIN * m / META_FLOOR + self.ring_bytes.load(SeqCst)
    }

    fn warn(&self, what: &str, free: u64, floor: u64) {
        // At most one line per 10 s.
        let now = self.t0.elapsed().as_secs() + 1;
        let last = self.warned.load(SeqCst);
        if now >= last + 10 && self.warned.compare_exchange(last, now, SeqCst, SeqCst).is_ok() {
            eprintln!("kraken: low space: {what} refused — {:.0} MiB free on the store's volume, {:.0} MiB kept", free as f64 / 1048576.0, floor as f64 / 1048576.0);
        }
    }

    /// A client WRITE of `bytes`.
    pub fn check_client(&self, bytes: u64) -> Result<()> {
        let (free, floor) = (self.free(bytes), self.client_floor());
        if free < floor {
            self.sub_since(bytes);
            self.warn("writes", free, floor);
            return Err(enospc(format!("low space: {} MiB free, {} MiB kept for the disk's own work", free >> 20, floor >> 20)));
        }
        Ok(())
    }

    /// An operation that grows the namespace (create, mkdir, symlink, link, setxattr).
    pub fn check_meta(&self) -> Result<()> {
        let (free, floor) = (self.free(0), self.meta_floor() / 2);
        if free < floor {
            self.warn("new names and attributes", free, floor);
            return Err(enospc(format!("low space: {} MiB free", free >> 20)));
        }
        Ok(())
    }

    /// A segment append of `bytes` (sealing, compaction, recompression, media).
    pub fn check_append(&self, bytes: u64) -> Result<()> {
        if bytes == 0 {
            return Ok(());
        }
        let (free, floor) = (self.free(bytes), self.meta_floor());
        if free < floor {
            self.sub_since(bytes);
            self.warn("compression into segments (data stays in place)", free, floor);
            return Err(enospc(format!("low space: {} MiB free, {} MiB kept for metadata", free >> 20, floor >> 20)));
        }
        Ok(())
    }

    fn reserve_path(&self) -> PathBuf {
        self.root.join(RESERVE_FILE)
    }

    /// Keeps the reserve file from now on (made immediately if enough room is available).
    pub fn enable_reserve(&self) {
        self.reserve_on.store(true, SeqCst);
        self.refresh_with_reserve(true);
    }

    fn reserve_upkeep(&self, free: u64, sync_create: bool) {
        if !self.reserve_on.load(SeqCst) {
            return;
        }
        let Ok(_g) = self.reserve.try_lock() else { return };
        let p = self.reserve_path();
        let exists = p.exists();
        if exists && free < RESERVE_RELEASE_BELOW {
            if std::fs::remove_file(&p).is_ok() {
                eprintln!("kraken: low space: released the {} MiB space reserve ({} MiB were free)", RESERVE_BYTES >> 20, free >> 20);
            }
        } else if !exists && free != u64::MAX && free > self.restore_above && self.fake_free.load(SeqCst) == u64::MAX {
            if sync_create {
                if let Err(e) = make_reserve(&p) {
                    let _ = std::fs::remove_file(&p);
                    eprintln!("kraken: space reserve not made: {e:#}");
                }
            } else {
                drop(_g);
                if self.reserve_building.compare_exchange(false, true, SeqCst, SeqCst).is_ok() {
                    let reserve = self.reserve.clone();
                    let building = self.reserve_building.clone();
                    let root = self.root.clone();
                    let spawned = std::thread::Builder::new().name("kraken-reserve".into()).spawn(move || {
                        struct Clear(Arc<AtomicBool>);
                        impl Drop for Clear {
                            fn drop(&mut self) {
                                self.0.store(false, SeqCst);
                            }
                        }
                        let _clear = Clear(building);
                        let _g = reserve.lock().unwrap();
                        if !root.exists() || p.exists() {
                            return;
                        }
                        if let Err(e) = make_reserve(&p) {
                            let _ = std::fs::remove_file(&p);
                            eprintln!("kraken: space reserve not made: {e:#}");
                        }
                    });
                    if spawned.is_err() {
                        self.reserve_building.store(false, SeqCst);
                    }
                }
            }
        }
    }

    /// Notes `e` on this store: a poisoning error marks this `Space` for a reopen.
    pub fn note_error(&self, e: &anyhow::Error) {
        if is_poisoning(e) && !self.poisoned.swap(true, SeqCst) {
            eprintln!("kraken: the metadata database failed on I/O and must be reopened: {e:#}");
        }
    }

    /// True if this store's metadata database failed on I/O (or the legacy global hook fired).
    pub fn is_poisoned(&self) -> bool {
        self.poisoned.load(SeqCst) || POISONED.load(SeqCst)
    }

    /// Frees the reserve now (a poisoned database is about to be reopened).
    pub fn release_reserve(&self) -> bool {
        let _g = self.reserve.lock().unwrap();
        let _ = std::fs::remove_file(self.reserve_path().with_extension("tmp"));
        std::fs::remove_file(self.reserve_path()).is_ok()
    }

    pub fn has_reserve(&self) -> bool {
        self.reserve_path().exists()
    }

    /// Tests: pretend the volume has `free` bytes free (None: statvfs again).
    pub fn set_fake_free(&self, free: Option<u64>) {
        self.fake_free.store(free.unwrap_or(u64::MAX), SeqCst);
        self.refresh_with_reserve(true);
    }
}

/// The reserve: allocated for real (F_PREALLOCATE, then the length), so that deleting it gives
/// the space back.
fn make_reserve(p: &Path) -> Result<()> {
    use std::os::unix::io::AsRawFd;
    let tmp = p.with_extension("tmp");
    let f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).open(&tmp)?;
    let res = (|| -> Result<()> {
        let mut fst = libc::fstore_t { fst_flags: libc::F_ALLOCATEALL, fst_posmode: libc::F_PEOFPOSMODE, fst_offset: 0, fst_length: RESERVE_BYTES as libc::off_t, fst_bytesalloc: 0 };
        if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_PREALLOCATE, &mut fst) } == -1 {
            return Err(std::io::Error::last_os_error().into());
        }
        f.set_len(RESERVE_BYTES)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, p)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// The error comes from a redb transaction that failed on I/O: the database refuses every later
/// transaction ("Previous I/O error") until it is reopened.
pub fn is_poisoning(e: &anyhow::Error) -> bool {
    use redb::StorageError as S;
    let st = |s: &S| matches!(s, S::PreviousIo | S::Io(_));
    e.chain().any(|c| {
        c.downcast_ref::<S>().is_some_and(st)
            || matches!(c.downcast_ref::<redb::TransactionError>(), Some(redb::TransactionError::Storage(s)) if st(s))
            || matches!(c.downcast_ref::<redb::CommitError>(), Some(redb::CommitError::Storage(s)) if st(s))
            || matches!(c.downcast_ref::<redb::TableError>(), Some(redb::TableError::Storage(s)) if st(s))
            || matches!(c.downcast_ref::<redb::CompactionError>(), Some(redb::CompactionError::Storage(s)) if st(s))
            || matches!(c.downcast_ref::<redb::Error>(), Some(redb::Error::PreviousIo | redb::Error::Io(_)))
    }) || format!("{e:#}").contains("Previous I/O error occurred")
}

/// Notes `e`: a poisoning one marks the store for a reopen (`poisoned`).
pub fn note_error(e: &anyhow::Error) {
    if is_poisoning(e) && !POISONED.swap(true, SeqCst) {
        eprintln!("kraken: the metadata database failed on I/O and must be reopened: {e:#}");
    }
}

pub fn poisoned() -> bool {
    POISONED.load(SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poisoning_errors_are_recognized() {
        let io = || std::io::Error::from_raw_os_error(libc::ENOSPC);
        assert!(is_poisoning(&anyhow::Error::new(redb::StorageError::PreviousIo)));
        assert!(is_poisoning(&anyhow::Error::new(redb::TransactionError::Storage(redb::StorageError::PreviousIo)).context("mkdir")));
        assert!(is_poisoning(&anyhow::Error::new(redb::CommitError::Storage(redb::StorageError::Io(io())))));
        assert!(is_poisoning(&anyhow::Error::new(redb::Error::PreviousIo)));
        assert!(is_poisoning(&anyhow::anyhow!("Previous I/O error occurred. Please close and re-open the database.")));
        // Not redb's: a segment or hot-file ENOSPC, a refused operation.
        assert!(!is_poisoning(&anyhow::Error::new(io()).context("append")));
        assert!(!is_poisoning(&enospc("low space".into())));
        assert!(!is_poisoning(&anyhow::anyhow!("not found")));
    }
}
