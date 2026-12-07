//! Space map (a DaisyDisk-style view of the volume): for every file and directory its logical
//! size and the bytes it occupies in the store.
//!
//! Attribution: a chunk's record (payload + header) is split evenly between the extents that
//! reference it, so a deduplicated chunk costs each of its N users 1/N and the parts of the whole
//! tree add up to the live segment bytes. Inline data counts its row; a hot file or copy-on-write
//! overlay counts its allocated blocks. Parity, metadata and garbage are not attributed to files
//! (the status shows them). A directory aggregates its subtree; hard links count once per link.
//! AppleDouble companions (`._name`) are included in their directory's totals but neither listed
//! nor counted as files.
//!
//! Granularity: folders and programs, not every file — a volume holds hundreds of thousands of
//! small files. A directory lists its subdirectories and only its large files (>= `LARGE_FILE`
//! and >= 2 % of the directory); all other files of it are one "N files" entry. The map keeps
//! totals for directories and large files only.

use super::*;
use serde::Serialize;
use std::hash::{BuildHasherDefault, Hasher};
use std::os::unix::fs::MetadataExt;

/// Fast non-cryptographic hasher for u64 inodes and already-BLAKE3 ChunkIds inside `usage_map`.
/// Eliminates SipHash overhead across tens of millions of table lookups/insertions.
#[derive(Default)]
struct FastHasher(u64);

impl Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        if bytes.len() >= 8 {
            // ChunkId ([u8; 32]) is already a BLAKE3 digest: its first 8 bytes are uniform.
            let v = u64::from_le_bytes(bytes[..8].try_into().unwrap());
            self.0 = self.0.wrapping_mul(0x517c_c1b7_2722_0a95) ^ v;
        } else {
            let mut h = self.0;
            for &b in bytes {
                h = h.wrapping_mul(0x517c_c1b7_2722_0a95) ^ (b as u64);
            }
            self.0 = h;
        }
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = i.wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

type FastMap<K, V> = std::collections::HashMap<K, V, BuildHasherDefault<FastHasher>>;
type FastSet<K> = std::collections::HashSet<K, BuildHasherDefault<FastHasher>>;

/// Files at least this large (and >= 2 % of their directory) are listed on their own.
pub const LARGE_FILE: u64 = 64 << 20;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Usage {
    pub logical: u64,
    pub stored: u64,
    pub files: u64,
    pub dirs: u64,
}

impl Usage {
    fn add(&mut self, o: &Usage) {
        self.logical += o.logical;
        self.stored += o.stored;
        self.files += o.files;
        self.dirs += o.dirs;
    }
}

/// Usage of every inode at one moment (store epoch `epoch`).
pub struct UsageMap {
    pub epoch: u64,
    pub built_at: Instant,
    pub secs: f64,
    /// Directories (subtree totals) and files >= `LARGE_FILE`.
    usage: FastMap<u64, Usage>,
    dirs: FastSet<u64>,
}

/// One node of a usage tree as returned to front-ends.
#[derive(Debug, Clone, Serialize)]
pub struct UsageEntry {
    pub name: String,
    pub path: String,
    pub ino: u64,
    /// "dir", "file" (a large file), "files" (the other files of a directory, summed) or
    /// "other" (directories/large files beyond the limit, summed).
    pub kind: &'static str,
    pub logical: u64,
    pub stored: u64,
    /// logical / stored (1.0 when nothing is stored).
    pub ratio: f64,
    pub files: u64,
    pub dirs: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<UsageEntry>,
}

impl UsageMap {
    pub fn get(&self, ino: u64) -> Usage {
        self.usage.get(&ino).copied().unwrap_or_default()
    }

    /// The subtree at `ino` (named `name`, at `path`), `depth` levels deep. A directory lists its
    /// subdirectories and large files (the `limit` largest by logical size, the rest summed as
    /// "other") and one "files" entry for all its other files.
    pub fn tree(&self, store: &StoreInner, ino: u64, name: &str, path: &str, depth: u32, limit: usize) -> Result<UsageEntry> {
        self.tree_sorted(store, ino, name, path, depth, limit, false)
    }

    /// Like [`Self::tree`], but selects and orders children by `stored` size when `by_stored` is
    /// true (otherwise by `logical` size).
    pub fn tree_sorted(&self, store: &StoreInner, ino: u64, name: &str, path: &str, depth: u32, limit: usize, by_stored: bool) -> Result<UsageEntry> {
        let dir = self.dirs.contains(&ino);
        let u = self.get(ino);
        let mut e = entry(name, path, ino, if dir { "dir" } else { "file" }, u);
        if !dir || depth == 0 {
            return Ok(e);
        }
        let big = LARGE_FILE.max(u.logical / 50);
        let mut shown: Vec<(Vec<u8>, u64, Usage, bool)> = vec![];
        for (n, c) in store.read_dir(ino)? {
            if is_appledouble(&n) {
                continue;
            }
            let is_dir = self.dirs.contains(&c);
            if let Some(cu) = self.usage.get(&c) {
                if is_dir || cu.logical >= big {
                    shown.push((n, c, *cu, is_dir));
                }
            }
        }
        if by_stored {
            shown.sort_by(|a, b| b.2.stored.cmp(&a.2.stored).then(b.2.logical.cmp(&a.2.logical)));
        } else {
            shown.sort_by(|a, b| b.2.logical.cmp(&a.2.logical).then(b.2.stored.cmp(&a.2.stored)));
        }
        let rest = shown.split_off(shown.len().min(limit.max(1)));
        let mut listed = Usage::default();
        for (n, c, cu, _) in shown {
            listed.add(&cu);
            let n = String::from_utf8_lossy(&n).into_owned();
            let p = if path == "/" { format!("/{n}") } else { format!("{path}/{n}") };
            e.children.push(self.tree_sorted(store, c, &n, &p, depth - 1, limit, by_stored)?);
        }
        if !rest.is_empty() {
            let mut sum = Usage::default();
            for (_, _, cu, _) in &rest {
                sum.add(cu);
            }
            listed.add(&sum);
            e.children.push(entry(&format!("{} more", rest.len()), path, 0, "other", sum));
        }
        // Everything else directly in this directory: its small and medium files.
        let files = Usage {
            logical: u.logical.saturating_sub(listed.logical),
            stored: u.stored.saturating_sub(listed.stored),
            files: u.files.saturating_sub(listed.files),
            dirs: 0,
        };
        if files.files > 0 {
            e.children.push(entry(&format!("{} files", files.files), path, 0, "files", files));
        }
        if by_stored {
            e.children.sort_by(|a, b| b.stored.cmp(&a.stored).then(b.logical.cmp(&a.logical)));
        } else {
            e.children.sort_by(|a, b| b.logical.cmp(&a.logical));
        }
        Ok(e)
    }
}

fn entry(name: &str, path: &str, ino: u64, kind: &'static str, u: Usage) -> UsageEntry {
    UsageEntry {
        name: name.to_string(),
        path: path.to_string(),
        ino,
        kind,
        logical: u.logical,
        stored: u.stored,
        ratio: if u.stored == 0 { 1.0 } else { ((u.logical as f64 / u.stored as f64) * 1000.0).round() / 1000.0 },
        files: u.files,
        dirs: u.dirs,
        children: vec![],
    }
}

impl StoreInner {
    /// Builds the usage of every inode from one read snapshot (front-ends cache the map and
    /// rebuild it when the store changed).
    pub fn usage_map(&self) -> Result<UsageMap> {
        self.usage_map_progress(|_, _| {})
    }

    /// Like [`Self::usage_map`], reporting `(stage, percent 0..=100)` as each metadata table is
    /// scanned and aggregated.
    pub fn usage_map_progress(&self, mut on_progress: impl FnMut(&str, u8)) -> Result<UsageMap> {
        let t0 = Instant::now();
        let epoch = self.epoch();
        let mut last_pct: u8 = u8::MAX;
        let mut report = |stage: &str, pct: u8| {
            let pct = pct.min(100);
            if pct != last_pct {
                last_pct = pct;
                on_progress(stage, pct);
            }
        };
        report("Opening metadata snapshot…", 1);
        // Read all metadata tables in one snapshot and drop `tx` before stat'ing hot files
        // and aggregating the tree so redb never pins freed pages during I/O or CPU work.
        let (mut usage, dirs, hot_inos, parent_of_dir, entries) = {
            let tx = self.j.db.begin_read()?;
            // Each live chunk's record, split between its references.
            let chunks = tx.open_table(CHUNKS)?;
            let n_chunks = chunks.len()? as usize;
            let mut share: FastMap<ChunkId, f64> = FastMap::with_capacity_and_hasher(n_chunks, Default::default());
            report("Scanning chunks…", 2);
            let mut seen = 0usize;
            for r in chunks.iter()? {
                let (k, v) = r?;
                let (loc, refs) = decode_chunk(v.value());
                if refs > 0 {
                    share.insert(*k.value(), (loc.stored_len as u64 + crate::segment::HEADER_LEN as u64) as f64 / refs as f64);
                }
                seen += 1;
                if seen & 0x3ffff == 0 && n_chunks > 0 {
                    report("Scanning chunks…", 2 + ((seen as u64 * 20) / n_chunks as u64).min(20) as u8);
                }
            }
            drop(chunks);

            let ext_table = tx.open_table(EXTENTS)?;
            let n_ext = ext_table.len()? as usize;
            let mut stored: FastMap<u64, f64> = FastMap::with_capacity_and_hasher((n_chunks / 2).max(1024), Default::default());
            report("Scanning file extents…", 24);
            seen = 0;
            for r in ext_table.iter()? {
                let (k, v) = r?;
                let (id, _) = decode_extent(v.value());
                if let Some(s) = share.get(&id) {
                    *stored.entry(k.value().0).or_default() += s;
                }
                seen += 1;
                if seen & 0x3ffff == 0 && n_ext > 0 {
                    report("Scanning file extents…", 24 + ((seen as u64 * 24) / n_ext as u64).min(24) as u8);
                }
            }
            drop(ext_table);
            drop(share);

            let inline_table = tx.open_table(INLINE)?;
            let n_inline = inline_table.len()? as usize;
            report("Scanning small files…", 50);
            seen = 0;
            for r in inline_table.iter()? {
                let (k, v) = r?;
                *stored.entry(k.value()).or_default() += v.value().len() as f64;
                seen += 1;
                if seen & 0x3ffff == 0 && n_inline > 0 {
                    report("Scanning small files…", 50 + ((seen as u64 * 8) / n_inline as u64).min(8) as u8);
                }
            }
            drop(inline_table);

            let hot = tx.open_table(HOT)?;
            let mut hot_inos: Vec<u64> = Vec::with_capacity(hot.len()? as usize);
            for r in hot.iter()? {
                hot_inos.push(r?.0.value());
            }
            drop(hot);

            // Own usage of every inode; directories start empty.
            let inodes = tx.open_table(INODES)?;
            let n_inodes = inodes.len()? as usize;
            let mut usage: FastMap<u64, Usage> = FastMap::with_capacity_and_hasher(n_inodes, Default::default());
            let mut dirs: FastSet<u64> = FastSet::with_capacity_and_hasher((n_inodes / 8).max(256), Default::default());
            report("Scanning files…", 60);
            seen = 0;
            for r in inodes.iter()? {
                let (k, v) = r?;
                let i = Inode::decode(v.value())?;
                let ino = k.value();
                if i.kind == Kind::Dir {
                    dirs.insert(ino);
                    usage.insert(ino, Usage::default());
                } else {
                    usage.insert(ino, Usage { logical: i.size, stored: stored.get(&ino).copied().unwrap_or(0.0).round() as u64, files: 1, dirs: 0 });
                }
                seen += 1;
                if seen & 0x3ffff == 0 && n_inodes > 0 {
                    report("Scanning files…", 60 + ((seen as u64 * 14) / n_inodes as u64).min(14) as u8);
                }
            }
            drop(inodes);
            drop(stored);

            let dirents = tx.open_table(DIRENTS)?;
            let n_dirents = dirents.len()? as usize;
            let mut parent_of_dir: FastMap<u64, u64> = FastMap::with_capacity_and_hasher(dirs.len(), Default::default());
            let mut entries: Vec<(u64, u64, bool)> = Vec::with_capacity(n_dirents);
            report("Reading folder tree…", 76);
            seen = 0;
            for r in dirents.iter()? {
                let (k, v) = r?;
                let (parent, name) = k.value();
                let child = v.value();
                if dirs.contains(&child) {
                    parent_of_dir.entry(child).or_insert(parent);
                }
                entries.push((parent, child, is_appledouble(name)));
                seen += 1;
                if seen & 0x3ffff == 0 && n_dirents > 0 {
                    report("Reading folder tree…", 76 + ((seen as u64 * 14) / n_dirents as u64).min(14) as u8);
                }
            }
            drop(dirents);
            drop(tx);
            (usage, dirs, hot_inos, parent_of_dir, entries)
        };
        // Hot files and copy-on-write overlays: what they take on APFS (outside redb ReadTransaction).
        for ino in hot_inos {
            if let Ok(m) = std::fs::metadata(self.hot_path(ino)) {
                if !dirs.contains(&ino) {
                    if let Some(u) = usage.get_mut(&ino) {
                        u.stored += m.blocks() * 512;
                    }
                }
            }
        }
        report("Aggregating folder sizes…", 92);
        // O(N) bottom-up aggregation:
        // 1. Accumulate each direct entry into its immediate parent directory.
        let mut totals: FastMap<u64, Usage> = FastMap::with_capacity_and_hasher(dirs.len(), Default::default());
        for (parent, child, appledouble) in entries {
            let mut own = if dirs.contains(&child) {
                Usage { dirs: 1, ..Default::default() }
            } else {
                usage.get(&child).copied().unwrap_or_default()
            };
            if appledouble {
                own.files = 0;
            }
            totals.entry(parent).or_default().add(&own);
        }
        // 2. Propagate each directory's subtree total up to its parent in bottom-up topological
        //    order (leaf directories first, guarded against cycles).
        let mut in_degree: FastMap<u64, u32> = FastMap::with_capacity_and_hasher(parent_of_dir.len(), Default::default());
        for (&d, &p) in &parent_of_dir {
            if d != ROOT_INO && p != d {
                *in_degree.entry(p).or_default() += 1;
            }
        }
        let mut queue: std::collections::VecDeque<u64> = parent_of_dir
            .keys()
            .copied()
            .filter(|&d| d != ROOT_INO && in_degree.get(&d).copied().unwrap_or(0) == 0)
            .collect();
        let mut visited = 0usize;
        let max_nodes = dirs.len();
        while let Some(d) = queue.pop_front() {
            visited += 1;
            if visited > max_nodes {
                break;
            }
            let Some(&p) = parent_of_dir.get(&d) else { continue };
            if p == d {
                continue;
            }
            if let Some(sub) = totals.get(&d).copied() {
                totals.entry(p).or_default().add(&sub);
            }
            if p != ROOT_INO {
                if let Some(deg) = in_degree.get_mut(&p) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        queue.push_back(p);
                    }
                }
            }
        }
        // Keep directories and large files only (small files are summed per directory).
        usage.retain(|ino, u| dirs.contains(ino) || u.logical >= LARGE_FILE);
        for (ino, t) in totals {
            usage.insert(ino, t);
        }
        report("Done", 100);
        Ok(UsageMap { epoch, built_at: t0, secs: t0.elapsed().as_secs_f64(), usage, dirs })
    }
}
