use std::collections::{hash_map, HashMap};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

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
    last_housekeeping: SystemTime,
}

impl TransactionTracker {
    pub fn new(retention_period: Duration) -> Self {
        Self {
            retention_period,
            inner: Mutex::new(Inner { transactions: HashMap::new(), last_housekeeping: SystemTime::now() }),
        }
    }

    /// Checks if the transaction is a retransmission.
    /// If it's a new transaction, it is marked as `InProgress`.
    ///
    /// Returns `true` if the transaction is a retransmission, `false` otherwise.
    pub fn is_retransmission(&self, xid: u32, conn_id: u64) -> bool {
        let mut inner = self.inner.lock().expect("unable to unlock transactions mutex");
        let now = SystemTime::now();
        if now.duration_since(inner.last_housekeeping).map(|d| d >= Duration::from_secs(1)).unwrap_or(true) {
            housekeeping(&mut inner.transactions, self.retention_period);
            inner.last_housekeeping = now;
        }
        if let hash_map::Entry::Vacant(e) = inner.transactions.entry((xid, conn_id)) {
            e.insert(TransactionState::InProgress);
            false
        } else {
            true
        }
    }

    /// Marks the transaction as processed.
    pub fn mark_processed(&self, xid: u32, conn_id: u64) {
        let completion_time = SystemTime::now();
        let mut inner = self.inner.lock().expect("unable to unlock transactions mutex");
        if let Some(tx) = inner.transactions.get_mut(&(xid, conn_id)) {
            *tx = TransactionState::Completed(completion_time);
        }
    }
}

fn housekeeping(transactions: &mut HashMap<(u32, u64), TransactionState>, max_age: Duration) {
    let cutoff = SystemTime::now() - max_age;
    transactions.retain(|_, v| match v {
        TransactionState::InProgress => true,
        TransactionState::Completed(completion_time) => *completion_time >= cutoff,
    });
}

pub enum TransactionState {
    InProgress,
    Completed(SystemTime),
}
