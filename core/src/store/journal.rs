//! Metadata journal: redb over a storage backend whose flush strength is chosen per commit,
//! group commit for namespace mutations, and an intent log that makes "fsync this file" cheap.
//!
//! Every mutation is its own redb write transaction committed with `Durability::None`: it is
//! atomic and immediately visible to readers, but only reaches the disk with the next
//! `Durability::Immediate` commit, which persists every earlier non-durable commit at once
//! (redb keeps them as a chain of committed roots). A background thread issues that durable
//! commit at most `interval` after the first unpersisted change (F_FULLFSYNC, ~5 ms, a redb
//! commit with fsync(2) alone costs ~0.7 ms because its pages are scattered).
//!
//! Callers that need durability NOW (fsync(2) from a front-end, NFS COMMIT / FILE_SYNC writes —
//! the macOS client asks 2–3 times per copied file) do not wait for a redb commit: every
//! mutation also appends a small logical record (`Op`) to `<store>/kraken.log`, and `sync()`
//! just fsyncs that append-only file (~50 µs). At open, records newer than the last durable
//! redb commit are replayed — the same code path as the original mutation, with the same inode
//! numbers and timestamps — then committed durably and the log is truncated (also after every
//! periodic commit, so the log stays tiny).
//!
//! Guarantee: after a crash the namespace is the state at some point in the mutation sequence
//! — a prefix, never a torn state. Everything a client asked to be committed is in that prefix;
//! of what it did not ask for, at most the last `interval` (50 ms) can be missing — except
//! `WriteMeta` / `CowAppend` records (size/mtime after an unstable data write to a hot file or to
//! the streaming tail of a copy-on-write file), which do not trigger the periodic flush on their
//! own: they only describe UNSTABLE data the client did not ask to be committed (the client
//! re-sends it after a server restart), after a power loss the size of a hot file is reconciled
//! with the file itself anyway (whose unstable data was never flushed either), and a streaming
//! tail whose data did not reach the disk reads as zeros past it — so only such an mtime (or an
//! uncommitted tail) can be up to `LAZY_CHECKPOINT` old. Measured with 1 MB sequential writes:
//! a log F_FULLFSYNC every 50 ms during the write stalls it by ~30 % (4.0–4.4 GB/s vs 6.2). Hot files
//! whose deletion is implied by a mutation (unlink, seal) are only removed from disk once that
//! mutation is recoverable, so a reverted namespace never points at a deleted hot file.
//!
//! `Append` records (a streaming ingest publishing records it appended to the segments, see
//! stream.rs) are non-critical as well, and they reference segment bytes: the record is written
//! only after those bytes reached the segment's fd (W2, `Segments::flush`: a kill -9 keeps
//! both), and every flush that makes an `Append` recoverable — a log flush of any strength, a
//! durable redb commit — first syncs the segments at least as strongly (W3, `sync_appends`), so
//! a recovered `Append` never points at segment bytes the crash took. Replay still checks every
//! record it inserts a chunk row for and stops the prefix at an `Append` whose records are torn
//! (a flush of plain strength orders nothing on the drive).
//!
//! Flush strength is tracked per level (`durable_at`): a caller that needs a barrier or a full
//! flush (before destroying bytes an earlier state still references, or for F_FULLFSYNC) is not
//! satisfied by a weaker flush that happened to cover its record first.

use crate::segment::{ChunkId, Loc, Segments};
use anyhow::Result;
use redb::{Database, DatabaseError, Durability, StorageBackend};
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicU8, Ordering::*};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How hard a durable commit flushes. Measured on the internal SSD of this M4 Max (4 KB write +
/// flush): fsync(2) 53 µs, F_BARRIERFSYNC 324 µs, F_FULLFSYNC 4.8 ms.
/// (Internally the mode byte also carries `CRASHED`, which turns the backend into a black hole.)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SyncMode {
    /// fsync(2): survives process crash and kernel panic; the drive may still cache the write.
    Plain = 0,
    /// F_BARRIERFSYNC: fsync + write barrier: power loss can lose a suffix of commits but never
    /// reorders them, which is what redb's checksummed one-phase commit needs to stay consistent.
    Barrier = 1,
    /// F_FULLFSYNC: the drive flushes its cache; survives power loss.
    Full = 2,
}

const CRASHED: u8 = 255;

/// Flushes `fd` with the given strength; falls back to fsync(2) where the fcntl flushes are not
/// implemented (some file systems).
pub(crate) fn sync_fd(fd: std::os::unix::io::RawFd, mode: SyncMode) -> io::Result<()> {
    let rc = match mode {
        SyncMode::Plain => unsafe { libc::fsync(fd) },
        SyncMode::Barrier => unsafe { libc::fcntl(fd, libc::F_BARRIERFSYNC) },
        SyncMode::Full => unsafe { libc::fcntl(fd, libc::F_FULLFSYNC) },
    };
    if rc == 0 || unsafe { libc::fsync(fd) } == 0 {
        return Ok(());
    }
    Err(io::Error::last_os_error())
}

/// Every level at or below `mode` (a stronger flush satisfies every weaker need).
fn levels(mode: SyncMode) -> std::ops::RangeInclusive<usize> {
    0..=mode as usize
}

/// Attribute changes for `setattr` (None = unchanged).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SetAttr {
    pub size: Option<u64>,
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub mtime_ns: Option<i64>,
    pub atime_ns: Option<i64>,
    pub flags: Option<u32>,
    /// Creation (birth) time.
    pub btime_ns: Option<i64>,
}

/// One logical mutation, as replayed from the intent log. Inode numbers and timestamps are
/// part of the record so that replay reproduces the original result exactly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    Create { parent: u64, name: Vec<u8>, mode: u32, exclusive: bool, ino: u64, now: i64 },
    Mkdir { parent: u64, name: Vec<u8>, mode: u32, ino: u64, now: i64 },
    Symlink { parent: u64, name: Vec<u8>, target: Vec<u8>, mode: u32, ino: u64, now: i64 },
    Link { ino: u64, parent: u64, name: Vec<u8>, now: i64 },
    Unlink { parent: u64, name: Vec<u8>, now: i64 },
    Rmdir { parent: u64, name: Vec<u8>, now: i64 },
    Rename { from_dir: u64, from_name: Vec<u8>, to_dir: u64, to_name: Vec<u8>, now: i64 },
    SetXattr { ino: u64, name: String, value: Vec<u8>, now: i64 },
    RemoveXattr { ino: u64, name: String, now: i64 },
    /// Sealed → hot (the hot file was materialized and fsynced before this record).
    MakeHot { ino: u64, now: i64 },
    /// After a data write: size = max(size, end), mtime = ctime = now.
    WriteMeta { ino: u64, end: u64, now: i64 },
    SetAttr { ino: u64, attr: SetAttr, now: i64 },
    /// Range copy-on-write on a sealed file: [off, off + len) becomes an overlay range (its
    /// extents are dropped, the data was copied into the overlay and fsynced before this
    /// record); size = max(size, off + len), mtime = ctime = now.
    CowRange { ino: u64, off: u64, len: u64, now: i64 },
    /// Append to the streaming tail of a copy-on-write file (the last overlay range, which
    /// reaches EOF; a write starting inside it or in the zero gap after it): that range and the
    /// size grow to `end`, mtime = ctime = now. Nothing is dropped, so unlike `CowRange` no data
    /// had to be made durable first (see mutate.rs `try_cow_append`).
    CowAppend { ino: u64, off: u64, end: u64, now: i64 },
    /// AppleDouble absorption (appledouble.rs): each of `xattrs` (parsed from `parent/name`,
    /// inode `ad`) is set on `target` unless it has that attribute already, and `parent/name` is
    /// removed; timestamps are left alone except the ctime of a hard-linked `ad` (`now`).
    Absorb { parent: u64, name: Vec<u8>, ad: u64, target: u64, xattrs: Vec<(String, Vec<u8>)>, now: i64 },
    /// Streaming publish (stream.rs): the chunks `extents` tile [base, base + Σ len) of `ino`
    /// and become its extents, with the table effects of a streaming checkpoint — chunk rows
    /// for `new_chunks` (records the stream appended; a row that exists already wins), refcounts,
    /// and the state flip: a hot file (`hot`, base 0) becomes copy-on-write with OVERLAY
    /// [end, size) (or sealed if end == size), the copy-on-write range containing `base` loses
    /// [base, end). Timestamps are untouched (no data changed). The records reached the segment
    /// fd before this record was written (W2); replay verifies every record it inserts a row for.
    Append { ino: u64, hot: bool, base: u64, extents: Vec<(ChunkId, u32)>, new_chunks: Vec<(ChunkId, Loc)> },
    /// Final seal of small files staged in the ring (ring.rs `ring_seal_small`), many per record:
    /// chunk rows for `new_chunks` (a row that exists already wins; replay verifies each record
    /// it inserts), then per file — if it is still hot, not copy-on-write and exactly `size`
    /// bytes, else it is skipped (the same outcome on replay) — its INLINE row or its extents
    /// (tiling [0, size), refcounts up), hot flag and HOT row off. Timestamps untouched.
    SealSmall { files: Vec<(u64, u64, SmallBody)>, new_chunks: Vec<(ChunkId, Loc)> },
    /// renamex_np(RENAME_SWAP): the entries `a_dir/a_name` and `b_dir/b_name` exchange the
    /// inodes they name (spellings stay); both inodes' parent and ctime, both folders' times.
    Swap { a_dir: u64, a_name: Vec<u8>, b_dir: u64, b_name: Vec<u8>, now: i64 },
    /// clonefile(2) of a sealed file or symlink `src` (not hot, not copy-on-write) as inode `ino`
    /// named `parent/name`: its INLINE row, its extents (refcounts up), extended attributes and
    /// MEDIA row are copied; mode/owner/flags from `attr` where given; mtime, btime, atime from
    /// `src`, ctime `now`.
    Clone { src: u64, parent: u64, name: Vec<u8>, ino: u64, attr: CloneAttr, now: i64 },
}

/// Attributes of a clone as the kernel asks for them (clonefile(2): the source's mode and
/// flags; the caller as owner unless it is root). None: taken from the source (owner: the
/// store's default owner).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CloneAttr {
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub flags: Option<u32>,
}

/// What `Op::SealSmall` stores for one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SmallBody {
    /// The INLINE row: [codec tag, level, encoded bytes].
    Inline(Vec<u8>),
    /// Chunks tiling the file from offset 0: (id, length).
    Extents(Vec<(ChunkId, u32)>),
}

impl Op {
    /// The record payload as written to the intent log.
    pub fn to_bytes(&self) -> Vec<u8> {
        wire::encode(self)
    }

    pub fn from_bytes(b: &[u8]) -> Result<Op> {
        wire::decode(b)
    }

    /// One line for logs (an `Append` lists thousands of chunks).
    pub fn summary(&self) -> String {
        match self {
            Op::Append { ino, hot, base, extents, new_chunks } => {
                let end = base + extents.iter().map(|e| e.1 as u64).sum::<u64>();
                format!("Append {{ ino: {ino}, hot: {hot}, range: {base}..{end}, {} extents, {} new chunks }}", extents.len(), new_chunks.len())
            }
            Op::SealSmall { files, new_chunks } => format!("SealSmall {{ {} files, {} new chunks }}", files.len(), new_chunks.len()),
            op => format!("{op:?}"),
        }
    }
}

pub(crate) mod wire {
    use super::{ChunkId, CloneAttr, Loc, Op, SetAttr, SmallBody};
    use anyhow::{bail, Result};

    fn u64_(b: &mut Vec<u8>, v: u64) { b.extend_from_slice(&v.to_le_bytes()); }
    fn u32_(b: &mut Vec<u8>, v: u32) { b.extend_from_slice(&v.to_le_bytes()); }
    fn bytes(b: &mut Vec<u8>, v: &[u8]) { u32_(b, v.len() as u32); b.extend_from_slice(v); }
    fn opt64(b: &mut Vec<u8>, v: Option<u64>) { b.push(v.is_some() as u8); u64_(b, v.unwrap_or(0)); }
    fn opt32(b: &mut Vec<u8>, v: Option<u32>) { b.push(v.is_some() as u8); u32_(b, v.unwrap_or(0)); }

    pub fn encode(op: &Op) -> Vec<u8> {
        let mut b = Vec::with_capacity(64);
        match op {
            Op::Create { parent, name, mode, exclusive, ino, now } => { b.push(1); u64_(&mut b, *parent); bytes(&mut b, name); u32_(&mut b, *mode); b.push(*exclusive as u8); u64_(&mut b, *ino); u64_(&mut b, *now as u64); }
            Op::Mkdir { parent, name, mode, ino, now } => { b.push(2); u64_(&mut b, *parent); bytes(&mut b, name); u32_(&mut b, *mode); u64_(&mut b, *ino); u64_(&mut b, *now as u64); }
            Op::Symlink { parent, name, target, mode, ino, now } => { b.push(3); u64_(&mut b, *parent); bytes(&mut b, name); bytes(&mut b, target); u32_(&mut b, *mode); u64_(&mut b, *ino); u64_(&mut b, *now as u64); }
            Op::Link { ino, parent, name, now } => { b.push(4); u64_(&mut b, *ino); u64_(&mut b, *parent); bytes(&mut b, name); u64_(&mut b, *now as u64); }
            Op::Unlink { parent, name, now } => { b.push(5); u64_(&mut b, *parent); bytes(&mut b, name); u64_(&mut b, *now as u64); }
            Op::Rmdir { parent, name, now } => { b.push(6); u64_(&mut b, *parent); bytes(&mut b, name); u64_(&mut b, *now as u64); }
            Op::Rename { from_dir, from_name, to_dir, to_name, now } => { b.push(7); u64_(&mut b, *from_dir); bytes(&mut b, from_name); u64_(&mut b, *to_dir); bytes(&mut b, to_name); u64_(&mut b, *now as u64); }
            Op::SetXattr { ino, name, value, now } => { b.push(8); u64_(&mut b, *ino); bytes(&mut b, name.as_bytes()); bytes(&mut b, value); u64_(&mut b, *now as u64); }
            Op::RemoveXattr { ino, name, now } => { b.push(9); u64_(&mut b, *ino); bytes(&mut b, name.as_bytes()); u64_(&mut b, *now as u64); }
            Op::MakeHot { ino, now } => { b.push(10); u64_(&mut b, *ino); u64_(&mut b, *now as u64); }
            Op::WriteMeta { ino, end, now } => { b.push(11); u64_(&mut b, *ino); u64_(&mut b, *end); u64_(&mut b, *now as u64); }
            // 12 = without a birth time (the only form older binaries know), 16 = with one.
            Op::SetAttr { ino, attr, now } => {
                b.push(if attr.btime_ns.is_some() { 16 } else { 12 });
                u64_(&mut b, *ino); opt64(&mut b, attr.size); opt32(&mut b, attr.mode); opt32(&mut b, attr.uid); opt32(&mut b, attr.gid); opt64(&mut b, attr.mtime_ns.map(|v| v as u64)); opt32(&mut b, attr.flags); opt64(&mut b, attr.atime_ns.map(|v| v as u64)); u64_(&mut b, *now as u64);
                if let Some(t) = attr.btime_ns {
                    u64_(&mut b, t as u64);
                }
            }
            Op::CowRange { ino, off, len, now } => { b.push(13); u64_(&mut b, *ino); u64_(&mut b, *off); u64_(&mut b, *len); u64_(&mut b, *now as u64); }
            Op::CowAppend { ino, off, end, now } => { b.push(14); u64_(&mut b, *ino); u64_(&mut b, *off); u64_(&mut b, *end); u64_(&mut b, *now as u64); }
            Op::Absorb { parent, name, ad, target, xattrs, now } => {
                b.push(15); u64_(&mut b, *parent); bytes(&mut b, name); u64_(&mut b, *ad); u64_(&mut b, *target); u32_(&mut b, xattrs.len() as u32);
                for (k, v) in xattrs { bytes(&mut b, k.as_bytes()); bytes(&mut b, v); }
                u64_(&mut b, *now as u64);
            }
            Op::Append { ino, hot, base, extents, new_chunks } => {
                b.reserve(extents.len() * 36 + new_chunks.len() * 52 + 32);
                b.push(17); u64_(&mut b, *ino); b.push(*hot as u8); u64_(&mut b, *base);
                u32_(&mut b, extents.len() as u32);
                for (id, len) in extents { b.extend_from_slice(id); u32_(&mut b, *len); }
                u32_(&mut b, new_chunks.len() as u32);
                for (id, l) in new_chunks { b.extend_from_slice(id); u32_(&mut b, l.segment); u64_(&mut b, l.offset); u32_(&mut b, l.stored_len); u32_(&mut b, l.raw_len); }
            }
            Op::Swap { a_dir, a_name, b_dir, b_name, now } => { b.push(19); u64_(&mut b, *a_dir); bytes(&mut b, a_name); u64_(&mut b, *b_dir); bytes(&mut b, b_name); u64_(&mut b, *now as u64); }
            Op::Clone { src, parent, name, ino, attr, now } => {
                b.push(20); u64_(&mut b, *src); u64_(&mut b, *parent); bytes(&mut b, name); u64_(&mut b, *ino);
                for v in [attr.mode, attr.uid, attr.gid, attr.flags] {
                    match v { Some(x) => { b.push(1); u32_(&mut b, x); } None => b.push(0) }
                }
                u64_(&mut b, *now as u64);
            }
            Op::SealSmall { files, new_chunks } => {
                b.push(18); u32_(&mut b, files.len() as u32);
                for (ino, size, body) in files {
                    u64_(&mut b, *ino); u64_(&mut b, *size);
                    match body {
                        SmallBody::Inline(v) => { b.push(0); bytes(&mut b, v); }
                        SmallBody::Extents(e) => { b.push(1); u32_(&mut b, e.len() as u32); for (id, len) in e { b.extend_from_slice(id); u32_(&mut b, *len); } }
                    }
                }
                u32_(&mut b, new_chunks.len() as u32);
                for (id, l) in new_chunks { b.extend_from_slice(id); u32_(&mut b, l.segment); u64_(&mut b, l.offset); u32_(&mut b, l.stored_len); u32_(&mut b, l.raw_len); }
            }
        }
        b
    }

    struct R<'a>(&'a [u8], usize);
    impl R<'_> {
        fn take(&mut self, n: usize) -> Result<&[u8]> {
            if self.1 + n > self.0.len() { bail!("short log record"); }
            let s = &self.0[self.1..self.1 + n];
            self.1 += n;
            Ok(s)
        }
        fn u8(&mut self) -> Result<u8> { Ok(self.take(1)?[0]) }
        fn u32(&mut self) -> Result<u32> { Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap())) }
        fn u64(&mut self) -> Result<u64> { Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap())) }
        fn i64(&mut self) -> Result<i64> { Ok(self.u64()? as i64) }
        fn bytes(&mut self) -> Result<Vec<u8>> { let n = self.u32()? as usize; Ok(self.take(n)?.to_vec()) }
        fn string(&mut self) -> Result<String> { Ok(String::from_utf8(self.bytes()?)?) }
        fn opt64(&mut self) -> Result<Option<u64>> { let some = self.u8()? != 0; let v = self.u64()?; Ok(some.then_some(v)) }
        fn opt32(&mut self) -> Result<Option<u32>> { let some = self.u8()? != 0; let v = self.u32()?; Ok(some.then_some(v)) }
        fn id(&mut self) -> Result<ChunkId> { Ok(self.take(32)?.try_into().unwrap()) }
    }

    pub fn decode(b: &[u8]) -> Result<Op> {
        let mut r = R(b, 0);
        Ok(match r.u8()? {
            1 => Op::Create { parent: r.u64()?, name: r.bytes()?, mode: r.u32()?, exclusive: r.u8()? != 0, ino: r.u64()?, now: r.i64()? },
            2 => Op::Mkdir { parent: r.u64()?, name: r.bytes()?, mode: r.u32()?, ino: r.u64()?, now: r.i64()? },
            3 => Op::Symlink { parent: r.u64()?, name: r.bytes()?, target: r.bytes()?, mode: r.u32()?, ino: r.u64()?, now: r.i64()? },
            4 => Op::Link { ino: r.u64()?, parent: r.u64()?, name: r.bytes()?, now: r.i64()? },
            5 => Op::Unlink { parent: r.u64()?, name: r.bytes()?, now: r.i64()? },
            6 => Op::Rmdir { parent: r.u64()?, name: r.bytes()?, now: r.i64()? },
            7 => Op::Rename { from_dir: r.u64()?, from_name: r.bytes()?, to_dir: r.u64()?, to_name: r.bytes()?, now: r.i64()? },
            8 => Op::SetXattr { ino: r.u64()?, name: r.string()?, value: r.bytes()?, now: r.i64()? },
            9 => Op::RemoveXattr { ino: r.u64()?, name: r.string()?, now: r.i64()? },
            10 => Op::MakeHot { ino: r.u64()?, now: r.i64()? },
            11 => Op::WriteMeta { ino: r.u64()?, end: r.u64()?, now: r.i64()? },
            t @ (12 | 16) => {
                let (ino, size, mode, uid, gid, mtime_ns, flags, atime_ns, now) = (r.u64()?, r.opt64()?, r.opt32()?, r.opt32()?, r.opt32()?, r.opt64()?.map(|v| v as i64), r.opt32()?, r.opt64()?.map(|v| v as i64), r.i64()?);
                let btime_ns = if t == 16 { Some(r.i64()?) } else { None };
                Op::SetAttr { ino, attr: SetAttr { size, mode, uid, gid, mtime_ns, flags, atime_ns, btime_ns }, now }
            }
            13 => Op::CowRange { ino: r.u64()?, off: r.u64()?, len: r.u64()?, now: r.i64()? },
            14 => Op::CowAppend { ino: r.u64()?, off: r.u64()?, end: r.u64()?, now: r.i64()? },
            15 => {
                let (parent, name, ad, target, n) = (r.u64()?, r.bytes()?, r.u64()?, r.u64()?, r.u32()?);
                let mut xattrs = Vec::with_capacity(n.min(256) as usize);
                for _ in 0..n {
                    xattrs.push((r.string()?, r.bytes()?));
                }
                Op::Absorb { parent, name, ad, target, xattrs, now: r.i64()? }
            }
            17 => {
                let (ino, hot, base) = (r.u64()?, r.u8()? != 0, r.u64()?);
                let n = r.u32()? as usize;
                // (Counts are bounded by the record itself, not trusted for the allocation.)
                let mut extents = Vec::with_capacity(n.min(b.len() / 36));
                for _ in 0..n {
                    extents.push((r.id()?, r.u32()?));
                }
                let n = r.u32()? as usize;
                let mut new_chunks = Vec::with_capacity(n.min(b.len() / 52));
                for _ in 0..n {
                    let id = r.id()?;
                    new_chunks.push((id, Loc { segment: r.u32()?, offset: r.u64()?, stored_len: r.u32()?, raw_len: r.u32()? }));
                }
                Op::Append { ino, hot, base, extents, new_chunks }
            }
            19 => Op::Swap { a_dir: r.u64()?, a_name: r.bytes()?, b_dir: r.u64()?, b_name: r.bytes()?, now: r.i64()? },
            20 => {
                let (src, parent, name, ino) = (r.u64()?, r.u64()?, r.bytes()?, r.u64()?);
                let mut v = [None; 4];
                for x in v.iter_mut() {
                    *x = match r.u8()? { 0 => None, 1 => Some(r.u32()?), t => bail!("bad clone attribute tag {t}") };
                }
                Op::Clone { src, parent, name, ino, attr: CloneAttr { mode: v[0], uid: v[1], gid: v[2], flags: v[3] }, now: r.i64()? }
            }
            18 => {
                let n = r.u32()? as usize;
                let mut files = Vec::with_capacity(n.min(b.len() / 17));
                for _ in 0..n {
                    let (ino, size) = (r.u64()?, r.u64()?);
                    let body = match r.u8()? {
                        0 => SmallBody::Inline(r.bytes()?),
                        1 => {
                            let k = r.u32()? as usize;
                            let mut e = Vec::with_capacity(k.min(b.len() / 36));
                            for _ in 0..k {
                                e.push((r.id()?, r.u32()?));
                            }
                            SmallBody::Extents(e)
                        }
                        t => bail!("unknown small-file body {t}"),
                    };
                    files.push((ino, size, body));
                }
                let n = r.u32()? as usize;
                let mut new_chunks = Vec::with_capacity(n.min(b.len() / 52));
                for _ in 0..n {
                    let id = r.id()?;
                    new_chunks.push((id, Loc { segment: r.u32()?, offset: r.u64()?, stored_len: r.u32()?, raw_len: r.u32()? }));
                }
                Op::SealSmall { files, new_chunks }
            }
            t => bail!("unknown log op {t}"),
        })
    }
}

/// Record framing: u32 payload length, u64 seq, u64 xxh3(payload), payload.
const REC_HDR: usize = 20;

/// The append-only intent log.
struct Log {
    file: Arc<File>,
    /// Append position (the file may be longer: the mapped region, stale records after a
    /// checkpoint — see `LogMap`).
    len: u64,
    /// Length at the last fsync (a simulated crash truncates back to it).
    synced_len: u64,
    /// Bumped whenever the log is truncated (a checkpoint made its records redundant).
    generation: u64,
    /// The first `LOG_MAP` bytes of the file, mapped (None: every record is pwritten).
    map: Option<Arc<LogMap>>,
}

/// Bytes of the intent log appended through a shared mapping instead of a pwrite per record.
///
/// A record lands in the file's page cache by a memcpy — exactly where a pwrite puts it, so a
/// killed process leaves it behind the same way — without a system call and without waiting
/// on the file while the committer flushes it (measured: the append was 8.9 µs of a ~31 µs
/// mutation during a copy of small files). `sync_log` writes the mapped range with
/// msync(MS_SYNC) before its fsync / barrier / full flush, so the flush strengths mean what they
/// meant. The region is preallocated (F_PREALLOCATE): write-back can never meet ENOSPC and the
/// mapping never extends past EOF (no SIGBUS). It is fixed for the journal's lifetime, so a
/// flush reads it without the log lock. Records beyond it are pwritten as before (the periodic
/// checkpoint truncates the log long before, normally). After a checkpoint the region is reused
/// from offset 0: the older records behind the new ones carry sequence numbers the durable
/// commit covers, which replay skips, and a torn boundary stops it (read_log).
const LOG_MAP: u64 = 16 << 20;

struct LogMap {
    ptr: *mut u8,
}

// SAFETY: the mapping lives as long as the `LogMap`; writes happen under the log lock, msync
// reads concurrently (page-level, as the kernel's own write-back would).
unsafe impl Send for LogMap {}
unsafe impl Sync for LogMap {}

impl Drop for LogMap {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.ptr as *mut libc::c_void, LOG_MAP as usize) };
    }
}

impl LogMap {
    /// Preallocates and maps the log's first `LOG_MAP` bytes; None where that fails (a full
    /// volume, a file system without F_PREALLOCATE): records are then pwritten.
    fn new(file: &File) -> Option<LogMap> {
        if std::env::var_os("KRAKEN_LOG_PWRITE").is_some() {
            return None;
        }
        let fd = file.as_raw_fd();
        let len = file.metadata().ok()?.len();
        if len < LOG_MAP {
            let mut fst = libc::fstore_t { fst_flags: libc::F_ALLOCATEALL, fst_posmode: libc::F_PEOFPOSMODE, fst_offset: 0, fst_length: (LOG_MAP - len) as libc::off_t, fst_bytesalloc: 0 };
            if unsafe { libc::fcntl(fd, libc::F_PREALLOCATE, &mut fst) } == -1 {
                return None;
            }
            file.set_len(LOG_MAP).ok()?;
        }
        let p = unsafe { libc::mmap(std::ptr::null_mut(), LOG_MAP as usize, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0) };
        (p != libc::MAP_FAILED).then_some(LogMap { ptr: p as *mut u8 })
    }

    /// msync(MS_SYNC) of the mapped part of [from, to).
    fn sync(&self, from: u64, to: u64) -> io::Result<()> {
        let to = to.min(LOG_MAP);
        if from >= to {
            return Ok(());
        }
        let page = 16384u64;
        let a = from / page * page;
        if unsafe { libc::msync(self.ptr.add(a as usize) as *mut libc::c_void, (to - a) as usize, libc::MS_SYNC) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Single-pass scan of a log image: returns `(valid_end, records_after)` where `valid_end` is the
/// append position after a restart and `records_after` are the contiguous records with `seq > after`.
fn scan_log(buf: &[u8], after: u64) -> (usize, Vec<(u64, Op)>) {
    let mut out = vec![];
    let mut off = 0usize;
    let mut gap = false;
    while off + REC_HDR <= buf.len() {
        let len = u32::from_le_bytes(buf[off..off + 4].try_into().unwrap()) as usize;
        if len == 0 {
            break;
        }
        let seq = u64::from_le_bytes(buf[off + 4..off + 12].try_into().unwrap());
        let sum = u64::from_le_bytes(buf[off + 12..off + 20].try_into().unwrap());
        let Some(payload) = buf.get(off + REC_HDR..off + REC_HDR + len) else { break };
        if xxhash_rust::xxh3::xxh3_64(payload) != sum {
            break;
        }
        let Ok(op) = wire::decode(payload) else { break };
        if !gap && seq > after {
            if out.last().is_some_and(|(s, _)| *s + 1 != seq) {
                gap = true;
            } else {
                out.push((seq, op));
            }
        }
        off += REC_HDR + len;
    }
    (off, out)
}

/// O(1) live space counters for STATFS (logical bytes of regular files, total inodes),
/// maintained incrementally on every mutation and persisted into SUPER on checkpoints.
pub struct StatfsCounters {
    pub logical: AtomicU64,
    pub inodes: AtomicU64,
    /// True when opened from a store without matching `statfs_seq` (or after partial replay):
    /// `compute_stats` calibrates exact totals and clears this flag.
    pub needs_sync: AtomicBool,
    /// True once exact totals are known and not yet persisted into SUPER.
    pub dirty_persist: AtomicBool,
    /// Signed deltas applied while a `compute_stats` snapshot is in flight (prevents drift or
    /// clamping during calibration).
    pub cal_logical: AtomicI64,
    pub cal_inodes: AtomicI64,
}

impl StatfsCounters {
    pub fn new(logical: u64, inodes: u64, needs_sync: bool, dirty_persist: bool) -> Self {
        Self {
            logical: AtomicU64::new(logical),
            inodes: AtomicU64::new(inodes),
            needs_sync: AtomicBool::new(needs_sync),
            dirty_persist: AtomicBool::new(dirty_persist),
            cal_logical: AtomicI64::new(0),
            cal_inodes: AtomicI64::new(0),
        }
    }

    /// Applies signed deltas (call under `Journal::wlock`).
    pub fn apply(&self, delta_logical: i64, delta_inodes: i64) {
        if delta_logical != 0 {
            let cur = self.logical.load(SeqCst);
            self.logical.store(cur.saturating_add_signed(delta_logical), SeqCst);
            self.cal_logical.fetch_add(delta_logical, SeqCst);
        }
        if delta_inodes != 0 {
            let cur = self.inodes.load(SeqCst);
            self.inodes.store(cur.saturating_add_signed(delta_inodes), SeqCst);
            self.cal_inodes.fetch_add(delta_inodes, SeqCst);
        }
    }
}

#[derive(Debug, Default)]
pub struct BackendStats {
    pub syncs: AtomicU64,
    pub sync_ns: AtomicU64,
    pub writes: AtomicU64,
    pub write_bytes: AtomicU64,
}

#[derive(Debug)]
struct Backend {
    file: File,
    mode: Arc<AtomicU8>,
    stats: Arc<BackendStats>,
}

impl StorageBackend for Backend {
    fn len(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> io::Result<()> {
        self.file.read_exact_at(out, offset)
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        if self.mode.load(Relaxed) == CRASHED {
            return Ok(());
        }
        self.file.set_len(len)
    }
    fn sync_data(&self) -> io::Result<()> {
        let fd = self.file.as_raw_fd();
        let t0 = Instant::now();
        self.stats.syncs.fetch_add(1, Relaxed);
        let _t = Timer(&self.stats.sync_ns, t0);
        let mode = match self.mode.load(Relaxed) {
            0 => SyncMode::Plain,
            1 => SyncMode::Barrier,
            CRASHED => return Ok(()),
            _ => SyncMode::Full,
        };
        let p = super::ioprof::start();
        let r = sync_fd(fd, mode);
        super::ioprof::flush(super::ioprof::Site::Redb, mode, p);
        r
    }
    fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        if self.mode.load(Relaxed) == CRASHED {
            return Ok(());
        }
        self.stats.writes.fetch_add(1, Relaxed);
        self.stats.write_bytes.fetch_add(data.len() as u64, Relaxed);
        self.file.write_all_at(data, offset)
    }
    fn close(&self) -> io::Result<()> {
        self.file.unlock()
    }
}

/// Counts a durable commit in progress for its lifetime (`Journal::committing`).
pub(crate) struct Committing<'a>(&'a AtomicU64);

impl<'a> Committing<'a> {
    pub(crate) fn new(c: &'a AtomicU64) -> Self {
        c.fetch_add(1, SeqCst);
        Committing(c)
    }
}

impl Drop for Committing<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, SeqCst);
    }
}

struct Timer<'a>(&'a AtomicU64, Instant);
impl Drop for Timer<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(self.1.elapsed().as_nanos() as u64, Relaxed);
    }
}

/// Opens (or creates) the metadata DB with the selectable-flush backend. The exclusive file lock
/// redb's own backend takes is taken here too: one process per store.
pub fn open_db(path: &Path, create: bool, cache_bytes: usize) -> Result<(Database, Arc<AtomicU8>, Arc<BackendStats>)> {
    let file = std::fs::OpenOptions::new().read(true).write(true).create(create).truncate(false).open(path)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Err(DatabaseError::DatabaseAlreadyOpen.into()),
        Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
    }
    let mode = Arc::new(AtomicU8::new(SyncMode::Full as u8));
    let stats = Arc::new(BackendStats::default());
    let db = Database::builder().set_cache_size(cache_bytes).create_with_backend(Backend { file, mode: mode.clone(), stats: stats.clone() })?;
    Ok((db, mode, stats))
}

/// Upper bound for folding `WriteMeta`-only log records into redb (see the module doc).
pub const LAZY_CHECKPOINT: Duration = Duration::from_secs(30);

/// Group-commit tuning.
#[derive(Clone, Debug)]
pub struct CommitConfig {
    /// Upper bound on how long a metadata change stays unpersisted (default 50 ms): the
    /// background thread flushes the intent log this often when there is anything new.
    pub interval: Duration,
    /// Flush used by that periodic log flush (default F_FULLFSYNC: power-loss durable).
    pub periodic: SyncMode,
    /// Flush used when a caller asks for durability — fsync(), NFS COMMIT or a FILE_SYNC write.
    /// Default fsync(2): the same guarantee macOS gives every application's `fsync()`; the next
    /// periodic flush (≤ `interval` later) upgrades it to F_FULLFSYNC.
    pub forced: SyncMode,
    /// How often the log is folded into a durable redb commit (F_FULLFSYNC) and truncated
    /// (default 1 s, or earlier once the log exceeds 64 MB). Bounds replay work at open.
    pub checkpoint: Duration,
}

impl Default for CommitConfig {
    fn default() -> Self {
        Self { interval: Duration::from_millis(50), periodic: SyncMode::Full, forced: SyncMode::Plain, checkpoint: Duration::from_secs(1) }
    }
}

#[derive(Default, Debug, Clone)]
pub struct CommitStats {
    pub mutations: u64,
    /// Durable redb commits (checkpoints) made by the background committer.
    pub periodic_commits: u64,
    /// Intent-log flushes made by the background committer.
    pub log_flushes: u64,
    /// Flushes requested by callers (fsync / NFS COMMIT / FILE_SYNC writes).
    pub forced_commits: u64,
    pub commit_ns: u64,
    /// Backend: flush calls, time in them, page writes, bytes written.
    pub file_syncs: u64,
    pub file_sync_ns: u64,
    pub file_writes: u64,
    pub file_write_bytes: u64,
}

/// The redb database, closable while shared. redb records a clean close only when the
/// `Database` is dropped (it clears the header's recovery flag); a process that ends with
/// `exit()` while the store is still referenced never drops it, and the next open then repairs
/// the whole file — measured ~27 s for the 2.3 GB metadata of a 900 000-file disk, i.e. that long
/// without a disk after every restart. `close` (from `Store::shutdown`, after the final
/// checkpoint) drops it; later transactions fail with `DatabaseClosed`.
pub struct Db(std::sync::RwLock<Option<Database>>);

impl Db {
    pub fn new(db: Database) -> Self {
        Db(std::sync::RwLock::new(Some(db)))
    }

    pub fn begin_read(&self) -> Result<redb::ReadTransaction, redb::TransactionError> {
        match self.0.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
            Some(db) => redb::ReadableDatabase::begin_read(db),
            None => Err(redb::TransactionError::Storage(redb::StorageError::DatabaseClosed)),
        }
    }

    pub fn begin_write(&self) -> Result<redb::WriteTransaction, redb::TransactionError> {
        match self.0.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
            Some(db) => db.begin_write(),
            None => Err(redb::TransactionError::Storage(redb::StorageError::DatabaseClosed)),
        }
    }

    /// Compacts the redb database file in place (requires no active read/write transactions).
    pub fn compact(&self) -> Result<bool, redb::CompactionError> {
        let mut guard = self.0.write().unwrap_or_else(|e| e.into_inner());
        match guard.as_mut() {
            Some(db) => db.compact(),
            None => Err(redb::CompactionError::Storage(redb::StorageError::DatabaseClosed)),
        }
    }

    /// Drops the database: redb writes its clean-shutdown header (deferred until a write
    /// transaction still in flight ends). Idempotent.
    pub fn close(&self) {
        let db = self.0.write().unwrap_or_else(|e| e.into_inner()).take();
        drop(db);
    }
}

pub struct Journal {
    pub db: Db,
    mode: Arc<AtomicU8>,
    backend: Arc<BackendStats>,
    log: Mutex<Log>,
    /// Serializes log flushes (callers arriving during a flush share the next one).
    log_sync: Mutex<()>,
    /// Serializes mutation transactions together with the cache updates that follow them.
    pub wlock: Mutex<()>,
    /// Sequence number of the last committed (possibly non-durable) mutation.
    applied: AtomicU64,
    /// Sequence number of the last mutation that must be flushed within `interval` (every op
    /// except `WriteMeta`, see the module doc).
    applied_critical: AtomicU64,
    /// All mutations with seq <= redb_durable are in a durable redb commit.
    redb_durable: AtomicU64,
    /// Per flush strength (`SyncMode as usize`): all mutations with seq <= durable_at[m] are
    /// recoverable by a flush at least that strong (a log flush, or a durable redb commit, which
    /// counts as `Full`). durable_at[Plain] is "recoverable" at all.
    durable_at: [AtomicU64; 3],
    /// Serializes durable commits; waiters re-check `durable` after acquiring (group commit).
    force: Mutex<()>,
    /// Durable redb commits in progress (they hold `wlock` across a drive flush: every mutation
    /// waits meanwhile). Front-ends read it to keep such waits off threads that must not block.
    pub committing: AtomicU64,
    /// The segments `Append` records point into (W3: synced before a flush covering one).
    segs: Arc<Segments>,
    /// Sequence number of the last applied `Append`.
    append_hi: AtomicU64,
    /// Per strength: every `Append` with seq <= segs_synced[m] has its records synced at least
    /// that strongly.
    segs_synced: [AtomicU64; 3],
    /// (seq, path): hot files to delete once seq is durable, subject to a liveness check.
    deferred: Mutex<Vec<(u64, u64, PathBuf)>>,
    pub cfg: Mutex<CommitConfig>,
    pub committer: Mutex<Option<std::thread::Thread>>,
    pub shutdown: AtomicBool,
    stats: Mutex<CommitStats>,
    /// Per-store space/poisoning tracker.
    space: Arc<super::space::Space>,
    /// O(1) STATFS counters persisted alongside `commit_seq`.
    pub statfs: StatfsCounters,
    /// Records decoded once during `Journal::new`, consumed by `replay_log` without a second read.
    pending_replay: Mutex<Option<Vec<(u64, Op)>>>,
}

impl Journal {
    /// `commit_seq`: the sequence number of the last durable redb commit (from SUPER).
    pub fn new(db: Database, mode: Arc<AtomicU8>, backend: Arc<BackendStats>, log_path: &Path, commit_seq: u64, segs: Arc<Segments>, space: Arc<super::space::Space>, statfs: StatfsCounters) -> Result<Self> {
        let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(log_path)?;
        let file_len = file.metadata()?.len();
        // Fast path for a clean reopen: if the log is shorter than a header or starts
        // with a zero-length sentinel (written by `after_durable_commit`), skip reading
        // the full 16 MiB preallocated mapped region. Otherwise decode once for both
        // `valid_end` and `replay_log`.
        let (log_len, pending) = if file_len < REC_HDR as u64 {
            (0u64, vec![])
        } else {
            let mut first = [0u8; 4];
            file.read_exact_at(&mut first, 0)?;
            if u32::from_le_bytes(first) == 0 {
                (0u64, vec![])
            } else {
                let mut img = vec![0u8; file_len as usize];
                file.read_exact_at(&mut img, 0)?;
                let (end, recs) = scan_log(&img, commit_seq);
                (end as u64, recs)
            }
        };
        let map = LogMap::new(&file).map(Arc::new);
        Ok(Self {
            db: Db::new(db),
            mode,
            backend,
            log: Mutex::new(Log { file: Arc::new(file), len: log_len, synced_len: log_len, generation: 0, map }),
            log_sync: Mutex::new(()),
            wlock: Mutex::new(()),
            applied: AtomicU64::new(commit_seq),
            applied_critical: AtomicU64::new(commit_seq),
            redb_durable: AtomicU64::new(commit_seq),
            durable_at: std::array::from_fn(|_| AtomicU64::new(commit_seq)),
            force: Mutex::new(()),
            committing: AtomicU64::new(0),
            segs,
            append_hi: AtomicU64::new(0),
            segs_synced: std::array::from_fn(|_| AtomicU64::new(commit_seq)),
            deferred: Mutex::new(Vec::new()),
            cfg: Mutex::new(CommitConfig::default()),
            committer: Mutex::new(None),
            shutdown: AtomicBool::new(false),
            stats: Mutex::new(CommitStats::default()),
            space,
            statfs,
            pending_replay: Mutex::new(Some(pending)),
        })
    }

    /// Sequence number the next mutation gets (call with `wlock` held).
    pub fn next_seq(&self) -> u64 {
        self.applied.load(SeqCst) + 1
    }

    /// Called with `wlock` held, after a non-durable mutation committed: appends its record to
    /// the intent log (not fsynced) and publishes the sequence number.
    pub fn note_applied(&self, seq: u64, op: Option<&Op>) -> Result<()> {
        if let Some(op) = op {
            if self.mode.load(Relaxed) != CRASHED {
                let payload = wire::encode(op);
                let mut rec = Vec::with_capacity(REC_HDR + payload.len());
                rec.extend_from_slice(&(payload.len() as u32).to_le_bytes());
                rec.extend_from_slice(&seq.to_le_bytes());
                rec.extend_from_slice(&xxhash_rust::xxh3::xxh3_64(&payload).to_le_bytes());
                rec.extend_from_slice(&payload);
                let mut log = self.log.lock().unwrap();
                let at = log.len;
                match &log.map {
                    // SAFETY: [at, at + rec.len()) lies inside the mapping.
                    Some(m) if at + rec.len() as u64 <= LOG_MAP => unsafe { std::ptr::copy_nonoverlapping(rec.as_ptr(), m.ptr.add(at as usize), rec.len()) },
                    _ => log.file.write_all_at(&rec, at)?,
                }
                log.len += rec.len() as u64;
            }
        }
        self.stats.lock().unwrap().mutations += 1;
        if !matches!(op, Some(Op::WriteMeta { .. } | Op::CowAppend { .. } | Op::Append { .. } | Op::SealSmall { .. })) {
            self.applied_critical.store(seq, SeqCst);
        }
        // (Both reference segment records: W3.)
        if matches!(op, Some(Op::Append { .. } | Op::SealSmall { .. })) {
            self.append_hi.store(seq, SeqCst);
        }
        self.applied.store(seq, SeqCst);
        Ok(())
    }

    /// W3: before a flush of strength `mode` makes every mutation up to `covered` recoverable,
    /// the records of the `Append`s among them are synced at least as strongly. `seg_mode` is
    /// what the segments need: the flush's own strength, or `Barrier` in front of a full flush
    /// (the barrier orders the records before the flush's writes, whose drive-cache flush then
    /// makes them durable too). Every `Append` up to `covered` had its records in the segment
    /// fd before it was logged (W2), so one sync of the open segment covers them all (rotated
    /// segments got their barrier at rotation). Cheap when there is nothing to do.
    pub fn sync_appends(&self, covered: u64, seg_mode: SyncMode) -> Result<()> {
        if self.append_hi.load(SeqCst) <= self.segs_synced[seg_mode as usize].load(SeqCst) || self.crashed() {
            return Ok(());
        }
        self.segs.sync(seg_mode)?;
        for m in levels(seg_mode) {
            self.segs_synced[m].fetch_max(covered, SeqCst);
        }
        Ok(())
    }

    /// Syncs the open segment with `mode` — records about to be referenced by a durable commit
    /// (`Barrier`, see segment.rs) — and notes that this also covers the records of every
    /// `Append` applied so far (they were in the fd before their log record, W2), so the
    /// commit's own `sync_appends` has nothing left to do (it may run under `seal_gate`).
    pub fn sync_segments(&self, mode: SyncMode) -> Result<()> {
        let covered = self.applied.load(SeqCst);
        self.segs.sync(mode)?;
        for m in levels(mode) {
            self.segs_synced[m].fetch_max(covered, SeqCst);
        }
        Ok(())
    }

    /// Consumes records decoded during `Journal::new` (avoids scanning the log a second time on open).
    pub fn take_pending_replay(&self, after: u64) -> Result<Vec<(u64, Op)>> {
        if let Some(records) = self.pending_replay.lock().unwrap().take() {
            return Ok(records);
        }
        self.read_log(after)
    }

    /// Resets the log when open found only already-committed records (`seq <= commit_seq`), so
    /// new records start at offset 0 and the next reopen sees the synced zero sentinel.
    pub fn reset_empty_log(&self) {
        let mut log = self.log.lock().unwrap();
        if log.len > 0 && self.mode.load(Relaxed) != CRASHED {
            let zero = [0u8; REC_HDR];
            match &log.map {
                Some(m) => {
                    // SAFETY: [0, REC_HDR) lies inside the LOG_MAP mapping.
                    unsafe { std::ptr::copy_nonoverlapping(zero.as_ptr(), m.ptr, REC_HDR) };
                    let _ = m.sync(0, REC_HDR as u64);
                    if log.len > LOG_MAP {
                        let _ = log.file.set_len(LOG_MAP);
                    }
                }
                None => {
                    let _ = log.file.set_len(0);
                }
            }
            log.len = 0;
            log.synced_len = 0;
            log.generation += 1;
        }
    }

    /// Records (seq, op) in the log beyond `after`, in order, up to the first torn/corrupt one.
    pub fn read_log(&self, after: u64) -> Result<Vec<(u64, Op)>> {
        let log = self.log.lock().unwrap();
        let mut buf = vec![0u8; log.len as usize];
        log.file.read_exact_at(&mut buf, 0)?;
        // (The unified buffer cache: a read sees what the mapping wrote.)
        Ok(scan_log(&buf, after).1)
    }

    /// A periodic redb commit is due.
    pub fn is_dirty(&self) -> bool {
        self.applied.load(SeqCst) > self.redb_durable.load(SeqCst)
    }

    /// A mutation that the periodic flusher must make recoverable within `interval` at `mode` strength.
    pub fn log_dirty_critical(&self, mode: SyncMode) -> bool {
        self.applied_critical.load(SeqCst) > self.durable_at[mode as usize].load(SeqCst)
    }

    /// A periodic redb checkpoint is due for something other than `WriteMeta` records.
    pub fn is_dirty_critical(&self) -> bool {
        self.applied_critical.load(SeqCst) > self.redb_durable.load(SeqCst)
    }

    /// Cheap durability for everything applied so far: flush the intent log. Mutations keep
    /// running during the flush (neither `wlock` nor the log lock is held); callers that arrive
    /// meanwhile coalesce into the next flush — of at least their strength: a record covered
    /// by a plain fsync is flushed again for a caller that needs a barrier or a full flush.
    pub fn sync_log(&self, mode: SyncMode, periodic: bool) -> Result<()> {
        let target = self.applied.load(SeqCst);
        let done = &self.durable_at[mode as usize];
        if done.load(SeqCst) >= target {
            return Ok(());
        }
        let _s = self.log_sync.lock().unwrap();
        if done.load(SeqCst) >= target {
            return Ok(());
        }
        let t0 = Instant::now();
        let (file, len, generation, covered, map, from) = {
            let log = self.log.lock().unwrap();
            // Every seq <= applied has its record in the file already (appended before publish).
            (log.file.clone(), log.len, log.generation, self.applied.load(SeqCst), log.map.clone(), log.synced_len)
        };
        if self.mode.load(Relaxed) != CRASHED {
            // W3: the records of the `Append`s this flush makes recoverable first.
            self.sync_appends(covered, if mode == SyncMode::Full { SyncMode::Barrier } else { mode })?;
            let p = super::ioprof::start();
            // Mapped records are dirty pages of the mapping: written out first, then the flush
            // of the requested strength (which also covers the pwritten tail, if any).
            if let Some(m) = &map {
                m.sync(if generation == self.log.lock().unwrap().generation { from } else { 0 }, len)?;
            }
            sync_fd(file.as_raw_fd(), mode)?;
            super::ioprof::flush(super::ioprof::Site::Log, mode, p);
        }
        {
            let mut log = self.log.lock().unwrap();
            if log.generation == generation {
                log.synced_len = log.synced_len.max(len);
            }
        }
        for m in levels(mode) {
            self.durable_at[m].fetch_max(covered, SeqCst);
        }
        let mut st = self.stats.lock().unwrap();
        if periodic { st.log_flushes += 1 } else { st.forced_commits += 1 }
        st.commit_ns += t0.elapsed().as_nanos() as u64;
        Ok(())
    }

    pub fn log_len(&self) -> u64 {
        self.log.lock().unwrap().len
    }

    /// Call with `wlock` held right after a durable redb commit covering `covered` (preceded by
    /// `sync_appends(covered, Barrier)`: the commit's F_FULLFSYNC made those records durable).
    pub fn after_durable_commit(&self, covered: u64) {
        self.redb_durable.fetch_max(covered, SeqCst);
        for m in 0..3 {
            self.durable_at[m].fetch_max(covered, SeqCst);
            self.segs_synced[m].fetch_max(covered, SeqCst);
        }
        let mut log = self.log.lock().unwrap();
        if log.len > 0 && self.mode.load(Relaxed) != CRASHED {
            // Write and flush a zero sentinel at offset 0 so a reopen detects an empty log in 4
            // bytes instead of reading the full 16 MiB preallocated region; a mapped log keeps its
            // preallocated region and loses only a pwritten tail.
            let zero = [0u8; REC_HDR];
            match &log.map {
                Some(m) => {
                    // SAFETY: [0, REC_HDR) lies inside the LOG_MAP mapping.
                    unsafe { std::ptr::copy_nonoverlapping(zero.as_ptr(), m.ptr, REC_HDR) };
                    let _ = m.sync(0, REC_HDR as u64);
                    if log.len > LOG_MAP {
                        let _ = log.file.set_len(LOG_MAP);
                    }
                }
                None => {
                    let _ = log.file.set_len(0);
                }
            }
        }
        log.len = 0;
        log.synced_len = 0;
        log.generation += 1;
    }

    /// Queue `path` (the hot file of `ino`) for deletion once mutation `seq` is durable.
    pub fn defer_delete(&self, seq: u64, ino: u64, path: PathBuf) {
        self.deferred.lock().unwrap().push((seq, ino, path));
    }

    pub fn has_deferred_deletes(&self) -> bool {
        !self.deferred.lock().unwrap().is_empty()
    }

    pub fn stats(&self) -> CommitStats {
        let mut s = self.stats.lock().unwrap().clone();
        s.file_syncs = self.backend.syncs.load(Relaxed);
        s.file_sync_ns = self.backend.sync_ns.load(Relaxed);
        s.file_writes = self.backend.writes.load(Relaxed);
        s.file_write_bytes = self.backend.write_bytes.load(Relaxed);
        s
    }

    /// Periodic (or shutdown) durable redb commit of every mutation applied so far; truncates
    /// the intent log afterwards. Concurrent callers coalesce.
    pub fn sync(&self, mode: SyncMode, periodic: bool) -> Result<()> {
        self.sync_inner(mode, periodic).inspect_err(|e| self.space.note_error(e))
    }

    fn sync_inner(&self, mode: SyncMode, periodic: bool) -> Result<()> {
        let target = self.applied.load(SeqCst);
        if self.redb_durable.load(SeqCst) >= target && !self.statfs.dirty_persist.load(SeqCst) {
            return Ok(());
        }
        let _f = self.force.lock().unwrap();
        if self.redb_durable.load(SeqCst) >= target && !self.statfs.dirty_persist.load(SeqCst) {
            return Ok(());
        }
        let t0 = Instant::now();
        let _committing = Committing::new(&self.committing);
        // W3: the records of the logged `Append`s this commit persists first — outside `wlock`
        // (mutations keep running), then for one applied meanwhile (rare) under it.
        let seg_mode = if mode == SyncMode::Full { SyncMode::Barrier } else { mode };
        self.sync_appends(self.applied.load(SeqCst), seg_mode)?;
        let _w = self.wlock.lock().unwrap();
        let covered = self.applied.load(SeqCst);
        self.sync_appends(covered, seg_mode)?;
        let mut tx = self.db.begin_write()?;
        tx.set_durability(Durability::Immediate)?;
        // Quick repair: the commit also saves redb's allocator state (and commits in two phases),
        // so opening after a crash, kill -9 or power loss takes a moment instead of walking the
        // whole metadata file (~27–38 s for 2.4 GB, measured at login). Costs one more flush a
        // checkpoint, off the request path.
        tx.set_quick_repair(true);
        let persist_statfs = !self.statfs.needs_sync.load(SeqCst);
        {
            let mut sup = tx.open_table(crate::meta::SUPER)?;
            sup.insert("commit_seq", covered)?;
            if persist_statfs {
                sup.insert("statfs_logical", self.statfs.logical.load(SeqCst))?;
                sup.insert("statfs_inodes", self.statfs.inodes.load(SeqCst))?;
                sup.insert("statfs_seq", covered)?;
            }
        }
        self.mode.compare_exchange(SyncMode::Full as u8, mode as u8, SeqCst, SeqCst).ok();
        let r = tx.commit();
        self.mode.compare_exchange(mode as u8, SyncMode::Full as u8, SeqCst, SeqCst).ok();
        r?;
        if persist_statfs {
            self.statfs.dirty_persist.store(false, SeqCst);
        }
        self.after_durable_commit(covered);
        let mut st = self.stats.lock().unwrap();
        if periodic { st.periodic_commits += 1 } else { st.forced_commits += 1 }
        st.commit_ns += t0.elapsed().as_nanos() as u64;
        Ok(())
    }

    /// Hot-file deletions whose mutation is durable by now (the caller applies them).
    pub fn take_ready(&self) -> Vec<(u64, PathBuf)> {
        let durable = self.durable_at[SyncMode::Barrier as usize].load(SeqCst);
        let mut d = self.deferred.lock().unwrap();
        let mut ready = vec![];
        let mut i = 0;
        while i < d.len() {
            if d[i].0 <= durable {
                let (_, ino, p) = d.swap_remove(i);
                ready.push((ino, p));
            } else {
                i += 1;
            }
        }
        ready
    }

    /// Simulated crash: the metadata file stops receiving writes and flushes, and the intent
    /// log loses its unsynced tail (as it would in a kernel panic or power loss) — or, with
    /// `keep_log`, keeps everything written to it (a killed process: the page cache survives).
    pub fn crash(&self, keep_log: bool) {
        let _w = self.wlock.lock().unwrap();
        self.mode.store(CRASHED, SeqCst);
        self.shutdown.store(true, SeqCst);
        if !keep_log {
            let mut log = self.log.lock().unwrap();
            let synced = log.synced_len;
            match &log.map {
                Some(m) => {
                    // The unsynced part of the mapped region reads as zeros (what a lost write
                    // leaves), and a pwritten tail goes.
                    let to = log.len.min(LOG_MAP);
                    if synced < to {
                        unsafe { std::ptr::write_bytes(m.ptr.add(synced as usize), 0, (to - synced) as usize) };
                    }
                    let _ = log.file.set_len(synced.max(LOG_MAP));
                }
                None => {
                    let _ = log.file.set_len(synced);
                }
            }
            log.len = synced;
        }
    }

    pub fn crashed(&self) -> bool {
        self.mode.load(SeqCst) == CRASHED
    }

    /// Everything applied so far (call with `wlock` held before a durable commit that will
    /// cover it; pass the value to `after_durable_commit` once that commit returned).
    pub fn durable_snapshot(&self) -> u64 {
        self.applied.load(SeqCst)
    }
}
