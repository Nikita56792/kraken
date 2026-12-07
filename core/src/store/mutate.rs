//! Namespace and hot-tier mutations. Every operation is one redb write transaction (atomic,
//! validated against the transaction's own view of the metadata, never against a cached
//! value), committed non-durably and group-committed by `journal.rs`.
//!
//! Locking order (never take a later lock while holding an earlier one in reverse):
//!   `seal_gate` (shared by data writers, exclusive by the sealer's durable publish step)
//!   → per-inode gate (shared by data writers, exclusive by a logged streaming publish)
//!   → per-inode stripe (materialization, copy-on-write, deferred hot-file deletion)
//!   → `j.wlock` (the transaction) → `cache_lock`.
//!
//! Writes to a sealed file (`prepare_write`): a file smaller than `COW_MIN` is materialized
//! whole into a hot file (`ensure_hot`); a larger one keeps its extents and gets a sparse hot
//! OVERLAY (`cow_range`): only the chunk-aligned range around the write is copied out of the
//! store into `<store>/hot/<ino>` and recorded in OVERLAY (its extents are dropped in the same
//! transaction); reads merge the two, and the sealer later re-chunks just those ranges. The
//! overlay is F_BARRIERFSYNC'd before the transaction is logged, so a recovered OVERLAY row
//! never points at data that did not reach the disk before it.
//!
//! Overlay bytes outside the current overlay ranges (APFS zero-fill of small holes, leftovers of
//! a truncate) are destroyed (F_PUNCHHOLE, ftruncate) only while holding the inode's stripe,
//! and every mutation that SHRINKS the overlay ranges of an inode (a truncate, sealed→hot) makes
//! the intent log recoverable (F_BARRIERFSYNC) before it releases the stripe. So no state that
//! crash recovery can return to references a destroyed byte.

use super::*;
use std::fs::OpenOptions;
use std::os::unix::fs::OpenOptionsExt;

/// Errors a filesystem front-end maps to errno / nfsstat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsError {
    NotFound,
    Exists,
    NotDir,
    IsDir,
    NotEmpty,
    Invalid,
    NameTooLong,
    NoAttr,
}

impl std::fmt::Display for FsError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(match self {
            FsError::NotFound => "no such file or directory",
            FsError::Exists => "file exists",
            FsError::NotDir => "not a directory",
            FsError::IsDir => "is a directory",
            FsError::NotEmpty => "directory not empty",
            FsError::Invalid => "invalid argument",
            FsError::NameTooLong => "name too long",
            FsError::NoAttr => "attribute not found",
        })
    }
}
impl std::error::Error for FsError {}

impl FsError {
    pub fn errno(&self) -> i32 {
        match self {
            FsError::NotFound => libc::ENOENT,
            FsError::Exists => libc::EEXIST,
            FsError::NotDir => libc::ENOTDIR,
            FsError::IsDir => libc::EISDIR,
            FsError::NotEmpty => libc::ENOTEMPTY,
            FsError::Invalid => libc::EINVAL,
            FsError::NameTooLong => libc::ENAMETOOLONG,
            FsError::NoAttr => libc::ENOATTR,
        }
    }
    /// The `FsError` behind an engine error, if any.
    pub fn of(e: &anyhow::Error) -> Option<FsError> {
        e.chain().find_map(|c| c.downcast_ref::<FsError>().copied())
    }
}

/// A name may have up to 255 characters (as on APFS: 228 Cyrillic letters are 398 bytes of
/// UTF-8) and up to `NAME_MAX_BYTES` bytes; a name that is not UTF-8 counts its bytes.
const NAME_MAX: usize = 255;
const NAME_MAX_BYTES: usize = 1023;

/// Inode numbers the committed high-water mark runs ahead of the allocator (`mutate_tx`).
const INO_BLOCK: u64 = 1024;

/// What `Store::clone_file` did.
#[derive(Debug)]
pub enum CloneOutcome {
    /// The new inode, sharing the source's chunks.
    Cloned(u64, Inode),
    /// The source's data is not all in chunks (hot, copy-on-write): copy it instead.
    NeedsCopy,
}

/// `clone_impl` found the source hot (nothing was changed).
#[derive(Debug)]
struct NeedsCopy;

impl std::fmt::Display for NeedsCopy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the clone source is not sealed")
    }
}

impl std::error::Error for NeedsCopy {}

/// A transaction found its preconditions gone (the entry was renamed, removed or rewritten
/// after the caller looked): nothing was changed.
#[derive(Debug)]
pub(crate) struct Raced;

impl std::fmt::Display for Raced {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("changed concurrently")
    }
}
impl std::error::Error for Raced {}

/// Cache updates a transaction wants applied after it commits (under the epoch lock).
#[derive(Default)]
struct Changes {
    inodes: Vec<(u64, Option<Inode>)>,
    dentries: Vec<((u64, Vec<u8>), Option<u64>)>,
    layouts: Vec<u64>,
    /// Copy-on-write range added: (inode, new size, all overlay ranges). A cached layout is
    /// updated in place (its extent list is shared, see `Layout::extents`) instead of being
    /// reloaded — a reload is O(extents), per write on a large image.
    overlays: Vec<(u64, u64, Vec<(u64, u64)>)>,
    /// Streaming tail extended (`CowAppend`): (inode, new size). A cached layout gets its last
    /// overlay range and size extended in place.
    tail_extends: Vec<(u64, u64)>,
    /// Hot files to delete once this transaction is durable.
    deletes: Vec<u64>,
    /// Xattr cache updates: `Some(v)` inserts `v` (where `None` caches ENOATTR), `None` removes key.
    xattrs: Vec<(u64, String, Option<Option<Arc<[u8]>>>)>,
    /// Inodes whose `xattr_list_cache` entry must be invalidated.
    xattr_lists: Vec<u64>,
    /// Inodes removed by this transaction (evicted from `readahead` after commit).
    dropped_inodes: Vec<u64>,
    /// Signed deltas to the live O(1) STATFS counters.
    delta_logical: i64,
    delta_inodes: i64,
    /// True if any dirent was added, removed, or swapped (bumps `ns_epoch`).
    ns_changed: bool,
}

impl Changes {
    fn inode(&mut self, ino: u64, i: &Inode) {
        self.inodes.push((ino, Some(i.clone())));
    }
    fn drop_inode(&mut self, ino: u64) {
        self.inodes.push((ino, None));
        self.layouts.push(ino);
        self.xattr_lists.push(ino);
        self.dropped_inodes.push(ino);
    }
    fn dentry(&mut self, parent: u64, name: &[u8], child: Option<u64>) {
        self.dentries.push(((parent, name.to_vec()), child));
        self.ns_changed = true;
    }
    fn xattr_set(&mut self, ino: u64, name: &str, value: &[u8]) {
        self.xattr_lists.push(ino);
        let entry = (value.len() <= XATTR_CACHE_MAX_VALUE).then(|| Some(Arc::from(value)));
        self.xattrs.push((ino, name.to_string(), entry));
    }
    fn xattr_remove(&mut self, ino: u64, name: &str) {
        self.xattr_lists.push(ino);
        self.xattrs.push((ino, name.to_string(), Some(None)));
    }
    fn xattr_drop_names(&mut self, ino: u64, names: Vec<String>) {
        self.xattr_lists.push(ino);
        for name in names {
            self.xattrs.push((ino, name, None));
        }
    }
}

/// The tables of one write transaction, each opened on first use: opening all nine cost ~3 µs
/// of a ~10 µs setattr, and most mutations touch two to four.
struct T<'t> {
    tx: &'t redb::WriteTransaction,
    inodes: Option<redb::Table<'t, u64, &'static [u8]>>,
    dirents: Option<redb::Table<'t, (u64, &'static [u8]), u64>>,
    folded: Option<redb::Table<'t, (u64, &'static [u8]), &'static [u8]>>,
    extents: Option<redb::Table<'t, (u64, u64), &'static [u8; 36]>>,
    inline: Option<redb::Table<'t, u64, &'static [u8]>>,
    xattrs: Option<redb::Table<'t, (u64, &'static str), &'static [u8]>>,
    chunks: Option<redb::Table<'t, &'static [u8; 32], &'static [u8; 32]>>,
    hot: Option<redb::Table<'t, u64, u64>>,
    overlay: Option<redb::Table<'t, (u64, u64), u64>>,
}

macro_rules! lazy_table {
    ($name:ident, $def:ident, $k:ty, $v:ty) => {
        fn $name(&mut self) -> Result<&mut redb::Table<'t, $k, $v>> {
            if self.$name.is_none() {
                self.$name = Some(self.tx.open_table($def)?);
            }
            Ok(self.$name.as_mut().unwrap())
        }
    };
}

impl<'t> T<'t> {
    fn open(tx: &'t redb::WriteTransaction) -> Result<Self> {
        Ok(Self { tx, inodes: None, dirents: None, folded: None, extents: None, inline: None, xattrs: None, chunks: None, hot: None, overlay: None })
    }

    lazy_table!(inodes, INODES, u64, &'static [u8]);
    lazy_table!(dirents, DIRENTS, (u64, &'static [u8]), u64);
    lazy_table!(folded, FOLDED, (u64, &'static [u8]), &'static [u8]);
    lazy_table!(extents, EXTENTS, (u64, u64), &'static [u8; 36]);
    lazy_table!(inline, INLINE, u64, &'static [u8]);
    lazy_table!(xattrs, XATTRS, (u64, &'static str), &'static [u8]);
    lazy_table!(chunks, CHUNKS, &'static [u8; 32], &'static [u8; 32]);
    lazy_table!(hot, HOT, u64, u64);
    lazy_table!(overlay, OVERLAY, (u64, u64), u64);

    fn inode(&mut self, ino: u64) -> Result<Inode> {
        match self.inodes()?.get(ino)? {
            Some(v) => Inode::decode(v.value()),
            None => Err(FsError::NotFound.into()),
        }
    }

    fn dir(&mut self, ino: u64) -> Result<Inode> {
        let i = self.inode(ino)?;
        if i.kind != Kind::Dir {
            return Err(FsError::NotDir.into());
        }
        Ok(i)
    }

    fn put(&mut self, ino: u64, i: &Inode) -> Result<()> {
        self.inodes()?.insert(ino, &i.encode()[..])?;
        Ok(())
    }

    fn child(&mut self, parent: u64, name: &[u8]) -> Result<Option<u64>> {
        Ok(self.dirents()?.get((parent, name))?.map(|v| v.value()))
    }

    /// The entry `name` means, spelled as stored: the exact name, else the stored spelling that
    /// folds to the same key (APFS semantics: case- and normalization-insensitive).
    fn resolve(&mut self, parent: u64, name: &[u8]) -> Result<Option<(Vec<u8>, u64)>> {
        if let Some(ino) = self.child(parent, name)? {
            return Ok(Some((name.to_vec(), ino)));
        }
        let Some(real) = self.folded()?.get((parent, &fold_name(name)[..]))?.map(|v| v.value().to_vec()) else { return Ok(None) };
        Ok(self.child(parent, &real)?.map(|ino| (real, ino)))
    }

    fn add_dirent(&mut self, parent: u64, name: &[u8], ino: u64) -> Result<()> {
        self.dirents()?.insert((parent, name), ino)?;
        let tx = self.tx;
        crate::store::folded_insert(tx, self.folded()?, parent, name)
    }

    fn remove_dirent(&mut self, parent: u64, name: &[u8]) -> Result<()> {
        self.dirents()?.remove((parent, name))?;
        let key = fold_name(name);
        if self.folded()?.get((parent, &key[..]))?.is_some_and(|v| v.value() == name) {
            self.folded()?.remove((parent, &key[..]))?;
            // Only a key more than one spelling shares (FOLD_VARIANTS, rare) has an heir: another
            // spelling (written case-sensitively) takes the key over. Found by scanning the
            // directory — so only then.
            let mut variants = self.tx.open_table(FOLD_VARIANTS)?;
            if variants.get((parent, &key[..]))?.is_some() {
                let mut heirs = vec![];
                for r in self.dirents()?.range((parent, &[][..])..(parent + 1, &[][..]))? {
                    let (k, _) = r?;
                    if fold_name(k.value().1) == key {
                        heirs.push(k.value().1.to_vec());
                        if heirs.len() > 1 {
                            break;
                        }
                    }
                }
                if let Some(h) = heirs.first() {
                    self.folded()?.insert((parent, &key[..]), &h[..])?;
                }
                if heirs.len() < 2 {
                    // One spelling (or none) left: no longer shared.
                    variants.remove((parent, &key[..]))?;
                }
            }
        }
        Ok(())
    }

    fn has_children(&mut self, dir: u64) -> Result<bool> {
        Ok(self.dirents()?.range((dir, &[][..])..(dir + 1, &[][..]))?.next().is_some())
    }

    /// Removes a file's data references: extents (decrementing chunk refcounts in the same
    /// transaction), inline data, overlay ranges and the HOT row. Returns true if a hot file
    /// (or overlay) may exist.
    fn drop_data(&mut self, ino: u64) -> Result<bool> {
        self.drop_extents_from(ino, 0)?;
        self.inline()?.remove(ino)?;
        self.overlay()?.retain_in((ino, 0)..=(ino, u64::MAX), |_, _| false)?;
        Ok(self.hot()?.remove(ino)?.is_some())
    }

    /// Removes all xattrs of `ino` and returns their names (for cache invalidation).
    fn drop_xattrs(&mut self, ino: u64) -> Result<Vec<String>> {
        let mut names = vec![];
        self.xattrs()?.retain_in((ino, "")..(ino + 1, ""), |k, _| {
            names.push(k.1.to_string());
            false
        })?;
        Ok(names)
    }

    /// Removes the inode entirely (its dirents must already be gone).
    fn drop_inode(&mut self, ino: u64, ch: &mut Changes) -> Result<bool> {
        let had_hot = self.drop_data(ino)?;
        let names = self.drop_xattrs(ino)?;
        ch.xattr_drop_names(ino, names);
        self.inodes()?.remove(ino)?;
        Ok(had_hot)
    }

    /// Removes any hidden AppleDouble `._*` companion files inside `dir`, failing with `NotEmpty`
    /// if any non-AppleDouble entry or subdirectory exists. Shared by `rmdir` and `rename` over
    /// a directory.
    fn clear_hidden_appledouble(&mut self, dir: u64, now: i64, ch: &mut Changes) -> Result<()> {
        if !self.has_children(dir)? {
            return Ok(());
        }
        let mut left = vec![];
        for r in self.dirents()?.range((dir, &[][..])..(dir + 1, &[][..]))? {
            let (k, v) = r?;
            left.push((k.value().1.to_vec(), v.value()));
        }
        if left.iter().any(|(n, _)| !is_appledouble(n)) {
            return Err(FsError::NotEmpty.into());
        }
        for (n, child) in left {
            let mut ci = self.inode(child)?;
            if ci.kind == Kind::Dir {
                return Err(FsError::NotEmpty.into());
            }
            self.remove_dirent(dir, &n)?;
            ch.dentry(dir, &n, None);
            if ci.nlink <= 1 {
                if self.drop_inode(child, ch)? {
                    ch.deletes.push(child);
                }
                ch.drop_inode(child);
                ch.delta_inodes -= 1;
                if ci.kind == Kind::File {
                    ch.delta_logical -= ci.size as i64;
                }
            } else {
                ci.nlink -= 1;
                ci.ctime_ns = now;
                self.put(child, &ci)?;
                ch.inode(child, &ci);
            }
        }
        Ok(())
    }

    fn addref(&mut self, id: &ChunkId) -> Result<()> {
        let cur = self.chunks()?.get(id)?.map(|v| *v.value()).with_context(|| format!("extent references unknown chunk {}", hex(&id[..8])))?;
        let (loc, refs) = decode_chunk(&cur);
        self.chunks()?.insert(id, &encode_chunk(loc, refs + 1))?;
        Ok(())
    }

    fn unref(&mut self, id: &ChunkId) -> Result<()> {
        let cur = self.chunks()?.get(id)?.map(|v| *v.value());
        if let Some(cur) = cur {
            let (loc, refs) = decode_chunk(&cur);
            self.chunks()?.insert(id, &encode_chunk(loc, refs.saturating_sub(1)))?;
        }
        Ok(())
    }

    /// Drops every extent of `ino` starting at or after `from` (refcounts decremented).
    fn drop_extents_from(&mut self, ino: u64, from: u64) -> Result<()> {
        let mut ids = vec![];
        for r in self.extents()?.range((ino, from)..=(ino, u64::MAX))? {
            let (_, v) = r?;
            ids.push(decode_extent(v.value()).0);
        }
        for id in &ids {
            self.unref(id)?;
        }
        self.extents()?.retain_in((ino, from)..=(ino, u64::MAX), |_, _| false)?;
        Ok(())
    }

    /// Drops the extents of `ino` inside [off, off + len), which must be aligned to extent
    /// boundaries (the caller widened the range to whole extents).
    fn drop_extents_in(&mut self, ino: u64, off: u64, len: u64) -> Result<()> {
        let hi = off + len;
        let mut ids = vec![];
        for r in self.extents()?.range((ino, off)..(ino, hi))? {
            let (k, v) = r?;
            let (id, elen) = decode_extent(v.value());
            ensure!(k.value().1 + elen as u64 <= hi, "copy-on-write range [{off}, {hi}) cuts extent {ino}@{}", k.value().1);
            ids.push(id);
        }
        if let Some(r) = self.extents()?.range((ino, 0)..(ino, off))?.next_back() {
            let (k, v) = r?;
            let (_, elen) = decode_extent(v.value());
            ensure!(k.value().1 + elen as u64 <= off, "copy-on-write range [{off}, {hi}) cuts extent {ino}@{}", k.value().1);
        }
        for id in &ids {
            self.unref(id)?;
        }
        self.extents()?.retain_in((ino, off)..(ino, hi), |_, _| false)?;
        Ok(())
    }

    /// Adds [off, off + len) to the overlay ranges of `ino`, merging overlapping and adjacent ones.
    fn overlay_insert(&mut self, ino: u64, off: u64, len: u64) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let (mut lo, mut hi) = (off, off + len);
        let mut remove = vec![];
        for r in self.overlay()?.range((ino, 0)..=(ino, hi))?.rev() {
            let (k, v) = r?;
            let (s, l) = (k.value().1, v.value());
            if s + l < lo {
                break;
            }
            remove.push(s);
            lo = lo.min(s);
            hi = hi.max(s + l);
        }
        for s in remove {
            self.overlay()?.remove((ino, s))?;
        }
        self.overlay()?.insert((ino, lo), hi - lo)?;
        Ok(())
    }

    /// Clips the overlay ranges of `ino` to [0, size).
    fn overlay_truncate(&mut self, ino: u64, size: u64) -> Result<()> {
        self.overlay()?.retain_in((ino, size)..=(ino, u64::MAX), |_, _| false)?;
        let last = match self.overlay()?.range((ino, 0)..(ino, size))?.next_back() {
            Some(r) => { let (k, v) = r?; Some((k.value().1, v.value())) }
            None => None,
        };
        if let Some((s, l)) = last {
            if s + l > size {
                self.overlay()?.insert((ino, s), size - s)?;
            }
        }
        Ok(())
    }

    fn has_overlay(&mut self, ino: u64) -> Result<bool> {
        Ok(self.overlay()?.range((ino, 0)..=(ino, u64::MAX))?.next().is_some())
    }

    fn touch_dir(&mut self, dir: u64, now: i64, ch: &mut Changes) -> Result<()> {
        let mut d = self.inode(dir)?;
        d.mtime_ns = now;
        d.ctime_ns = now;
        self.put(dir, &d)?;
        ch.inode(dir, &d);
        Ok(())
    }
}

/// F_BARRIERFSYNC (~0.3 ms): the file's data is ordered before every later write to the
/// volume — enough for "the overlay holds the chunk's bytes before the log record that drops the
/// chunk is durable" — without the ~5 ms of F_FULLFSYNC. Falls back to fsync(2).
pub(crate) fn barrier_fsync(f: &File) {
    let t0 = ioprof::start();
    let _ = sync_fd(std::os::unix::io::AsRawFd::as_raw_fd(f), SyncMode::Barrier);
    ioprof::flush(ioprof::Site::Overlay, SyncMode::Barrier, t0);
}

const APFS_FILL: u64 = (16 << 20) + (64 << 10);

/// Infix of hot files renamed aside for deletion (`trash_hot`): `<ino>.trash-<n>`.
const TRASH_MARK: &str = ".trash-";

/// APFS zero-fills a hole smaller than 16 MiB in front of a write into it (measured: a 4 KB
/// write at 5 MB into an empty file allocates 5 MB; at 16 MB and beyond it stays sparse). After
/// copy-on-write data lands at `at`, the non-overlay bytes up to 16 MiB before it are punched
/// back out — they are never read (extents serve them). Best effort.
fn punch_fill_before(f: &File, layout: &Layout, at: u64) {
    let from = at.saturating_sub(APFS_FILL);
    let mut pos = from;
    let mut gaps = vec![];
    for &(o, l) in layout.overlay_slice(from, at) {
        if o > pos {
            gaps.push((pos, o));
        }
        pos = pos.max(o + l);
    }
    if pos < at {
        gaps.push((pos, at));
    }
    for (lo, hi) in gaps {
        let (lo, hi) = (lo.div_ceil(4096) * 4096, hi / 4096 * 4096);
        if lo < hi {
            let arg = libc::fpunchhole_t { fp_flags: 0, reserved: 0, fp_offset: lo as libc::off_t, fp_length: (hi - lo) as libc::off_t };
            unsafe { libc::fcntl(std::os::unix::io::AsRawFd::as_raw_fd(f), libc::F_PUNCHHOLE, &arg) };
        }
    }
}

/// Cuts an overlay file back to `len` if it is longer (bytes past the file size are leftovers).
fn clip_overlay_file(f: &File, len: u64) -> Result<()> {
    if f.metadata()?.len() > len {
        f.set_len(len)?;
        barrier_fsync(f);
    }
    Ok(())
}

fn check_name(name: &[u8]) -> Result<()> {
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') || name.contains(&0) {
        return Err(FsError::Invalid.into());
    }
    let chars = std::str::from_utf8(name).map_or(name.len(), |s| s.chars().count());
    if chars > NAME_MAX || name.len() > NAME_MAX_BYTES {
        return Err(FsError::NameTooLong.into());
    }
    Ok(())
}

impl StoreInner {
    pub(crate) fn hot_path(&self, ino: u64) -> PathBuf {
        self.root.join("hot").join(ino.to_string())
    }

    pub(crate) fn stripe(&self, ino: u64) -> &Mutex<()> {
        &self.stripes[(ino % self.stripes.len() as u64) as usize]
    }

    /// The per-inode gate of `ino` (see `StoreInner::inode_gates`).
    pub(crate) fn inode_gate(&self, ino: u64) -> &RwLock<()> {
        &self.inode_gates[(ino % self.inode_gates.len() as u64) as usize]
    }

    /// Renames the hot file of `ino` to a unique trash name in `hot/`; the caller unlinks the
    /// returned path later. Called under `seal_gate` right after a durable seal: the rename is
    /// instant, while unlinking a 1 GiB file takes APFS milliseconds that would stall every
    /// writer. (Moving a plain unlink out of the gate would not do: a copy-on-write write after
    /// the gate may create a new `hot/<ino>`, which that unlink would then destroy.) Trash left
    /// by a crash is removed at open (`recover_hot`).
    pub(crate) fn trash_hot(&self, ino: u64) -> Option<PathBuf> {
        let to = self.root.join("hot").join(format!("{ino}{TRASH_MARK}{}", self.trash_seq.fetch_add(1, SeqCst)));
        std::fs::rename(self.hot_path(ino), &to).ok().map(|_| to)
    }

    pub(crate) fn hot_state(&self, ino: u64) -> Arc<HotState> {
        let mut m = self.hot[(ino % self.hot.len() as u64) as usize].lock().unwrap();
        m.entry(ino).or_insert_with(|| Arc::new(HotState::new(self.now_ms()))).clone()
    }

    /// The in-memory state of a hot/copy-on-write inode, without creating one.
    pub(crate) fn hot_state_if_present(&self, ino: u64) -> Option<Arc<HotState>> {
        self.hot[(ino % self.hot.len() as u64) as usize].lock().unwrap().get(&ino).cloned()
    }

    /// `st` is still THE state of `ino` (not dropped by `forget_hot` and replaced since): every
    /// write since `st` was created was noted in it. Checked by publishes under the seal gate.
    pub(crate) fn hot_state_is(&self, ino: u64, st: &Arc<HotState>) -> bool {
        self.hot[(ino % self.hot.len() as u64) as usize].lock().unwrap().get(&ino).is_some_and(|x| Arc::ptr_eq(x, st))
    }

    pub(crate) fn forget_hot(&self, ino: u64) {
        // (Unlink of a file in the staging ring: its record is logged, the staged bytes go.)
        self.ring_drop(ino);
        let st = self.hot[(ino % self.hot.len() as u64) as usize].lock().unwrap().remove(&ino);
        self.hot_fds.remove(&ino);
        if st.is_some_and(|st| st.stream.try_lock().map(|s| s.is_some()).unwrap_or(true)) {
            // A streamed file went away (unlink, truncate to sealed): let the sealer drop it.
            self.signal_work();
        }
    }

    /// Records a data change of [lo, hi) (a write, or the range a truncate cut or grew), AFTER
    /// the data reached the hot file: write generation (seal validation), low-water mark
    /// (streaming ingest, see stream.rs for the race argument), quiescence clock, and a sealer
    /// wake-up once per stream window of growth of a file large enough to stream.
    pub(crate) fn note_write(&self, ino: u64, lo: u64, hi: u64) {
        let st = self.hot_state(ino);
        let base = st.stream_base.load(SeqCst);
        if hi > base {
            st.low_water.fetch_min(lo.max(base), SeqCst);
        }
        st.generation.fetch_add(1, SeqCst);
        st.dirty.store(true, SeqCst);
        st.last_write_ms.store(self.now_ms(), SeqCst);
        if hi >= st.wake_at.load(Relaxed) {
            st.wake_at.store(hi + stream::STREAM_WAKE, Relaxed);
            if hi >= self.stream_min_bytes.load(Relaxed) {
                self.signal_work();
            }
        }
    }

    /// One mutation: `f` runs inside a write transaction; on success the transaction is
    /// committed (non-durably), `op` is appended to the intent log, and the recorded cache
    /// changes are applied atomically with respect to readers (`cache_put`).
    fn mutate<R>(&self, op: Option<&Op>, f: impl FnOnce(&mut T, &mut Changes) -> Result<R>) -> Result<R> {
        self.mutate_tx(op, |tx, ch| f(&mut T::open(tx)?, ch))
    }

    /// `mutate` for a closure that opens only the tables it needs (opening all of them costs
    /// more than a small transaction's own work — see `write_meta_impl`).
    fn mutate_tx<R>(&self, op: Option<&Op>, f: impl FnOnce(&redb::WriteTransaction, &mut Changes) -> Result<R>) -> Result<R> {
        // A transaction that failed on I/O leaves redb refusing every later one (space.rs).
        self.mutate_tx_inner(op, f).inspect_err(|e| self.space.note_error(e))
    }

    fn mutate_tx_inner<R>(&self, op: Option<&Op>, f: impl FnOnce(&redb::WriteTransaction, &mut Changes) -> Result<R>) -> Result<R> {
        let mut ch = Changes::default();
        let r;
        let seq;
        let prof = mutprof::on();
        let t0 = prof.then(std::time::Instant::now);
        {
            let _w = self.j.wlock.lock().unwrap();
            seq = self.j.next_seq();
            let mut tx = self.j.db.begin_write()?;
            tx.set_durability(Durability::None)?;
            let t1 = prof.then(std::time::Instant::now);
            {
                r = f(&tx, &mut ch)?;
                // Inode numbers are never reused: the allocator's high-water mark is committed
                // together with the first inode that uses it — a block ahead, so that only one
                // create in `INO_BLOCK` pays for it (numbers a crash skips are simply unused).
                let next = self.next_ino.load(SeqCst);
                if self.next_ino_persisted.load(SeqCst) < next {
                    tx.open_table(SUPER)?.insert("next_inode", next + INO_BLOCK)?;
                    self.next_ino_persisted.store(next + INO_BLOCK, SeqCst);
                }
            }
            let t2 = prof.then(std::time::Instant::now);
            tx.commit()?;
            let t3 = prof.then(std::time::Instant::now);
            self.j.statfs.apply(ch.delta_logical, ch.delta_inodes);
            self.j.note_applied(seq, op)?;
            if let (Some(t0), Some(t1), Some(t2), Some(t3)) = (t0, t1, t2, t3) {
                mutprof::add(t1 - t0, t2 - t1, t3 - t2, t3.elapsed());
            }
            self.bump_epoch_and(|| {
                if ch.ns_changed {
                    self.ns_epoch.fetch_add(1, SeqCst);
                }
                for (ino, i) in ch.inodes.drain(..) {
                    match i {
                        Some(i) => self.inode_cache.insert(ino, i),
                        None => { self.inode_cache.remove(&ino); }
                    }
                }
                for (key, child) in ch.dentries.drain(..) {
                    match child {
                        Some(c) => {
                            self.neg_dentry_cache.remove(&DentryRef(key.0, &fold_name(&key.1)));
                            self.dentry_cache.insert(DentryKey(key.0, key.1), c);
                        }
                        None => {
                            self.dentry_cache.remove(&DentryRef(key.0, &key.1));
                        }
                    }
                }
                for (ino, name, entry) in ch.xattrs.drain(..) {
                    match entry {
                        Some(v) => self.xattr_cache.insert(XattrKey(ino, name), v),
                        None => { self.xattr_cache.remove(&XattrRef(ino, &name)); }
                    }
                }
                for ino in ch.xattr_lists.drain(..) {
                    self.xattr_list_cache.remove(&ino);
                }
                for (ino, size, overlay) in ch.overlays.drain(..) {
                    if let Some(old) = self.layout_cache.get(&ino) {
                        if !old.hot && old.inline.is_none() {
                            let l = Layout { size, inline: None, extents: old.extents.clone(), hot: false, overlay, raw_extents: old.raw_extents };
                            self.layout_cache.insert(ino, Arc::new(l));
                        } else {
                            self.layout_cache.remove(&ino);
                        }
                    }
                }
                for (ino, size) in ch.tail_extends.drain(..) {
                    if let Some(old) = self.layout_cache.get(&ino) {
                        match old.overlay.last() {
                            Some(&(s, len)) if !old.hot && old.inline.is_none() && s + len == old.size && size >= old.size => {
                                let mut overlay = old.overlay.clone();
                                overlay.last_mut().unwrap().1 = size - s;
                                let l = Layout { size, inline: None, extents: old.extents.clone(), hot: false, overlay, raw_extents: old.raw_extents };
                                self.layout_cache.insert(ino, Arc::new(l));
                            }
                            _ => {
                                self.layout_cache.remove(&ino);
                            }
                        }
                    }
                }
                for ino in ch.layouts.drain(..) {
                    self.layout_cache.remove(&ino);
                }
            });
            if !ch.dropped_inodes.is_empty() {
                let mut ra = self.readahead.lock().unwrap();
                for ino in ch.dropped_inodes.drain(..) {
                    ra.remove(&ino);
                }
            }
            self.invalidate_stats();
            for ino in ch.deletes.drain(..) {
                self.forget_hot(ino);
                self.j.defer_delete(seq, ino, self.hot_path(ino));
            }
        }
        self.run_deferred_deletes();
        Ok(r)
    }

    pub(crate) fn run_deferred_deletes(&self) {
        let _d = self.delete_lock.lock().unwrap();
        self.apply_deferred_deletes(self.j.take_ready());
    }

    /// Deletes hot files whose removal is durable, unless the inode became hot again meanwhile
    /// (re-materialized after a seal): the file is then live and must stay.
    ///
    /// Never waits for a stripe. Lock order elsewhere is stripe → `delete_lock`: every
    /// `mutate` ends in `run_deferred_deletes`, also when the caller holds a stripe
    /// (`ensure_hot_locked` → `make_hot_impl`: a truncate or write of a sealed file). Waiting here
    /// for the stripe of a pending deletion that hashes to the same stripe — while
    /// `run_deferred_deletes` holds `delete_lock` — deadlocked the committer, that writer and every
    /// later mutation (seen 29 Sep: ftruncate of a sealed file right after 1 150 unlinks). A
    /// busy stripe only delays the deletion: it goes back to the queue (already durable, so it
    /// is ready at the next pass; an unreferenced hot file is harmless meanwhile, and one left by
    /// a crash is removed by `recover_hot`).
    pub(crate) fn apply_deferred_deletes(&self, ready: Vec<(u64, PathBuf)>) {
        for (ino, path) in ready {
            let _s = match self.stripe(ino).try_lock() {
                Ok(g) => g,
                Err(std::sync::TryLockError::WouldBlock) => {
                    self.j.defer_delete(0, ino, path);
                    continue;
                }
                Err(std::sync::TryLockError::Poisoned(e)) => panic!("stripe lock poisoned: {e}"),
            };
            let live = self.stat(ino).map(|i| i.hot || i.cow).unwrap_or(false);
            if !live {
                self.hot_unlinks.fetch_add(1, SeqCst);
                self.hot_fds.remove(&ino);
                let _ = std::fs::remove_file(&path);
            }
        }
    }

    /// At open: register every hot inode and remove orphan hot files (left by a crash that
    /// reverted the metadata to before their creation, or by an interrupted deletion).
    ///
    /// After an unclean shutdown (`unclean`) the size of every hot inode is also reconciled with
    /// its hot file: a kernel panic or power loss can persist a size change (log record) without
    /// the data write it describes, or the other way round. The hot file wins — reads never see
    /// a size that the data does not back.
    pub(crate) fn recover_hot(&self, unclean: bool) -> Result<()> {
        let mut live = HashSet::new();
        let mut fix = vec![];
        {
            let tx = self.j.db.begin_read()?;
            let hot = tx.open_table(HOT)?;
            let inodes = tx.open_table(INODES)?;
            for r in hot.iter()? {
                let (k, _) = r?;
                let ino = k.value();
                let Some(i) = inodes.get(ino)?.map(|v| Inode::decode(v.value())).transpose()? else { continue };
                if !i.hot && !i.cow {
                    continue;
                }
                live.insert(ino);
                self.hot_state(ino);
                // (A copy-on-write overlay is sparse by design; the inode's size is authoritative.)
                if unclean && i.hot {
                    let len = match std::fs::metadata(self.hot_path(ino)) {
                        Ok(md) => md.len(),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
                        Err(e) => return Err(e.into()),
                    };
                    if len != i.size {
                        fix.push((ino, i.size, len));
                    }
                }
            }
        }
        for (ino, was, len) in &fix {
            eprintln!("kraken: recovery: hot inode {ino} size {was} → {len} (length of its hot file)");
            self.setattr_impl(*ino, SetAttr { size: Some(*len), ..Default::default() }, now_ns())?;
        }
        let (mut orphans, mut trash) = (0, 0);
        for e in std::fs::read_dir(self.root.join("hot"))? {
            let e = e?;
            let name = e.file_name();
            let name = name.to_str();
            match name.and_then(|s| s.parse::<u64>().ok()) {
                Some(ino) if live.contains(&ino) => {}
                _ => {
                    // A sealed file's hot file renamed aside whose unlink the crash cut short
                    // (`trash_hot`), or an orphan: nothing references either.
                    if name.is_some_and(|s| s.contains(TRASH_MARK)) { trash += 1 } else { orphans += 1 }
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        if orphans + trash > 0 {
            eprintln!("kraken: removed {orphans} orphan hot file(s) and {trash} left to be deleted in {}", self.root.display());
        }
        Ok(())
    }

    fn fresh(&self, kind: Kind, mode: u32, parent: u64, now: i64) -> Inode {
        let fmt = match kind { Kind::File => libc::S_IFREG, Kind::Dir => libc::S_IFDIR, Kind::Symlink => libc::S_IFLNK } as u32;
        Inode {
            kind,
            mode: fmt | (mode & 0o7777),
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
            nlink: if kind == Kind::Dir { 2 } else { 1 },
            flags: 0,
            size: 0,
            mtime_ns: now,
            ctime_ns: now,
            btime_ns: now,
            parent,
            hot: kind == Kind::File,
            cow: false,
            media: false,
            atime_ns: now,
        }
    }

    // ------------------------------------------------------------------ namespace

    /// Creates an empty (hot) regular file. `exclusive` fails with `Exists` if the name is
    /// taken; otherwise an existing regular file is returned as is (`O_CREAT` semantics).
    pub fn create_file(&self, parent: u64, name: &[u8], mode: u32, exclusive: bool) -> Result<(u64, Inode)> {
        check_name(name)?;
        if !exclusive {
            // Fast path: avoid allocating an inode or committing an empty Op::Create transaction
            // when opening an already-existing file with O_CREAT.
            if let Some(existing) = self.lookup_child(parent, name)? {
                match self.stat(existing) {
                    Ok(i) if i.kind == Kind::Dir => return Err(FsError::IsDir.into()),
                    Ok(i) => return Ok((existing, i)),
                    Err(e) if FsError::of(&e) == Some(FsError::NotFound) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        self.space.check_meta()?;
        self.create_impl(parent, name, mode, exclusive, self.alloc_inos(1), now_ns())
    }

    fn create_impl(&self, parent: u64, name: &[u8], mode: u32, exclusive: bool, ino: u64, now: i64) -> Result<(u64, Inode)> {
        let op = Op::Create { parent, name: name.to_vec(), mode, exclusive, ino, now };
        self.mutate(Some(&op), |t, ch| {
            t.dir(parent)?;
            if let Some((_, existing)) = t.resolve(parent, name)? {
                if exclusive {
                    return Err(FsError::Exists.into());
                }
                let i = t.inode(existing)?;
                if i.kind == Kind::Dir {
                    return Err(FsError::IsDir.into());
                }
                return Ok((existing, i));
            }
            let i = self.fresh(Kind::File, mode, parent, now);
            t.put(ino, &i)?;
            t.hot()?.insert(ino, 0u64)?;
            t.add_dirent(parent, name, ino)?;
            t.touch_dir(parent, now, ch)?;
            ch.inode(ino, &i);
            ch.dentry(parent, name, Some(ino));
            ch.delta_inodes += 1;
            Ok((ino, i))
        })
        .inspect(|(i, _)| {
            if *i == ino {
                self.hot_state(ino);
            }
        })
    }

    /// NFS EXCLUSIVE create: idempotent on retransmission (same verifier → same inode).
    pub fn create_exclusive(&self, parent: u64, name: &[u8], verifier: u64) -> Result<(u64, Inode)> {
        let key = (parent, name.to_vec());
        if let Some(&(v, ino)) = self.excl_verfs.lock().unwrap().get(&key) {
            if v == verifier {
                if let Ok(i) = self.stat(ino) {
                    return Ok((ino, i));
                }
            }
        }
        let r = self.create_file(parent, name, 0o644, true)?;
        let mut m = self.excl_verfs.lock().unwrap();
        if m.len() > 4096 {
            m.clear();
        }
        m.insert(key, (verifier, r.0));
        Ok(r)
    }

    pub fn mkdir(&self, parent: u64, name: &[u8], mode: u32) -> Result<(u64, Inode)> {
        check_name(name)?;
        self.space.check_meta()?;
        self.mkdir_impl(parent, name, mode, self.alloc_inos(1), now_ns())
    }

    fn mkdir_impl(&self, parent: u64, name: &[u8], mode: u32, ino: u64, now: i64) -> Result<(u64, Inode)> {
        let op = Op::Mkdir { parent, name: name.to_vec(), mode, ino, now };
        self.mutate(Some(&op), |t, ch| {
            t.dir(parent)?;
            if t.resolve(parent, name)?.is_some() {
                return Err(FsError::Exists.into());
            }
            let i = self.fresh(Kind::Dir, mode, parent, now);
            t.put(ino, &i)?;
            t.add_dirent(parent, name, ino)?;
            t.touch_dir(parent, now, ch)?;
            ch.inode(ino, &i);
            ch.dentry(parent, name, Some(ino));
            ch.delta_inodes += 1;
            Ok((ino, i))
        })
    }

    pub fn symlink(&self, parent: u64, name: &[u8], target: &[u8], mode: u32) -> Result<(u64, Inode)> {
        check_name(name)?;
        self.space.check_meta()?;
        if target.is_empty() || target.len() > 4096 {
            return Err(FsError::Invalid.into());
        }
        self.symlink_impl(parent, name, target, mode, self.alloc_inos(1), now_ns())
    }

    fn symlink_impl(&self, parent: u64, name: &[u8], target: &[u8], mode: u32, ino: u64, now: i64) -> Result<(u64, Inode)> {
        let op = Op::Symlink { parent, name: name.to_vec(), target: target.to_vec(), mode, ino, now };
        self.mutate(Some(&op), |t, ch| {
            t.dir(parent)?;
            if t.resolve(parent, name)?.is_some() {
                return Err(FsError::Exists.into());
            }
            let mut i = self.fresh(Kind::Symlink, mode, parent, now);
            i.size = target.len() as u64;
            t.put(ino, &i)?;
            let mut v = vec![0u8, 0u8];
            v.extend_from_slice(target);
            t.inline()?.insert(ino, &v[..])?;
            t.add_dirent(parent, name, ino)?;
            t.touch_dir(parent, now, ch)?;
            ch.inode(ino, &i);
            ch.dentry(parent, name, Some(ino));
            ch.delta_inodes += 1;
            Ok((ino, i))
        })
    }

    /// Hard link: `parent/name` → existing non-directory inode.
    pub fn link(&self, ino: u64, parent: u64, name: &[u8]) -> Result<Inode> {
        check_name(name)?;
        self.space.check_meta()?;
        self.link_impl(ino, parent, name, now_ns())
    }

    fn link_impl(&self, ino: u64, parent: u64, name: &[u8], now: i64) -> Result<Inode> {
        let op = Op::Link { ino, parent, name: name.to_vec(), now };
        self.mutate(Some(&op), |t, ch| {
            t.dir(parent)?;
            let mut i = t.inode(ino)?;
            if i.kind == Kind::Dir {
                return Err(FsError::IsDir.into());
            }
            if t.resolve(parent, name)?.is_some() {
                return Err(FsError::Exists.into());
            }
            i.nlink += 1;
            i.ctime_ns = now;
            t.put(ino, &i)?;
            t.add_dirent(parent, name, ino)?;
            t.touch_dir(parent, now, ch)?;
            ch.inode(ino, &i);
            ch.dentry(parent, name, Some(ino));
            Ok(i)
        })
    }

    /// Removes a non-directory entry; the inode (and its data references) go with the last link.
    pub fn unlink(&self, parent: u64, name: &[u8]) -> Result<()> {
        self.unlink_impl(parent, name, now_ns())
    }

    fn unlink_impl(&self, parent: u64, name: &[u8], now: i64) -> Result<()> {
        let op = Op::Unlink { parent, name: name.to_vec(), now };
        self.mutate(Some(&op), |t, ch| {
            t.dir(parent)?;
            let (name, ino) = t.resolve(parent, name)?.ok_or(FsError::NotFound)?;
            let name = &name[..];
            let mut i = t.inode(ino)?;
            if i.kind == Kind::Dir {
                return Err(FsError::IsDir.into());
            }
            t.remove_dirent(parent, name)?;
            ch.dentry(parent, name, None);
            if i.nlink <= 1 {
                if t.drop_inode(ino, ch)? {
                    ch.deletes.push(ino);
                }
                ch.drop_inode(ino);
                ch.delta_inodes -= 1;
                if i.kind == Kind::File {
                    ch.delta_logical -= i.size as i64;
                }
            } else {
                i.nlink -= 1;
                i.ctime_ns = now;
                t.put(ino, &i)?;
                ch.inode(ino, &i);
            }
            t.touch_dir(parent, now, ch)
        })
    }

    pub fn rmdir(&self, parent: u64, name: &[u8]) -> Result<()> {
        self.rmdir_impl(parent, name, now_ns())
    }

    fn rmdir_impl(&self, parent: u64, name: &[u8], now: i64) -> Result<()> {
        let op = Op::Rmdir { parent, name: name.to_vec(), now };
        self.mutate(Some(&op), |t, ch| {
            t.dir(parent)?;
            let (name, ino) = t.resolve(parent, name)?.ok_or(FsError::NotFound)?;
            let name = &name[..];
            let i = t.inode(ino)?;
            if i.kind != Kind::Dir {
                return Err(FsError::NotDir.into());
            }
            // Only AppleDouble companions left (hidden from listings, so `rm -r` cannot
            // see them): they go with the directory, as the files they described did.
            t.clear_hidden_appledouble(ino, now, ch)?;
            t.remove_dirent(parent, name)?;
            let xnames = t.drop_xattrs(ino)?;
            ch.xattr_drop_names(ino, xnames);
            t.inodes()?.remove(ino)?;
            ch.dentry(parent, name, None);
            ch.drop_inode(ino);
            ch.delta_inodes -= 1;
            t.touch_dir(parent, now, ch)
        })
    }

    /// Generic remove (file or empty directory).
    pub fn remove(&self, parent: u64, name: &[u8]) -> Result<()> {
        match self.lookup_child(parent, name)? {
            None => Err(FsError::NotFound.into()),
            Some(ino) => {
                if self.stat(ino)?.kind == Kind::Dir { self.rmdir(parent, name) } else { self.unlink(parent, name) }
            }
        }
    }

    /// POSIX rename: replaces an existing destination (a directory only by an empty directory),
    /// moves across directories, refuses to move a directory into itself.
    pub fn rename(&self, from_dir: u64, from_name: &[u8], to_dir: u64, to_name: &[u8]) -> Result<()> {
        self.rename_moved(from_dir, from_name, to_dir, to_name).map(|_| ())
    }

    /// `rename`, telling whether the source entry left `from_dir` (decided in the transaction):
    /// `Some(inode)` of the moved entry, or `None` when the rename was a no-op (the destination
    /// already names the same inode: POSIX leaves both names) or changed only the spelling of the
    /// entry itself ("foo" → "Foo" in one directory). The krakenfs kext relies on this to forget
    /// a name exactly (kfs "complete directories").
    pub fn rename_moved(&self, from_dir: u64, from_name: &[u8], to_dir: u64, to_name: &[u8]) -> Result<Option<u64>> {
        check_name(to_name)?;
        self.rename_impl(from_dir, from_name, to_dir, to_name, now_ns(), false)
    }

    /// renamex_np(RENAME_EXCL): `rename` that fails with `Exists` if the destination name is
    /// taken — decided inside the transaction, so it cannot race a creation of that name. Only
    /// a change of spelling of the entry itself ("foo" → "Foo") is allowed onto its own name.
    /// Logged as a plain `Rename` (the destination did not exist; replay does the same).
    pub fn rename_excl(&self, from_dir: u64, from_name: &[u8], to_dir: u64, to_name: &[u8]) -> Result<()> {
        self.rename_excl_moved(from_dir, from_name, to_dir, to_name).map(|_| ())
    }

    /// `rename_excl`, telling whether the source entry left (see `rename_moved`).
    pub fn rename_excl_moved(&self, from_dir: u64, from_name: &[u8], to_dir: u64, to_name: &[u8]) -> Result<Option<u64>> {
        check_name(to_name)?;
        self.rename_impl(from_dir, from_name, to_dir, to_name, now_ns(), true)
    }

    /// Returns the moved inode if the source entry left `from_dir` (see `rename_moved`).
    fn rename_impl(&self, from_dir: u64, from_name: &[u8], to_dir: u64, to_name: &[u8], now: i64, excl: bool) -> Result<Option<u64>> {
        let op = Op::Rename { from_dir, from_name: from_name.to_vec(), to_dir, to_name: to_name.to_vec(), now };
        self.mutate(Some(&op), |t, ch| {
            t.dir(from_dir)?;
            t.dir(to_dir)?;
            let (from_name, src) = t.resolve(from_dir, from_name)?.ok_or(FsError::NotFound)?;
            let from_name = &from_name[..];
            let mut si = t.inode(src)?;
            let dst_entry = t.resolve(to_dir, to_name)?;
            if excl && dst_entry.as_ref().is_some_and(|d| !(from_dir == to_dir && d.0 == from_name)) {
                return Err(FsError::Exists.into());
            }
            let dst = dst_entry.as_ref().map(|d| d.1);
            if dst == Some(src) {
                // Same entry: nothing to do, unless only the spelling changes ("foo" → "Foo").
                // Either way the entry (its folded key) stays in from_dir: not "moved".
                if from_dir != to_dir || from_name == to_name || dst_entry.as_ref().is_some_and(|d| d.0 != from_name) {
                    return Ok(None);
                }
                t.remove_dirent(from_dir, from_name)?;
                t.add_dirent(to_dir, to_name, src)?;
                ch.dentry(from_dir, from_name, None);
                ch.dentry(to_dir, to_name, Some(src));
                si.ctime_ns = now;
                t.put(src, &si)?;
                ch.inode(src, &si);
                t.touch_dir(from_dir, now, ch)?;
                return Ok(None);
            }
            if si.kind == Kind::Dir {
                // to_dir must not be src or below it
                let mut d = to_dir;
                while d != ROOT_INO {
                    if d == src {
                        return Err(FsError::Invalid.into());
                    }
                    d = t.inode(d)?.parent;
                    if d == 0 {
                        break;
                    }
                }
            }
            if let Some(dst) = dst {
                let mut di = t.inode(dst)?;
                match (si.kind == Kind::Dir, di.kind == Kind::Dir) {
                    (true, false) => return Err(FsError::NotDir.into()),
                    (false, true) => return Err(FsError::IsDir.into()),
                    (true, true) => {
                        t.clear_hidden_appledouble(dst, now, ch)?;
                        let xnames = t.drop_xattrs(dst)?;
                        ch.xattr_drop_names(dst, xnames);
                        t.inodes()?.remove(dst)?;
                        ch.drop_inode(dst);
                        ch.delta_inodes -= 1;
                    }
                    (false, false) => {
                        if di.nlink <= 1 {
                            if t.drop_inode(dst, ch)? {
                                ch.deletes.push(dst);
                            }
                            ch.drop_inode(dst);
                            ch.delta_inodes -= 1;
                            if di.kind == Kind::File {
                                ch.delta_logical -= di.size as i64;
                            }
                        } else {
                            di.nlink -= 1;
                            di.ctime_ns = now;
                            t.put(dst, &di)?;
                            ch.inode(dst, &di);
                        }
                    }
                }
            }
            if let Some((dst_name, _)) = &dst_entry {
                // The replaced entry, whatever its spelling.
                t.remove_dirent(to_dir, dst_name)?;
                ch.dentry(to_dir, dst_name, None);
            }
            t.remove_dirent(from_dir, from_name)?;
            t.add_dirent(to_dir, to_name, src)?;
            ch.dentry(from_dir, from_name, None);
            ch.dentry(to_dir, to_name, Some(src));
            si.ctime_ns = now;
            si.parent = to_dir;
            t.put(src, &si)?;
            ch.inode(src, &si);
            t.touch_dir(from_dir, now, ch)?;
            if to_dir != from_dir {
                t.touch_dir(to_dir, now, ch)?;
            }
            // The source entry is gone. (Same directory, names folding alike but a different
            // entry than the source cannot be: one entry per folded key and directory.)
            Ok(Some(src))
        })
    }

    /// renamex_np(RENAME_SWAP): the two entries exchange the inodes they name, atomically (the
    /// names and their spellings stay). Both must exist; neither may be a directory that would
    /// end up inside itself. Names of one inode: nothing changes.
    pub fn rename_swap(&self, a_dir: u64, a_name: &[u8], b_dir: u64, b_name: &[u8]) -> Result<()> {
        self.swap_impl(a_dir, a_name, b_dir, b_name, now_ns())
    }

    fn swap_impl(&self, a_dir: u64, a_name: &[u8], b_dir: u64, b_name: &[u8], now: i64) -> Result<()> {
        let op = Op::Swap { a_dir, a_name: a_name.to_vec(), b_dir, b_name: b_name.to_vec(), now };
        self.mutate(Some(&op), |t, ch| {
            t.dir(a_dir)?;
            t.dir(b_dir)?;
            let (an, a) = t.resolve(a_dir, a_name)?.ok_or(FsError::NotFound)?;
            let (bn, b) = t.resolve(b_dir, b_name)?.ok_or(FsError::NotFound)?;
            if a == b {
                return Ok(());
            }
            let (mut ai, mut bi) = (t.inode(a)?, t.inode(b)?);
            // A directory moving into `into` must not be `into` or above it.
            for (moving, is_dir, into) in [(a, ai.kind == Kind::Dir, b_dir), (b, bi.kind == Kind::Dir, a_dir)] {
                if !is_dir {
                    continue;
                }
                let mut d = into;
                while d != ROOT_INO && d != 0 {
                    if d == moving {
                        return Err(FsError::Invalid.into());
                    }
                    d = t.inode(d)?.parent;
                }
            }
            t.dirents()?.insert((a_dir, &an[..]), b)?;
            t.dirents()?.insert((b_dir, &bn[..]), a)?;
            ch.dentry(a_dir, &an, Some(b));
            ch.dentry(b_dir, &bn, Some(a));
            ai.parent = b_dir;
            ai.ctime_ns = now;
            bi.parent = a_dir;
            bi.ctime_ns = now;
            t.put(a, &ai)?;
            t.put(b, &bi)?;
            ch.inode(a, &ai);
            ch.inode(b, &bi);
            t.touch_dir(a_dir, now, ch)?;
            if b_dir != a_dir {
                t.touch_dir(b_dir, now, ch)?;
            }
            Ok(())
        })
    }

    /// clonefile(2) of a file or symlink: `parent/name` becomes a new inode sharing `src`'s data
    /// (its chunks gain a reference; nothing is copied or written but metadata) with a copy of
    /// its extended attributes; see `Op::Clone`. A source whose data is not all in chunks yet
    /// (hot, or sealed with a copy-on-write overlay) gives `CloneOutcome::NeedsCopy`: the caller
    /// copies the data instead. A directory: `IsDir` (the caller clones its entries one by one).
    pub fn clone_file(&self, src: u64, parent: u64, name: &[u8], attr: CloneAttr) -> Result<CloneOutcome> {
        check_name(name)?;
        self.space.check_meta()?;
        let i = self.stat(src)?;
        if i.kind == Kind::Dir {
            return Err(FsError::IsDir.into());
        }
        if i.hot || i.cow {
            return Ok(CloneOutcome::NeedsCopy);
        }
        match self.clone_impl(src, parent, name, self.alloc_inos(1), attr, now_ns()) {
            Ok(r) => Ok(CloneOutcome::Cloned(r.0, r.1)),
            Err(e) if e.chain().any(|c| c.downcast_ref::<NeedsCopy>().is_some()) => Ok(CloneOutcome::NeedsCopy),
            Err(e) => Err(e),
        }
    }

    fn clone_impl(&self, src: u64, parent: u64, name: &[u8], ino: u64, attr: CloneAttr, now: i64) -> Result<(u64, Inode)> {
        let op = Op::Clone { src, parent, name: name.to_vec(), ino, attr, now };
        self.mutate(Some(&op), |t, ch| {
            t.dir(parent)?;
            if t.resolve(parent, name)?.is_some() {
                return Err(FsError::Exists.into());
            }
            let si = t.inode(src)?;
            if si.kind == Kind::Dir {
                return Err(FsError::IsDir.into());
            }
            if si.hot || si.cow {
                // Became hot since the caller looked (a write): nothing changed, not logged.
                return Err(NeedsCopy.into());
            }
            let fresh = self.fresh(si.kind, 0, parent, now);
            let i = Inode {
                mode: (si.mode & libc::S_IFMT as u32) | (attr.mode.unwrap_or(si.mode) & 0o7777),
                uid: attr.uid.unwrap_or(fresh.uid),
                gid: attr.gid.unwrap_or(fresh.gid),
                flags: attr.flags.unwrap_or(si.flags),
                nlink: 1,
                parent,
                ctime_ns: now,
                hot: false,
                cow: false,
                ..si
            };
            t.put(ino, &i)?;
            let inline = t.inline()?.get(src)?.map(|v| v.value().to_vec());
            if let Some(v) = inline {
                t.inline()?.insert(ino, &v[..])?;
            }
            let mut extents = vec![];
            for r in t.extents()?.range((src, 0)..=(src, u64::MAX))? {
                let (k, v) = r?;
                extents.push((k.value().1, *v.value()));
            }
            for (off, e) in &extents {
                t.addref(&decode_extent(e).0)?;
                t.extents()?.insert((ino, *off), e)?;
            }
            let mut xattrs = vec![];
            for r in t.xattrs()?.range((src, "")..(src + 1, ""))? {
                let (k, v) = r?;
                xattrs.push((k.value().1.to_string(), v.value().to_vec()));
            }
            for (k, v) in &xattrs {
                t.xattrs()?.insert((ino, k.as_str()), &v[..])?;
            }
            if si.media {
                let mut media = t.tx.open_table(MEDIA)?;
                let row = media.get(src)?.map(|v| v.value().to_vec());
                match row {
                    Some(row) => { media.insert(ino, &row[..])?; }
                    None => bail!("inode {src} is marked JPEG XL but has no media record"),
                }
            }
            t.add_dirent(parent, name, ino)?;
            t.touch_dir(parent, now, ch)?;
            ch.inode(ino, &i);
            ch.dentry(parent, name, Some(ino));
            ch.delta_inodes += 1;
            if i.kind == Kind::File {
                ch.delta_logical += i.size as i64;
            }
            Ok((ino, i))
        })
    }

    pub fn set_xattr(&self, ino: u64, name: &str, value: &[u8]) -> Result<()> {
        if name.is_empty() || name.len() > NAME_MAX {
            return Err(FsError::Invalid.into());
        }
        self.space.check_meta()?;
        self.set_xattr_impl(ino, name, value, now_ns())
    }

    fn set_xattr_impl(&self, ino: u64, name: &str, value: &[u8], now: i64) -> Result<()> {
        let op = Op::SetXattr { ino, name: name.to_string(), value: value.to_vec(), now };
        self.mutate(Some(&op), |t, ch| {
            let mut i = t.inode(ino)?;
            t.xattrs()?.insert((ino, name), value)?;
            i.ctime_ns = now;
            t.put(ino, &i)?;
            ch.inode(ino, &i);
            ch.xattr_set(ino, name, value);
            Ok(())
        })
    }

    pub fn remove_xattr(&self, ino: u64, name: &str) -> Result<()> {
        self.remove_xattr_impl(ino, name, now_ns())
    }

    fn remove_xattr_impl(&self, ino: u64, name: &str, now: i64) -> Result<()> {
        let op = Op::RemoveXattr { ino, name: name.to_string(), now };
        self.mutate(Some(&op), |t, ch| {
            let mut i = t.inode(ino)?;
            if t.xattrs()?.remove((ino, name))?.is_none() {
                return Err(FsError::NoAttr.into());
            }
            i.ctime_ns = now;
            t.put(ino, &i)?;
            ch.inode(ino, &i);
            ch.xattr_remove(ino, name);
            Ok(())
        })
    }

    /// AppleDouble absorption, one companion (see appledouble.rs, `Op::Absorb`): every one of
    /// `xattrs` that `target` does not have yet is set on it, and `parent/name` (inode `ad`) is
    /// removed, in one transaction. No timestamp changes (the attributes were `target`'s all
    /// along; `._name` was never listed). `expect`: `ad`'s record as the caller read it before
    /// its data — anything else, or `name` / the companion no longer where they were, fails with
    /// `Raced` and changes nothing. Returns the number of attributes set.
    pub(crate) fn absorb_impl(&self, parent: u64, name: &[u8], ad: u64, target: u64, xattrs: &[(String, Vec<u8>)], expect: Option<&Inode>, now: i64) -> Result<u64> {
        let op = Op::Absorb { parent, name: name.to_vec(), ad, target, xattrs: xattrs.to_vec(), now };
        self.mutate(Some(&op), |t, ch| {
            let companion = name.strip_prefix(b"._").ok_or(FsError::Invalid)?;
            if t.child(parent, name)? != Some(ad) || t.resolve(parent, companion)?.map(|c| c.1) != Some(target) {
                return Err(Raced.into());
            }
            let mut i = t.inode(ad)?;
            if i.kind != Kind::File || expect.is_some_and(|e| *e != i) {
                return Err(Raced.into());
            }
            t.inode(target)?;
            // The companion's value wins: a `._name` file only appears after the disk was
            // served over NFS, whose client cannot see native attributes, so it is newer.
            let mut added = 0;
            for (k, v) in xattrs {
                let same = t.xattrs()?.get((target, k.as_str()))?.is_some_and(|old| old.value() == &v[..]);
                if !same {
                    t.xattrs()?.insert((target, k.as_str()), &v[..])?;
                    ch.xattr_set(target, k, v);
                    added += 1;
                }
            }
            t.remove_dirent(parent, name)?;
            ch.dentry(parent, name, None);
            if i.nlink <= 1 {
                if t.drop_inode(ad, ch)? {
                    ch.deletes.push(ad);
                }
                ch.drop_inode(ad);
                ch.delta_inodes -= 1;
                if i.kind == Kind::File {
                    ch.delta_logical -= i.size as i64;
                }
            } else {
                i.nlink -= 1;
                i.ctime_ns = now;
                t.put(ad, &i)?;
                ch.inode(ad, &i);
            }
            Ok(added)
        })
    }

    // ------------------------------------------------------------------ hot tier

    /// Open (cached) read/write handle to a hot file, created on first use. Only called for
    /// inodes known to be hot by the caller.
    pub(crate) fn hot_fd(&self, ino: u64) -> Result<Arc<File>> {
        if let Some(f) = self.hot_fds.get(&ino) {
            return Ok(f);
        }
        let f = Arc::new(OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).open(self.hot_path(ino))?);
        self.hot_fds.insert(ino, f.clone());
        Ok(f)
    }

    /// Makes a sealed regular file hot by materializing its first `keep` bytes into the hot
    /// file (whole file for a write; only the surviving prefix for a truncate), then in one
    /// transaction: hot flag on, extents/inline/overlay dropped, chunk refcounts decremented.
    /// A copy-on-write file keeps its overlay (the same file): only its sealed extents are
    /// copied in around the overlay ranges. Used for files below `COW_MIN`.
    fn ensure_hot(&self, ino: u64, keep: u64) -> Result<Inode> {
        let i = self.stat(ino)?;
        if i.kind != Kind::File {
            return Err(FsError::IsDir.into());
        }
        if i.hot {
            return Ok(i);
        }
        let _s = self.stripe(ino).lock().unwrap();
        self.ensure_hot_locked(ino, keep)
    }

    /// `ensure_hot` with the inode's stripe held by the caller. A copy-on-write file is always
    /// materialized whole (`keep` is ignored: its overlay bytes may not be destroyed before the
    /// transaction is recoverable).
    pub(crate) fn ensure_hot_locked(&self, ino: u64, keep: u64) -> Result<Inode> {
        let i = self.stat(ino)?;
        if i.hot {
            return Ok(i);
        }
        // Its extents are JPEG XL, not its bytes: writers restore it first (`media_write_gate`).
        ensure!(!i.media, "inode {ino} is stored as JPEG XL and must be restored before a write");
        let path = self.hot_path(ino);
        let copy = if i.cow { i.size } else { i.size.min(keep) };
        if copy == 0 && !i.cow {
            // Do not create an empty hot/<ino> file on disk (e.g. truncate(0) of a sealed file or
            // materializing an empty sealed file): `create_file` does not create one until written,
            // and `ring_attach` / `read_hot` / `seal_batch` / `recover_hot` handle absence cleanly.
            if path.exists() {
                self.j.sync_log(SyncMode::Barrier, false)?;
                self.hot_fds.remove(&ino);
                let _ = std::fs::remove_file(&path);
            }
            let r = self.make_hot_impl(ino, now_ns())?;
            self.hot_state(ino);
            self.backoff_rewrite(ino);
            return Ok(r);
        }
        let f = OpenOptions::new().read(true).write(true).create(true).truncate(!i.cow).mode(0o600).open(&path)?;
        if copy > 0 {
            let copied = self.retry_stale(|| {
                let layout = self.load_layout(ino)?;
                if let Some(data) = &layout.inline {
                    f.write_all_at(&data[..copy as usize], 0)?;
                } else {
                    // 64 MB windows: batched, parallel, verified decode straight into pwrite.
                    const WINDOW: u64 = 64 << 20;
                    let mut from = 0u64;
                    while from < copy {
                        let to = (from + WINDOW).min(copy);
                        let list = layout.slice(from, to);
                        let batch: Vec<(ChunkId, Loc)> = list.iter().map(|c| (c.1, c.2)).collect();
                        let fref = &f;
                        fetch_batch(&self.segs, Some(&*self.pool()), &batch, &|k, data| {
                            let coff = list[k].0;
                            let lo = coff.max(from);
                            let hi = (coff + data.len() as u64).min(to);
                            if lo < hi {
                                fref.write_all_at(&data[(lo - coff) as usize..(hi - coff) as usize], lo)?;
                            }
                            Ok(())
                        })?;
                        from = to;
                    }
                }
                Ok(())
            });
            if let Err(e) = copied {
                if !i.cow {
                    let _ = std::fs::remove_file(&path);
                }
                return Err(e);
            }
        }
        if f.metadata()?.len() != copy {
            // (A copy-on-write overlay may end before `copy` in a hole: the hot file's length
            // must match the size, crash recovery reconciles hot sizes with it.)
            f.set_len(copy)?;
        }
        barrier_fsync(&f);
        let was_cow = i.cow;
        let r = self.make_hot_impl(ino, now_ns());
        match r {
            Ok(i) => {
                self.hot_state(ino);
                self.hot_fds.insert(ino, Arc::new(f));
                if !was_cow {
                    self.backoff_rewrite(ino);
                }
                if was_cow {
                    // Overlay ranges were dropped (copy-on-write → hot): make that recoverable
                    // before a hot-file truncate may destroy former overlay bytes.
                    self.j.sync_log(SyncMode::Barrier, false)?;
                }
                Ok(i)
            }
            Err(e) => {
                if !was_cow {
                    let _ = std::fs::remove_file(&path);
                }
                Err(e)
            }
        }
    }

    /// Prepares `[lo, hi)` of a regular file for a data write: nothing for a hot file, whole
    /// materialization below `COW_MIN`, range copy-on-write above. Returns the current inode.
    fn prepare_write(&self, ino: u64, lo: u64, hi: u64) -> Result<Inode> {
        let i = self.stat(ino)?;
        if i.kind != Kind::File {
            return Err(FsError::IsDir.into());
        }
        if i.hot || lo >= hi {
            return Ok(i);
        }
        if i.size < COW_MIN {
            return self.ensure_hot(ino, u64::MAX);
        }
        self.cow_range(ino, lo, hi)
    }

    /// Range copy-on-write: makes `[lo, hi)` of a sealed file writable in its overlay. The
    /// range is widened to whole extents (and to the current size when extending, so the hole
    /// in between reads as zeros); the touched chunks are decoded into the overlay, the overlay
    /// is F_BARRIERFSYNC'd, then one transaction drops those extents and records the range.
    fn cow_range(&self, ino: u64, lo: u64, hi: u64) -> Result<Inode> {
        let _s = self.stripe(ino).lock().unwrap();
        let i = self.stat(ino)?;
        if i.hot {
            return Ok(i);
        }
        ensure!(!i.media, "inode {ino} is stored as JPEG XL and must be restored before a write");
        // Fast path from the (possibly in-place updated) cached layout: its overlay list is exact.
        let cached = self.layout(ino)?;
        if !cached.hot && hi <= cached.size && cached.overlay_covers(lo, hi) {
            return Ok(i);
        }
        let path = self.hot_path(ino);
        let existed = i.cow || path.exists();
        enum Step {
            Done(Inode),
            Copied(u64, u64),
        }
        // Retried if a segment was compacted away between the view and the fetch.
        let step = self.retry_stale(|| {
            let layout = self.cow_view(ino, lo, hi)?;
            if layout.hot {
                return Ok(Step::Done(self.stat(ino)?));
            }
            if hi <= layout.size && layout.overlay_covers(lo, hi) {
                return Ok(Step::Done(i.clone()));
            }
            let list = layout.slice(lo, hi);
            let (mut a, mut b) = (lo, hi);
            if let Some(first) = list.first() {
                a = a.min(first.0);
            }
            if let Some(last) = list.last() {
                b = b.max(last.0 + last.2.raw_len as u64);
            }
            if hi > layout.size {
                a = a.min(layout.size);
            }
            let f = self.hot_fd(ino)?;
            if hi > layout.size {
                // Bytes past the current size are unreferenced leftovers (a truncate never
                // shrinks the overlay before its metadata is durable); the extension reads zeros.
                clip_overlay_file(&f, layout.size)?;
            }
            if !list.is_empty() {
                let batch: Vec<(ChunkId, Loc)> = list.iter().map(|c| (c.1, c.2)).collect();
                let fref = &f;
                fetch_batch(&self.segs, Some(&*self.pool()), &batch, &|k, data| {
                    fref.write_all_at(data, list[k].0)?;
                    Ok(())
                })?;
                punch_fill_before(&f, &layout, a);
                barrier_fsync(&f);
            }
            Ok(Step::Copied(a, b))
        });
        let (a, b) = match step {
            Ok(Step::Done(i)) => return Ok(i),
            Ok(Step::Copied(a, b)) => (a, b),
            Err(e) => {
                if !existed {
                    self.hot_fds.remove(&ino);
                    let _ = std::fs::remove_file(&path);
                }
                return Err(e);
            }
        };
        match self.cow_range_impl(ino, a, b - a, now_ns()) {
            Ok(r) => {
                if !i.cow {
                    self.backoff_rewrite(ino);
                }
                Ok(r)
            }
            Err(e) => {
                if !existed {
                    self.hot_fds.remove(&ino);
                    let _ = std::fs::remove_file(&path);
                }
                Err(e)
            }
        }
    }

    /// A partial layout straight from the database for a copy-on-write step around [lo, hi): the
    /// extents overlapping it (exact, never stale) and the overlay ranges from `APFS_FILL` before
    /// the widened range up to its end (what `punch_fill_before` must not touch).
    fn cow_view(&self, ino: u64, lo: u64, hi: u64) -> Result<Layout> {
        let tx = self.j.db.begin_read()?;
        let inode = Inode::decode(tx.open_table(INODES)?.get(ino)?.ok_or(FsError::NotFound)?.value())?;
        if inode.hot {
            return Ok(Layout { size: inode.size, inline: None, extents: Arc::new(vec![]), hot: true, overlay: vec![], raw_extents: 0 });
        }
        let ext = tx.open_table(EXTENTS)?;
        let chunks = tx.open_table(CHUNKS)?;
        let mut keys = vec![];
        if let Some(r) = ext.range((ino, 0)..(ino, lo))?.next_back() {
            let (k, v) = r?;
            let (id, len) = decode_extent(v.value());
            if k.value().1 + len as u64 > lo {
                keys.push((k.value().1, id));
            }
        }
        for r in ext.range((ino, lo)..(ino, hi.max(lo)))? {
            let (k, v) = r?;
            keys.push((k.value().1, decode_extent(v.value()).0));
        }
        let mut extents = Vec::with_capacity(keys.len());
        for (off, id) in keys {
            let (loc, _) = decode_chunk(chunks.get(&id)?.context("dangling extent")?.value());
            extents.push((off, id, loc));
        }
        let a = extents.first().map(|e| e.0).unwrap_or(lo).min(lo);
        let b = extents.last().map(|e| e.0 + e.2.raw_len as u64).unwrap_or(hi).max(hi);
        let from = a.min(inode.size).saturating_sub(APFS_FILL);
        let ov = tx.open_table(OVERLAY)?;
        let mut overlay = vec![];
        if let Some(r) = ov.range((ino, 0)..(ino, from))?.next_back() {
            let (k, v) = r?;
            if k.value().1 + v.value() > from {
                overlay.push((k.value().1, v.value()));
            }
        }
        for r in ov.range((ino, from)..(ino, b))? {
            let (k, v) = r?;
            overlay.push((k.value().1, v.value()));
        }
        Ok(Layout { size: inode.size, inline: None, extents: Arc::new(extents), hot: false, overlay, raw_extents: 0 })
    }

    /// The transaction half of range copy-on-write (also replayed from the log).
    fn cow_range_impl(&self, ino: u64, off: u64, len: u64, now: i64) -> Result<Inode> {
        let op = Op::CowRange { ino, off, len, now };
        self.mutate(Some(&op), |t, ch| {
            let mut cur = t.inode(ino)?;
            if cur.hot || cur.kind != Kind::File || t.inline()?.get(ino)?.is_some() {
                return Err(FsError::Invalid.into()); // changed under us; caller retries
            }
            t.drop_extents_in(ino, off, len)?;
            t.overlay_insert(ino, off, len)?;
            let flags = t.hot()?.get(ino)?.map(|v| v.value()).unwrap_or(0);
            t.hot()?.insert(ino, flags | HOT_OVERLAY)?;
            let old_size = cur.size;
            cur.cow = true;
            cur.size = cur.size.max(off + len);
            ch.delta_logical += (cur.size - old_size) as i64;
            cur.mtime_ns = now;
            cur.ctime_ns = now;
            t.put(ino, &cur)?;
            ch.inode(ino, &cur);
            let mut ranges = vec![];
            for r in t.overlay()?.range((ino, 0)..=(ino, u64::MAX))? {
                let (k, v) = r?;
                ranges.push((k.value().1, v.value()));
            }
            ch.overlays.push((ino, cur.size, ranges));
            Ok(cur)
        })
    }

    /// Data half of resizing a large sealed (or copy-on-write) file without materializing it.
    /// Shrink: the prefix of the extent cut by `size` is copied into the overlay (so that
    /// `setattr_impl` can drop the extents from there on). The overlay file itself is NOT
    /// shortened: that would destroy data before the size change is durable; bytes beyond the
    /// size are unreferenced and cleared by the next extension (`clip_overlay_file`) or seal.
    /// Grow: leftovers past the old size are clipped so the new range reads as zeros.
    /// Called with the stripe held, for a sealed (non-hot) file.
    fn cow_truncate_locked(&self, ino: u64, i: &Inode, size: u64) -> Result<()> {
        if size > i.size {
            if i.cow || self.hot_path(ino).exists() {
                clip_overlay_file(&*self.hot_fd(ino)?, i.size)?;
            }
            return Ok(());
        }
        self.retry_stale(|| {
            let layout = self.cow_view(ino, size, size + 1)?;
            if let Some(&(eoff, id, loc)) = layout.slice(size, size + 1).first() {
                if eoff < size {
                    let f = self.hot_fd(ino)?;
                    let data = self.fetch_chunk(&id, loc)?;
                    f.write_all_at(&data[..(size - eoff) as usize], eoff)?;
                    punch_fill_before(&f, &layout, eoff);
                    barrier_fsync(&f);
                }
            }
            Ok(())
        })
    }

    /// Runs `f` again (up to twice) if it failed on a location that vanished — a segment retired
    /// by a concurrent compaction (see compact.rs). `f` must reload its locations each time.
    fn retry_stale<R>(&self, mut f: impl FnMut() -> Result<R>) -> Result<R> {
        let mut attempt = 0;
        loop {
            match f() {
                Err(e) if attempt < 2 && is_stale_loc(&e) => attempt += 1,
                r => return r,
            }
        }
    }

    /// The transaction half of materialization (also replayed from the log).
    fn make_hot_impl(&self, ino: u64, now: i64) -> Result<Inode> {
        let op = Op::MakeHot { ino, now };
        self.mutate(Some(&op), |t, ch| {
            let mut cur = t.inode(ino)?;
            if cur.hot || cur.kind != Kind::File {
                return Err(FsError::Invalid.into()); // changed under us; caller retries
            }
            t.drop_data(ino)?;
            cur.hot = true;
            cur.cow = false;
            cur.ctime_ns = now;
            t.put(ino, &cur)?;
            t.hot()?.insert(ino, 0u64)?;
            ch.inode(ino, &cur);
            ch.layouts.push(ino);
            Ok(cur)
        })
    }

    pub(crate) fn write_meta_impl(&self, ino: u64, end: u64, now: i64) -> Result<Inode> {
        let op = Op::WriteMeta { ino, end, now };
        // One per extending WRITE: only the inode table is opened (measured with 1 MB sequential
        // writes: all eight tables 4.8 GB/s, inodes only EXP GB/s, APFS pwrite 6.3 GB/s).
        self.mutate_tx(Some(&op), |tx, ch| {
            let mut inodes = tx.open_table(INODES)?;
            let mut cur = match inodes.get(ino)? {
                Some(v) => Inode::decode(v.value())?,
                None => return Err(FsError::NotFound.into()),
            };
            if !cur.hot && !(cur.cow && end <= cur.size) {
                return Err(FsError::Invalid.into());
            }
            let old_size = cur.size;
            cur.size = cur.size.max(end);
            if cur.kind == Kind::File {
                ch.delta_logical += (cur.size - old_size) as i64;
            }
            cur.mtime_ns = now;
            cur.ctime_ns = now;
            inodes.insert(ino, &cur.encode()[..])?;
            ch.inode(ino, &cur);
            Ok(cur)
        })
    }

    /// Fast path for a write that extends the streaming tail of a copy-on-write file — the last
    /// overlay range reaches EOF (a streaming checkpoint left `[cursor, size)` there, or an
    /// earlier extension did) and the write starts inside it or in the zero gap after it. Such a
    /// write needs no copy-on-write (nothing sealed is overwritten) and no barrier fsync
    /// (nothing is dropped): one light transaction extends the range and the size, exactly the
    /// cost of `WriteMeta` for a hot file. Returns None when the slow path (`prepare_write`)
    /// must run instead.
    ///
    /// Unlike a hot write, the metadata is committed BEFORE the data is written: a concurrent
    /// slow-path extension of this file clips overlay bytes past the committed size
    /// (`clip_overlay_file`), which would otherwise cut an append whose data landed first. The
    /// window in which the new range reads zeros is the same a copy-on-write extension has.
    fn try_cow_append(&self, ino: u64, off: u64, data: &[u8]) -> Result<Option<Inode>> {
        let end = off + data.len() as u64;
        let i = self.stat(ino)?;
        if !i.cow || end <= i.size {
            return Ok(None);
        }
        let l = self.layout(ino)?;
        match l.overlay.last() {
            Some(&(s, len)) if s + len == l.size && l.size == i.size && s <= off => {}
            _ => return Ok(None),
        }
        // Hold the inode's stripe across both metadata extension and the hot write so a
        // concurrent `cow_range`, `cow_truncate_locked`, or `ensure_hot_locked` cannot clip
        // the overlay file underneath an acknowledged append.
        // Lock order: seal_gate -> inode_gate -> stripe -> j.wlock -> cache_lock.
        let _s = self.stripe(ino).lock().unwrap();
        let i = match self.cow_append_impl(ino, off, end, now_ns(), true) {
            Ok(i) => i,
            Err(e) if FsError::of(&e) == Some(FsError::Invalid) => return Ok(None),
            Err(e) => return Err(e),
        };
        let f = self.hot_fd(ino)?;
        f.write_all_at(data, off)?;
        self.note_write(ino, off, end);
        Ok(Some(i))
    }

    /// The transaction of `try_cow_append` (also replayed from the log or called by ring staging
    /// with `materialize_hot == false`: the leftover check below is skipped when there is no APFS
    /// overlay file to check). Validated against the transaction's own view: copy-on-write, the
    /// last overlay range ends at the size, the write starts at or after its start.
    pub(crate) fn cow_append_impl(&self, ino: u64, off: u64, end: u64, now: i64, materialize_hot: bool) -> Result<Inode> {
        let op = Op::CowAppend { ino, off, end, now };
        self.mutate_tx(Some(&op), |tx, ch| {
            let mut inodes = tx.open_table(INODES)?;
            let mut overlay = tx.open_table(OVERLAY)?;
            let mut cur = match inodes.get(ino)? {
                Some(v) => Inode::decode(v.value())?,
                None => return Err(FsError::NotFound.into()),
            };
            let tail = match overlay.range((ino, 0)..=(ino, u64::MAX))?.next_back() {
                Some(r) => {
                    let (k, v) = r?;
                    Some((k.value().1, v.value()))
                }
                None => None,
            };
            let Some((s, len)) = tail else { return Err(FsError::Invalid.into()) };
            if !cur.cow || cur.hot || s + len != cur.size || off < s || end <= cur.size {
                return Err(FsError::Invalid.into());
            }
            if materialize_hot && off > cur.size {
                // A gap [size, off) reads as zeros only if the overlay file holds nothing past
                // the size. Check metadata without creating an empty hot/<ino> file if absent.
                let hot_len = match self.hot_fds.get(&ino) {
                    Some(f) => f.metadata()?.len(),
                    None => match std::fs::metadata(self.hot_path(ino)) {
                        Ok(md) => md.len(),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
                        Err(e) => return Err(e.into()),
                    },
                };
                if hot_len > cur.size {
                    return Err(FsError::Invalid.into());
                }
            }
            overlay.insert((ino, s), end - s)?;
            let old_size = cur.size;
            cur.size = end;
            ch.delta_logical += (end - old_size) as i64;
            cur.mtime_ns = now;
            cur.ctime_ns = now;
            inodes.insert(ino, &cur.encode()[..])?;
            ch.inode(ino, &cur);
            ch.tail_extends.push((ino, end));
            Ok(cur)
        })
    }

    /// The transaction of a logged streaming publish (`Op::Append`, stream.rs
    /// `stream_publish`; also replayed from the log, `live == false`: every record that gets a
    /// chunk row must have survived the crash, else the replay stops here). Strict: it does
    /// exactly what the record says or nothing (`stream::PublishRefused`). A publish that leaves
    /// no overlay range does not delete the hot/overlay file: the live caller does, once the
    /// publish is recoverable (I5); after a replay `recover_hot` removes it as an orphan.
    pub(crate) fn append_impl(&self, op: &Op, live: bool) -> Result<stream::PublishOut> {
        let Op::Append { ino, hot, base, extents, new_chunks } = op else { bail!("not an Append: {}", op.summary()) };
        let (ino, hot, base) = (*ino, *hot, *base);
        let mut off = base;
        let tiled: Vec<(u64, ChunkId, u32)> = extents
            .iter()
            .map(|&(id, len)| {
                off += len as u64;
                (off - len as u64, id, len)
            })
            .collect();
        let own: HashMap<ChunkId, Loc> = new_chunks.iter().copied().collect();
        self.mutate_tx(Some(op), |tx, ch| {
            let out = self.publish_tables(tx, ino, hot, base, &tiled, &|id| own.get(id).copied(), !live)?;
            ch.inode(ino, &out.inode);
            ch.layouts.push(ino);
            Ok(out)
        })
    }

    /// The transaction of `Op::SealSmall` (ring.rs `ring_seal_small`; also replayed from the
    /// log, `live == false`: a record that gets a chunk row must have survived the crash, else
    /// the replay stops here). Returns the files sealed: one that is no longer hot, copy-on-write
    /// or of the recorded size, or whose chunk vanished, is skipped — deterministically, so a
    /// replay skips the same ones.
    pub(crate) fn seal_small_impl(&self, op: &Op, live: bool) -> Result<Vec<u64>> {
        let Op::SealSmall { files, new_chunks } = op else { bail!("not a SealSmall: {}", op.summary()) };
        self.mutate_tx(Some(op), |tx, ch| {
            let mut inodes = tx.open_table(INODES)?;
            let mut chunks = tx.open_table(CHUNKS)?;
            let mut extents = tx.open_table(EXTENTS)?;
            let mut inline = tx.open_table(INLINE)?;
            let mut hot = tx.open_table(HOT)?;
            for (id, loc) in new_chunks {
                if chunks.get(id)?.is_none() {
                    if !live {
                        self.segs.verify_record(id, *loc).with_context(|| format!("record of chunk {} did not survive", hex(&id[..8])))?;
                    }
                    chunks.insert(id, &encode_chunk(*loc, 0))?;
                }
            }
            let mut sealed = vec![];
            'files: for (ino, size, body) in files {
                let Some(mut cur) = inodes.get(*ino)?.map(|v| Inode::decode(v.value())).transpose()? else { continue };
                if cur.kind != Kind::File || !cur.hot || cur.cow || cur.size != *size {
                    continue;
                }
                match body {
                    SmallBody::Inline(v) => {
                        inline.insert(*ino, &v[..])?;
                    }
                    SmallBody::Extents(list) => {
                        for (id, _) in list {
                            if chunks.get(id)?.is_none() {
                                continue 'files;
                            }
                        }
                        let mut off = 0u64;
                        for (id, len) in list {
                            let c = chunks.get(id)?.map(|v| *v.value()).context("extent references unknown chunk")?;
                            let (loc, refs) = decode_chunk(&c);
                            chunks.insert(id, &encode_chunk(loc, refs + 1))?;
                            extents.insert((*ino, off), &encode_extent(id, *len))?;
                            off += *len as u64;
                        }
                        ensure!(off == *size, "small-file seal of inode {ino}: extents cover {off} of {size} bytes");
                    }
                }
                cur.hot = false;
                inodes.insert(*ino, &cur.encode()[..])?;
                hot.remove(*ino)?;
                ch.inode(*ino, &cur);
                ch.layouts.push(*ino);
                sealed.push(*ino);
            }
            Ok(sealed)
        })
    }

    fn setattr_impl(&self, ino: u64, a: SetAttr, now: i64) -> Result<Inode> {
        let op = Op::SetAttr { ino, attr: a, now };
        self.mutate(Some(&op), |t, ch| {
            let mut i = t.inode(ino)?;
            if let Some(size) = a.size {
                if i.kind != Kind::File {
                    return Err(FsError::IsDir.into());
                }
                if !i.hot && size != i.size {
                    // Sealed (large) file: truncate at the extent level. The caller copied the
                    // prefix of a cut extent into the overlay (`cow_truncate`).
                    if t.inline()?.get(ino)?.is_some() {
                        return Err(FsError::Invalid.into());
                    }
                    if size < i.size {
                        let cut = match t.extents()?.range((ino, 0)..(ino, size))?.next_back() {
                            Some(r) => { let (k, v) = r?; let (_, l) = decode_extent(v.value()); (k.value().1 + l as u64 > size).then_some(k.value().1) }
                            None => None,
                        };
                        t.drop_extents_from(ino, cut.unwrap_or(size))?;
                        t.overlay_truncate(ino, size)?;
                        if let Some(off) = cut {
                            t.overlay_insert(ino, off, size - off)?;
                        }
                    } else {
                        t.overlay_insert(ino, i.size, size - i.size)?;
                    }
                    let cow = t.has_overlay(ino)?;
                    if cow {
                        let flags = t.hot()?.get(ino)?.map(|v| v.value()).unwrap_or(0);
                        t.hot()?.insert(ino, flags | HOT_OVERLAY)?;
                    } else if t.hot()?.remove(ino)?.is_some() {
                        ch.deletes.push(ino);
                    }
                    i.cow = cow;
                    ch.layouts.push(ino);
                }
                if size != i.size {
                    let old_size = i.size;
                    i.size = size;
                    ch.delta_logical += size as i64 - old_size as i64;
                    i.mtime_ns = now;
                }
            }
            if let Some(m) = a.mode {
                i.mode = (i.mode & !0o7777) | (m & 0o7777);
            }
            if let Some(u) = a.uid {
                i.uid = u;
            }
            if let Some(g) = a.gid {
                i.gid = g;
            }
            if let Some(m) = a.mtime_ns {
                i.mtime_ns = m;
            }
            if let Some(m) = a.atime_ns {
                i.atime_ns = m;
            }
            if let Some(f) = a.flags {
                i.flags = f;
            }
            if let Some(b) = a.btime_ns {
                i.btime_ns = b;
            }
            i.ctime_ns = now;
            t.put(ino, &i)?;
            ch.inode(ino, &i);
            Ok(i)
        })
    }

    /// Re-applies one intent-log record (see `journal.rs`). The record carries the inode number
    /// and timestamp the original used, so the outcome is identical.
    pub(crate) fn replay(&self, op: &Op) -> Result<()> {
        match op {
            Op::Create { parent, name, mode, exclusive, ino, now } => { self.next_ino.fetch_max(ino + 1, SeqCst); self.create_impl(*parent, name, *mode, *exclusive, *ino, *now)?; }
            Op::Mkdir { parent, name, mode, ino, now } => { self.next_ino.fetch_max(ino + 1, SeqCst); self.mkdir_impl(*parent, name, *mode, *ino, *now)?; }
            Op::Symlink { parent, name, target, mode, ino, now } => { self.next_ino.fetch_max(ino + 1, SeqCst); self.symlink_impl(*parent, name, target, *mode, *ino, *now)?; }
            Op::Link { ino, parent, name, now } => { self.link_impl(*ino, *parent, name, *now)?; }
            Op::Unlink { parent, name, now } => self.unlink_impl(*parent, name, *now)?,
            Op::Rmdir { parent, name, now } => self.rmdir_impl(*parent, name, *now)?,
            Op::Rename { from_dir, from_name, to_dir, to_name, now } => { self.rename_impl(*from_dir, from_name, *to_dir, to_name, *now, false)?; }
            Op::Swap { a_dir, a_name, b_dir, b_name, now } => self.swap_impl(*a_dir, a_name, *b_dir, b_name, *now)?,
            Op::Clone { src, parent, name, ino, attr, now } => {
                // (A replayed clone found its source as it was: sealed.)
                self.next_ino.fetch_max(ino + 1, SeqCst);
                self.clone_impl(*src, *parent, name, *ino, *attr, *now)?;
            }
            Op::SetXattr { ino, name, value, now } => self.set_xattr_impl(*ino, name, value, *now)?,
            Op::RemoveXattr { ino, name, now } => self.remove_xattr_impl(*ino, name, *now)?,
            Op::MakeHot { ino, now } => { self.make_hot_impl(*ino, *now)?; }
            Op::WriteMeta { ino, end, now } => { self.write_meta_impl(*ino, *end, *now)?; }
            Op::SetAttr { ino, attr, now } => { self.setattr_impl(*ino, *attr, *now)?; }
            Op::CowRange { ino, off, len, now } => { self.cow_range_impl(*ino, *off, *len, *now)?; }
            Op::CowAppend { ino, off, end, now } => { self.cow_append_impl(*ino, *off, *end, *now, false)?; }
            Op::Absorb { parent, name, ad, target, xattrs, now } => { self.absorb_impl(*parent, name, *ad, *target, xattrs, None, *now)?; }
            Op::Append { .. } => { self.append_impl(op, false)?; }
            Op::SealSmall { .. } => { self.seal_small_impl(op, false)?; }
        }
        Ok(())
    }

    /// Writes `data` at `offset` (extends the file as needed). The data lands in the hot file
    /// immediately (page cache); size/mtime go through the group-committed journal.
    pub fn write_at(&self, ino: u64, offset: u64, data: &[u8]) -> Result<Inode> {
        // The volume keeps room for sealing what was accepted and for metadata (space.rs).
        self.space.check_client(data.len() as u64)?;
        let t0 = ioprof::start();
        let mut ring = true;
        loop {
            // (A JPEG stored as JPEG XL is restored to plain chunks first.)
            let _g = self.media_write_gate(ino, None)?;
            ioprof::gate_wait(t0);
            let t1 = ioprof::start();
            // A logged streaming publish of this file waits for the whole write, and vice versa.
            let _ig = self.inode_gate(ino).read().unwrap();
            ioprof::inode_gate_wait(t1);
            // Large sequential writes of a new file go to the staging ring (ring.rs).
            match if ring { self.ring_stage(ino, offset, data)? } else { ring::Staged::NotRing } {
                ring::Staged::Done(i) => {
                    ioprof::write(t0);
                    return Ok(i);
                }
                ring::Staged::NotRing => {
                    let r = self.write_at_gated(ino, offset, data);
                    ioprof::write(t0);
                    return r;
                }
                ring::Staged::Attach => {
                    drop(_ig);
                    drop(_g);
                    self.ring_attach(ino)?;
                    // Staged if attached (or attached by a concurrent WRITE), else the hot path.
                    if self.ring_stream(ino).is_none() {
                        ring = false;
                    }
                    continue;
                }
                ring::Staged::Full(k) => {
                    drop(_ig);
                    drop(_g);
                    // Back-pressure: this writer waits for the ingest (burst pool meanwhile).
                    let waited = {
                        let _wait = self.ring_wait();
                        self.signal_work();
                        self.ring().is_some_and(|r| r.wait_free(k, ring::FULL_WAIT))
                    };
                    if waited {
                        continue;
                    }
                    // Still full: the file leaves the ring.
                }
                ring::Staged::Detach => {
                    drop(_ig);
                    drop(_g);
                }
            }
            // Off the ring's frontier (or the ring stayed full, or its ingest failed): the file
            // leaves the ring, then this write takes the hot path.
            self.ring_detach(ino)?;
            ring = false;
        }
    }

    /// `write_at` with both gates held.
    fn write_at_gated(&self, ino: u64, offset: u64, data: &[u8]) -> Result<Inode> {
        let end = offset + data.len() as u64;
        if !data.is_empty() {
            if let Some(i) = self.try_cow_append(ino, offset, data)? {
                return Ok(i);
            }
        }
        let mut attempt = 0;
        loop {
            let i = self.prepare_write(ino, offset, end)?;
            if data.is_empty() {
                return Ok(i);
            }
            let f = self.hot_fd(ino)?;
            f.write_all_at(data, offset)?;
            self.note_write(ino, offset, end);
            let now = now_ns();
            if end <= i.size && now - i.mtime_ns < 10_000_000 {
                // Burst of in-place writes: mtime is at most 10 ms stale, no transaction per write.
                return Ok(i);
            }
            match self.write_meta_impl(ino, end, now) {
                // Copy-on-write file truncated below `end` between prepare and publish: the range
                // is no longer an overlay range; prepare it again and rewrite.
                Err(e) if !i.hot && attempt < 3 && FsError::of(&e) == Some(FsError::Invalid) => attempt += 1,
                r => return r,
            }
        }
    }

    /// Truncates/extends to `size` (sparse extension).
    pub fn truncate(&self, ino: u64, size: u64) -> Result<Inode> {
        self.setattr(ino, SetAttr { size: Some(size), ..Default::default() })
    }

    pub fn setattr(&self, ino: u64, a: SetAttr) -> Result<Inode> {
        loop {
            // A size change detaches a file from the staging ring first (its staged bytes go
            // into its hot file): re-checked under the gates, a WRITE may re-attach it meanwhile.
            if a.size.is_some() {
                self.ring_detach(ino)?;
            }
            let _g = match a.size {
                Some(size) => self.media_write_gate(ino, Some(size))?,
                None => self.seal_gate.read().unwrap(),
            };
            // A size change is a data change: excluded from a logged streaming publish of the file.
            let _ig = a.size.map(|_| self.inode_gate(ino).read().unwrap());
            if a.size.is_some() && self.ring_stream(ino).is_some() {
                continue;
            }
            return self.setattr_gated(ino, a);
        }
    }

    /// `setattr` with the gates held (and, for a size change, the file out of the ring).
    fn setattr_gated(&self, ino: u64, a: SetAttr) -> Result<Inode> {
        let now = now_ns();
        if let Some(size) = a.size {
            let _s = self.stripe(ino).lock().unwrap();
            let cur = self.stat(ino)?;
            if cur.kind != Kind::File {
                return Err(FsError::IsDir.into());
            }
            if cur.hot {
                if size == 0 {
                    // Truncate an existing hot/<ino> in place without creating or unlinking it:
                    // unlinking would orphan any active streaming `Source::File` handle (which
                    // would then read EOF/zeros for subsequent writes to a new hot/<ino> inode).
                    // `ring_attach` unlinks 0-byte hot files only once no stream exists, and
                    // sealing deletes them on completion.
                    if let Some(f) = self.hot_fds.get(&ino) {
                        f.set_len(0)?;
                    } else {
                        match OpenOptions::new().write(true).open(self.hot_path(ino)) {
                            Ok(f) => f.set_len(0)?,
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                            Err(e) => return Err(e.into()),
                        }
                    }
                } else {
                    // Always set_len even when size == cur.size: a concurrent write may have
                    // extended the hot file past cur.size before its WriteMeta committed.
                    let f = self.hot_fd(ino)?;
                    f.set_len(size)?;
                }
                self.note_write(ino, size.min(cur.size), size.max(cur.size));
                return self.setattr_impl(ino, a, now);
            } else if size != cur.size {
                if !cur.cow && size.min(cur.size) < COW_MIN {
                    // Small sealed file: materialize the surviving prefix.
                    self.ensure_hot_locked(ino, size)?;
                    if size > 0 {
                        let f = self.hot_fd(ino)?;
                        f.set_len(size)?;
                    }
                    self.note_write(ino, size.min(cur.size), size.max(cur.size));
                    return self.setattr_impl(ino, a, now);
                } else {
                    // Large sealed or copy-on-write file: truncate at the extent level.
                    self.cow_truncate_locked(ino, &cur, size)?;
                    self.note_write(ino, size.min(cur.size), size.max(cur.size));
                    let i = self.setattr_impl(ino, a, now)?;
                    if !cur.cow {
                        self.backoff_rewrite(ino);
                    }
                    if size < cur.size {
                        // See the module doc: a shrink is recoverable before the stripe is released.
                        self.j.sync_log(SyncMode::Barrier, false)?;
                    }
                    return Ok(i);
                }
            }
            return self.setattr_impl(ino, a, now);
        }
        self.setattr_impl(ino, a, now)
    }

    /// Durability on request (NFS COMMIT / FILE_SYNC write, fsync(2) from a front-end): the
    /// hot file's data is fsynced and every metadata change so far is committed.
    pub fn fsync(&self, ino: u64) -> Result<()> {
        self.fsync_mode(ino, false)
    }

    /// fcntl(F_FULLFSYNC) from a program: as `fsync`, and the drive's cache is flushed too
    /// (F_FULLFSYNC of the hot file, a full sync of the log), so the data survives a power loss.
    pub fn fsync_full(&self, ino: u64) -> Result<()> {
        self.fsync_mode(ino, true)
    }

    fn fsync_mode(&self, ino: u64, full: bool) -> Result<()> {
        // A file in the staging ring: its staged bytes are compressed and published up to the
        // last cut, the rest written into its hot/overlay file (B3) — which the code below
        // fsyncs, with the log (whose flush syncs the segments first, W3).
        if self.ring_stream(ino).is_some() {
            if let Err(e) = self.ring_drain(ino) {
                if is_test_hook(&e) {
                    return Err(e);
                }
                eprintln!("kraken: staging ring: drain of inode {ino} failed ({e:#}); detaching it");
                self.ring_detach(ino)?;
            }
        }
        let i = self.stat(ino)?;
        if i.hot || i.cow {
            // Serialize per-inode fsync on the stripe so a concurrent fsync waits for the first
            // one to finish, errors keep `dirty = true`, and writes during fsync are not lost.
            let _s = self.stripe(ino).lock().unwrap();
            let f = match self.hot_fds.get(&ino) {
                Some(f) => Some(f),
                None => match File::open(self.hot_path(ino)) {
                    Ok(f) => Some(Arc::new(f)),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                    Err(e) => return Err(e.into()),
                },
            };
            if let Some(f) = f {
                let st = self.hot_state(ino);
                let fd = std::os::unix::io::AsRawFd::as_raw_fd(&*f);
                let t0 = ioprof::start();
                if full {
                    // Also after a plain fsync already cleared `dirty`: only this reaches the media.
                    let g = st.generation.load(SeqCst);
                    let rc = unsafe { libc::fcntl(fd, libc::F_FULLFSYNC) };
                    if rc != 0 {
                        let err = std::io::Error::last_os_error();
                        if matches!(err.raw_os_error(), Some(libc::ENOTSUP) | Some(libc::EINVAL)) {
                            ensure!(unsafe { libc::fsync(fd) } == 0, "fsync: {}", std::io::Error::last_os_error());
                        } else {
                            bail!("F_FULLFSYNC: {err}");
                        }
                    }
                    if st.generation.load(SeqCst) == g {
                        st.dirty.store(false, SeqCst);
                    }
                    ioprof::flush(ioprof::Site::HotFsync, SyncMode::Full, t0);
                } else if st.dirty.load(SeqCst) {
                    let g = st.generation.load(SeqCst);
                    ensure!(unsafe { libc::fsync(fd) } == 0, "fsync: {}", std::io::Error::last_os_error());
                    if st.generation.load(SeqCst) == g {
                        st.dirty.store(false, SeqCst);
                    }
                    ioprof::flush(ioprof::Site::HotFsync, SyncMode::Plain, t0);
                }
            }
        }
        if full {
            self.j.sync_log(SyncMode::Full, false)?;
            self.run_deferred_deletes();
            return Ok(());
        }
        self.sync()
    }
}


/// Per-phase cost of `mutate_tx` (KRAKEN_MUT_PROFILE=1): lock + begin, the transaction's own work,
/// commit, the intent-log append. Printed by `mutprof::report`.
pub mod mutprof {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::time::Duration;
    static N: AtomicU64 = AtomicU64::new(0);
    static PH: [AtomicU64; 4] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
    pub fn on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("KRAKEN_MUT_PROFILE").is_some())
    }
    pub fn add(begin: Duration, work: Duration, commit: Duration, log: Duration) {
        N.fetch_add(1, Relaxed);
        for (a, d) in PH.iter().zip([begin, work, commit, log]) {
            a.fetch_add(d.as_nanos() as u64, Relaxed);
        }
    }
    /// "begin x us, work y us, commit z us, log w us" per mutation since the last report; resets.
    pub fn report() -> String {
        let n = N.swap(0, Relaxed).max(1) as f64;
        let v: Vec<f64> = PH.iter().map(|a| a.swap(0, Relaxed) as f64 / n / 1e3).collect();
        format!("begin {:.1} us, work {:.1} us, commit {:.1} us, log {:.1} us", v[0], v[1], v[2], v[3])
    }
}

#[cfg(test)]
mod wave1a_mutate_tests {
    use super::*;
    use std::time::Duration;

    fn test_settings() -> Settings {
        let mut s = crate::profile::Profile::Balanced.settings();
        s.cache_bytes = 16 << 20;
        s.threads = 2;
        s
    }

    #[test]
    fn statfs_fast_accuracy_across_mutations_and_reopen() {
        let dir = std::env::temp_dir().join(format!("kraken-statfs-fast-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = Store::create(&dir, test_settings()).unwrap();
        assert_eq!(st.statfs_fast(), (0, 1));

        let (d, _) = st.mkdir(ROOT_INO, b"dir", 0o755).unwrap();
        assert_eq!(st.statfs_fast(), (0, 2));

        let (_sym, _) = st.symlink(ROOT_INO, b"sym", b"/target/path", 0o777).unwrap();
        assert_eq!(st.statfs_fast(), (0, 3), "symlinks count as inodes, not logical_bytes");

        let (a, _) = st.create_file(ROOT_INO, b"a", 0o644, true).unwrap();
        assert_eq!(st.statfs_fast(), (0, 4));
        // Non-exclusive create on existing file: no new inode, no empty Op::Create.
        let next_before = st.next_ino.load(SeqCst);
        let (a2, _) = st.create_file(ROOT_INO, b"a", 0o644, false).unwrap();
        assert_eq!(a2, a);
        assert_eq!(st.next_ino.load(SeqCst), next_before, "non-exclusive create_file did not allocate an inode");
        assert_eq!(st.statfs_fast(), (0, 4));

        // Negative dentry + xattr caches stay consistent across mutations.
        assert_eq!(st.lookup_child(ROOT_INO, b"Missing").unwrap(), None);
        let (m, _) = st.create_file(ROOT_INO, b"missing", 0o644, true).unwrap();
        assert_eq!(st.lookup_child(ROOT_INO, b"Missing").unwrap(), Some(m), "case-insensitive create invalidated negative dentry cache");
        assert_eq!(st.get_xattr(m, "user.k").unwrap(), None);
        st.set_xattr(m, "user.k", b"val").unwrap();
        assert_eq!(st.get_xattr(m, "user.k").unwrap().as_deref(), Some(&b"val"[..]));
        st.remove_xattr(m, "user.k").unwrap();
        assert_eq!(st.get_xattr(m, "user.k").unwrap(), None);
        st.unlink(ROOT_INO, b"missing").unwrap();
        assert_eq!(st.statfs_fast(), (0, 4));

        st.write_at(a, 0, &[1u8; 4096]).unwrap();
        assert_eq!(st.statfs_fast(), (4096, 4));
        st.write_at(a, 2048, &[2u8; 4096]).unwrap();
        assert_eq!(st.statfs_fast(), (6144, 4));
        st.truncate(a, 1000).unwrap();
        assert_eq!(st.statfs_fast(), (1000, 4));
        st.truncate(a, 5000).unwrap();
        assert_eq!(st.statfs_fast(), (5000, 4));

        // Hard link shares inode and logical bytes until last link is removed.
        st.link(a, d, b"a_link").unwrap();
        assert_eq!(st.statfs_fast(), (5000, 4));
        st.unlink(ROOT_INO, b"a").unwrap();
        assert_eq!(st.statfs_fast(), (5000, 4));
        st.unlink(d, b"a_link").unwrap();
        assert_eq!(st.statfs_fast(), (0, 3));

        // Sealed file + clone_file.
        let (b, _) = st.create_file(ROOT_INO, b"b", 0o644, true).unwrap();
        st.write_at(b, 0, &[7u8; 2500]).unwrap();
        st.seal_pass(&SealConfig { seal_after: Duration::ZERO, ..SealConfig::realtime() }).unwrap();
        assert!(matches!(st.clone_file(b, ROOT_INO, b"c", CloneAttr::default()).unwrap(), CloneOutcome::Cloned(_, _)));
        assert_eq!(st.statfs_fast(), (5000, 5));

        let exact = st.stats().unwrap();
        assert_eq!(st.statfs_fast(), (exact.logical_bytes, exact.inodes));

        let rep = st.compact_db().unwrap();
        assert!(rep.bytes_before > 0 && rep.bytes_after > 0);
        st.checkpoint().unwrap();
        drop(st);

        // Reopen: statfs_fast() is immediately exact without scanning tables.
        let st = Store::open(&dir, test_settings()).unwrap();
        assert!(!st.j.statfs.needs_sync.load(SeqCst));
        assert_eq!(st.statfs_fast(), (5000, 5));
        let (problems, _, _, _) = st.fsck().unwrap();
        assert!(problems.is_empty(), "fsck: {problems:?}");
        drop(st);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_over_dir_with_hidden_appledouble() {
        let dir = std::env::temp_dir().join(format!("kraken-rename-ad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = Store::create(&dir, test_settings()).unwrap();

        let (src, _) = st.mkdir(ROOT_INO, b"src", 0o755).unwrap();
        let (keep, _) = st.create_file(src, b"keep.txt", 0o644, true).unwrap();
        st.write_at(keep, 0, b"payload").unwrap();

        let (dst, _) = st.mkdir(ROOT_INO, b"dst", 0o755).unwrap();
        let (ad, _) = st.create_file(dst, b"._ghost", 0o644, true).unwrap();
        st.write_at(ad, 0, b"appledouble-bytes").unwrap();
        st.set_xattr(ad, "user.ad", b"1").unwrap();

        // Replacing a directory containing ONLY hidden AppleDouble `._*` entries must succeed.
        st.rename(ROOT_INO, b"src", ROOT_INO, b"dst").unwrap();
        assert_eq!(st.lookup_child(ROOT_INO, b"src").unwrap(), None);
        assert_eq!(st.lookup_child(ROOT_INO, b"dst").unwrap(), Some(src));
        assert_eq!(st.lookup_child(src, b"keep.txt").unwrap(), Some(keep));
        assert!(st.stat(dst).is_err());
        assert!(st.stat(ad).is_err());

        // Replacing a directory containing a visible (non-AppleDouble) entry must still fail.
        let (src2, _) = st.mkdir(ROOT_INO, b"src2", 0o755).unwrap();
        let (dst2, _) = st.mkdir(ROOT_INO, b"dst2", 0o755).unwrap();
        st.create_file(dst2, b"real.txt", 0o644, true).unwrap();
        let err = st.rename(ROOT_INO, b"src2", ROOT_INO, b"dst2").unwrap_err();
        assert_eq!(FsError::of(&err), Some(FsError::NotEmpty));
        assert_eq!(st.lookup_child(ROOT_INO, b"src2").unwrap(), Some(src2));

        let exact = st.stats().unwrap();
        assert_eq!(st.statfs_fast(), (exact.logical_bytes, exact.inodes));
        let (problems, _, _, _) = st.fsck().unwrap();
        assert!(problems.is_empty(), "fsck: {problems:?}");
        drop(st);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
