//! Store side of media-aware storage.
//!
//! * **Audio** (always on): the PCM region of a WAV/AIFF file comes from its header
//!   ([`crate::media::audio::sniff`]); every chunk of it is compressed with `Hint::Audio`
//!   (FLAC-class codec, zstd fallback). Import, batch seal, copy-on-write ranges and streaming
//!   ingest all do this; idle recompression re-evaluates audio chunks written before
//!   ([`StoreInner::audio_chunk_hints`]).
//! * **JPEG XL** (option, `jpeg_xl` in disk.toml): a sealed JPEG file can be converted — its
//!   extents are replaced by the chunks of a lossless JPEG XL transcode, the inode gets the
//!   `media` bit and a MEDIA row records (original length, JPEG XL length, original BLAKE3). The
//!   inode keeps its original size; reads reconstruct the original once into a bounded restore
//!   cache (keyed by the original's BLAKE3; concurrent readers wait for one reconstruction; a
//!   miss prefetches the next converted files of the same directory on the store pool) and are
//!   served from it. Any data write, truncate or size change first restores the file to plain
//!   chunks (`media_write_gate`), then the usual hot/copy-on-write path applies.
//!
//! Crash safety: a conversion ingests the JPEG XL bytes (records appended, barrier) and is
//! published only after the transcode was decoded back and its BLAKE3 matched the original, in
//! ONE durable transaction under `ingest_lock` and the seal gate (exclusive: no writer is inside
//! a write), which also checks that the inode and its extents are exactly the ones read. A crash
//! before that commit leaves unindexed records (compaction reclaims them) and the original file.
//! A restore is the same in reverse (the reconstruction is verified against the stored BLAKE3
//! before its chunks are published). Both are idempotent and resumable: the background job
//! re-derives its work list from the MEDIA table and the namespace.

use super::*;
use crate::media::audio::{self, AudioRegion, PcmFormat};
use quick_cache::sync::GuardResult;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

/// Header bytes read to find a WAV/AIFF PCM region (big LIST/ID3 chunks may precede `data`).
const SNIFF_BYTES: u64 = 256 << 10;
/// Restore cache budget (reconstructed JPEGs).
pub const RESTORE_CACHE_BYTES: u64 = 512 << 20;
/// Converted files after a restore-cache miss whose reconstruction starts in the background.
const PREFETCH_FILES: usize = 8;
/// JPEG files outside this size range are not converted (small ones are inline or gain bytes;
/// huge ones would pin the restore cache).
pub const JXL_MIN_BYTES: u64 = 16 << 10;
pub const JXL_MAX_BYTES: u64 = 256 << 20;
/// libjxl effort: on the sample set 3 and 7 give the same size (−23.0 %) and speed for JPEG
/// transcoding, 1 only −15.4 %.
pub const JXL_EFFORT: u32 = 7;
/// A transcode that saves less than this share is declined.
#[cfg(feature = "jxl")]
const JXL_MIN_SAVING: f64 = 0.02;

/// The codec hint for the chunk `[off, off + len)` of a file whose PCM region is `audio`.
pub(crate) fn chunk_hint(audio: Option<&AudioRegion>, off: u64, len: usize) -> codec::Hint<'static> {
    match audio.and_then(|r| r.chunk(off, len).map(|(phase, start, end)| (r.fmt, phase, start, end))) {
        Some((fmt, phase, start, end)) => codec::Hint::Audio { fmt, phase, start, end },
        None => codec::Hint::Auto,
    }
}

/// PCM region of a file being ingested (None unless its first bytes are a WAV/AIFF header).
pub(crate) fn audio_region_of_file(f: &File, size: u64) -> Option<AudioRegion> {
    let mut magic = [0u8; 12];
    if size < 44 || f.read_at(&mut magic, 0).ok()? < 12 || !audio::maybe_header(&magic) {
        return None;
    }
    let mut head = vec![0u8; SNIFF_BYTES.min(size) as usize];
    let mut n = 0;
    while n < head.len() {
        match f.read_at(&mut head[n..], n as u64) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    audio::sniff(&head[..n], size)
}

/// Every MEDIA row (fsck; an absent table is empty).
pub(crate) fn read_rows(tx: &redb::ReadTransaction) -> Result<HashMap<u64, MediaRow>> {
    let mut out = HashMap::new();
    match tx.open_table(MEDIA) {
        Ok(t) => {
            for r in t.iter()? {
                let (k, v) = r?;
                out.insert(k.value(), MediaRow::decode(v.value())?);
            }
        }
        Err(redb::TableError::TableDoesNotExist(_)) => {}
        Err(e) => return Err(e.into()),
    }
    Ok(out)
}

#[derive(Clone)]
struct RestoreWeighter;
impl quick_cache::Weighter<[u8; 32], Arc<[u8]>> for RestoreWeighter {
    fn weight(&self, _: &[u8; 32], v: &Arc<[u8]>) -> u64 {
        v.len() as u64 + 64
    }
}
type RestoreCache = quick_cache::sync::Cache<[u8; 32], Arc<[u8]>, RestoreWeighter>;

/// In-memory media state of a store.
pub(crate) struct MediaState {
    /// Original BLAKE3 → reconstructed original (LRU by bytes).
    cache: Arc<RestoreCache>,
    /// inode → MEDIA row (kept exact like the inode cache: removed by every publish, inserted
    /// by readers only if no mutation intervened).
    rows: quick_cache::sync::Cache<u64, MediaRow>,
    /// Per-inode (striped) lock: one conversion or restore of an inode at a time.
    locks: Vec<Mutex<()>>,
    prefetching: Arc<AtomicUsize>,
    /// Decline rows not yet written (published with the next conversion or `jxl_flush`).
    pending_skips: Mutex<Vec<(u64, MediaRow)>>,
    /// Cached list of WAV/AIFF inodes keyed by `StoreInner::ns_epoch`, so idle recompression
    /// does not re-scan millions of DIRENTS on every 256 MiB pass.
    audio_inodes: Mutex<Option<(u64, Vec<u64>)>>,
    /// Original JPEG BLAKE3 → (orig_len, jxl_len, donor_ino): lets `jxl_convert_staged` reuse
    /// existing JXL chunk extents for identical JPEGs without re-running libjxl effort 7.
    jxl_by_hash: quick_cache::sync::Cache<[u8; 32], (u64, u64, u64)>,
    /// Reconstructions done by this process and their total time (status / tests).
    pub reconstructions: Arc<AtomicU64>,
    pub reconstruct_ns: Arc<AtomicU64>,
}

impl MediaState {
    pub(crate) fn new() -> Self {
        MediaState {
            cache: Arc::new(RestoreCache::with_weighter(4096, RESTORE_CACHE_BYTES, RestoreWeighter)),
            rows: quick_cache::sync::Cache::new(1 << 16),
            locks: (0..64).map(|_| Mutex::new(())).collect(),
            prefetching: Arc::new(AtomicUsize::new(0)),
            pending_skips: Mutex::new(vec![]),
            audio_inodes: Mutex::new(None),
            jxl_by_hash: quick_cache::sync::Cache::new(64 << 10),
            reconstructions: Arc::new(AtomicU64::new(0)),
            reconstruct_ns: Arc::new(AtomicU64::new(0)),
        }
    }

    pub(crate) fn clear_cache(&self) {
        self.cache.clear();
        self.jxl_by_hash.clear();
        *self.audio_inodes.lock().unwrap() = None;
    }

    /// Releases the restore cache from another thread (memory-pressure handler).
    fn lock(&self, ino: u64) -> std::sync::MutexGuard<'_, ()> {
        self.locks[(ino % self.locks.len() as u64) as usize].lock().unwrap()
    }
}

/// Outcome of [`StoreInner::jxl_convert`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConvertOutcome {
    /// Published: `orig` bytes are now stored as `jxl` bytes of JPEG XL.
    Converted { orig: u64, jxl: u64 },
    /// Not convertible (libjxl refused it, not a JPEG, no gain): marked, not retried while the
    /// file is unchanged.
    Declined(String),
    /// Not eligible now (hot or being written, inline, outside the size range, already
    /// converted, gone).
    Ineligible(&'static str),
    /// The file changed while it was converted: nothing published, try again later.
    Raced,
}

/// `jpeg_xl_estimate`: what the JPEG XL option would change.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct JxlEstimate {
    /// Photos on the disk (*.jpg/.jpeg/.jpe/.jfif) and their bytes.
    pub jpeg_files: u64,
    pub jpeg_bytes: u64,
    /// Stored as JPEG XL now, and what that saves (= what turning the option off costs).
    pub converted_files: u64,
    pub converted_saved_bytes: u64,
    /// Not converted yet (sealed, in the size range) and their bytes.
    pub pending_files: u64,
    pub pending_bytes: u64,
    /// The sample: original bytes, what their records occupy now, what JPEG XL would occupy.
    pub sampled_files: u64,
    pub sampled_bytes: u64,
    pub sampled_stored_bytes: u64,
    pub sampled_jxl_bytes: u64,
    /// What turning the option on would free, extrapolated from the sample.
    pub est_saving_bytes: u64,
    pub secs: f64,
}

/// What the media job and `status` need, from one pass over the namespace.
#[derive(Clone, Debug, Default)]
pub struct MediaScan {
    /// Files named *.jpg/.jpeg/.jpe/.jfif (AppleDouble companions excluded) and their bytes.
    pub jpeg_files: u64,
    pub jpeg_bytes: u64,
    /// Of them: stored as JPEG XL, and the bytes that saves (original − JPEG XL length).
    pub jpeg_converted: u64,
    pub jpeg_saved_bytes: u64,
    /// Declined by the converter (unchanged since).
    pub jpeg_declined: u64,
    /// Neither converted nor declined, in the size range (hot ones included).
    pub jpeg_pending: u64,
    /// Sealed pending files, in directory order (the conversion work list).
    pub pending: Vec<u64>,
    /// Converted files (the restore work list) and their original bytes.
    pub converted: Vec<u64>,
    pub converted_bytes: u64,
    /// WAV/AIFF files and what their chunks save (logical − stored, record headers included).
    pub audio_files: u64,
    pub audio_bytes: u64,
    pub audio_saved_bytes: u64,
    /// Store epoch the scan saw.
    pub epoch: u64,
}

/// Audio layout of a chunk as the file it belongs to describes it (recompression).
#[derive(Clone, Copy, Debug)]
pub(crate) struct AudioChunk {
    pub fmt: PcmFormat,
    pub phase: u8,
    pub start: u32,
    pub end: u32,
}

impl AudioChunk {
    pub(crate) fn hint(&self) -> codec::Hint<'static> {
        codec::Hint::Audio { fmt: self.fmt, phase: self.phase, start: self.start, end: self.end }
    }
}

fn name_ext_is(name: &[u8], f: fn(&str) -> bool) -> bool {
    let Some(dot) = name.iter().rposition(|&b| b == b'.') else { return false };
    std::str::from_utf8(&name[dot + 1..]).is_ok_and(f)
}

fn is_jpeg_name(name: &[u8]) -> bool {
    name_ext_is(name, |e| matches!(e.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "jpe" | "jfif"))
}

impl StoreInner {
    // ------------------------------------------------------------------ audio

    /// Reads up to `buf.len()` bytes from offset 0 of `ino`, looping across short reads
    /// (e.g. a file straddling the ring published boundary).
    fn read_prefix(&self, ino: u64, buf: &mut [u8]) -> Option<usize> {
        let mut done = 0;
        while done < buf.len() {
            let n = self.read_at(ino, done as u64, &mut buf[done..]).ok()?;
            if n == 0 {
                break;
            }
            done += n;
        }
        Some(done)
    }

    /// PCM region of the file `ino` (header read through the store: works for hot, sealed and
    /// copy-on-write files). None unless it starts with a WAV/AIFF header.
    pub(crate) fn audio_region(&self, ino: u64) -> Option<AudioRegion> {
        let i = self.stat(ino).ok()?;
        if i.kind != Kind::File || i.size < 44 || i.media {
            return None;
        }
        let mut magic = [0u8; 12];
        if self.read_prefix(ino, &mut magic)? < 12 || !audio::maybe_header(&magic) {
            return None;
        }
        let mut head = vec![0u8; SNIFF_BYTES.min(i.size) as usize];
        let n = self.read_prefix(ino, &mut head)?;
        audio::sniff(&head[..n], i.size)
    }

    /// For idle recompression: the audio layout of every chunk of a WAV/AIFF file (by name and
    /// header) located in one of `segments`. A chunk shared by several files takes the first
    /// file's layout (any is valid: the record carries the one it was encoded with).
    pub(crate) fn audio_chunk_hints(&self, segments: &HashSet<u32>) -> Result<HashMap<ChunkId, AudioChunk>> {
        if segments.is_empty() {
            return Ok(HashMap::new());
        }
        let ns_ep = self.ns_epoch.load(SeqCst);
        let inos = {
            let cached = self.media.audio_inodes.lock().unwrap();
            match &*cached {
                Some((ep, list)) if *ep == ns_ep => Some(list.clone()),
                _ => None,
            }
        };
        let inos = match inos {
            Some(list) => list,
            None => {
                let mut list = vec![];
                {
                    let tx = self.j.db.begin_read()?;
                    for r in tx.open_table(DIRENTS)?.iter()? {
                        let (k, v) = r?;
                        let name = k.value().1;
                        if !is_appledouble(name) && name_ext_is(name, audio::is_audio_ext) {
                            list.push(v.value());
                        }
                    }
                }
                list.sort_unstable();
                list.dedup();
                if self.ns_epoch.load(SeqCst) == ns_ep {
                    *self.media.audio_inodes.lock().unwrap() = Some((ns_ep, list.clone()));
                }
                list
            }
        };
        if inos.is_empty() {
            return Ok(HashMap::new());
        }
        // Only inspect/read WAV/AIFF headers for files that actually have at least one extent in
        // `segments`, avoiding disk reads for unrelated audio files.
        let mut matching: Vec<(u64, Vec<(u64, ChunkId, u32)>)> = vec![];
        {
            let tx = self.j.db.begin_read()?;
            let inodes = tx.open_table(INODES)?;
            let ext = tx.open_table(EXTENTS)?;
            let chunks = tx.open_table(CHUNKS)?;
            for ino in inos {
                let Some(v) = inodes.get(ino)? else { continue };
                let Ok(i) = Inode::decode(v.value()) else { continue };
                if i.kind != Kind::File || i.hot || i.media || i.size < 44 {
                    continue;
                }
                let mut hits = vec![];
                for r in ext.range((ino, 0)..=(ino, u64::MAX))? {
                    let (k, v) = r?;
                    let (id, len) = decode_extent(v.value());
                    if let Some(c) = chunks.get(&id)? {
                        let (loc, _) = decode_chunk(c.value());
                        if segments.contains(&loc.segment) {
                            hits.push((k.value().1, id, len));
                        }
                    }
                }
                if !hits.is_empty() {
                    matching.push((ino, hits));
                }
            }
        }
        let mut out = HashMap::new();
        for (ino, hits) in matching {
            let Some(region) = self.audio_region(ino) else { continue };
            for (off, id, len) in hits {
                if let Some((phase, start, end)) = region.chunk(off, len as usize) {
                    out.entry(id).or_insert(AudioChunk { fmt: region.fmt, phase, start, end });
                }
            }
        }
        Ok(out)
    }

    // ------------------------------------------------------------------ JPEG XL: reads

    /// The MEDIA row of `ino` (cached).
    fn media_row(&self, ino: u64) -> Result<Option<MediaRow>> {
        if let Some(r) = self.media.rows.get(&ino) {
            return Ok(Some(r));
        }
        let e = self.epoch.load(SeqCst);
        let tx = self.j.db.begin_read()?;
        let row = match tx.open_table(MEDIA) {
            Ok(t) => t.get(ino)?.map(|v| MediaRow::decode(v.value())).transpose()?,
            Err(redb::TableError::TableDoesNotExist(_)) => None,
            Err(e) => return Err(e.into()),
        };
        if let Some(r) = row {
            self.cache_put(e, || self.media.rows.insert(ino, r));
        }
        Ok(row)
    }

    /// `read_at` of a file stored as JPEG XL: served from its reconstruction. None: not
    /// converted (or restored meanwhile) — the caller takes the normal path.
    pub(crate) fn media_read_at(&self, ino: u64, offset: u64, buf: &mut [u8]) -> Option<Result<usize>> {
        let i = self.stat(ino).ok()?;
        if !i.media {
            return None;
        }
        match self.media_original(ino, true) {
            Ok(Some(data)) => {
                let off = (offset as usize).min(data.len());
                let n = buf.len().min(data.len() - off);
                buf[..n].copy_from_slice(&data[off..off + n]);
                Some(Ok(n))
            }
            Ok(None) => None,
            // Restored under us (its JPEG XL chunks may be gone): the plain path serves it.
            Err(_) if !self.stat(ino).is_ok_and(|i| i.media) => None,
            Err(e) => Some(Err(e)),
        }
    }

    /// `read_file` of a converted file (None: not converted).
    pub(crate) fn media_read_file(&self, ino: u64) -> Option<Result<Vec<u8>>> {
        let i = self.stat(ino).ok()?;
        if !i.media {
            return None;
        }
        match self.media_original(ino, false) {
            Ok(Some(data)) => Some(Ok(data.to_vec())),
            Ok(None) => None,
            Err(_) if !self.stat(ino).is_ok_and(|i| i.media) => None,
            Err(e) => Some(Err(e)),
        }
    }

    /// The original bytes of converted file `ino`, from the restore cache or reconstructed once
    /// (concurrent callers wait for that one reconstruction). A caller already on a rayon worker
    /// never waits for another thread's reconstruction (that one may need the same workers):
    /// it decodes its own copy instead.
    fn media_original(&self, ino: u64, prefetch: bool) -> Result<Option<Arc<[u8]>>> {
        let Some(MediaRow::Jxl { orig_len, jxl_len, hash }) = self.media_row(ino)? else { return Ok(None) };
        if let Some(v) = self.media.cache.get(&hash) {
            return Ok(Some(v));
        }
        let load = || reconstruct(&self.j, &self.segs, &self.pool(), ino, orig_len, jxl_len, &hash, &self.media);
        let v = if rayon::current_thread_index().is_some() {
            match self.media.cache.get_value_or_guard(&hash, Some(Duration::ZERO)) {
                GuardResult::Value(v) => v,
                GuardResult::Guard(g) => {
                    let v = load()?;
                    let _ = g.insert(v.clone());
                    v
                }
                GuardResult::Timeout => load()?,
            }
        } else {
            self.media.cache.get_or_insert_with(&hash, load)?
        };
        // The neighbours only once the file asked for is decoded: started first, they took the
        // pool from it (8 decodes ahead of it: ~150 ms instead of ~50 for a 4 MB photo).
        if prefetch {
            self.media_prefetch_after(ino);
        }
        Ok(Some(v))
    }

    /// Starts reconstructing the next converted files of `ino`'s directory (name order): a viewer,
    /// Finder's thumbnails or `cp` walking a folder of photos finds them decoded, and the decodes
    /// of several files run in parallel. They run on their own pool at utility QoS, half the live
    /// pool's width: the files someone is waiting for (user-initiated QoS on the live pool) get
    /// the cores first, the guesses take what is left. Bounded to that pool's width in flight.
    fn media_prefetch_after(&self, ino: u64) {
        const MAX_PREFETCH_DIR_SCAN: usize = 2048;
        const MAX_PREFETCH_LOOKAHEAD: usize = PREFETCH_FILES * 8;
        let Ok(i) = self.stat(ino) else { return };
        if i.parent == 0 {
            return;
        }
        // Cap directory scan so a huge folder (>2048 entries) never stalls every restore miss.
        let candidates: Vec<u64> = {
            let Ok(tx) = self.j.db.begin_read() else { return };
            let Ok(t) = tx.open_table(DIRENTS) else { return };
            let Ok(iter) = t.range((i.parent, &[][..])..(i.parent + 1, &[][..])) else { return };
            let mut found = false;
            let mut seen = 0usize;
            let mut out = Vec::new();
            for r in iter {
                let Ok((_, v)) = r else { return };
                let child = v.value();
                if found {
                    out.push(child);
                    if out.len() >= MAX_PREFETCH_LOOKAHEAD {
                        break;
                    }
                } else if child == ino {
                    found = true;
                } else {
                    seen += 1;
                    if seen >= MAX_PREFETCH_DIR_SCAN {
                        return;
                    }
                }
            }
            out
        };
        if candidates.is_empty() {
            return;
        }
        let Ok(pool) = self.pool_for((self.pool().current_num_threads() / 2).max(2), libc::qos_class_t::QOS_CLASS_UTILITY) else { return };
        let limit = pool.current_num_threads();
        let mut started = 0;
        for child in candidates {
            if started >= PREFETCH_FILES || self.media.prefetching.load(SeqCst) >= limit {
                break;
            }
            if !self.stat(child).is_ok_and(|c| c.media) {
                continue;
            }
            let Ok(Some(MediaRow::Jxl { orig_len, jxl_len, hash })) = self.media_row(child) else { continue };
            if self.media.cache.get(&hash).is_some() {
                continue;
            }
            started += 1;
            self.media.prefetching.fetch_add(1, SeqCst);
            let (j, segs, state_cache, inflight, pool2) = (self.j.clone(), self.segs.clone(), self.media.cache.clone(), self.media.prefetching.clone(), pool.clone());
            let (count, ns) = (self.media.reconstructions.clone(), self.media.reconstruct_ns.clone());
            pool.spawn(move || {
                if let GuardResult::Guard(g) = state_cache.get_value_or_guard(&hash, Some(Duration::ZERO)) {
                    let t0 = Instant::now();
                    if let Ok(v) = reconstruct_raw(&j, &segs, &pool2, child, orig_len, jxl_len, &hash) {
                        count.fetch_add(1, Relaxed);
                        ns.fetch_add(t0.elapsed().as_nanos() as u64, Relaxed);
                        let _ = g.insert(v);
                    }
                }
                inflight.fetch_sub(1, SeqCst);
            });
        }
    }

    // ------------------------------------------------------------------ JPEG XL: writes

    /// The seal gate (shared) for a data write to `ino` (`new_size`: a size change; None: a
    /// write). A file stored as JPEG XL is restored to plain chunks first, outside the gate —
    /// except `truncate(0)`, which drops the JPEG XL extents and MEDIA row directly without
    /// restoring (never failing `truncate(0)` with ENOSPC). Under the gate the state is
    /// re-checked (a conversion publishes holding it exclusively), so the write never runs on a
    /// converted file.
    pub(crate) fn media_write_gate(&self, ino: u64, new_size: Option<u64>) -> Result<std::sync::RwLockReadGuard<'_, ()>> {
        loop {
            let g = self.seal_gate.read().unwrap();
            match self.stat(ino) {
                Ok(i) if i.media && new_size == Some(0) => {
                    drop(g);
                    self.jxl_drop_zero(ino)?;
                }
                Ok(i) if i.media && new_size.is_none_or(|s| s != i.size) => {
                    drop(g);
                    self.jxl_restore(ino)?;
                }
                _ => return Ok(g),
            }
        }
    }

    /// Drops a JPEG XL file's extents and MEDIA row directly on `truncate(0)` without decoding
    /// or appending new chunks (freeing space cleanly even when the volume is full).
    pub(crate) fn jxl_drop_zero(&self, ino: u64) -> Result<bool> {
        if rayon::current_thread_index().is_some() {
            return off_pool(|| self.jxl_drop_zero(ino));
        }
        let _m = self.media.lock(ino);
        let _gate = self.seal_gate.write().unwrap();
        let now = now_ns();
        let done = self.durable_txn_with_delta(|tx| {
            let mut inodes = tx.open_table(INODES)?;
            let Some(mut cur) = inodes.get(ino)?.map(|v| Inode::decode(v.value())).transpose()? else {
                return Ok((false, 0, 0));
            };
            if !cur.media {
                return Ok((false, 0, 0));
            }
            let mut chunks = tx.open_table(CHUNKS)?;
            let mut extents = tx.open_table(EXTENTS)?;
            let mut ids = vec![];
            for r in extents.range((ino, 0)..=(ino, u64::MAX))? {
                let (_, v) = r?;
                ids.push(decode_extent(v.value()).0);
            }
            for id in &ids {
                let cur = chunks.get(id)?.map(|v| *v.value());
                if let Some(v) = cur {
                    let (loc, refs) = decode_chunk(&v);
                    chunks.insert(id, &encode_chunk(loc, refs.saturating_sub(1)))?;
                }
            }
            extents.retain_in((ino, 0)..=(ino, u64::MAX), |_, _| false)?;
            tx.open_table(INLINE)?.remove(ino)?;
            tx.open_table(MEDIA)?.remove(ino)?;
            tx.open_table(HOT)?.insert(ino, 0u64)?;
            let old_size = cur.size;
            cur.media = false;
            cur.hot = true;
            cur.cow = false;
            cur.size = 0;
            cur.mtime_ns = now;
            cur.ctime_ns = now;
            inodes.insert(ino, &cur.encode()[..])?;
            Ok((true, -(old_size as i64), 0))
        }, || {
            self.inode_cache.remove(&ino);
            self.layout_cache.remove(&ino);
            self.media.rows.remove(&ino);
        })?;
        if done {
            self.hot_state(ino);
        }
        Ok(done)
    }

    /// Reads the bytes an extent list describes (`len` bytes from offset 0).
    #[cfg(feature = "jxl")]
    fn read_extent_bytes(&self, extents: &[(u64, ChunkId, Loc)], len: u64) -> Result<Vec<u8>> {
        read_extents(&self.segs, &self.pool(), extents, len)
    }

    /// Ingests `data` as the new content of a file (no inline row, never declined).
    fn ingest_bytes(&self, data: &[u8], audio: Option<AudioRegion>, new_chunks: &mut Vec<(ChunkId, Loc)>) -> Result<Vec<(u64, ChunkId, u32)>> {
        let reader_tx = self.j.db.begin_read()?;
        let known = reader_tx.open_table(CHUNKS)?;
        let claims = ClaimSet::new();
        let (stored, new_raw) = (AtomicU64::new(0), AtomicU64::new(0));
        let cx = IngestCtx { known: &known, claims: &claims, stored: &stored, new_raw: &new_raw, policy: None };
        match self.ingest_stream(data, Some(data.len() as u64), 0, audio, &cx, new_chunks)? {
            Body::Extents(list) => Ok(list),
            _ => bail!("ingest returned no extents"),
        }
    }

    /// In a publish transaction: replaces the extents of `ino` — which must still be exactly
    /// `old` — by `new` (whose records `new_chunks` were appended and synced). Refcounts follow.
    /// Ok(false): the file or a deduplicated-against chunk changed meanwhile (nothing written).
    fn swap_extents(tx: &redb::WriteTransaction, ino: u64, old: &[(u64, ChunkId, Loc)], new: &[(u64, ChunkId, u32)], new_chunks: &[(ChunkId, Loc)]) -> Result<bool> {
        let mut chunks = tx.open_table(CHUNKS)?;
        let mut extents = tx.open_table(EXTENTS)?;
        let mut cur = vec![];
        for r in extents.range((ino, 0)..=(ino, u64::MAX))? {
            let (k, v) = r?;
            let (id, len) = decode_extent(v.value());
            cur.push((k.value().1, id, len));
        }
        if cur.len() != old.len() || cur.iter().zip(old).any(|(c, o)| c.0 != o.0 || c.1 != o.1 || c.2 != o.2.raw_len) {
            return Ok(false);
        }
        for (id, loc) in new_chunks {
            if chunks.get(id)?.is_none() {
                chunks.insert(id, &encode_chunk(*loc, 0))?;
            }
        }
        for (_, id, _) in new {
            if chunks.get(id)?.is_none() {
                return Ok(false); // deduplicated against a chunk compacted away meanwhile
            }
        }
        for (_, id, _) in &cur {
            let v = chunks.get(id)?.map(|v| *v.value()).context("extent references unknown chunk")?;
            let (loc, refs) = decode_chunk(&v);
            chunks.insert(id, &encode_chunk(loc, refs.saturating_sub(1)))?;
        }
        extents.retain_in((ino, 0)..=(ino, u64::MAX), |_, _| false)?;
        for (off, id, len) in new {
            let v = chunks.get(id)?.map(|v| *v.value()).context("extent references unknown chunk")?;
            let (loc, refs) = decode_chunk(&v);
            chunks.insert(id, &encode_chunk(loc, refs + 1))?;
            extents.insert((ino, *off), &encode_extent(id, *len))?;
        }
        Ok(true)
    }

    /// Writes the decline rows collected so far (one durable transaction; a crash before it
    /// only means those files are tried again).
    pub fn jxl_flush(&self) -> Result<()> {
        let skips = std::mem::take(&mut *self.media.pending_skips.lock().unwrap());
        if skips.is_empty() {
            return Ok(());
        }
        self.durable_txn(|tx| {
            let mut t = tx.open_table(MEDIA)?;
            for (ino, row) in &skips {
                if t.get(*ino)?.is_none_or(|v| !matches!(MediaRow::decode(v.value()), Ok(MediaRow::Jxl { .. }))) {
                    t.insert(*ino, &row.encode()[..])?;
                }
            }
            Ok(())
        }, || {
            for (ino, _) in &skips {
                self.media.rows.remove(ino);
            }
        })
    }

    #[cfg(feature = "jxl")]
    fn jxl_decline(&self, ino: u64, i: &Inode, why: String) -> ConvertOutcome {
        self.media.pending_skips.lock().unwrap().push((ino, MediaRow::Skip { size: i.size, mtime_ns: i.mtime_ns }));
        ConvertOutcome::Declined(why)
    }

    /// Converts the sealed JPEG file `ino` to JPEG XL (see the module doc). `pool`: where libjxl
    /// runs (the media job passes a low-priority pool).
    #[cfg(feature = "jxl")]
    pub fn jxl_convert(&self, ino: u64, pool: &rayon::ThreadPool) -> Result<ConvertOutcome> {
        self.jxl_convert_staged(ino, pool, false)
    }

    /// `jxl_convert` with a test hook: `stop_before_publish` appends and syncs the JPEG XL
    /// records, then returns `Raced` without publishing (what a crash at that point leaves).
    #[cfg(feature = "jxl")]
    #[doc(hidden)]
    pub fn jxl_convert_staged(&self, ino: u64, pool: &rayon::ThreadPool, stop_before_publish: bool) -> Result<ConvertOutcome> {
        use crate::media::jpegxl;
        if rayon::current_thread_index().is_some() {
            return off_pool(|| self.jxl_convert_staged(ino, pool, stop_before_publish));
        }
        let _m = self.media.lock(ino);
        let i = match self.stat(ino) {
            Ok(i) => i,
            Err(_) => return Ok(ConvertOutcome::Ineligible("gone")),
        };
        if i.kind != Kind::File {
            return Ok(ConvertOutcome::Ineligible("not a file"));
        }
        if i.media {
            return Ok(ConvertOutcome::Ineligible("already converted"));
        }
        if i.hot || i.cow {
            return Ok(ConvertOutcome::Ineligible("being written"));
        }
        if !(JXL_MIN_BYTES..=JXL_MAX_BYTES).contains(&i.size) {
            return Ok(ConvertOutcome::Ineligible("size"));
        }
        if let Ok(Some(MediaRow::Skip { size, mtime_ns })) = self.media_row(ino) {
            if size == i.size && mtime_ns == i.mtime_ns {
                return Ok(ConvertOutcome::Ineligible("declined before"));
            }
        }
        let layout = match self.load_layout(ino) {
            Ok(l) => l,
            Err(_) => return Ok(ConvertOutcome::Raced),
        };
        if layout.hot || layout.inline.is_some() || !layout.overlay.is_empty() || layout.size != i.size {
            return Ok(ConvertOutcome::Ineligible("not plain sealed"));
        }
        let orig = match self.read_extent_bytes(&layout.extents, i.size) {
            Ok(v) => v,
            Err(e) if is_stale_loc(&e) => return Ok(ConvertOutcome::Raced),
            Err(e) => return Err(e),
        };
        if !jpegxl::is_jpeg(&orig) {
            return Ok(self.jxl_decline(ino, &i, "not a JPEG (no FF D8 FF)".into()));
        }
        let hash = *blake3::hash(&orig).as_bytes();
        // Fast dedup path: if another converted JPEG with the exact same original BLAKE3 already
        // exists, reuse its JXL chunk extents directly without running expensive libjxl encode+decode.
        let reused = if !stop_before_publish {
            self.find_jxl_donor(ino, i.size, &hash)?
        } else {
            None
        };
        let was_reused = reused.is_some();
        let (jxl_len, list, new_chunks, _ingest_guard) = if let Some((jxl_len, donor_extents)) = reused {
            drop(orig);
            let ingest = self.ingest_lock.lock().unwrap();
            (jxl_len, donor_extents, vec![], ingest)
        } else {
            let jxl = match jpegxl::transcode_verified(&orig, JXL_EFFORT, pool) {
                Ok(v) => v,
                Err(e) if e.downcast_ref::<jpegxl::Rejected>().is_some() => return Ok(self.jxl_decline(ino, &i, format!("{e:#}"))),
                Err(e) => return Err(e),
            };
            if (jxl.len() as f64) > (orig.len() as f64) * (1.0 - JXL_MIN_SAVING) {
                return Ok(self.jxl_decline(ino, &i, format!("no gain ({} → {} bytes)", orig.len(), jxl.len())));
            }
            drop(orig);
            let ingest = self.ingest_lock.lock().unwrap();
            let mut new_chunks = vec![];
            let list = self.ingest_bytes(&jxl, None, &mut new_chunks)?;
            // Records before the durable commit that references them (I4, segment.rs).
            self.j.sync_segments(SyncMode::Barrier)?;
            if stop_before_publish {
                return Ok(ConvertOutcome::Raced);
            }
            (jxl.len() as u64, list, new_chunks, ingest)
        };
        let _gate = self.seal_gate.write().unwrap();
        let skips = std::mem::take(&mut *self.media.pending_skips.lock().unwrap());
        let row = MediaRow::Jxl { orig_len: i.size, jxl_len, hash };
        let done = self.durable_txn(|tx| {
            let mut media = tx.open_table(MEDIA)?;
            for (s_ino, s_row) in &skips {
                if media.get(*s_ino)?.is_none_or(|v| !matches!(MediaRow::decode(v.value()), Ok(MediaRow::Jxl { .. }))) {
                    media.insert(*s_ino, &s_row.encode()[..])?;
                }
            }
            let mut inodes = tx.open_table(INODES)?;
            let Some(mut cur) = inodes.get(ino)?.map(|v| Inode::decode(v.value())).transpose()? else { return Ok(false) };
            if cur.kind != Kind::File || cur.hot || cur.cow || cur.media || cur.size != i.size || cur.mtime_ns != i.mtime_ns {
                return Ok(false);
            }
            if tx.open_table(INLINE)?.get(ino)?.is_some() {
                return Ok(false);
            }
            if !Self::swap_extents(tx, ino, &layout.extents, &list, &new_chunks)? {
                return Ok(false);
            }
            cur.media = true;
            inodes.insert(ino, &cur.encode()[..])?;
            media.insert(ino, &row.encode()[..])?;
            tx.open_table(SUPER)?.insert("next_segment", self.segs.next_id() as u64)?;
            Ok(true)
        }, || {
            self.inode_cache.remove(&ino);
            self.layout_cache.remove(&ino);
            self.media.rows.remove(&ino);
            for (s_ino, _) in &skips {
                self.media.rows.remove(s_ino);
            }
        })?;
        drop(_gate);
        drop(_ingest_guard);
        if done {
            self.media.jxl_by_hash.insert(hash, (i.size, jxl_len, ino));
            Ok(ConvertOutcome::Converted { orig: i.size, jxl: jxl_len })
        } else {
            if was_reused {
                self.media.jxl_by_hash.remove(&hash);
            }
            Ok(ConvertOutcome::Raced)
        }
    }

    /// Looks up an existing converted JPEG inode with identical `(orig_len, hash)` and returns its
    /// JXL `(jxl_len, extents)` if all chunks are still live in CHUNKS.
    #[cfg(feature = "jxl")]
    fn find_jxl_donor(&self, self_ino: u64, orig_len: u64, hash: &[u8; 32]) -> Result<Option<(u64, Vec<(u64, ChunkId, u32)>)>> {
        let Some((d_orig, d_jxl, donor_ino)) = self.media.jxl_by_hash.get(hash) else {
            return Ok(None);
        };
        if d_orig != orig_len || donor_ino == self_ino {
            return Ok(None);
        }
        let tx = self.j.db.begin_read()?;
        let Some(iv) = tx.open_table(INODES)?.get(donor_ino)? else {
            self.media.jxl_by_hash.remove(hash);
            return Ok(None);
        };
        let di = Inode::decode(iv.value())?;
        if !di.media || di.hot || di.cow || di.size != orig_len {
            self.media.jxl_by_hash.remove(hash);
            return Ok(None);
        }
        let row = tx.open_table(MEDIA)?.get(donor_ino)?.map(|v| MediaRow::decode(v.value())).transpose()?;
        if !matches!(row, Some(MediaRow::Jxl { orig_len: o, jxl_len: j, hash: h }) if o == orig_len && j == d_jxl && &h == hash) {
            self.media.jxl_by_hash.remove(hash);
            return Ok(None);
        }
        let ext = tx.open_table(EXTENTS)?;
        let chunks = tx.open_table(CHUNKS)?;
        let mut out = vec![];
        let mut covered = 0u64;
        for r in ext.range((donor_ino, 0)..=(donor_ino, u64::MAX))? {
            let (k, v) = r?;
            let off = k.value().1;
            let (id, len) = decode_extent(v.value());
            if off != covered || chunks.get(&id)?.is_none() {
                return Ok(None);
            }
            out.push((off, id, len));
            covered += len as u64;
        }
        if covered != d_jxl || out.is_empty() {
            return Ok(None);
        }
        Ok(Some((d_jxl, out)))
    }

    /// Restores a file stored as JPEG XL to plain chunks (reconstruction verified against the
    /// original's BLAKE3 before anything is published). Ok(false): it was not converted.
    pub fn jxl_restore(&self, ino: u64) -> Result<bool> {
        if rayon::current_thread_index().is_some() {
            return off_pool(|| self.jxl_restore(ino));
        }
        let _m = self.media.lock(ino);
        for _ in 0..4 {
            let i = self.stat(ino)?;
            if !i.media {
                return Ok(false);
            }
            let Some(MediaRow::Jxl { orig_len, hash, .. }) = self.media_row(ino)? else { bail!("inode {ino} has the media flag but no JPEG XL row") };
            let layout = self.load_layout(ino)?;
            let orig = match self.media_original(ino, false) {
                Ok(Some(v)) => v,
                Ok(None) => bail!("inode {ino}: JPEG XL row vanished"),
                Err(e) if is_stale_loc(&e) => continue,
                Err(e) => return Err(e),
            };
            ensure!(orig.len() as u64 == orig_len && blake3::hash(&orig).as_bytes() == &hash, "inode {ino}: reconstruction does not match the original");
            let _ingest = self.ingest_lock.lock().unwrap();
            let mut new_chunks = vec![];
            let list = self.ingest_bytes(&orig, None, &mut new_chunks)?;
            // Records before the durable commit that references them (I4, segment.rs).
            self.j.sync_segments(SyncMode::Barrier)?;
            let done = self.durable_txn(|tx| {
                let mut inodes = tx.open_table(INODES)?;
                let Some(mut cur) = inodes.get(ino)?.map(|v| Inode::decode(v.value())).transpose()? else { return Ok(false) };
                if !cur.media || cur.size != orig_len {
                    return Ok(false);
                }
                if !Self::swap_extents(tx, ino, &layout.extents, &list, &new_chunks)? {
                    return Ok(false);
                }
                cur.media = false;
                inodes.insert(ino, &cur.encode()[..])?;
                tx.open_table(MEDIA)?.remove(ino)?;
                tx.open_table(SUPER)?.insert("next_segment", self.segs.next_id() as u64)?;
                Ok(true)
            }, || {
                self.inode_cache.remove(&ino);
                self.layout_cache.remove(&ino);
                self.media.rows.remove(&ino);
            })?;
            if done {
                return Ok(true);
            }
        }
        bail!("inode {ino}: JPEG XL restore kept racing with other changes")
    }

    // ------------------------------------------------------------------ job support

    /// One pass over the namespace for the media job and status (see [`MediaScan`]). Also
    /// sweeps MEDIA rows that no longer apply (inode gone; a decline for a file that changed).
    pub fn media_scan(&self) -> Result<MediaScan> {
        let epoch = self.epoch();
        let mut s = MediaScan { epoch, ..Default::default() };
        let mut stale = vec![];
        {
            let tx = self.j.db.begin_read()?;
            let inodes = tx.open_table(INODES)?;
            let chunks = tx.open_table(CHUNKS)?;
            let extents = tx.open_table(EXTENTS)?;
            let rows = read_rows(&tx)?;
            let mut seen = HashSet::new();
            for r in tx.open_table(DIRENTS)?.iter()? {
                let (k, v) = r?;
                let name = k.value().1;
                let ino = v.value();
                if is_appledouble(name) {
                    continue;
                }
                let (jpeg, wav) = (is_jpeg_name(name), name_ext_is(name, audio::is_audio_ext));
                let is_jxl = matches!(rows.get(&ino), Some(MediaRow::Jxl { .. }));
                if !jpeg && !wav && !is_jxl {
                    continue;
                }
                if !seen.insert(ino) {
                    continue;
                }
                let Some(i) = inodes.get(ino)?.map(|v| Inode::decode(v.value())).transpose()? else { continue };
                if i.kind != Kind::File {
                    continue;
                }
                if wav && !i.media {
                    s.audio_files += 1;
                    s.audio_bytes += i.size;
                    if !i.hot && !i.cow {
                        let mut stored = 0u64;
                        for r in extents.range((ino, 0)..=(ino, u64::MAX))? {
                            let (_, v) = r?;
                            let (id, _) = decode_extent(v.value());
                            if let Some(c) = chunks.get(&id)? {
                                stored += decode_chunk(c.value()).0.stored_len as u64 + crate::segment::HEADER_LEN as u64;
                            }
                        }
                        if stored > 0 {
                            s.audio_saved_bytes += i.size.saturating_sub(stored);
                        }
                    }
                    continue;
                }
                if !jpeg && !i.media {
                    continue;
                }
                s.jpeg_files += 1;
                s.jpeg_bytes += i.size;
                match rows.get(&ino) {
                    Some(MediaRow::Jxl { orig_len, jxl_len, hash }) if i.media => {
                        self.media.jxl_by_hash.insert(*hash, (*orig_len, *jxl_len, ino));
                        s.jpeg_converted += 1;
                        s.jpeg_saved_bytes += orig_len.saturating_sub(*jxl_len);
                        s.converted.push(ino);
                        s.converted_bytes += orig_len;
                        continue;
                    }
                    Some(MediaRow::Skip { size, mtime_ns }) if *size == i.size && *mtime_ns == i.mtime_ns => {
                        s.jpeg_declined += 1;
                        continue;
                    }
                    _ => {}
                }
                if (JXL_MIN_BYTES..=JXL_MAX_BYTES).contains(&i.size) {
                    s.jpeg_pending += 1;
                    if !i.hot && !i.cow {
                        s.pending.push(ino);
                    }
                }
            }
            for (ino, row) in &rows {
                let i = inodes.get(*ino)?.map(|v| Inode::decode(v.value())).transpose()?;
                let keep = match (row, &i) {
                    (MediaRow::Jxl { orig_len, jxl_len, .. }, Some(i)) => {
                        if i.media && i.kind == Kind::File && seen.insert(*ino) {
                            s.jpeg_files += 1;
                            s.jpeg_bytes += i.size;
                            s.jpeg_converted += 1;
                            s.jpeg_saved_bytes += orig_len.saturating_sub(*jxl_len);
                            s.converted.push(*ino);
                            s.converted_bytes += orig_len;
                        }
                        i.media
                    }
                    (MediaRow::Skip { size, mtime_ns }, Some(i)) => *size == i.size && *mtime_ns == i.mtime_ns,
                    (_, None) => false,
                };
                if !keep {
                    stale.push(*ino);
                }
            }
        }
        if !stale.is_empty() {
            self.durable_txn(|tx| {
                let inodes = tx.open_table(INODES)?;
                let mut t = tx.open_table(MEDIA)?;
                for ino in &stale {
                    // Re-checked inside the transaction: a conversion may have published since.
                    let media = inodes.get(*ino)?.map(|v| Inode::decode(v.value())).transpose()?.is_some_and(|i| i.media);
                    if !media {
                        t.remove(*ino)?;
                    }
                }
                Ok(())
            }, || {
                for ino in &stale {
                    self.media.rows.remove(ino);
                }
            })?;
        }
        Ok(s)
    }

    /// What the JPEG XL option would change (Preferences ▸ Photos ▸ Estimate): turning it on —
    /// up to `sample` of the photos not yet converted (spread evenly over the disk) are encoded as
    /// JPEG XL for real and compared with what they occupy now (their records), the rate applied
    /// to all of them; turning it off — the exact bytes the converted photos save now.
    #[cfg(feature = "jxl")]
    pub fn jpeg_xl_estimate(&self, sample: usize, pool: &rayon::ThreadPool) -> Result<JxlEstimate> {
        let t0 = std::time::Instant::now();
        let ms = self.media_scan()?;
        let mut e = JxlEstimate {
            jpeg_files: ms.jpeg_files,
            jpeg_bytes: ms.jpeg_bytes,
            converted_files: ms.jpeg_converted,
            converted_saved_bytes: ms.jpeg_saved_bytes,
            pending_files: ms.pending.len() as u64,
            ..Default::default()
        };
        for ino in &ms.pending {
            e.pending_bytes += self.stat(*ino).map(|i| i.size).unwrap_or(0);
        }
        let n = ms.pending.len();
        let take = sample.min(n);
        for k in 0..take {
            let ino = ms.pending[k * n / take];
            let Ok(orig) = self.read_file(ino) else { continue };
            // What its records occupy now (a JPEG is stored Raw or with zstd when that gains ≥ 1 %).
            let stored: u64 = {
                let tx = self.j.db.begin_read()?;
                let (ext, chunks) = (tx.open_table(EXTENTS)?, tx.open_table(CHUNKS)?);
                let mut b = 0u64;
                for r in ext.range((ino, 0)..=(ino, u64::MAX))? {
                    let (_, v) = r?;
                    let (id, _) = decode_extent(v.value());
                    if let Some(c) = chunks.get(&id)? {
                        b += decode_chunk(c.value()).0.stored_len as u64 + crate::segment::HEADER_LEN as u64;
                    }
                }
                b.max(1)
            };
            // A photo libjxl declines stays as it is: no saving.
            let jxl = crate::media::jpegxl::encode_jpeg(&orig, JXL_EFFORT, pool).map(|j| j.len() as u64 + crate::segment::HEADER_LEN as u64).unwrap_or(stored);
            e.sampled_files += 1;
            e.sampled_bytes += orig.len() as u64;
            e.sampled_stored_bytes += stored;
            e.sampled_jxl_bytes += jxl.min(stored);
        }
        if e.sampled_bytes > 0 {
            let rate = e.sampled_stored_bytes.saturating_sub(e.sampled_jxl_bytes) as f64 / e.sampled_bytes as f64;
            e.est_saving_bytes = (rate * e.pending_bytes as f64) as u64;
        }
        e.secs = t0.elapsed().as_secs_f64();
        Ok(e)
    }

    #[cfg(not(feature = "jxl"))]
    pub fn jpeg_xl_estimate(&self, _sample: usize, _pool: &rayon::ThreadPool) -> Result<JxlEstimate> {
        bail!("this build has no JPEG XL support (feature `jxl`)")
    }

    /// Bytes available to unprivileged writers on the store's volume.
    pub fn free_space(&self) -> u64 {
        let Ok(p) = CString::new(self.root.as_os_str().as_bytes()) else { return 0 };
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(p.as_ptr(), &mut st) } != 0 {
            return 0;
        }
        st.f_bavail as u64 * st.f_frsize as u64
    }

    /// (reconstructions done by this process, their mean latency in ms).
    pub fn media_reconstructions(&self) -> (u64, f64) {
        let n = self.media.reconstructions.load(Relaxed);
        (n, if n == 0 { 0.0 } else { self.media.reconstruct_ns.load(Relaxed) as f64 / n as f64 / 1e6 })
    }
}

/// Runs `f` on a plain thread and waits for it. Conversions and restores hold `ingest_lock` while
/// they wait for the store pool; on a rayon worker that wait steals queued tasks of the worker's
/// own pool — possibly another conversion, which then blocks on the lock its own stack holds.
fn off_pool<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    std::thread::scope(|s| s.spawn(f).join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
}

/// Reads `len` bytes described by `extents` (sorted, contiguous from 0) with batched parallel
/// fetches.
#[cfg(feature = "jxl")]
fn read_extents(segs: &Segments, pool: &rayon::ThreadPool, extents: &[(u64, ChunkId, Loc)], len: u64) -> Result<Vec<u8>> {
    let covered = extents.last().map(|e| e.0 + e.2.raw_len as u64).unwrap_or(0);
    ensure!(covered == len, "extents cover {covered} of {len} bytes");
    let mut out = uninit_vec(len as usize);
    let base = out.as_mut_ptr() as usize;
    let list: Vec<(ChunkId, Loc)> = extents.iter().map(|e| (e.1, e.2)).collect();
    fetch_batch(segs, Some(pool), &list, &|i, data| {
        let off = extents[i].0 as usize;
        ensure!(off + data.len() <= len as usize, "extent beyond the file");
        // SAFETY: extents are disjoint ranges inside `out`, which outlives the batch.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), (base + off) as *mut u8, data.len()) };
        Ok(())
    })?;
    Ok(out)
}

/// The JPEG XL extents of `ino` as committed now.
#[cfg(feature = "jxl")]
fn jxl_extents(j: &Journal, ino: u64) -> Result<Vec<(u64, ChunkId, Loc)>> {
    let tx = j.db.begin_read()?;
    let ext = tx.open_table(EXTENTS)?;
    let chunks = tx.open_table(CHUNKS)?;
    let mut out = vec![];
    for r in ext.range((ino, 0)..=(ino, u64::MAX))? {
        let (k, v) = r?;
        let (id, len) = decode_extent(v.value());
        let (loc, _) = decode_chunk(chunks.get(&id)?.context("dangling extent")?.value());
        ensure!(loc.raw_len == len, "extent/chunk length mismatch");
        out.push((k.value().1, id, loc));
    }
    Ok(out)
}

/// Reconstructs and verifies the original of a converted file (no cache involved).
#[allow(unused_variables)]
fn reconstruct_raw(j: &Journal, segs: &Segments, pool: &rayon::ThreadPool, ino: u64, orig_len: u64, jxl_len: u64, hash: &[u8; 32]) -> Result<Arc<[u8]>> {
    #[cfg(feature = "jxl")]
    {
        // Retry on stale segment locations (concurrent compaction retiring a segment).
        let mut attempt = 0;
        let jxl = loop {
            let extents = jxl_extents(j, ino)?;
            match read_extents(segs, pool, &extents, jxl_len) {
                Ok(v) => break v,
                Err(e) if attempt < 2 && is_stale_loc(&e) => attempt += 1,
                Err(e) => return Err(e),
            }
        };
        let orig = crate::media::jpegxl::decode_jpeg(&jxl, orig_len as usize, pool).with_context(|| format!("reconstruct JPEG of inode {ino}"))?;
        ensure!(orig.len() as u64 == orig_len && blake3::hash(&orig).as_bytes() == hash, "inode {ino}: JPEG XL reconstruction does not match the original ({} of {orig_len} bytes)", orig.len());
        Ok(Arc::from(orig))
    }
    #[cfg(not(feature = "jxl"))]
    bail!("inode {ino} is stored as JPEG XL, but this build has no JPEG XL support (feature `jxl`)")
}

#[allow(clippy::too_many_arguments)]
fn reconstruct(j: &Journal, segs: &Segments, pool: &rayon::ThreadPool, ino: u64, orig_len: u64, jxl_len: u64, hash: &[u8; 32], st: &MediaState) -> Result<Arc<[u8]>> {
    let t0 = Instant::now();
    let v = reconstruct_raw(j, segs, pool, ino, orig_len, jxl_len, hash)?;
    st.reconstructions.fetch_add(1, Relaxed);
    st.reconstruct_ns.fetch_add(t0.elapsed().as_nanos() as u64, Relaxed);
    Ok(v)
}

#[cfg(test)]
mod wave1a_media_tests {
    use super::*;

    #[test]
    fn truncate_zero_on_jxl_drops_without_restoring() {
        let dir = std::env::temp_dir().join(format!("kraken-jxl-trunc0-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = crate::profile::Profile::Balanced.settings();
        s.cache_bytes = 16 << 20;
        s.threads = 2;
        let st = Store::create(&dir, s).unwrap();

        // Create and seal a file (large enough to use extents, not inline).
        let (ino, _) = st.create_file(ROOT_INO, b"photo.jpg", 0o644, true).unwrap();
        let body = vec![0x42u8; 128 << 10];
        st.write_at(ino, 0, &body).unwrap();
        st.seal_pass(&SealConfig { seal_after: Duration::ZERO, ..SealConfig::realtime() }).unwrap();
        let orig_len = (body.len() as u64) + 32_768;
        let fake_hash = [0xAAu8; 32];

        // Mark `ino` as a JXL-converted file with a synthetic MEDIA row (if `truncate(0)` ever
        // attempted `jxl_restore`, decoding this payload would fail AND 0 free space would fail
        // with ENOSPC).
        st.durable_txn_with_delta(|tx| {
            let mut inodes = tx.open_table(INODES)?;
            let mut i = Inode::decode(inodes.get(ino)?.unwrap().value())?;
            let old = i.size;
            i.media = true;
            i.size = orig_len;
            inodes.insert(ino, &i.encode()[..])?;
            let row = MediaRow::Jxl { orig_len, jxl_len: body.len() as u64, hash: fake_hash };
            tx.open_table(MEDIA)?.insert(ino, &row.encode()[..])?;
            Ok(((), orig_len as i64 - old as i64, 0))
        }, || {
            st.inode_cache.remove(&ino);
            st.layout_cache.remove(&ino);
            st.media.rows.remove(&ino);
        }).unwrap();
        assert!(st.stat(ino).unwrap().media);
        assert_eq!(st.statfs_fast().0, orig_len);

        // Simulate a completely full volume: truncate(0) must still succeed without restoring.
        st.test_set_free_space(Some(0));
        let truncated = st.truncate(ino, 0).unwrap();
        assert_eq!(truncated.size, 0);
        assert!(!truncated.media);
        assert_eq!(st.media_reconstructions().0, 0, "truncate(0) must never reconstruct/restore JXL");
        assert_eq!(st.statfs_fast().0, 0);

        let exact = st.stats().unwrap();
        assert_eq!(st.statfs_fast(), (exact.logical_bytes, exact.inodes));
        let (problems, _, _, _) = st.fsck().unwrap();
        assert!(problems.is_empty(), "fsck: {problems:?}");
        drop(st);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
