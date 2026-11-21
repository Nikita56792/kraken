//! AppleDouble absorption: the `._name` companions the macOS NFS client writes (NFSv3 cannot
//! store extended attributes, so the kernel keeps them in a sibling file) become native
//! extended attributes of `name` in XATTRS, and the companion goes away.
//!
//! Needed by a front-end with native extended attributes (the kext, `kraken-nfs --frontend kfs`):
//! there the kernel no longer looks at `._name` files, so every quarantine flag, Finder tag,
//! provenance record and resource fork stored in one would silently disappear. Run it once when
//! such a front-end starts, before the volume is mounted:
//!
//! ```ignore
//! let st = store.absorb_appledouble(false)?; // idempotent; a no-op once nothing is left
//! ```
//!
//! Not over NFS: the macOS NFS client reads extended attributes from `._name` only, so absorbed
//! attributes are invisible to it (they stay in the store and reappear under the kext).
//!
//! Companions only appear while the store is served over NFS or macFUSE. The pass reads the whole
//! name table — ~10 s from a cold SSD cache right after login for a 2.4 GB metadata file — so the
//! kext front-end runs it only when the `APPLEDOUBLE_CLEAN` marker is missing: it is created after
//! a pass and removed whenever NFS or macFUSE serves the store.
//!
//! Format (xnu bsd/vfs/vfs_xattr.c, Apple's copyfile.c; every integer big-endian):
//!
//! ```text
//!   0    u32 magic 0x00051607, u32 version 0x00020000, 16 filler bytes, u16 entry count
//!   26   count × { u32 id, u32 offset, u32 length }       offsets from the start of the file
//!        id 9 Finder Info: 32 bytes. When it is the first entry (at offset 50) and an "ATTR"
//!             header follows its 2 pad bytes, the extended attributes live inside the entry:
//!   84   u32 'ATTR', u32 debug_tag, u32 total_size, u32 data_start, u32 data_length,
//!        12 reserved bytes, u16 flags, u16 num_attrs
//!   120  num_attrs × { u32 offset, u32 length, u16 flags, u8 namelen, name[namelen] }: the name is
//!        NUL-terminated UTF-8 (namelen counts the NUL), each entry padded to 4 bytes; values at
//!        their (absolute) offsets, everything within total_size
//!        id 2 Resource Fork: the fork. The kernel puts a 286-byte fork tagged "This resource fork
//!             intentionally left blank" into every file it creates: that means "none".
//! ```
//!
//! What the kernel reports for such a file is exactly what is absorbed: `com.apple.FinderInfo`
//! unless all 32 bytes are zero, every ATTR attribute as stored, `com.apple.ResourceFork` unless
//! empty. A file with any other entry id is foreign — written by netatalk, Samba or an archive,
//! not by the macOS NFS client (which writes entries 9 and 2 only) — and is left untouched: it may
//! be a genuine user file, and absorbing it would drop the entries attributes cannot represent.
//!
//! Crash safety: each companion is absorbed by one transaction with one intent-log record
//! (`Op::Absorb`, carrying the parsed attributes, so replay does not re-read the file): the
//! attributes and the removal of `._name` become visible — and durable — together. The
//! companion's value replaces one the file already has: a `._name` file only exists because the
//! disk was served over NFS after the first absorption (the kext was not loaded), and that NFS
//! client could not see the native attributes, so its value is the newer one. The run is idempotent: what is
//! absorbed is gone, what is left (malformed, no companion, changed meanwhile) is left as it was.

use super::*;

pub const XATTR_FINDERINFO: &str = "com.apple.FinderInfo";
pub const XATTR_RESOURCEFORK: &str = "com.apple.ResourceFork";

const AD_MAGIC: u32 = 0x0005_1607;
const AD_VERSION: u32 = 0x0002_0000;
const AD_RESOURCE: u32 = 2;
const AD_FINDERINFO: u32 = 9;
const ATTR_MAGIC: u32 = 0x4154_5452;
const FINDER_INFO_LEN: usize = 32;
/// `offsetof(apple_double_header_t, finfo)` with the two entries the kernel and copyfile write.
const FINDER_INFO_AT: u32 = 50;
/// `sizeof(apple_double_header_t)`: the ATTR header follows the Finder Info and 2 pad bytes.
const ATTR_HDR_AT: usize = 84;
/// `sizeof(attr_header_t)`: the first attribute entry.
const ATTR_ENTRIES_AT: usize = 120;
/// Fixed part of an attribute entry before its name (offset, length, flags, namelen).
const ATTR_ENTRY_FIXED: usize = 11;
/// `sizeof(rsrcfork_header_t)` and its tag at `systemData` (offset 16).
const EMPTY_RSRC_LEN: usize = 286;
const EMPTY_RSRC_TAG: &[u8] = b"This resource fork intentionally left blank";
/// Companions larger than this are left alone (a resource fork that size is a font suitcase or
/// similar; an extended attribute that large is not worth a metadata row).
pub const MAX_ABSORB_BYTES: u64 = 16 << 20;

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}

fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes(b[at..at + 2].try_into().unwrap())
}

/// The extended attributes an AppleDouble file holds, in the order the kernel lists them
/// (Finder Info, the ATTR attributes, the resource fork). Err: not AppleDouble, or damaged —
/// the reason, for reports.
/// Error prefix for an AppleDouble file the macOS NFS client did not write (see the module doc).
pub const FOREIGN_APPLEDOUBLE: &str = "foreign AppleDouble file";

pub fn parse_appledouble(b: &[u8]) -> std::result::Result<Vec<(String, Vec<u8>)>, String> {
    if b.len() < 26 || be32(b, 0) != AD_MAGIC {
        return Err("not an AppleDouble file".into());
    }
    if be32(b, 4) != AD_VERSION {
        return Err(format!("AppleDouble version {:#x}", be32(b, 4)));
    }
    let count = be16(b, 24) as usize;
    let table_end = 26 + 12 * count;
    if count == 0 || count > 15 || table_end > b.len() {
        return Err(format!("{count} entries in a {}-byte file", b.len()));
    }
    let mut finder: Option<(usize, usize)> = None;
    let mut rsrc: Option<(usize, usize)> = None;
    for i in 0..count {
        let e = 26 + 12 * i;
        let (id, off, len) = (be32(b, e), be32(b, e + 4) as usize, be32(b, e + 8) as usize);
        if len > 0 && (off < table_end || off.checked_add(len).is_none_or(|end| end > b.len())) {
            return Err(format!("entry {id} [{off}, +{len}) outside the file ({} bytes)", b.len()));
        }
        let slot = match id {
            AD_FINDERINFO => &mut finder,
            AD_RESOURCE => &mut rsrc,
            _ => return Err(format!("{FOREIGN_APPLEDOUBLE}: entry id {id}")),
        };
        if slot.replace((off, len)).is_some() {
            return Err(format!("entry {id} twice"));
        }
    }
    let mut out = vec![];
    if let Some((off, len)) = finder {
        if len < FINDER_INFO_LEN {
            return Err(format!("Finder Info of {len} bytes"));
        }
        let fi = &b[off..off + FINDER_INFO_LEN];
        if fi.iter().any(|&x| x != 0) {
            out.push((XATTR_FINDERINFO.to_string(), fi.to_vec()));
        }
        // Extended attributes: only in the layout the kernel and copyfile write (Finder Info
        // first, at 50, the ATTR header right behind it).
        let first_is_finder = be32(b, 26) == AD_FINDERINFO;
        if b.len() >= ATTR_ENTRIES_AT && be32(b, ATTR_HDR_AT) == ATTR_MAGIC {
            if !first_is_finder || off != FINDER_INFO_AT as usize {
                return Err("ATTR header in an unexpected layout".into());
            }
            out.extend(parse_attrs(b, off + len)?);
        }
    }
    if let Some((off, len)) = rsrc {
        let fork = &b[off..off + len];
        let empty = len == 0 || (len == EMPTY_RSRC_LEN && fork[16..].starts_with(EMPTY_RSRC_TAG));
        if !empty {
            out.push((XATTR_RESOURCEFORK.to_string(), fork.to_vec()));
        }
    }
    Ok(out)
}

/// The ATTR block (checks as in xnu `check_and_swap_attrhdr`): total_size within the Finder Info
/// entry (`finder_end`) and the file, the data area, every entry and every value within
/// total_size; names NUL-terminated UTF-8, unique, not the two names the entries carry.
fn parse_attrs(b: &[u8], finder_end: usize) -> std::result::Result<Vec<(String, Vec<u8>)>, String> {
    let h = ATTR_HDR_AT;
    let (total, data_start, data_len) = (be32(b, h + 8) as usize, be32(b, h + 12) as usize, be32(b, h + 16) as usize);
    let n = be16(b, h + 34) as usize;
    if total > finder_end || total > b.len() || data_start.checked_add(data_len).is_none_or(|end| end > total) {
        return Err(format!("ATTR header: total {total}, data [{data_start}, +{data_len}), Finder Info ends at {finder_end}, file {}", b.len()));
    }
    let mut out: Vec<(String, Vec<u8>)> = Vec::with_capacity(n);
    let mut p = ATTR_ENTRIES_AT;
    for i in 0..n {
        if p + ATTR_ENTRY_FIXED + 1 > total {
            return Err(format!("attribute entry {i} beyond total size {total}"));
        }
        let (off, len, namelen) = (be32(b, p) as usize, be32(b, p + 4) as usize, b[p + 10] as usize);
        let name_at = p + ATTR_ENTRY_FIXED;
        if namelen < 2 || name_at + namelen > total {
            return Err(format!("attribute entry {i}: name length {namelen}"));
        }
        let raw = &b[name_at..name_at + namelen];
        if raw[namelen - 1] != 0 || raw[..namelen - 1].contains(&0) {
            return Err(format!("attribute entry {i}: name not NUL-terminated"));
        }
        let name = std::str::from_utf8(&raw[..namelen - 1]).map_err(|_| format!("attribute entry {i}: name not UTF-8"))?;
        if off.checked_add(len).is_none_or(|end| end > total) {
            return Err(format!("attribute {name:?}: value [{off}, +{len}) beyond total size {total}"));
        }
        if name == XATTR_FINDERINFO || name == XATTR_RESOURCEFORK || out.iter().any(|(k, _)| k == name) {
            return Err(format!("attribute {name:?} twice"));
        }
        out.push((name.to_string(), b[off..off + len].to_vec()));
        p += (ATTR_ENTRY_FIXED + namelen + 3) & !3;
    }
    Ok(out)
}

/// Outcome of `absorb_appledouble` (a dry run counts what would happen).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct AbsorbStats {
    pub dry_run: bool,
    /// `._name` entries found (all directories).
    pub candidates: u64,
    /// Parsed, merged into their companion and removed.
    pub absorbed: u64,
    /// Of those: carrying nothing (all-zero Finder Info, empty fork, no attributes).
    pub empty: u64,
    /// Attributes written to the files: every new one and every one replaced. kept = the file
    /// already had that attribute; conflicts = of those, with a different value — replaced by the
    /// `._name` value (the NFS client wrote it last) and also counted in `xattrs_added`.
    pub xattrs_added: u64,
    pub xattrs_kept: u64,
    pub conflicts: u64,
    pub finder_info: u64,
    pub resource_forks: u64,
    /// Bytes of the removed `._name` files.
    pub bytes_removed: u64,
    /// Left in place: no `name` next to it; not AppleDouble or damaged; a directory or symlink;
    /// larger than `MAX_ABSORB_BYTES`; changed while it was being absorbed (the next run takes
    /// it); any other error.
    pub no_companion: u64,
    pub malformed: u64,
    /// AppleDouble files with entries the NFS client never writes (netatalk, Samba, archives).
    #[serde(default)]
    pub foreign: u64,
    pub not_a_file: u64,
    pub too_large: u64,
    pub changed: u64,
    pub failed: u64,
    /// Up to 20 of the files left in place, as "path: reason".
    pub examples: Vec<String>,
    pub secs: f64,
}

/// Marker file in the store: no AppleDouble companion was written since the last absorption.
pub const APPLEDOUBLE_CLEAN: &str = "appledouble-clean";

impl AbsorbStats {
    pub fn left(&self) -> u64 {
        self.no_companion + self.malformed + self.foreign + self.not_a_file + self.too_large + self.changed + self.failed
    }
}

impl StoreInner {
    /// Absorbs every AppleDouble companion `._name` whose `name` exists in the same directory
    /// (looked up like every name: case- and normalization-insensitively) into `name`'s extended
    /// attributes and removes it — the module doc has the rules. Safe while the store is served
    /// (a companion written to meanwhile is left for the next run); idempotent.
    pub fn absorb_appledouble(&self, dry_run: bool) -> Result<AbsorbStats> {
        let t0 = Instant::now();
        let mut st = AbsorbStats { dry_run, ..Default::default() };
        // One pass over the name table (sorted by directory): cheaper than a tree walk and it
        // leaves the dentry cache alone.
        let candidates: Vec<(u64, Vec<u8>, u64)> = {
            let tx = self.j.db.begin_read()?;
            let dirents = tx.open_table(DIRENTS)?;
            let mut v = vec![];
            for r in dirents.iter()? {
                let (k, child) = r?;
                let (parent, name) = k.value();
                if is_appledouble(name) {
                    v.push((parent, name.to_vec(), child.value()));
                }
            }
            v
        };
        st.candidates = candidates.len() as u64;
        for (parent, name, ad) in candidates {
            let left = |st: &mut AbsorbStats, why: String| {
                if st.examples.len() < 20 {
                    let path = self.path_of_dir(parent).unwrap_or_else(|_| format!("<dir {parent}>"));
                    st.examples.push(format!("{}/{}: {why}", path.trim_end_matches('/'), String::from_utf8_lossy(&name)));
                }
            };
            match self.absorb_one(parent, &name, ad, dry_run, &mut st) {
                Ok(None) => {}
                Ok(Some(why)) => left(&mut st, why),
                Err(e) => {
                    st.failed += 1;
                    left(&mut st, format!("{e:#}"));
                }
            }
        }
        if !dry_run && st.absorbed > 0 {
            self.sync()?;
        }
        st.secs = (t0.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;
        Ok(st)
    }

    /// One companion. Ok(Some(reason)) = left in place (counted), Ok(None) = absorbed.
    fn absorb_one(&self, parent: u64, name: &[u8], ad: u64, dry_run: bool, st: &mut AbsorbStats) -> Result<Option<String>> {
        let Some(target) = self.lookup_child(parent, &name[2..])? else {
            st.no_companion += 1;
            return Ok(Some("no companion".into()));
        };
        if target == ad {
            st.no_companion += 1;
            return Ok(Some("is its own companion".into()));
        }
        let before = self.stat(ad)?;
        if before.kind != Kind::File {
            st.not_a_file += 1;
            return Ok(Some(format!("a {:?}, not a file", before.kind)));
        }
        if before.size > MAX_ABSORB_BYTES {
            st.too_large += 1;
            return Ok(Some(format!("{} bytes", before.size)));
        }
        // Write generation before the read: a write that lands after it is caught below.
        let generation = |this: &Self| this.hot_state_if_present(ad).map_or(0, |s| s.generation.load(SeqCst));
        let gen0 = generation(self);
        let data = self.read_file(ad)?;
        let attrs = match parse_appledouble(&data) {
            Ok(a) => a,
            Err(why) => {
                if why.starts_with(FOREIGN_APPLEDOUBLE) { st.foreign += 1 } else { st.malformed += 1 }
                return Ok(Some(why));
            }
        };
        let companion = self.stat(target)?;
        if companion.kind != Kind::File && attrs.iter().any(|(k, _)| k == XATTR_RESOURCEFORK) {
            st.malformed += 1;
            return Ok(Some(format!("resource fork for a {:?}", companion.kind)));
        }
        let have: HashMap<String, Vec<u8>> = self.xattrs(target)?.into_iter().collect();
        let (mut kept, mut conflicts) = (0, 0);
        for (k, v) in &attrs {
            if let Some(old) = have.get(k) {
                kept += 1;
                conflicts += (old != v) as u64;
            }
        }
        let added = if dry_run {
            // written: every new attribute and every differing one (the companion's value wins)
            (attrs.len() - kept as usize) as u64 + conflicts
        } else {
            // Exclusive seal gate: no data write to `ad` is in flight, and none can start before
            // the transaction commits; one that landed since `gen0` moved the generation.
            let _gate = self.seal_gate.write().unwrap();
            if generation(self) != gen0 {
                st.changed += 1;
                return Ok(Some("written to while being absorbed".into()));
            }
            match self.absorb_impl(parent, name, ad, target, &attrs, Some(&before), now_ns()) {
                Ok(n) => n,
                Err(e) if e.downcast_ref::<mutate::Raced>().is_some() => {
                    st.changed += 1;
                    return Ok(Some("changed while being absorbed".into()));
                }
                Err(e) => return Err(e),
            }
        };
        st.absorbed += 1;
        st.empty += attrs.is_empty() as u64;
        st.xattrs_added += added;
        st.xattrs_kept += kept;
        st.conflicts += conflicts;
        st.finder_info += attrs.iter().any(|(k, _)| k == XATTR_FINDERINFO) as u64;
        st.resource_forks += attrs.iter().any(|(k, _)| k == XATTR_RESOURCEFORK) as u64;
        st.bytes_removed += before.size;
        Ok(None)
    }

    /// "/a/b" for a directory inode (parent pointers + one listing per level; for reports).
    fn path_of_dir(&self, mut dir: u64) -> Result<String> {
        let mut parts = vec![];
        while dir != ROOT_INO && parts.len() < 256 {
            let up = self.parent_of(dir)?;
            let name = self.read_dir(up)?.into_iter().find(|(_, c)| *c == dir).map(|(n, _)| n).context("detached directory")?;
            parts.push(String::from_utf8_lossy(&name).into_owned());
            dir = up;
        }
        parts.reverse();
        Ok(format!("/{}", parts.join("/")))
    }
}
