use std::collections::{hash_map, HashMap};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// `TransactionTracker` tracks the state of transactions to detect retransmissions.
///
/// kraken: keyed by (xid, connection id) instead of (xid, client address String) so that the
/// two lookups every RPC performs allocate nothing; housekeeping (a full scan of the last 60 s
/// of transactions under the global lock) runs at most once per second, not on every request.
pub struct TransactionTracker {
    retention_period: Duration,
    inner: Mutex<Inner>,
}

struct Inner {
    transactions: HashMap<(u32, u64), TransactionState>,
    last_housekeeping: Instant,
}

/// Maximum completed transaction replies retained in memory.
const MAX_TRACKED_COMPLETED: usize = 4096;
/// Target size after batch eviction so housekeeping amortizes to ~1x per 1024 RPCs.
const EVICT_TARGET: usize = MAX_TRACKED_COMPLETED * 3 / 4;

/// Result of attempting to begin a transaction for `(xid, conn_id)`.
pub enum BeginResult<'a> {
    /// New transaction (or re-execution of a completed transaction without a cached reply).
    New(TransactionGuard<'a>),
    /// Same transaction is currently executing; caller should drop the duplicate.
    InProgress,
    /// Transaction already completed and its serialized reply is cached; caller should replay it.
    Replay(Vec<u8>),
}

/// RAII guard for an `InProgress` transaction. Call `complete()` on normal completion; if dropped
/// without `complete()` (e.g. on panic, error, or task cancellation), the `InProgress` entry is
/// removed so the xid is never stuck forever.
pub struct TransactionGuard<'a> {
    tracker: &'a TransactionTracker,
    xid: u32,
    conn_id: u64,
    completed: bool,
}

impl TransactionGuard<'_> {
    pub fn complete(mut self, reply: Option<Vec<u8>>) {
        self.tracker.mark_processed(self.xid, self.conn_id, reply);
        self.completed = true;
    }
}

impl Drop for TransactionGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.tracker.remove_in_progress(self.xid, self.conn_id);
        }
    }
}

impl TransactionTracker {
    pub fn new(retention_period: Duration) -> Self {
        Self {
            retention_period,
            inner: Mutex::new(Inner { transactions: HashMap::new(), last_housekeeping: Instant::now() }),
        }
    }

    /// Starts tracking a transaction:
    /// - New XID -> `BeginResult::New(guard)`
    /// - Currently in flight -> `BeginResult::InProgress`
    /// - Already completed with cached reply -> `BeginResult::Replay(bytes)`
    /// - Already completed without cached reply -> re-executes (`BeginResult::New(guard)`)
    ///   instead of silently hanging the client.
    pub fn begin(&self, xid: u32, conn_id: u64) -> BeginResult<'_> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if now.saturating_duration_since(inner.last_housekeeping) >= Duration::from_secs(1) {
            housekeeping(&mut inner.transactions, now, self.retention_period);
            inner.last_housekeeping = now;
        }
        match inner.transactions.entry((xid, conn_id)) {
            hash_map::Entry::Vacant(e) => {
                e.insert(TransactionState::InProgress);
                BeginResult::New(TransactionGuard { tracker: self, xid, conn_id, completed: false })
            }
            hash_map::Entry::Occupied(mut e) => match e.get() {
                TransactionState::InProgress => BeginResult::InProgress,
                TransactionState::Completed { reply: Some(bytes), .. } => BeginResult::Replay(bytes.clone()),
                TransactionState::Completed { reply: None, .. } => {
                    e.insert(TransactionState::InProgress);
                    BeginResult::New(TransactionGuard { tracker: self, xid, conn_id, completed: false })
                }
            },
        }
    }

    /// Marks the transaction as processed.
    pub fn mark_processed(&self, xid: u32, conn_id: u64, reply: Option<Vec<u8>>) {
        let completion_time = Instant::now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = inner.transactions.get_mut(&(xid, conn_id)) {
            *tx = TransactionState::Completed { at: completion_time, reply };
        }
        if inner.transactions.len() > MAX_TRACKED_COMPLETED {
            housekeeping(&mut inner.transactions, completion_time, self.retention_period);
            inner.last_housekeeping = completion_time;
        }
    }

    /// Removes an `InProgress` entry if the handler failed, panicked, or was cancelled before completion.
    pub fn remove_in_progress(&self, xid: u32, conn_id: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(inner.transactions.get(&(xid, conn_id)), Some(TransactionState::InProgress)) {
            inner.transactions.remove(&(xid, conn_id));
        }
    }
}

fn housekeeping(transactions: &mut HashMap<(u32, u64), TransactionState>, now: Instant, max_age: Duration) {
    transactions.retain(|_, v| match v {
        TransactionState::InProgress => true,
        TransactionState::Completed { at, .. } => now.saturating_duration_since(*at) <= max_age,
    });
    if transactions.len() > MAX_TRACKED_COMPLETED {
        let mut completed: Vec<((u32, u64), Instant)> = transactions
            .iter()
            .filter_map(|(&k, v)| match v {
                TransactionState::Completed { at, .. } => Some((k, *at)),
                TransactionState::InProgress => None,
            })
            .collect();
        let excess = transactions.len().saturating_sub(EVICT_TARGET);
        if excess > 0 {
            if excess < completed.len() {
                completed.select_nth_unstable_by_key(excess, |&(_, at)| at);
            }
            for (k, _) in completed.into_iter().take(excess) {
                transactions.remove(&k);
            }
        }
    }
}

pub enum TransactionState {
    InProgress,
    Completed { at: Instant, reply: Option<Vec<u8>> },
}
