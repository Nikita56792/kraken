//! Segment compaction / garbage collection (docs/VOLUME-DESIGN.md §5.3).
//!
//! Segments are append-only, so chunks whose refcount dropped to 0 (garbage) and records that no
//! committed metadata describes (unindexed: appended by an ingest that crashed or whose publish
//! did not happen) only accumulate. `Store::compact` reclaims them:
//!
//! 1. Plan (under `ingest_lock`): the open segment is closed (`Segments::rotate`), so every
//!    segment below the returned id is immutable; the chunk table is scanned once and grouped by
//!    segment; a segment is a victim if its dead fraction (garbage + unindexed bytes over file
//!    bytes) reaches `min_garbage_fraction`, or it has at least `min_unindexed_bytes` unindexed.
//! 2. Per group of victims (again under `ingest_lock`, held until the old files are gone):
//!    every planned row is re-read; refcount > 0 → the record is read, fully verified (header,
//!    id, lengths, payload checksum) and its payload appended unchanged (same codec) through the
//!    normal append path; refcount 0 → dropped. The new segment gets a barrier (F_BARRIERFSYNC: ordered before the
//!    commit, whose F_FULLFSYNC then makes it durable — segment.rs).
//! 3. ONE durable transaction points the chunk rows at the copies (keeping their current
//!    refcounts), deletes the rows of dropped garbage, and records the victims in RETIRED.
//! 4. Only after that commit are the old files unlinked (RETIRED rows are removed afterwards; a
//!    crash in between leaves rows that `open` completes).
//!
//! Crash safety: until step 3 commits, no metadata references the copies (they are unindexed
//! bytes of a newer segment) and the old segments are untouched. After it, the copies are
//! durable (step 2 synced them first) and the old files are only garbage.
//!
//! Concurrency:
//! * Sealer / import: refcounts only INCREASE while `ingest_lock` is held (a publish), and chunk
//!   rows only get locations in segments at or above the rotation point. Holding the lock from
//!   re-validation to unlink therefore means a garbage chunk cannot be resurrected by a seal batch
//!   between "decided to drop" and "dropped" (the batch would dedup against a row that is about
//!   to vanish). Mutations that only DECREASE refcounts (unlink, copy-on-write, truncate) run
//!   concurrently: a chunk copied as live that becomes garbage meanwhile is simply garbage in its
//!   new segment.
//! * Readers holding locations of a retired segment (a cached `Layout`, a read in flight): segment
//!   ids are never reused, so a stale location can only (a) be read through a handle opened before
//!   the unlink — the unlinked file still holds the verified record, the data is right — or
//!   (b) fail with ENOENT. Every reader of locations re-resolves on ENOENT: `read_at` reloads the
//!   layout (the layout cache is cleared by the commit), the copy-on-write/materialization paths
//!   reload their view, scrub re-reads the chunk row. No reader epochs are needed.

use super::*;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct CompactPolicy {
    /// A segment is compacted when (garbage + unindexed bytes) / file bytes reaches this.
    pub min_garbage_fraction: f64,
    /// ... or when it holds at least this many unindexed bytes (crash leftovers).
    pub min_unindexed_bytes: u64,
    /// Plan and report only.
    pub dry_run: bool,
    /// Live bytes copied per transaction (bounds the time `ingest_lock` blocks the sealer).
    pub max_group_bytes: u64,
    /// Test hook: print a stage marker to stderr and sleep this long at every stage boundary.
    pub stage_pause: Duration,
}

impl Default for CompactPolicy {
    fn default() -> Self {
        Self { min_garbage_fraction: 0.5, min_unindexed_bytes: 1 << 20, dry_run: false, max_group_bytes: 1 << 30, stage_pause: Duration::ZERO }
    }
}

#[derive(Clone, Debug, Default)]
pub struct SegmentUsage {
    pub id: u32,
    pub file_bytes: u64,
    pub live_records: u64,
    pub live_bytes: u64,
    pub garbage_records: u64,
    pub garbage_bytes: u64,
    pub unindexed_bytes: u64,
}

impl SegmentUsage {
    pub fn dead_fraction(&self) -> f64 {
        if self.file_bytes == 0 { 0.0 } else { 1.0 - self.live_bytes as f64 / self.file_bytes as f64 }
    }
}

#[derive(Clone, Debug, Default)]
pub struct CompactReport {
    pub segments_scanned: u64,
    /// Victims chosen by the policy (with their usage at planning time).
    pub candidates: Vec<SegmentUsage>,
    pub segments_compacted: u64,
    pub records_copied: u64,
    pub bytes_copied: u64,
    pub garbage_records_dropped: u64,
    /// File bytes of the removed segments.
    pub bytes_removed: u64,
    /// Groups that were left untouched (reason), e.g. a record failed verification.
    pub skipped: Vec<(Vec<u32>, String)>,
}

impl CompactReport {
    /// Net space returned to the file system.
    pub fn bytes_reclaimed(&self) -> i64 {
        self.bytes_removed as i64 - self.bytes_copied as i64
    }
}

const REC_HDR: u64 = crate::segment::HEADER_LEN as u64;

/// Internal signal from a compaction commit when concurrent streaming/cloning resurrected
/// one or more planned-dead chunks: the caller copies ONLY those chunks and retries without
/// discarding the already-copied live records.
#[derive(Debug)]
struct ResurrectedChunks(Vec<(ChunkId, Loc)>);
impl std::fmt::Display for ResurrectedChunks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} garbage chunk(s) resurrected during compaction", self.0.len())
    }
}
impl std::error::Error for ResurrectedChunks {}

/// Same signal for `recompress_commit`, carrying indexes into its `dead` vec (whose verified
/// payloads are already in memory).
#[derive(Debug)]
struct ResurrectedIdx(Vec<usize>);
impl std::fmt::Display for ResurrectedIdx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} garbage chunk(s) resurrected during recompression", self.0.len())
    }
}
impl std::error::Error for ResurrectedIdx {}

impl StoreInner {
    fn compact_stage(&self, policy: &CompactPolicy, what: &str) {
        if !policy.stage_pause.is_zero() {
            eprintln!("kraken-compact-stage: {what}");
            std::thread::sleep(policy.stage_pause);
        }
    }

    fn retired_segments_tx(&self, tx: &redb::ReadTransaction) -> Result<HashSet<u32>> {
        let t = match tx.open_table(RETIRED) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(HashSet::new()),
            Err(e) => return Err(e.into()),
        };
        let mut out = HashSet::new();
        for r in t.iter()? {
            out.insert(r?.0.value());
        }
        Ok(out)
    }

    /// Per-segment usage of every immutable segment from a pre-captured snapshot (runs WITHOUT
    /// `ingest_lock` so the sealer is never stalled during the CHUNKS scan).
    fn segment_usage_from_snapshot(
        &self,
        snapshot: redb::ReadTransaction,
        boundary: u32,
        retired: &HashSet<u32>,
        seg_ids: &[u32],
    ) -> Result<(Vec<SegmentUsage>, HashMap<u32, Vec<(ChunkId, Loc)>>)> {
        let mut rows: HashMap<u32, Vec<(ChunkId, Loc)>> = HashMap::new();
        let mut usage: HashMap<u32, SegmentUsage> = HashMap::new();
        for (idx, r) in snapshot.open_table(CHUNKS)?.iter()?.enumerate() {
            if idx & 4095 == 0 && self.j.shutdown.load(Relaxed) {
                bail!("shutdown requested");
            }
            let (k, v) = r?;
            let (loc, refs) = decode_chunk(v.value());
            let u = usage.entry(loc.segment).or_insert_with(|| SegmentUsage { id: loc.segment, ..Default::default() });
            let bytes = REC_HDR + loc.stored_len as u64;
            if refs > 0 {
                u.live_records += 1;
                u.live_bytes += bytes;
            } else {
                u.garbage_records += 1;
                u.garbage_bytes += bytes;
            }
            if loc.segment < boundary {
                rows.entry(loc.segment).or_default().push((*k.value(), loc));
            }
        }
        drop(snapshot);
        let mut out = vec![];
        for &sid in seg_ids {
            if sid >= boundary || retired.contains(&sid) {
                continue;
            }
            let mut u = usage.remove(&sid).unwrap_or(SegmentUsage { id: sid, ..Default::default() });
            u.file_bytes = self.segs.file_len(sid)?;
            u.unindexed_bytes = u.file_bytes.saturating_sub(u.live_bytes + u.garbage_bytes);
            out.push(u);
        }
        Ok((out, rows))
    }

    pub(crate) fn retired_segments(&self) -> Result<HashSet<u32>> {
        let tx = self.j.db.begin_read()?;
        self.retired_segments_tx(&tx)
    }

    /// At open: finishes compactions whose commit happened but whose old files may still exist.
    pub(crate) fn finish_retired(&self) -> Result<()> {
        let retired = self.retired_segments()?;
        if retired.is_empty() {
            return Ok(());
        }
        for &sid in &retired {
            self.segs.retire(sid)?;
        }
        self.durable_txn(|tx| {
            let mut t = tx.open_table(RETIRED)?;
            for sid in &retired {
                t.remove(sid)?;
            }
            Ok(())
        }, || {})?;
        eprintln!("kraken: removed {} segment(s) retired by an interrupted compaction or recompression in {}", retired.len(), self.root.display());
        Ok(())
    }

    /// Reclaims garbage and unindexed segment bytes (see the module doc). Safe to run while the
    /// store serves reads and writes and the sealer runs.
    pub fn compact(&self, policy: &CompactPolicy) -> Result<CompactReport> {
        let mut report = CompactReport::default();
        // Hold `ingest_lock` only to rotate and capture a consistent read snapshot; release it
        // BEFORE scanning the full CHUNKS table so sealing is never stalled by planning.
        let (snapshot, boundary, retired, seg_ids, gen0) = {
            let _ingest = self.ingest_lock.lock().unwrap();
            // Segments at or above the pending floor hold records of a streaming ingest that are
            // not published yet: they look unindexed but must not be touched.
            let boundary = self.segs.rotate()?.min(self.pending_segment_floor().unwrap_or(u32::MAX));
            let snapshot = self.j.db.begin_read()?;
            let retired = self.retired_segments_tx(&snapshot)?;
            let seg_ids = self.segs.list_ids()?;
            (snapshot, boundary, retired, seg_ids, self.index_gen.load(SeqCst))
        };
        let (usage, mut rows) = self.segment_usage_from_snapshot(snapshot, boundary, &retired, &seg_ids)?;
        report.segments_scanned = usage.len() as u64;
        report.candidates = usage
            .into_iter()
            .filter(|u| u.file_bytes > u.live_bytes && (u.live_bytes == 0 || u.dead_fraction() >= policy.min_garbage_fraction || u.unindexed_bytes >= policy.min_unindexed_bytes))
            .collect();
        self.compact_stage(policy, &format!("planned {} victim(s)", report.candidates.len()));
        if policy.dry_run || report.candidates.is_empty() {
            return Ok(report);
        }
        let mut groups: Vec<Vec<SegmentUsage>> = vec![];
        let mut group_live = 0u64;
        for u in report.candidates.clone() {
            if groups.is_empty() || (group_live + u.live_bytes > policy.max_group_bytes && !groups.last().unwrap().is_empty()) {
                groups.push(vec![]);
                group_live = 0;
            }
            group_live += u.live_bytes;
            groups.last_mut().unwrap().push(u);
        }
        for group in groups {
            if self.j.shutdown.load(SeqCst) {
                break;
            }
            let ids: Vec<u32> = group.iter().map(|u| u.id).collect();
            let planned: Vec<(ChunkId, Loc)> = ids.iter().flat_map(|sid| rows.remove(sid).unwrap_or_default()).collect();
            match self.compact_group(policy, &group, planned, gen0, &mut report) {
                Ok(()) => {}
                Err(_) if self.j.shutdown.load(Relaxed) => break,
                Err(e) => report.skipped.push((ids, format!("{e:#}"))),
            }
        }
        if report.segments_compacted > 0 {
            // The copies live in a segment that is still open: seal it so that its parity
            // sidecar exists before the old (protected) segments are gone for good.
            self.seal_open_segment()?;
        }
        Ok(report)
    }

    /// Reads, verifies, and appends `list` (in segment/offset order) into the open segment,
    /// recording each `(id, old_loc, new_loc)` in `moves`.
    fn copy_compact_records(&self, list: &[(ChunkId, Loc)], moves: &mut Vec<(ChunkId, Loc, Loc)>, copied_bytes: &mut u64) -> Result<()> {
        if list.is_empty() {
            return Ok(());
        }
        let locs: Vec<Loc> = list.iter().map(|c| c.1).collect();
        let mut pending: Vec<(ChunkId, Codec, usize, Vec<u8>)> = vec![];
        let mut pending_from: Vec<Loc> = vec![];
        let mut pending_bytes = 0usize;
        let mut flush = |pending: &mut Vec<(ChunkId, Codec, usize, Vec<u8>)>, from: &mut Vec<Loc>, moves: &mut Vec<(ChunkId, Loc, Loc)>| -> Result<()> {
            if pending.is_empty() {
                return Ok(());
            }
            let new = self.segs.append_batch(pending)?;
            for ((rec, old), new) in pending.drain(..).zip(from.drain(..)).zip(new) {
                *copied_bytes += REC_HDR + new.stored_len as u64;
                moves.push((rec.0, old, new));
            }
            Ok(())
        };
        for run in crate::segment::plan_runs_max(&locs, 8 << 20) {
            if self.j.shutdown.load(Relaxed) {
                bail!("shutdown requested");
            }
            let first = locs[run[0]];
            let last = locs[*run.last().unwrap()];
            let span = self.segs.read_span(first.segment, first.offset, last.offset + REC_HDR + last.stored_len as u64 - first.offset)?;
            for &i in &run {
                let (id, loc) = list[i];
                let rec = &span.bytes()[(loc.offset - first.offset) as usize..];
                let h = crate::segment::RecordHeader::decode(rec).with_context(|| format!("segment {} offset {}", loc.segment, loc.offset))?;
                ensure!(h.id == id && h.stored_len == loc.stored_len && h.raw_len == loc.raw_len, "record at seg {} off {} does not match chunk index", loc.segment, loc.offset);
                let payload = &rec[REC_HDR as usize..REC_HDR as usize + loc.stored_len as usize];
                ensure!(xxhash_rust::xxh3::xxh3_64(payload) == h.payload_xxh3, "payload checksum mismatch at seg {} off {} (on-disk corruption): segment kept, run scrub", loc.segment, loc.offset);
                pending_bytes += payload.len();
                pending.push((id, h.codec, h.raw_len as usize, payload.to_vec()));
                pending_from.push(loc);
                if pending_bytes >= 8 << 20 {
                    flush(&mut pending, &mut pending_from, moves)?;
                    pending_bytes = 0;
                }
            }
        }
        flush(&mut pending, &mut pending_from, moves)?;
        Ok(())
    }

    fn compact_group(&self, policy: &CompactPolicy, group: &[SegmentUsage], planned: Vec<(ChunkId, Loc)>, gen0: u64, report: &mut CompactReport) -> Result<()> {
        let _ingest = self.ingest_lock.lock().unwrap();
        ensure!(self.index_gen.load(SeqCst) == gen0, "chunk index was rebuilt during compaction; run it again");
        let floor = self.pending_segment_floor().unwrap_or(u32::MAX);
        ensure!(group.iter().all(|u| u.id < floor), "segment at or above the streaming-ingest floor {floor}; run it again");
        // Re-validate under the lock: refcounts may have dropped or risen (streaming / clone).
        let mut live: Vec<(ChunkId, Loc)> = vec![];
        let mut dead: Vec<(ChunkId, Loc)> = vec![];
        {
            let tx = self.j.db.begin_read()?;
            let chunks = tx.open_table(CHUNKS)?;
            for (id, loc) in planned {
                let Some(v) = chunks.get(&id)? else { continue };
                let (cur, refs) = decode_chunk(v.value());
                if cur != loc {
                    continue;
                }
                if refs > 0 { live.push((id, loc)) } else { dead.push((id, loc)) }
            }
        }
        let victims: HashSet<u32> = group.iter().map(|u| u.id).collect();
        live.sort_by_key(|(_, l)| (l.segment, l.offset));
        self.compact_stage(policy, &format!("copying {} live record(s) out of segment(s) {:?}", live.len(), victims));
        // Copy: large reads of adjacent records, verified, appended unchanged in ≤ 8 MB batches.
        let mut moves: Vec<(ChunkId, Loc, Loc)> = Vec::with_capacity(live.len());
        let mut copied_bytes = 0u64;
        self.copy_compact_records(&live, &mut moves, &mut copied_bytes)?;
        self.compact_stage(policy, "copied (not yet synced)");
        // The copies before the durable commit that points at them (I4, segment.rs).
        self.j.sync_segments(SyncMode::Barrier)?;
        self.compact_stage(policy, "synced (not yet committed)");
        let file_bytes: u64 = group.iter().map(|u| u.file_bytes).sum();
        let mut retired_ok = false;
        let mut dropped_dead = 0u64;
        for _attempt in 0..8 {
            let res = self.durable_txn(|tx| {
                let mut chunks = tx.open_table(CHUNKS)?;
                // Check dead chunks FIRST before mutating any table: if a concurrent stream or
                // clone resurrected a garbage chunk while we copied 1 GiB of live data, abort
                // this unmodified tx and copy ONLY the resurrected chunk(s) instead of discarding
                // 1 GiB of already-appended records.
                let mut resurrected = vec![];
                for &(id, old) in &dead {
                    if let Some(v) = chunks.get(&id)? {
                        let (loc, refs) = decode_chunk(v.value());
                        if loc == old && refs > 0 {
                            resurrected.push((id, old));
                        }
                    }
                }
                if !resurrected.is_empty() {
                    return Err(ResurrectedChunks(resurrected).into());
                }
                for &(id, old, new) in &moves {
                    let cur = chunks.get(&id)?.map(|v| *v.value());
                    if let Some(cur) = cur {
                        let (loc, refs) = decode_chunk(&cur);
                        if loc == old {
                            chunks.insert(&id, &encode_chunk(new, refs))?;
                        }
                    }
                }
                let mut dropped = 0u64;
                for &(id, old) in &dead {
                    let cur = chunks.get(&id)?.map(|v| *v.value());
                    if let Some(cur) = cur {
                        let (loc, refs) = decode_chunk(&cur);
                        if refs == 0 && loc == old && victims.contains(&loc.segment) {
                            chunks.remove(&id)?;
                            dropped += 1;
                        }
                    }
                }
                let mut retired = tx.open_table(RETIRED)?;
                for u in group {
                    retired.insert(u.id, u.file_bytes)?;
                }
                tx.open_table(SUPER)?.insert("next_segment", self.segs.next_id() as u64)?;
                Ok(dropped)
            }, || self.layout_cache.clear());
            match res {
                Ok(dropped) => {
                    dropped_dead = dropped;
                    retired_ok = true;
                    break;
                }
                Err(e) => {
                    let Some(r) = e.downcast_ref::<ResurrectedChunks>() else {
                        return Err(e);
                    };
                    let mut extra = r.0.clone();
                    let extra_ids: HashSet<ChunkId> = extra.iter().map(|(id, _)| *id).collect();
                    dead.retain(|(id, _)| !extra_ids.contains(id));
                    extra.sort_by_key(|(_, l)| (l.segment, l.offset));
                    self.copy_compact_records(&extra, &mut moves, &mut copied_bytes)?;
                    self.j.sync_segments(SyncMode::Barrier)?;
                }
            }
        }
        if !retired_ok {
            // Even under relentless concurrent resurrection, preserve the already-copied live
            // records in CHUNKS so we never leak up to 1 GiB as unindexed garbage; leave the
            // victim segments unretired for the next pass.
            if !moves.is_empty() {
                self.durable_txn(|tx| {
                    let mut chunks = tx.open_table(CHUNKS)?;
                    for &(id, old, new) in &moves {
                        let cur = chunks.get(&id)?.map(|v| *v.value());
                        if let Some(cur) = cur {
                            let (loc, refs) = decode_chunk(&cur);
                            if loc == old {
                                chunks.insert(&id, &encode_chunk(new, refs))?;
                            }
                        }
                    }
                    tx.open_table(SUPER)?.insert("next_segment", self.segs.next_id() as u64)?;
                    Ok(())
                }, || self.layout_cache.clear())?;
                report.records_copied += moves.len() as u64;
                report.bytes_copied += copied_bytes;
            }
            bail!("garbage chunks kept being referenced concurrently; live records preserved, segments kept");
        }
        self.compact_stage(policy, "committed (old segments not yet deleted)");
        for u in group {
            self.segs.retire(u.id)?;
        }
        self.durable_txn(|tx| {
            let mut retired = tx.open_table(RETIRED)?;
            for u in group {
                retired.remove(u.id)?;
            }
            Ok(())
        }, || {})?;
        self.compact_stage(policy, "old segments deleted");
        report.segments_compacted += group.len() as u64;
        report.records_copied += moves.len() as u64;
        report.bytes_copied += copied_bytes;
        report.garbage_records_dropped += dropped_dead;
        report.bytes_removed += file_bytes;
        Ok(())
    }
}

// ------------------------------------------------------------------ idle deep recompression
//
// The write path compresses at a fast level (zstd-1/3 + content transforms) so that ingest keeps
// up with the writer. In idle time `recompress` lifts those records to a deep level, segment by
// segment, with the compaction machinery above (read + verify, append, barrier, ONE durable
// transaction that repoints the chunk rows with their current refcounts and records the victim
// in RETIRED, then unlink), so its crash safety is exactly compaction's:
//
// 1. Plan: under `ingest_lock` (no non-streaming ingest in flight, so every record of a segment
//    below the open one is either indexed or garbage) take a redb read snapshot and the segment
//    limit = min(open segment, pending_segment_floor()); scan the snapshot's chunk rows WITHOUT
//    the lock. New records only ever land in segments >= limit, so the rows of a planned
//    segment can later only move (compaction) or change refcount, never appear.
// 2. Prepare, WITHOUT any lock, on a utility-QoS pool: every record of the segment is read and
//    verified (header, id, lengths, payload checksum); records written at a fast codec are
//    decoded, checked against their BLAKE3 id, re-encoded with compress_smart(zstd-target) and
//    decoded again (the new payload must reproduce the chunk byte for byte). The CPU-heavy part
//    never blocks the sealer.
// 3. The segment is rewritten only if re-encoding saves >= min_saving of its live bytes (a
//    segment of HEVC / zip chunks costs one read, no writes). Commit under `ingest_lock`: every
//    planned row must still point where it did (else a concurrent compaction won: stop, the
//    cursor stays and the next pass replans); rows with refcount 0 NOW are dropped as garbage,
//    all others get their new (or unchanged) payload appended; sync; commit; retire.
//
// A persistent cursor (SUPER "recompress_cursor" = policy << 40 | target level << 32 | next
// segment id) makes passes resume where the last one stopped; segments written later (new data,
// compaction and recompression output) are above it and get their turn. Changing the target
// level or the policy restarts.
//
// Policy 1 (media): chunks of WAV/AIFF files (found by name, layout from their header, see
// `audio_chunk_hints`) are re-encoded with the PCM codec whatever codec they were written with,
// Raw ones included; Raw records are re-judged by the current media rule (zstd kept at >= 1 %,
// JPEG scans at entropy 7.8–7.95). A store last recompressed under policy 0 is walked once more
// from its first segment — that is how audio and media already on the disk get the new codecs.

#[derive(Clone, Debug)]
pub struct RecompressPolicy {
    /// zstd level fast records are re-encoded at (content transforms are chosen again).
    pub target_level: i8,
    /// A segment is rewritten only if re-encoding saves at least this share of its live bytes.
    pub min_saving: f64,
    /// Segment bytes examined per call (at least one segment): bounds the work of one call.
    pub max_bytes: u64,
    /// Compute and report the savings; write nothing (the cursor does not move, so a dry run
    /// with a budget below the unprocessed bytes always reports the same first segments).
    pub dry_run: bool,
}

impl Default for RecompressPolicy {
    fn default() -> Self {
        Self { target_level: 9, min_saving: 0.03, max_bytes: 1 << 30, dry_run: false }
    }
}

#[derive(Clone, Debug, Default)]
pub struct RecompressReport {
    /// Live records read and verified.
    pub chunks_examined: u64,
    /// Records re-encoded at the target level. In a dry run this and the fields below count
    /// what a real pass would do.
    pub chunks_recompressed: u64,
    /// File bytes of the rewritten segments / bytes appended for them (headers included).
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub segments_retired: u64,
    pub secs: f64,
    /// Segments read by this call (rewritten or not worth it).
    pub segments_examined: u64,
    /// The cursor reached the open segment: nothing left to do until new segments are written.
    pub done: bool,
    /// Segments left alone (id, reason), e.g. a record failed verification (run scrub).
    pub skipped: Vec<(u32, String)>,
}

/// A record as it will be written to the new segment.
struct Rewritten {
    id: ChunkId,
    old: Loc,
    codec: Codec,
    payload: Vec<u8>,
    recompressed: bool,
}

const CURSOR_KEY: &str = "recompress_cursor";
/// Re-encoding policy generation, part of the cursor tag (see the section comment).
const RECOMPRESS_POLICY: u64 = 1;

/// Whether a record written with `c` can gain from re-encoding at `target`. Raw records are
/// re-judged (cheap: the entropy verdict rejects incompressible data at ~10 GB/s); audio records
/// are final.
fn recompress_candidate(c: Codec, raw_len: u32, target: i8) -> bool {
    match c {
        Codec::Raw => true,
        Codec::ZstdDict(_) | Codec::Audio { .. } => false,
        Codec::Lz4 => true,
        // A small chunk written before a class dictionary existed may now compress with it.
        Codec::Zstd(l) => l < target || (raw_len as usize <= codec::DICT_MAX_LEN && codec::dict::any_loaded()),
        Codec::Bcj64 { level, .. } | Codec::Planes { level, .. } | Codec::Nuc(level) => level < target,
    }
}

impl StoreInner {
    /// Idle-time deep recompression (see the section comment above): crash-safe, bounded by
    /// `max_bytes` per call, resumable through a persistent cursor.
    pub fn recompress(&self, p: &RecompressPolicy) -> Result<RecompressReport> {
        self.recompress_staged(p, Duration::ZERO)
    }

    /// `recompress` with a test hook: prints `kraken-recompress-stage: <what>` to stderr and
    /// sleeps `stage_pause` at every stage boundary of a segment rewrite.
    #[doc(hidden)]
    pub fn recompress_staged(&self, p: &RecompressPolicy, stage_pause: Duration) -> Result<RecompressReport> {
        ensure!((1..=22).contains(&p.target_level), "recompression level must be 1..=22");
        let t0 = std::time::Instant::now();
        let stage = |what: &str| {
            if !stage_pause.is_zero() {
                eprintln!("kraken-recompress-stage: {what}");
                std::thread::sleep(stage_pause);
            }
        };
        let mut report = RecompressReport::default();
        let tag = RECOMPRESS_POLICY << 40 | (p.target_level as u8 as u64) << 32;
        // 1. plan
        let (snapshot, todo, gen0, mut cursor) = {
            let _ingest = self.ingest_lock.lock().unwrap();
            let snapshot = self.j.db.begin_read()?;
            let stored = match snapshot.open_table(SUPER) {
                Ok(t) => t.get(CURSOR_KEY)?.map(|v| v.value()),
                Err(redb::TableError::TableDoesNotExist(_)) => None,
                Err(e) => return Err(e.into()),
            };
            let cursor = stored.filter(|v| v & !0xFFFF_FFFF == tag).map_or(0, |v| (v & 0xFFFF_FFFF) as u32);
            let retired = self.retired_segments()?;
            let ids = self.segs.list_ids()?;
            let floor = self.pending_segment_floor().unwrap_or(u32::MAX);
            let pick = |limit: u32| -> Vec<u32> { ids.iter().copied().filter(|&s| s >= cursor && s < limit && !retired.contains(&s)).collect() };
            // The newest segment may still be open (the sealer appends to it). Close it only
            // when everything below is done and it holds enough to be worth a pass (16 MiB, or
            // a whole call's budget), so idle passes do not leave a trail of tiny segments.
            let open = self.segs.open_segment().map(|(id, _, _)| id);
            let mut limit = open.unwrap_or(self.segs.next_id()).min(floor);
            let mut todo = pick(limit);
            if todo.is_empty() {
                if let Some(open_id) = open {
                    if open_id < floor && open_id >= cursor && self.segs.file_len(open_id)? >= p.max_bytes.clamp(1, 16 << 20) {
                        // A dry run only reads: the tail's indexed records are synced, so it can be
                        // examined in place without closing it.
                        limit = if p.dry_run { open_id + 1 } else { self.segs.rotate()?.min(floor) };
                        todo = pick(limit);
                    }
                }
            }
            (snapshot, todo, self.index_gen.load(SeqCst), cursor)
        };
        if todo.is_empty() {
            report.done = true;
            report.secs = t0.elapsed().as_secs_f64();
            return Ok(report);
        }
        // Select ONLY the prefix of segments that fits within `p.max_bytes` (at least one) BEFORE
        // scanning CHUNKS, so we only materialize chunk rows for this pass's segments (~hundreds
        // of KB instead of 340+ MB for millions of rows across the entire store).
        let mut batch_todo: Vec<(u32, u64)> = vec![];
        let mut batch_bytes = 0u64;
        for &sid in &todo {
            if batch_bytes > 0 && batch_bytes >= p.max_bytes {
                break;
            }
            let file_bytes = self.segs.file_len(sid)?;
            batch_bytes += file_bytes;
            batch_todo.push((sid, file_bytes));
        }
        let has_more_todo = batch_todo.len() < todo.len();
        let batch_max = batch_todo.last().map(|&(sid, _)| sid).unwrap_or(0);
        let batch_set: HashSet<u32> = batch_todo.iter().map(|&(sid, _)| sid).collect();
        let mut rows: HashMap<u32, Vec<(ChunkId, Loc, u64)>> = HashMap::new();
        for (idx, r) in snapshot.open_table(CHUNKS)?.iter()?.enumerate() {
            if idx & 4095 == 0 && self.j.shutdown.load(Relaxed) {
                bail!("shutdown requested");
            }
            let (k, v) = r?;
            let (loc, refs) = decode_chunk(v.value());
            if loc.segment >= cursor && loc.segment <= batch_max && batch_set.contains(&loc.segment) {
                rows.entry(loc.segment).or_default().push((*k.value(), loc, refs));
            }
        }
        drop(snapshot);
        // Audio layout of the chunks of WAV/AIFF files in ONLY this pass's target segments.
        let audio = self.audio_chunk_hints(&batch_set).unwrap_or_default();
        let qos = libc::qos_class_t::QOS_CLASS_UTILITY;
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(self.settings.threads.max(1))
            .thread_name(|i| format!("kraken-recompress-{i}"))
            .start_handler(move |_| unsafe {
                libc::pthread_set_qos_class_self_np(qos, 0);
            })
            .build()?;
        let mut committed_any = false;
        let mut stopped = false;
        let mut advance_cursor = true;
        for &(sid, file_bytes) in &batch_todo {
            if self.j.shutdown.load(SeqCst) {
                stopped = true;
                break;
            }
            report.segments_examined += 1;
            let mut planned = rows.remove(&sid).unwrap_or_default();
            planned.sort_by_key(|(_, l, _)| l.offset);
            // 2. prepare
            let prepared = match self.recompress_prepare(sid, &planned, p.target_level, &audio, &pool) {
                Ok(v) => v,
                Err(e) if is_stale_loc(&e) => {
                    // Retired by a concurrent compaction: its records moved above the cursor.
                    if advance_cursor {
                        cursor = sid + 1;
                    }
                    continue;
                }
                Err(_) if self.j.shutdown.load(Relaxed) => {
                    stopped = true;
                    break;
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    report.skipped.push((sid, msg));
                    // Never advance the persistent cursor past a failed segment.
                    advance_cursor = false;
                    continue;
                }
            };
            report.chunks_examined += planned.iter().filter(|r| r.2 > 0).count() as u64;
            let old_bytes: u64 = prepared.iter().map(|r| REC_HDR + r.old.stored_len as u64).sum();
            let new_bytes: u64 = prepared.iter().map(|r| REC_HDR + r.payload.len() as u64).sum();
            let gain = old_bytes.saturating_sub(new_bytes);
            if gain == 0 || (gain as f64) < p.min_saving * old_bytes as f64 {
                if advance_cursor {
                    cursor = sid + 1;
                }
                continue;
            }
            let recompressed = prepared.iter().filter(|r| r.recompressed).count() as u64;
            if p.dry_run {
                report.segments_retired += 1;
                report.chunks_recompressed += recompressed;
                report.bytes_before += file_bytes;
                report.bytes_after += new_bytes;
                continue;
            }
            // 3. commit
            stage(&format!("prepared segment {sid}: {} record(s) re-encoded", recompressed));
            let next_cursor = advance_cursor.then_some(sid + 1);
            match self.recompress_commit(sid, file_bytes, prepared, gen0, tag, next_cursor, &stage) {
                Ok(appended) => {
                    committed_any = true;
                    report.segments_retired += 1;
                    report.chunks_recompressed += recompressed;
                    report.bytes_before += file_bytes;
                    report.bytes_after += appended;
                    if advance_cursor {
                        cursor = sid + 1;
                    }
                }
                Err(e) => {
                    // Rows moved (concurrent compaction) or the index was rebuilt: replan later.
                    report.skipped.push((sid, format!("{e:#}")));
                    stopped = true;
                    break;
                }
            }
        }
        report.done = !stopped && !has_more_todo && report.skipped.is_empty();
        if committed_any {
            // As after compaction: the copies' segment gets its parity sidecar before the old
            // (protected) segments are gone for good.
            self.seal_open_segment()?;
        }
        if !p.dry_run {
            let _ingest = self.ingest_lock.lock().unwrap();
            let cur = self.j.db.begin_read()?.open_table(SUPER)?.get(CURSOR_KEY)?.map(|v| v.value());
            let cur_id = cur.filter(|v| v & !0xFFFF_FFFF == tag).map_or(0, |v| (v & 0xFFFF_FFFF) as u32);
            let next = cur_id.max(cursor);
            if cur != Some(tag | next as u64) {
                self.durable_txn(|tx| {
                    tx.open_table(SUPER)?.insert(CURSOR_KEY, tag | next as u64)?;
                    Ok(())
                }, || {})?;
            }
        }
        report.secs = t0.elapsed().as_secs_f64();
        Ok(report)
    }

    /// Reads, verifies and (where it gains) re-encodes every planned record of segment `sid`.
    /// Returns them in offset order.
    fn recompress_prepare(&self, sid: u32, planned: &[(ChunkId, Loc, u64)], target: i8, audio: &HashMap<ChunkId, super::media::AudioChunk>, pool: &rayon::ThreadPool) -> Result<Vec<Rewritten>> {
        use crate::segment::{Corrupt, RecordHeader};
        let locs: Vec<Loc> = planned.iter().map(|c| c.1).collect();
        let runs = crate::segment::plan_runs_max(&locs, 8 << 20);
        let one = |span: &crate::segment::Span, first: Loc, i: usize| -> Result<Rewritten> {
            let (id, loc, refs) = planned[i];
            let rec = &span.bytes()[(loc.offset - first.offset) as usize..];
            let h = RecordHeader::decode(rec).with_context(|| format!("segment {sid} offset {}", loc.offset))?;
            ensure!(h.id == id && h.stored_len == loc.stored_len && h.raw_len == loc.raw_len, "record at seg {sid} off {} does not match chunk index", loc.offset);
            let payload = &rec[REC_HDR as usize..REC_HDR as usize + loc.stored_len as usize];
            if xxhash_rust::xxh3::xxh3_64(payload) != h.payload_xxh3 {
                return Err(Corrupt(format!("payload checksum mismatch at seg {sid} off {} (on-disk corruption): segment kept, run scrub", loc.offset)).into());
            }
            // Garbage (refcount 0 at planning) is only carried along in case a dedup hit revives it.
            let pcm = audio.get(&id).filter(|_| !matches!(h.codec, Codec::Audio { .. }));
            if refs > 0 && (pcm.is_some() || recompress_candidate(h.codec, loc.raw_len, target)) {
                let mut raw = vec![0u8; loc.raw_len as usize];
                codec::decompress(h.codec, payload, &mut raw).with_context(|| format!("decode seg {sid} off {}", loc.offset))?;
                if blake3::hash(&raw).as_bytes() != &id {
                    return Err(Corrupt(format!("content hash mismatch at seg {sid} off {}: segment kept, run scrub", loc.offset)).into());
                }
                let hint = pcm.map(|a| a.hint()).unwrap_or(codec::Hint::from_codec(h.codec));
                let (c, out) = codec::compress_smart(Codec::Zstd(target), &raw, None, hint);
                // Strictly smaller only: a compressed record never reaches raw_len (see `is_raw`).
                if c != Codec::Raw && out.len() < payload.len() {
                    let mut check = vec![0u8; raw.len()];
                    codec::decompress(c, &out, &mut check)?;
                    ensure!(check == raw, "re-encoded chunk {} does not round-trip ({c:?})", hex(&id[..8]));
                    return Ok(Rewritten { id, old: loc, codec: c, payload: out, recompressed: true });
                }
            }
            Ok(Rewritten { id, old: loc, codec: h.codec, payload: payload.to_vec(), recompressed: false })
        };
        let parts: Vec<Vec<(usize, Rewritten)>> = pool.install(|| {
            runs.par_iter()
                .map(|run| -> Result<Vec<(usize, Rewritten)>> {
                    if self.j.shutdown.load(Relaxed) {
                        bail!("shutdown requested");
                    }
                    let first = locs[run[0]];
                    let last = locs[*run.last().unwrap()];
                    let span = self.segs.read_span(sid, first.offset, last.offset + REC_HDR + last.stored_len as u64 - first.offset)?;
                    run.par_iter()
                        .map(|&i| -> Result<(usize, Rewritten)> {
                            if self.j.shutdown.load(Relaxed) {
                                bail!("shutdown requested");
                            }
                            Ok((i, one(&span, first, i)?))
                        })
                        .collect()
                })
                .collect::<Result<Vec<_>>>()
        })?;
        let mut out: Vec<(usize, Rewritten)> = parts.into_iter().flatten().collect();
        ensure!(out.len() == planned.len(), "duplicate record locations in segment {sid}");
        out.sort_by_key(|(i, _)| *i);
        Ok(out.into_iter().map(|(_, r)| r).collect())
    }

    /// Appends the prepared records of segment `sid`, syncs, repoints the chunk rows in one
    /// durable transaction (retiring `sid`) and unlinks the old file. Returns the bytes appended.
    fn recompress_commit(&self, sid: u32, file_bytes: u64, prepared: Vec<Rewritten>, gen0: u64, tag: u64, next_cursor: Option<u32>, stage: &dyn Fn(&str)) -> Result<u64> {
        let _ingest = self.ingest_lock.lock().unwrap();
        ensure!(self.index_gen.load(SeqCst) == gen0, "chunk index was rebuilt during recompression; run it again");
        ensure!(sid < self.pending_segment_floor().unwrap_or(u32::MAX), "segment {sid} is at or above the streaming-ingest floor");
        let mut live: Vec<Rewritten> = Vec::with_capacity(prepared.len());
        let mut dead: Vec<Rewritten> = vec![];
        {
            let tx = self.j.db.begin_read()?;
            let chunks = tx.open_table(CHUNKS)?;
            for r in prepared {
                let Some(v) = chunks.get(&r.id)? else { continue };
                let (cur, refs) = decode_chunk(v.value());
                ensure!(cur == r.old, "chunk {} moved during recompression", hex(&r.id[..8]));
                if refs > 0 { live.push(r) } else { dead.push(r) }
            }
        }
        stage(&format!("copying {} record(s) out of segment {sid}", live.len()));
        let mut moves: Vec<(ChunkId, Loc, Loc)> = Vec::with_capacity(live.len());
        let mut appended = 0u64;
        let append_rewritten = |list: &mut [Rewritten], moves: &mut Vec<(ChunkId, Loc, Loc)>, appended: &mut u64| -> Result<()> {
            let mut i = 0;
            while i < list.len() {
                // ≤ 8 MB per append batch; payloads move out of `list` (no copy).
                let mut j = i;
                let mut bytes = 0usize;
                while j < list.len() && (j == i || bytes + list[j].payload.len() <= 8 << 20) {
                    bytes += list[j].payload.len();
                    j += 1;
                }
                let batch: Vec<(ChunkId, Codec, usize, Vec<u8>)> =
                    list[i..j].iter_mut().map(|r| (r.id, r.codec, r.old.raw_len as usize, std::mem::take(&mut r.payload))).collect();
                let new = self.segs.append_batch(&batch)?;
                for (r, n) in list[i..j].iter().zip(new) {
                    *appended += REC_HDR + n.stored_len as u64;
                    moves.push((r.id, r.old, n));
                }
                i = j;
            }
            Ok(())
        };
        append_rewritten(&mut live, &mut moves, &mut appended)?;
        stage("copied (not yet synced)");
        // The copies before the durable commit that points at them (I4, segment.rs).
        self.j.sync_segments(SyncMode::Barrier)?;
        stage("synced (not yet committed)");
        let mut retired_ok = false;
        for _attempt in 0..8 {
            let res = self.durable_txn(|tx| {
                let mut chunks = tx.open_table(CHUNKS)?;
                // Check dead chunks first: if any were concurrently resurrected by a streaming
                // publish or clone, append ONLY those payloads and retry without throwing away
                // the entire recompressed segment!
                let mut resurrected = vec![];
                for (idx, r) in dead.iter().enumerate() {
                    if let Some(v) = chunks.get(&r.id)? {
                        let (loc, refs) = decode_chunk(v.value());
                        if loc == r.old && refs > 0 {
                            resurrected.push(idx);
                        }
                    }
                }
                if !resurrected.is_empty() {
                    return Err(ResurrectedIdx(resurrected).into());
                }
                for &(id, old, new) in &moves {
                    let cur = chunks.get(&id)?.map(|v| *v.value());
                    if let Some(cur) = cur {
                        let (loc, refs) = decode_chunk(&cur);
                        if loc == old {
                            chunks.insert(&id, &encode_chunk(new, refs))?;
                        }
                    }
                }
                for r in &dead {
                    let cur = chunks.get(&r.id)?.map(|v| *v.value());
                    if let Some(cur) = cur {
                        let (loc, refs) = decode_chunk(&cur);
                        if refs == 0 && loc == r.old && loc.segment == sid {
                            chunks.remove(&r.id)?;
                        }
                    }
                }
                tx.open_table(RETIRED)?.insert(sid, file_bytes)?;
                let mut sup = tx.open_table(SUPER)?;
                sup.insert("next_segment", self.segs.next_id() as u64)?;
                if let Some(next) = next_cursor {
                    let cur = sup.get(CURSOR_KEY)?.map(|v| v.value());
                    let cur_id = cur.filter(|v| v & !0xFFFF_FFFF == tag).map_or(0, |v| (v & 0xFFFF_FFFF) as u32);
                    sup.insert(CURSOR_KEY, tag | cur_id.max(next) as u64)?;
                }
                Ok(())
            }, || self.layout_cache.clear());
            match res {
                Ok(()) => {
                    retired_ok = true;
                    break;
                }
                Err(e) => {
                    let Some(r) = e.downcast_ref::<ResurrectedIdx>() else {
                        return Err(e);
                    };
                    let mut extra = Vec::with_capacity(r.0.len());
                    for &idx in r.0.iter().rev() {
                        extra.push(dead.swap_remove(idx));
                    }
                    append_rewritten(&mut extra, &mut moves, &mut appended)?;
                    self.j.sync_segments(SyncMode::Barrier)?;
                }
            }
        }
        if !retired_ok {
            if !moves.is_empty() {
                self.durable_txn(|tx| {
                    let mut chunks = tx.open_table(CHUNKS)?;
                    for &(id, old, new) in &moves {
                        let cur = chunks.get(&id)?.map(|v| *v.value());
                        if let Some(cur) = cur {
                            let (loc, refs) = decode_chunk(&cur);
                            if loc == old {
                                chunks.insert(&id, &encode_chunk(new, refs))?;
                            }
                        }
                    }
                    tx.open_table(SUPER)?.insert("next_segment", self.segs.next_id() as u64)?;
                    Ok(())
                }, || self.layout_cache.clear())?;
            }
            bail!("garbage chunks in segment {sid} kept being referenced concurrently; live records preserved, segment kept");
        }
        stage("committed (old segment not yet deleted)");
        self.segs.retire(sid)?;
        self.durable_txn(|tx| {
            tx.open_table(RETIRED)?.remove(sid)?;
            Ok(())
        }, || {})?;
        stage("old segment deleted");
        Ok(appended)
    }
}
