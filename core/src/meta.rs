//! Metadata schema (redb: copy-on-write B-trees, atomic commits, checksummed pages).
//!
//! Data records live in segments; the DB only maps names → inodes → extents → chunk ids →
//! locations. All mutations of one logical operation go into one write transaction, and a
//! transaction may only reference records whose segment has already been fsynced.

use crate::segment::{ChunkId, Loc};
use anyhow::{bail, Result};
use redb::TableDefinition;

pub const ROOT_INO: u64 = 1;
/// 1: read-only import format. 2: adds parent pointers + state byte to inodes and the HOT
/// table (writable hybrid volume). 3: adds the OVERLAY table and the inode `cow` bit (range
/// copy-on-write: a sealed file whose written ranges live in a sparse hot overlay) and the
/// RETIRED table (segment compaction). 4: adds the FOLDED name index (case-insensitive,
/// normalization-insensitive lookups, as on APFS). Older stores are migrated in place at open;
/// FOLDED is rebuilt whenever the format is below 4 (a binary of format 3 that opened the store
/// in between, and did not maintain it, writes 3 back). 5: adds the MEDIA table and the inode
/// `media` bit (JPEG files stored as JPEG XL, reconstructed bit-exactly on read); the migration
/// only creates the table — existing data is unchanged, and a format-4 binary refuses the store
/// (it would serve the JPEG XL bytes of a converted file).
pub const FORMAT_VERSION: u64 = 6;

/// chunk id → location (seg u32, off u64, stored u32, raw u32) + refcount u64 + reserved u32
pub const CHUNKS: TableDefinition<&[u8; 32], &[u8; 32]> = TableDefinition::new("chunks");
/// inode → encoded `Inode`
pub const INODES: TableDefinition<u64, &[u8]> = TableDefinition::new("inodes");
/// (parent inode, name) → child inode
pub const DIRENTS: TableDefinition<(u64, &[u8]), u64> = TableDefinition::new("dirents");
/// (parent, `fold_name(name)`) → the name as stored in DIRENTS. Names are stored as given
/// (case-preserving) but looked up like APFS does by default: case- and normalization-
/// insensitively. Programs rely on it — a Unity editor links `@rpath/libpcre2-8.0.dylib`
/// and ships `libPcre2-8.0.dylib`; on a case-sensitive volume it dies in dyld.
pub const FOLDED: TableDefinition<(u64, &[u8]), &[u8]> = TableDefinition::new("folded_names");

/// (parent, folded key) of the rare folded keys held by more than one raw name in a directory —
/// case variants written case-sensitively (a store from before the folded index, an import from
/// a case-sensitive volume). Only for these does removing the key's owner look for an heir among
/// the directory's names; without it every rename/unlink scanned the whole directory (800 µs per
/// rename in a 20 000-name folder). Format 6.
pub const FOLD_VARIANTS: TableDefinition<(u64, &[u8]), u8> = TableDefinition::new("fold_variants");

/// The key a name is compared by: Unicode NFD, lowercased (then NFD again, lowercasing can
/// compose). Non-UTF-8 names fold their ASCII letters only.
pub fn fold_name(name: &[u8]) -> Vec<u8> {
    use unicode_normalization::UnicodeNormalization;
    match std::str::from_utf8(name) {
        Ok(s) if s.is_ascii() => s.to_ascii_lowercase().into_bytes(),
        Ok(s) => s.nfd().collect::<String>().to_lowercase().nfd().collect::<String>().into_bytes(),
        Err(_) => name.to_ascii_lowercase(),
    }
}

/// AppleDouble companions ("._name") the macOS NFS client writes to keep extended attributes on
/// a server without them. Listing them breaks programs that read every file of a directory
/// (KiCad's Python loads every `*.pth` in site-packages and dies on `._distutils-precedence.pth`);
/// they stay reachable by name, which is all the client needs.
pub fn is_appledouble(name: &[u8]) -> bool {
    name.len() > 2 && name.starts_with(b"._")
}
/// (inode, logical offset) → chunk id + length
pub const EXTENTS: TableDefinition<(u64, u64), &[u8; 36]> = TableDefinition::new("extents");
/// inode → small-file data or symlink target (first byte = codec tag, second = level)
pub const INLINE: TableDefinition<u64, &[u8]> = TableDefinition::new("inline");
/// (inode, xattr name) → value
pub const XATTRS: TableDefinition<(u64, &str), &[u8]> = TableDefinition::new("xattrs");
/// counters: next_inode, next_segment, format, commit_seq
pub const SUPER: TableDefinition<&str, u64> = TableDefinition::new("super");
/// inode → hot-state flags, one row per HOT inode (its data lives in `<store>/hot/<ino>`, not
/// in extents). Always changed in the same transaction as the inode's `hot` bit; it lets the
/// sealer and the open-time orphan sweep find hot inodes without scanning every inode.
pub const HOT: TableDefinition<u64, u64> = TableDefinition::new("hot");
/// HOT flag: the sealer measured a gain below its threshold for the current contents; the file
/// stays a plain hot file until it is written again.
pub const HOT_SEAL_DECLINED: u64 = 1;
/// HOT flag: the inode is SEALED but carries a hot overlay (`Inode::cow`): the ranges listed in
/// OVERLAY are served from `<store>/hot/<ino>`, everything else from its extents.
pub const HOT_OVERLAY: u64 = 2;
/// (inode, logical offset) → length: ranges of a sealed inode whose data lives in its hot
/// overlay instead of extents (range copy-on-write). Sorted, disjoint, never adjacent (merged
/// on insert); together with the inode's extents they cover exactly [0, size).
pub const OVERLAY: TableDefinition<(u64, u64), u64> = TableDefinition::new("overlay");
/// inode → media record ([`MediaRow`]): a JPEG stored as JPEG XL (the inode's `media` bit is set
/// and its extents hold the JPEG XL bitstream), or a JPEG the converter declined (not retried
/// while its size and mtime are unchanged). Rows of deleted inodes are ignored and swept by the
/// media job (inode numbers are never reused).
pub const MEDIA: TableDefinition<u64, &[u8]> = TableDefinition::new("media");

/// A row of [`MEDIA`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaRow {
    /// The inode's extents are `jxl_len` bytes of JPEG XL that reconstruct the original file of
    /// `orig_len` bytes (= the inode size) with BLAKE3 `hash`.
    Jxl { orig_len: u64, jxl_len: u64, hash: [u8; 32] },
    /// Conversion refused (libjxl rejected the JPEG, or no gain) for the file as it was.
    Skip { size: u64, mtime_ns: i64 },
}

impl MediaRow {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = vec![];
        match self {
            MediaRow::Jxl { orig_len, jxl_len, hash } => {
                b.push(1);
                b.extend_from_slice(&orig_len.to_le_bytes());
                b.extend_from_slice(&jxl_len.to_le_bytes());
                b.extend_from_slice(hash);
            }
            MediaRow::Skip { size, mtime_ns } => {
                b.push(2);
                b.extend_from_slice(&size.to_le_bytes());
                b.extend_from_slice(&mtime_ns.to_le_bytes());
            }
        }
        b
    }

    pub fn decode(b: &[u8]) -> Result<Self> {
        let u64_at = |i: usize| -> Result<u64> { Ok(u64::from_le_bytes(b.get(i..i + 8).ok_or_else(|| anyhow::anyhow!("short media row"))?.try_into()?)) };
        Ok(match b.first() {
            Some(1) => MediaRow::Jxl { orig_len: u64_at(1)?, jxl_len: u64_at(9)?, hash: b.get(17..49).ok_or_else(|| anyhow::anyhow!("short media row"))?.try_into()? },
            Some(2) => MediaRow::Skip { size: u64_at(1)?, mtime_ns: u64_at(9)? as i64 },
            k => bail!("bad media row kind {k:?}"),
        })
    }
}

/// segment id → file bytes at retirement: segments whose live records compaction moved away
/// (committed in the same transaction as the new locations). Their files are deleted after the
/// commit; if a crash intervenes, at the next open. Rows are removed once the file is gone.
pub const RETIRED: TableDefinition<u32, u64> = TableDefinition::new("retired_segments");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    File = 1,
    Dir = 2,
    Symlink = 3,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inode {
    pub kind: Kind,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub flags: u32,
    pub size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub btime_ns: i64,
    /// Directory: its parent (resolves ".."). File/symlink: the directory it was created in or
    /// last renamed into (informational; hard links may live elsewhere). 0 = unknown (v1).
    pub parent: u64,
    /// Data lives in the hot tier (`<store>/hot/<ino>`) instead of extents/inline.
    pub hot: bool,
    /// Sealed file with a hot overlay: the OVERLAY ranges are read from `<store>/hot/<ino>`
    /// (range copy-on-write after a write to a large sealed file); never set together with `hot`.
    pub cow: bool,
    /// Sealed file stored as JPEG XL (format 5, see [`MEDIA`]): its extents are not its content;
    /// reads reconstruct the original, a data write first restores it. Never set with hot/cow.
    pub media: bool,
    /// Access time as set by the client (records shorter than 72 bytes report mtime).
    pub atime_ns: i64,
}

impl Inode {
    pub const LEN: usize = 72;
    const LEN_V1: usize = 56;
    const LEN_V2: usize = 64;

    pub fn encode(&self) -> [u8; Self::LEN] {
        let mut b = [0u8; Self::LEN];
        b[0] = self.kind as u8;
        b[1] = self.hot as u8 | (self.cow as u8) << 1 | (self.media as u8) << 2;
        b[4..8].copy_from_slice(&self.mode.to_le_bytes());
        b[8..12].copy_from_slice(&self.uid.to_le_bytes());
        b[12..16].copy_from_slice(&self.gid.to_le_bytes());
        b[16..20].copy_from_slice(&self.nlink.to_le_bytes());
        b[20..24].copy_from_slice(&self.flags.to_le_bytes());
        b[24..32].copy_from_slice(&self.size.to_le_bytes());
        b[32..40].copy_from_slice(&self.mtime_ns.to_le_bytes());
        b[40..48].copy_from_slice(&self.ctime_ns.to_le_bytes());
        b[48..56].copy_from_slice(&self.btime_ns.to_le_bytes());
        b[56..64].copy_from_slice(&self.parent.to_le_bytes());
        b[64..72].copy_from_slice(&self.atime_ns.to_le_bytes());
        b
    }

    pub fn decode(b: &[u8]) -> Result<Self> {
        if b.len() < Self::LEN_V1 {
            bail!("short inode record");
        }
        let u32_at = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        let u64_at = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
        Ok(Self {
            kind: match b[0] {
                1 => Kind::File,
                2 => Kind::Dir,
                3 => Kind::Symlink,
                k => bail!("bad inode kind {k}"),
            },
            mode: u32_at(4),
            uid: u32_at(8),
            gid: u32_at(12),
            nlink: u32_at(16),
            flags: u32_at(20),
            size: u64_at(24),
            mtime_ns: u64_at(32) as i64,
            ctime_ns: u64_at(40) as i64,
            btime_ns: u64_at(48) as i64,
            parent: if b.len() >= Self::LEN_V2 { u64_at(56) } else { 0 },
            hot: b[1] & 1 != 0,
            cow: b[1] & 2 != 0,
            media: b[1] & 4 != 0,
            atime_ns: if b.len() >= Self::LEN { u64_at(64) as i64 } else { u64_at(32) as i64 },
        })
    }
}

pub fn encode_chunk(loc: Loc, refs: u64) -> [u8; 32] {
    let mut b = [0u8; 32];
    b[0..4].copy_from_slice(&loc.segment.to_le_bytes());
    b[4..12].copy_from_slice(&loc.offset.to_le_bytes());
    b[12..16].copy_from_slice(&loc.stored_len.to_le_bytes());
    b[16..20].copy_from_slice(&loc.raw_len.to_le_bytes());
    b[20..28].copy_from_slice(&refs.to_le_bytes());
    b
}

pub fn decode_chunk(b: &[u8; 32]) -> (Loc, u64) {
    let loc = Loc {
        segment: u32::from_le_bytes(b[0..4].try_into().unwrap()),
        offset: u64::from_le_bytes(b[4..12].try_into().unwrap()),
        stored_len: u32::from_le_bytes(b[12..16].try_into().unwrap()),
        raw_len: u32::from_le_bytes(b[16..20].try_into().unwrap()),
    };
    (loc, u64::from_le_bytes(b[20..28].try_into().unwrap()))
}

pub fn encode_extent(id: &ChunkId, len: u32) -> [u8; 36] {
    let mut b = [0u8; 36];
    b[..32].copy_from_slice(id);
    b[32..].copy_from_slice(&len.to_le_bytes());
    b
}

pub fn decode_extent(b: &[u8; 36]) -> (ChunkId, u32) {
    (b[..32].try_into().unwrap(), u32::from_le_bytes(b[32..].try_into().unwrap()))
}
