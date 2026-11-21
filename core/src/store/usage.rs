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
use std::os::unix::fs::MetadataExt;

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
    usage: HashMap<u64, Usage>,
    dirs: std::collections::HashSet<u64>,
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
        shown.sort_by(|a, b| b.2.logical.cmp(&a.2.logical).then(b.2.stored.cmp(&a.2.stored)));
        let rest = shown.split_off(shown.len().min(limit.max(1)));
        let mut listed = Usage::default();
        for (n, c, cu, _) in shown {
            listed.add(&cu);
            let n = String::from_utf8_lossy(&n).into_owned();
            let p = if path == "/" { format!("/{n}") } else { format!("{path}/{n}") };
            e.children.push(self.tree(store, c, &n, &p, depth - 1, limit)?);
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
        e.children.sort_by(|a, b| b.logical.cmp(&a.logical));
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
    /// Builds the usage of every inode from one read snapshot (measured: 440k inodes, 408k
    /// chunks — a few seconds; front-ends cache the map and rebuild it when the store changed).
    pub fn usage_map(&self) -> Result<UsageMap> {
        let t0 = Instant::now();
        let epoch = self.epoch();
        let tx = self.j.db.begin_read()?;
        // Each live chunk's record, split between its references.
        let chunks = tx.open_table(CHUNKS)?;
        let mut share: HashMap<ChunkId, f64> = HashMap::with_capacity(chunks.len()? as usize);
        for r in chunks.iter()? {
            let (k, v) = r?;
            let (loc, refs) = decode_chunk(v.value());
            if refs > 0 {
                share.insert(*k.value(), (loc.stored_len as u64 + crate::segment::HEADER_LEN as u64) as f64 / refs as f64);
            }
        }
        drop(chunks);
        let mut stored: HashMap<u64, f64> = HashMap::new();
        for r in tx.open_table(EXTENTS)?.iter()? {
            let (k, v) = r?;
            let (id, _) = decode_extent(v.value());
            if let Some(s) = share.get(&id) {
                *stored.entry(k.value().0).or_default() += s;
            }
        }
        drop(share);
        for r in tx.open_table(INLINE)?.iter()? {
            let (k, v) = r?;
            *stored.entry(k.value()).or_default() += v.value().len() as f64;
        }
        // Hot files and copy-on-write overlays: what they take on APFS.
        for r in tx.open_table(HOT)?.iter()? {
            let (k, _) = r?;
            if let Ok(m) = std::fs::metadata(self.hot_path(k.value())) {
                *stored.entry(k.value()).or_default() += (m.blocks() * 512) as f64;
            }
        }
        // Own usage of every inode; directories start empty.
        let inodes = tx.open_table(INODES)?;
        let mut usage: HashMap<u64, Usage> = HashMap::with_capacity(inodes.len()? as usize);
        let mut is_dir: HashMap<u64, bool> = HashMap::with_capacity(inodes.len()? as usize);
        for r in inodes.iter()? {
            let (k, v) = r?;
            let i = Inode::decode(v.value())?;
            let ino = k.value();
            is_dir.insert(ino, i.kind == Kind::Dir);
            let own = match i.kind {
                Kind::Dir => Usage::default(),
                _ => Usage { logical: i.size, stored: stored.get(&ino).copied().unwrap_or(0.0).round() as u64, files: 1, dirs: 0 },
            };
            usage.insert(ino, own);
        }
        drop(inodes);
        drop(stored);
        // Tree: every directory's parent, then each entry's own usage added to all ancestors.
        let dirents = tx.open_table(DIRENTS)?;
        let mut parent_of_dir: HashMap<u64, u64> = HashMap::new();
        let mut entries: Vec<(u64, u64, bool)> = Vec::with_capacity(usage.len());
        for r in dirents.iter()? {
            let (k, v) = r?;
            let (parent, name) = k.value();
            let child = v.value();
            if is_dir.get(&child).copied().unwrap_or(false) {
                parent_of_dir.entry(child).or_insert(parent);
            }
            entries.push((parent, child, is_appledouble(name)));
        }
        drop(dirents);
        let mut totals: HashMap<u64, Usage> = HashMap::with_capacity(parent_of_dir.len() + 1);
        for (parent, child, appledouble) in entries {
            let dir = is_dir.get(&child).copied().unwrap_or(false);
            let mut own = if dir { Usage { dirs: 1, ..Default::default() } } else { usage.get(&child).copied().unwrap_or_default() };
            if appledouble {
                own.files = 0;
            }
            let mut d = parent;
            let mut hops = 0;
            loop {
                totals.entry(d).or_default().add(&own);
                if d == ROOT_INO || hops > 4096 {
                    break;
                }
                match parent_of_dir.get(&d) {
                    Some(&p) if p != d => d = p,
                    _ => break,
                }
                hops += 1;
            }
        }
        // Keep directories and large files only (small files are summed per directory).
        usage.retain(|ino, u| is_dir.get(ino).copied().unwrap_or(false) || u.logical >= LARGE_FILE);
        let dirs: std::collections::HashSet<u64> = is_dir.iter().filter(|(_, d)| **d).map(|(i, _)| *i).collect();
        for (ino, t) in totals {
            usage.insert(ino, t);
        }
        Ok(UsageMap { epoch, built_at: Instant::now(), secs: t0.elapsed().as_secs_f64(), usage, dirs })
    }
}
