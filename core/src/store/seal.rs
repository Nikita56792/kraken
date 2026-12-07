//! The sealer: compresses and deduplicates written data into the chunk store in real time.
//!
//! Three kinds of work, all driven by `seal_pass` (the `start_sealer` thread, or a managed loop
//! parked in `wait_for_work` and woken by writes past a stream window, commits and unlinks of
//! streamed files):
//!
//! * **Growing files are streamed** (stream.rs): once a hot file (or the tail of a copy-on-write
//!   file) reaches `stream_min_bytes`, what was written so far is chunked, deduplicated,
//!   compressed and appended while the client keeps writing, and published in logged
//!   checkpoints every `checkpoint_bytes` whose plain prefix is punched out of the hot file.
//! * **Quiet files are sealed at once**: a file is final when it was not written for
//!   `seal_after` (1 s), or `commit_grace` (100 ms) after the client committed it
//!   (`notify_commit`, NFS COMMIT) with no write since. A streamed file finishes its stream (the
//!   last lag bytes) and publishes the rest in one logged publish; everything else — small
//!   files by the thousand, copy-on-write files with scattered overlay ranges — is sealed in
//!   batches below. Every file of any content is sealed (`min_gain` 0: incompressible chunks
//!   are stored Raw, which costs nothing to read), so nothing stays plain.
//! * **Files in the staging ring** (ring.rs) get their own step first (`ring_pass`): their
//!   streams advance whatever their size, and finish at once on RELEASE (`notify_release`), or
//!   when quiet / committed as above. `scan_hot` skips them (their hot file is empty).
//! * **Adaptive back-off**: a file written again within 10 s of being fully sealed (a database, a
//!   log) doubles its quiescence per repetition (1 s → 2 → 4 … 60 s) and loses the commit
//!   shortcut; the level resets after 10 minutes without such a rewrite. Streaming checkpoints
//!   are not seals for this purpose.
//!
//! A batch runs every file through the shared ingest pipeline (CDC → BLAKE3 → dedup → compress →
//! append, in parallel), syncs the segments (a barrier: the commit's F_FULLFSYNC makes them
//! durable, segment.rs), then publishes all of them in ONE durable
//! transaction while holding the seal gate exclusively: for every file whose write generation is
//! unchanged since ingest started, extents go in, refcounts up, hot flag off; files written
//! meanwhile are skipped (their new chunks stay in the table with refcount 0 for the next attempt
//! to deduplicate against). Hot files are renamed aside after the commit returns, still under
//! the gate, and unlinked after it is released (`trash_hot`).
//!
//! Optional policy (`min_gain` > 0, e.g. `kraken seal --min-gain`): a file whose measured gain
//! (compression + dedup, over the first `decision_window` bytes) is below it is left hot. It is
//! reconsidered after its next write.
//!
//! Copy-on-write files (sealed inodes with an overlay, `Inode::cow`) are re-sealed by chunking
//! ONLY their overlay ranges — each range is its own CDC stream, so chunk boundaries realign at
//! the range edges and every chunk outside the ranges is reused untouched (refcounts unchanged).
//! The publish step inserts the new extents, drops the OVERLAY rows and deletes the overlay.

use super::*;
use anyhow::bail;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct SealConfig {
    /// Quiescence after which a hot file or copy-on-write overlay is fully sealed (0 = at once).
    /// Multiplied by the file's back-off (see the module doc).
    pub seal_after: Duration,
    /// A file the client committed (`notify_commit`) and did not write since is sealed once it
    /// has been quiet this long (unless backed off).
    pub commit_grace: Duration,
    /// Longest park of the built-in sealer thread in `wait_for_work` between passes.
    pub interval: Duration,
    /// Files that became ready within this long of the previous batch publish wait for the next
    /// one: a copy of thousands of small files then costs ~4 durable transactions (and ~4 short
    /// pauses of all writers under `seal_gate`) per second instead of one per file (measured
    /// through NFS, ditto of VS Code.app, 2.8k files: 45.7 s unbatched vs 11.4 s with no
    /// real-time sealing at all). A batch of max_batch_files / 256 MiB goes at once.
    pub batch_interval: Duration,
    /// Minimum fraction of bytes saved for a file to be sealed (0.0 = never decline a whole file:
    /// incompressible chunks are stored Raw instead).
    pub min_gain: f64,
    /// Bytes over which the gain is measured before anything is written (whole file if smaller).
    pub decision_window: u64,
    pub max_batch_files: usize,
    pub max_batch_bytes: u64,
    /// A growing file is ingested WHILE being written once it is this large.
    pub stream_min_bytes: u64,
    /// Streaming ingest trails the written end by this much (NFS WRITEs arrive slightly out of order).
    pub stream_lag_bytes: u64,
    /// Durable partial publish + hole punch after every this many streamed bytes.
    pub checkpoint_bytes: u64,
}

impl SealConfig {
    /// Real-time defaults (== `Default`): compress + dedup while copying, final seal 100 ms after
    /// a commit or 1 s after the last write.
    pub fn realtime() -> Self {
        Self::default()
    }
}

impl Default for SealConfig {
    fn default() -> Self {
        Self {
            seal_after: Duration::from_secs(1),
            commit_grace: Duration::from_millis(100),
            interval: Duration::from_millis(250),
            batch_interval: Duration::from_millis(250),
            min_gain: 0.0,
            decision_window: 64 << 20,
            max_batch_files: 20_000,
            max_batch_bytes: 4 << 30,
            // Measured through NFS (dd/cat of 1.3–2 GiB, M4 Max): streaming a file while it is
            // written costs the copy ~30 % (reads of the hot file, segment appends) and each
            // checkpoint ~25 % more at 512 MiB (durable publish under the seal gate + punch):
            // 1460–1520 MB/s not streamed, 735–809 streamed/512 MiB, 1005–1086 with no
            // checkpoint. Files up to 1 GiB therefore copy at full speed and are sealed
            // `commit_grace` after the client closes them (during a folder copy: while the next
            // files are copied); larger ones stream past their first GiB so that at most ~2 GiB
            // of any file is ever held uncompressed.
            // Re-measured with logged checkpoints (kext, 1 GiB files in 8 MiB pwrites + fsync,
            // 27 Sep): 64 MiB / 256 MiB costs the copy ~5–7 % against 1 GiB / 1 GiB (unique
            // data 2.83–2.97 vs 3.00–3.18 GB/s; identical files 3.56–3.60 vs 3.65–3.98), drains
            // no sooner and writes as many bytes to the SSD (APFS writes the hot pages back
            // before a checkpoint can punch them). Lower thresholds pay off only once raw bytes
            // stop going through the hot file (docs/WRITE-ENGINE.md, design B).
            stream_min_bytes: 1 << 30,
            stream_lag_bytes: 8 << 20,
            checkpoint_bytes: 1 << 30,
        }
    }
}

#[derive(Default, Debug, Clone)]
pub struct SealReport {
    pub sealed: u64,
    /// Of `sealed`: copy-on-write files whose overlay ranges were re-chunked (their
    /// `sealed_bytes` count only the ranges).
    pub cow_sealed: u64,
    pub sealed_bytes: u64,
    pub inline: u64,
    pub declined: u64,
    /// Written during the seal and therefore left hot (retried next pass).
    pub raced: u64,
    /// Unlinked during the seal.
    pub vanished: u64,
    /// Deduplicated against a chunk another file in the batch claimed but did not write
    /// (declined/failed); retried next pass.
    pub retry: u64,
    pub failed: Vec<(u64, String)>,
    pub chunks_new: u64,
    pub stored_bytes: u64,
    /// Bytes chunked by streaming ingests (growing files and final stream steps).
    pub streamed_bytes: u64,
    /// Partial publishes of growing files (logged checkpoints, stream.rs).
    pub checkpoints: u64,
}

struct Candidate {
    ino: u64,
    size: u64,
    state: Arc<HotState>,
    /// Sealed with an overlay: only the overlay ranges are ingested.
    cow: bool,
}

/// A hot or copy-on-write file as a pass sees it.
struct Scanned {
    ino: u64,
    size: u64,
    cow: bool,
    /// Streamable bytes: the size of a hot file, the tail range (reaching EOF) of a copy-on-write one.
    tail: u64,
    state: Arc<HotState>,
    /// Quiet (or committed) long enough for its final seal.
    ready: bool,
    streaming: bool,
}

/// Stream work one file gets per pass before the pass moves on (≈ 0.5 s at full speed), so
/// that small files around a large copy are not held back.
const PASS_BUDGET: u64 = 1 << 30;

/// `Read` over a file starting at a fixed offset (positional reads, no shared cursor).
struct FileAt<'a> {
    f: &'a File,
    pos: u64,
}
impl Read for FileAt<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.f.read_at(buf, self.pos)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl StoreInner {
    pub(crate) fn now_ms(&self) -> u64 {
        self.opened_at.elapsed().as_millis() as u64
    }

    /// Wakes the sealer loops parked in `wait_for_work`.
    pub fn signal_work(&self) {
        *self.work.pending.lock().unwrap() = true;
        self.work.cv.notify_all();
    }

    /// Parks a sealer loop until there is work: a signal (writes grew a file by a stream window,
    /// a commit, a streamed file went away), the earliest final-seal deadline the last pass and
    /// later commits know of, `timeout`, or shutdown — whichever comes first.
    pub fn wait_for_work(&self, timeout: Duration) {
        let t0 = Instant::now();
        let mut pending = self.work.pending.lock().unwrap();
        loop {
            if *pending || self.j.shutdown.load(SeqCst) {
                break;
            }
            let until_deadline = Duration::from_millis(self.next_deadline_ms.load(SeqCst).saturating_sub(self.now_ms()));
            let left = timeout.saturating_sub(t0.elapsed()).min(until_deadline);
            if left.is_zero() {
                break;
            }
            pending = self.work.cv.wait_timeout(pending, left).unwrap().0;
        }
        *pending = false;
    }

    /// The client committed `ino` (NFS COMMIT, a FILE_SYNC write, fsync at close): unless it is
    /// written again, seal it once it has been quiet for `commit_grace` — typically ~100 ms after
    /// a copy finished instead of `seal_after`. A no-op for sealed files.
    pub fn notify_commit(&self, ino: u64) {
        let Some(st) = self.hot_state_if_present(ino) else { return };
        let now = self.now_ms().max(1);
        st.commit_gen.store(st.generation.load(SeqCst), SeqCst);
        st.commit_ms.store(now, SeqCst);
        self.next_deadline_ms.fetch_min(now + self.commit_grace_ms.load(Relaxed), SeqCst);
        // Not `signal_work`: nothing is ready before the grace period; the parked sealer only
        // re-reads the (now earlier) deadline. One pass per commit made a copy of small files
        // scan the whole HOT table ~70 times a second.
        self.work.cv.notify_all();
    }

    /// (files, bytes) written but not yet ingested: every hot and copy-on-write file, and its hot
    /// bytes / overlay bytes minus what its stream already chunked.
    pub fn ingest_backlog(&self) -> (u64, u64) {
        let r = (|| -> Result<(u64, u64)> {
            let tx = self.j.db.begin_read()?;
            let hot = tx.open_table(HOT)?;
            let inodes = tx.open_table(INODES)?;
            let overlay = tx.open_table(OVERLAY)?;
            let (mut files, mut bytes) = (0u64, 0u64);
            for r in hot.iter()? {
                let (k, _) = r?;
                let ino = k.value();
                let Some(v) = inodes.get(ino)? else { continue };
                let i = Inode::decode(v.value())?;
                if i.kind != Kind::File || !(i.hot || i.cow) {
                    continue;
                }
                let total = if i.hot {
                    i.size
                } else {
                    let mut t = 0;
                    for r in overlay.range((ino, 0)..=(ino, u64::MAX))? {
                        t += r?.1.value();
                    }
                    t
                };
                let streamed = self.hot_state_if_present(ino).map(|st| st.streamed_to.load(Relaxed).saturating_sub(st.stream_base.load(Relaxed))).unwrap_or(0);
                files += 1;
                bytes += total.saturating_sub(streamed);
            }
            Ok((files, bytes))
        })();
        r.unwrap_or((0, 0))
    }

    // -------------------------------------------------------------- adaptive back-off

    /// A fully sealed file became writable again (materialized or copied-on-write).
    pub(crate) fn backoff_rewrite(&self, ino: u64) {
        let now = self.now_ms();
        if let Some(b) = self.backoff.lock().unwrap().get_mut(&ino) {
            if now.saturating_sub(b.sealed_at_ms) < BACKOFF_WINDOW_MS {
                b.level = (b.level + 1).min(6);
                b.last_hit_ms = now;
            } else if now.saturating_sub(b.last_hit_ms) >= BACKOFF_RESET_MS {
                b.level = 0;
            }
        }
    }

    /// `ino` was just fully sealed.
    pub(crate) fn backoff_sealed(&self, ino: u64) {
        let now = self.now_ms();
        self.backoff.lock().unwrap().entry(ino).or_default().sealed_at_ms = now;
    }

    /// (quiescence, back-off level) of `ino` for a base quiescence of `base_ms`.
    fn quiet_for(&self, ino: u64, base_ms: u64, now: u64) -> (u64, u32) {
        let level = self.backoff.lock().unwrap().get(&ino).filter(|b| b.level > 0 && now.saturating_sub(b.last_hit_ms) < BACKOFF_RESET_MS).map(|b| b.level).unwrap_or(0);
        if level == 0 {
            return (base_ms, 0);
        }
        ((base_ms << level).min(BACKOFF_MAX_MS).max(base_ms), level)
    }

    fn prune_backoff(&self, now: u64) {
        self.backoff.lock().unwrap().retain(|_, b| now.saturating_sub(b.sealed_at_ms) < BACKOFF_WINDOW_MS || (b.level > 0 && now.saturating_sub(b.last_hit_ms) < BACKOFF_RESET_MS));
    }

    // -------------------------------------------------------------- passes

    pub(crate) fn sealer_loop(&self, cfg: SealConfig) {
        while !self.j.shutdown.load(SeqCst) {
            self.wait_for_work(cfg.interval);
            if self.j.shutdown.load(SeqCst) {
                break;
            }
            let t0 = std::time::Instant::now();
            match self.seal_pass(&cfg) {
                Ok(r) if r.sealed + r.declined + r.raced + r.retry + r.checkpoints > 0 || !r.failed.is_empty() => {
                    eprintln!(
                        "kraken: seal pass: {} sealed ({:.3} GB, {} inline), {} checkpoints, {:.3} GB streamed, {} declined, {} raced, {} retry, {} failed, {} new chunks, {:.3} GB stored, {:.2}s",
                        r.sealed, r.sealed_bytes as f64 / 1e9, r.inline, r.checkpoints, r.streamed_bytes as f64 / 1e9, r.declined, r.raced, r.retry, r.failed.len(), r.chunks_new, r.stored_bytes as f64 / 1e9, t0.elapsed().as_secs_f64()
                    );
                    if let Some(p) = super::profile_report() {
                        eprintln!("kraken: {p}");
                    }
                }
                Ok(_) => {}
                Err(e) => eprintln!("kraken: seal pass failed in {}: {e:#}", self.root.display()),
            }
        }
    }

    /// Every hot / copy-on-write file, with its readiness for the final seal. Also recomputes
    /// the next final-seal deadline of the files that are not ready yet.
    fn scan_hot(&self, cfg: &SealConfig, now: u64) -> Result<Vec<Scanned>> {
        let quiet_ms = cfg.seal_after.as_millis() as u64;
        let grace_ms = cfg.commit_grace.as_millis() as u64;
        let tx = self.j.db.begin_read()?;
        let hot = tx.open_table(HOT)?;
        let inodes = tx.open_table(INODES)?;
        let overlay = tx.open_table(OVERLAY)?;
        let mut out = vec![];
        let mut deadline = u64::MAX;
        for r in hot.iter()? {
            let (k, _) = r?;
            let ino = k.value();
            let Some(v) = inodes.get(ino)? else { continue };
            let i = Inode::decode(v.value())?;
            if !(i.hot || i.cow) || i.kind != Kind::File {
                continue;
            }
            // Files in the staging ring have their own step (`seal_pass`): nothing is in their
            // hot file.
            if self.ring_stream(ino).is_some() {
                continue;
            }
            let st = self.hot_state(ino);
            let generation = st.generation.load(SeqCst);
            if st.declined_generation.load(SeqCst) == generation {
                continue;
            }
            let (quiet, level) = self.quiet_for(ino, quiet_ms, now);
            let last = st.last_write_ms.load(SeqCst);
            let commit = st.commit_ms.load(SeqCst);
            let committed = level == 0 && commit > 0 && st.commit_gen.load(SeqCst) == generation;
            let ready = now.saturating_sub(last) >= quiet || (committed && now.saturating_sub(commit) >= grace_ms);
            if !ready {
                deadline = deadline.min(last + quiet);
                if committed {
                    deadline = deadline.min(commit + grace_ms);
                }
            }
            let tail = if i.hot {
                i.size
            } else {
                match overlay.range((ino, 0)..=(ino, u64::MAX))?.next_back() {
                    Some(r) => {
                        let (k, v) = r?;
                        if k.value().1 + v.value() == i.size { v.value() } else { 0 }
                    }
                    None => 0,
                }
            };
            let streaming = st.stream.lock().unwrap().is_some();
            out.push(Scanned { ino, size: i.size, cow: i.cow, tail, state: st, ready, streaming });
        }
        self.next_deadline_ms.fetch_min(deadline, SeqCst);
        Ok(out)
    }

    /// One synchronous sealer pass: advances the stream of every growing file (bounded work per
    /// file), finishes the streams of quiet ones and seals every other quiet hot/copy-on-write
    /// file in batches. With `seal_after` 0 every file is quiet: the pass seals everything.
    pub fn seal_pass(&self, cfg: &SealConfig) -> Result<SealReport> {
        let _pass = self.seal_pass_lock.lock().unwrap();
        self.stream_min_bytes.store(cfg.stream_min_bytes, Relaxed);
        self.commit_grace_ms.store(cfg.commit_grace.as_millis() as u64, Relaxed);
        let mut report = SealReport::default();
        // Recomputed by the scan; commits from here on lower it again.
        self.next_deadline_ms.store(u64::MAX, SeqCst);
        let now = self.now_ms();
        let files = self.scan_hot(cfg, now)?;
        self.prune_backoff(now);
        let streamable = |f: &Scanned| f.streaming || f.tail >= cfg.stream_min_bytes;
        // 0. Files in the staging ring: their streams advance whatever their size (the ring is
        // reused only as they publish); released, committed-and-quiet or quiet ones finish.
        let mut more = self.ring_pass(cfg, now, &mut report);
        // 1. Growing files first: they are what a copy waits on.
        for f in files.iter().filter(|f| !f.ready && streamable(f)) {
            if self.j.shutdown.load(SeqCst) {
                return Ok(report);
            }
            match self.stream_advance(f.ino, &f.state, cfg, PASS_BUDGET, &mut report) {
                Ok(m) => more |= m,
                Err(e) if FsError::of(&e) == Some(FsError::NotFound) => report.vanished += 1,
                Err(e) if e.downcast_ref::<stream::PublishRefused>().is_some() || e.downcast_ref::<stream::RingDetached>().is_some() => report.raced += 1,
                Err(e) => report.failed.push((f.ino, format!("stream: {e:#}"))),
            }
        }
        // 2. Quiet files that stream (or are large enough to): the rest of the stream, one publish.
        let mut cands = vec![];
        for f in files.into_iter().filter(|f| f.ready) {
            if self.j.shutdown.load(SeqCst) {
                return Ok(report);
            }
            if !streamable(&f) || (!f.cow && f.size as usize <= self.settings.inline_max) {
                if f.streaming {
                    self.stream_discard(&f.state);
                }
                cands.push(Candidate { ino: f.ino, size: f.size, state: f.state, cow: f.cow });
                continue;
            }
            match self.stream_finish(f.ino, &f.state, cfg, &mut report) {
                Ok(stream::Published::Sealed) => {}
                Ok(stream::Published::Gone) => report.vanished += 1,
                Ok(stream::Published::NoStream) => {
                    self.stream_discard(&f.state);
                    cands.push(Candidate { ino: f.ino, size: f.size, state: f.state, cow: f.cow });
                }
                Ok(stream::Published::Partial(end)) if self.stat(f.ino).is_ok_and(|i| i.cow && end >= i.size) => {
                    // Tail published; other overlay ranges remain: the batch below seals them.
                    self.stream_discard(&f.state);
                    if let Ok(i) = self.stat(f.ino) {
                        if i.cow {
                            cands.push(Candidate { ino: f.ino, size: i.size, state: f.state, cow: true });
                        }
                    }
                }
                Ok(_) => report.raced += 1,
                Err(e) if FsError::of(&e) == Some(FsError::NotFound) => report.vanished += 1,
                Err(e) if e.downcast_ref::<stream::PublishRefused>().is_some() || e.downcast_ref::<stream::RingDetached>().is_some() => report.raced += 1,
                Err(e) => report.failed.push((f.ino, format!("stream: {e:#}"))),
            }
        }
        // 3. Batches, coalesced (see `SealConfig::batch_interval`).
        let since_batch = now.saturating_sub(self.last_batch_ms.load(Relaxed));
        let batch_ms = cfg.batch_interval.as_millis() as u64;
        let small = cands.len() < cfg.max_batch_files && cands.iter().map(|c| c.size).sum::<u64>() < cfg.max_batch_bytes.min(256 << 20);
        if !cands.is_empty() && small && since_batch < batch_ms && cfg.seal_after > Duration::ZERO {
            self.next_deadline_ms.fetch_min(self.last_batch_ms.load(Relaxed) + batch_ms, SeqCst);
            cands.clear();
        }
        if !cands.is_empty() {
            self.last_batch_ms.store(now, Relaxed);
            let _ingest = self.ingest_lock.lock().unwrap();
            cands.sort_by_key(|c| c.ino);
            let mut start = 0;
            while start < cands.len() && !self.j.shutdown.load(SeqCst) {
                let mut end = start;
                let mut bytes = 0u64;
                while end < cands.len() && end - start < cfg.max_batch_files && bytes < cfg.max_batch_bytes {
                    bytes += cands[end].size;
                    end += 1;
                }
                self.seal_batch(&cands[start..end], cfg, &mut report)?;
                start = end;
            }
        }
        if more {
            self.signal_work();
        }
        Ok(report)
    }

    /// Step 0 of `seal_pass`: every file in the staging ring. Returns true if one had more data
    /// ready than its budget allowed.
    fn ring_pass(&self, cfg: &SealConfig, now: u64, report: &mut SealReport) -> bool {
        let quiet_ms = cfg.seal_after.as_millis() as u64;
        let grace_ms = cfg.commit_grace.as_millis() as u64;
        let mut more = false;
        let mut small = vec![];
        for ws in self.ring_streams() {
            if self.j.shutdown.load(SeqCst) {
                break;
            }
            let ino = ws.ino;
            let st = self.hot_state(ino);
            let (finish, failed) = {
                let w = ws.st.lock().unwrap();
                (w.finish, w.failed.is_some())
            };
            let generation = st.generation.load(SeqCst);
            let last = st.last_write_ms.load(SeqCst);
            let commit = st.commit_ms.load(SeqCst);
            let committed = commit > 0 && st.commit_gen.load(SeqCst) == generation;
            let ready = finish || now.saturating_sub(last) >= quiet_ms || (committed && now.saturating_sub(commit) >= grace_ms);
            if !ready {
                self.next_deadline_ms.fetch_min(if committed { (last + quiet_ms).min(commit + grace_ms) } else { last + quiet_ms }, SeqCst);
            }
            // Small files: no stream while they grow (a step needs 1 MiB anyway), and one batch for
            // all that are ready (`ring_seal_small`).
            let small_now = !failed && ws.st.lock().unwrap().end <= ring::SMALL_MAX && st.stream.try_lock().is_ok_and(|s| s.is_none());
            if small_now && !ready {
                continue;
            }
            if small_now && self.ring_small(&ws, &st) {
                small.push((ws, st));
                continue;
            }
            let r = if failed {
                Err(anyhow::anyhow!("ingest failed earlier"))
            } else if ready {
                self.stream_finish(ino, &st, cfg, report).map(|p| match p {
                    stream::Published::Partial(_) | stream::Published::Nothing => {
                        // Written meanwhile: finished by a later pass.
                        more = true;
                    }
                    stream::Published::Gone => {
                        // Unlinked, detached, or truncated concurrently while streaming: benign
                        // race; drop/detach any remaining ring stream cleanly without logging failure.
                        report.raced += 1;
                        let _ = self.ring_detach(ino);
                    }
                    stream::Published::Sealed | stream::Published::NoStream => {}
                })
            } else {
                self.stream_advance(ino, &st, cfg, PASS_BUDGET, report).map(|m| more |= m)
            };
            if let Err(e) = r {
                if super::is_test_hook(&e) {
                    report.failed.push((ino, format!("{e:#}")));
                    continue;
                }
                if FsError::of(&e) == Some(FsError::NotFound)
                    || e.downcast_ref::<stream::PublishRefused>().is_some()
                    || e.downcast_ref::<stream::RingDetached>().is_some()
                {
                    report.raced += 1;
                    let _ = self.ring_detach(ino);
                    continue;
                }
                // (ENOSPC on a segment append, …): the file leaves the ring — its staged bytes
                // go into its hot file, the batch sealer takes it from there. If even that fails,
                // it stays staged (acknowledged bytes are never dropped) and its next WRITE or
                // fsync reports the error.
                ws.st.lock().unwrap().failed = Some(format!("{e:#}"));
                if let Err(e2) = self.ring_detach(ino) {
                    report.failed.push((ino, format!("staging ring: {e:#}; detach: {e2:#}")));
                } else if !failed {
                    report.failed.push((ino, format!("staging ring: {e:#} (detached)")));
                }
            }
        }
        if !small.is_empty() {
            let inos: Vec<u64> = small.iter().map(|s| s.0.ino).collect();
            if let Err(e) = self.ring_seal_small(small, report) {
                // (ENOSPC flushing the records, …): the next pass detaches them.
                for ino in inos {
                    if let Some(ws) = self.ring_stream(ino) {
                        ws.st.lock().unwrap().failed.get_or_insert_with(|| format!("{e:#}"));
                    }
                }
                if !super::is_test_hook(&e) {
                    more = true;
                }
                report.failed.push((0, format!("small-file seal: {e:#}")));
            }
        }
        more
    }

    fn seal_batch(&self, batch: &[Candidate], cfg: &SealConfig, report: &mut SealReport) -> Result<()> {
        let claims = ClaimSet::new();
        let stored = AtomicU64::new(0);
        let new_raw = AtomicU64::new(0);
        // Read the generations BEFORE the snapshot and before opening any file: a write that
        // lands after this point bumps its generation and the publish step notices. (For a
        // copy-on-write file the overlay ranges are read from the snapshot, so the generation
        // must precede the snapshot, not just the file open.)
        let gens: Vec<u64> = batch.iter().map(|c| c.state.generation.load(SeqCst)).collect();
        let reader_tx = self.j.db.begin_read()?;
        let known = reader_tx.open_table(CHUNKS)?;
        let overlay_t = reader_tx.open_table(OVERLAY)?;
        let cx = IngestCtx { known: &known, claims: &claims, stored: &stored, new_raw: &new_raw, policy: (cfg.min_gain > 0.0).then_some((cfg.min_gain, cfg.decision_window)) };
        let cx_cow = IngestCtx { policy: None, ..cx };
        let results: Vec<(u64, Vec<(u64, u64)>, FileOut)> = self.pool().install(|| {
            batch.par_iter().zip(&gens).map(|(c, &generation)| {
                let mut new_chunks = Vec::new();
                let mut ranges = vec![];
                let body = if c.cow {
                    (|| -> Result<Body> {
                        for r in overlay_t.range((c.ino, 0)..=(c.ino, u64::MAX))? {
                            let (k, v) = r?;
                            ranges.push((k.value().1, v.value()));
                        }
                        // No overlay file at all: the ranges are holes (grown by truncate).
                        let f = match File::open(self.hot_path(c.ino)) {
                            Ok(f) => Some(f),
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                            Err(e) => return Err(e.into()),
                        };
                        if let Some(f) = &f {
                            unsafe { libc::fcntl(std::os::unix::io::AsRawFd::as_raw_fd(f), libc::F_RDAHEAD, 1) };
                        }
                        let audio = self.audio_region(c.ino);
                        let mut extents = vec![];
                        for &(off, len) in &ranges {
                            let inner: Box<dyn Read + Send> = match &f {
                                Some(f) => Box::new(FileAt { f, pos: off }.take(len)),
                                None => Box::new(std::io::empty()),
                            };
                            let reader = PadReader { inner, left: len };
                            match self.ingest_stream(reader, Some(len), off, audio, &cx_cow, &mut new_chunks)? {
                                Body::Extents(list) => extents.extend(list),
                                _ => bail!("range ingest returned no extents"),
                            }
                        }
                        Ok(Body::Extents(extents))
                    })()
                    .map_err(|e| format!("{e:#}"))
                } else {
                    match File::open(self.hot_path(c.ino)) {
                        Ok(f) => self.ingest_reader(f, c.size, &cx, &mut new_chunks).map_err(|e| format!("{e:#}")),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound && c.size == 0 => {
                            // Never written: an empty file.
                            let (tag, level) = Codec::Raw.tag();
                            Ok(Body::Inline(vec![tag, level as u8]))
                        }
                        Err(e) => Err(e.to_string()),
                    }
                };
                (generation, ranges, FileOut { body, new_chunks, xattrs: vec![] })
            }).collect()
        });
        drop(known);
        drop(overlay_t);
        drop(reader_tx);
        // Records before the commit that references them (I4): a barrier suffices, the commit's
        // F_FULLFSYNC flushes the drive's cache (segment.rs).
        self.j.sync_segments(SyncMode::Barrier)?;

        let _gate = self.seal_gate.write().unwrap();
        let sealed: Mutex<Vec<u64>> = Mutex::new(vec![]);
        let declined: Mutex<Vec<u64>> = Mutex::new(vec![]);
        self.durable_txn(|tx| {
            let mut chunks = tx.open_table(CHUNKS)?;
            let mut extents = tx.open_table(EXTENTS)?;
            let mut inline = tx.open_table(INLINE)?;
            let mut inodes = tx.open_table(INODES)?;
            let mut hot = tx.open_table(HOT)?;
            let mut overlay = tx.open_table(OVERLAY)?;
            for (_, _, out) in &results {
                for (id, loc) in &out.new_chunks {
                    if chunks.get(id)?.is_none() {
                        chunks.insert(id, &encode_chunk(*loc, 0))?;
                        report.chunks_new += 1;
                    }
                }
            }
            for (c, (generation, ranges, out)) in batch.iter().zip(results) {
                let Some(cur) = inodes.get(c.ino)?.map(|v| Inode::decode(v.value())).transpose()? else {
                    report.vanished += 1;
                    continue;
                };
                if cur.hot != !c.cow || cur.cow != c.cow {
                    report.vanished += 1;
                    continue;
                }
                if c.state.generation.load(SeqCst) != generation || cur.size != c.size || !self.hot_state_is(c.ino, &c.state) {
                    report.raced += 1;
                    continue;
                }
                let body = match out.body {
                    Ok(b) => b,
                    Err(e) => { report.failed.push((c.ino, e)); continue; }
                };
                if c.cow {
                    // Defensive: the overlay ranges must be exactly the ones ingested.
                    let mut now = vec![];
                    for r in overlay.range((c.ino, 0)..=(c.ino, u64::MAX))? {
                        let (k, v) = r?;
                        now.push((k.value().1, v.value()));
                    }
                    if now != ranges {
                        report.raced += 1;
                        continue;
                    }
                }
                match body {
                    Body::Declined => {
                        hot.insert(c.ino, HOT_SEAL_DECLINED)?;
                        c.state.declined_generation.store(generation, SeqCst);
                        declined.lock().unwrap().push(c.ino);
                        report.declined += 1;
                        continue;
                    }
                    Body::Inline(v) => {
                        inline.insert(c.ino, &v[..])?;
                        report.inline += 1;
                    }
                    Body::Extents(list) => {
                        // A chunk this file deduplicated against may have been claimed by a
                        // file that was then declined or failed (and never wrote it): leave the
                        // file hot for the next pass instead of failing the whole batch.
                        let mut missing = false;
                        for (_, id, _) in &list {
                            if chunks.get(id)?.is_none() {
                                missing = true;
                                break;
                            }
                        }
                        if missing {
                            report.retry += 1;
                            continue;
                        }
                        for (off, id, len) in list {
                            let cur = chunks.get(&id)?.map(|v| *v.value()).context("extent references unknown chunk")?;
                            let (loc, refs) = decode_chunk(&cur);
                            chunks.insert(&id, &encode_chunk(loc, refs + 1))?;
                            extents.insert((c.ino, off), &encode_extent(&id, len))?;
                        }
                        if c.cow {
                            overlay.retain_in((c.ino, 0)..=(c.ino, u64::MAX), |_, _| false)?;
                        }
                    }
                }
                let mut i = cur;
                i.hot = false;
                i.cow = false;
                inodes.insert(c.ino, &i.encode()[..])?;
                hot.remove(c.ino)?;
                sealed.lock().unwrap().push(c.ino);
                report.sealed += 1;
                if c.cow {
                    report.cow_sealed += 1;
                    report.sealed_bytes += ranges.iter().map(|r| r.1).sum::<u64>();
                } else {
                    report.sealed_bytes += c.size;
                }
            }
            tx.open_table(SUPER)?.insert("next_segment", self.segs.next_id() as u64)?;
            Ok(())
        }, || {
            for ino in sealed.lock().unwrap().iter().chain(declined.lock().unwrap().iter()) {
                self.inode_cache.remove(ino);
                self.layout_cache.remove(ino);
            }
        })?;
        // The transaction above was durable: the hot files are no longer needed. Renamed aside
        // under the gate (no write can re-create them meanwhile), unlinked after it (`trash_hot`).
        self.hot_unlinks.fetch_add(1, SeqCst);
        let mut trash = vec![];
        for ino in sealed.into_inner().unwrap() {
            self.forget_hot(ino);
            trash.extend(self.trash_hot(ino));
            self.backoff_sealed(ino);
        }
        drop(_gate);
        for p in trash {
            let _ = std::fs::remove_file(p);
        }
        report.stored_bytes += stored.load(Relaxed);
        Ok(())
    }
}
