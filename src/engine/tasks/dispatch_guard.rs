//! RAII guard for the per-task dispatching [`DashMap`].
//!
//! [`DispatchGuard`] removes a key from the shared `dispatching` map when it is
//! dropped — whether the owning async task completes normally **or panics**.
//!
//! ## Problem it solves
//!
//! Without this guard, the cleanup code (`map.remove(&key)`) only runs when the
//! spawned async block reaches the end of its normal execution path.  If the block
//! panics (e.g. from an `unwrap()` inside `review_and_merge`), Tokio catches the
//! panic and terminates the task, but the manual remove never executes.  The key
//! leaks in the map permanently: subsequent attempts to review the task are skipped
//! by the guard check, and stuck-task recovery keeps resetting the task to
//! `NeedsReview` in an infinite loop until the service is restarted.
//!
//! ## Why DashMap instead of Mutex\<HashMap\>
//!
//! The dispatching map is accessed from both async contexts (tick, sync, subscribers)
//! and synchronous `Drop` implementations.  `DashMap` is a lock-free concurrent map
//! that works in both contexts without risk of blocking Tokio worker threads — unlike
//! `std::sync::Mutex` which blocks the OS thread, or `tokio::sync::Mutex` which
//! cannot be used in `Drop`.
//!
//! ## Why DashMap instead of DashSet
//!
//! `DashSet::insert` returns `false` in two distinct cases:
//! 1. The same task is already being dispatched (intended skip).
//! 2. A different task happens to produce the same key (should never happen, but
//!    silently skips a valid dispatch if it does).
//!
//! By storing the task-id as the map value, the caller can distinguish these cases:
//! a matching task-id means an expected duplicate; a mismatched task-id is an
//! unexpected collision that warrants a warning log.
//!
//! ## Usage
//!
//! ```rust,ignore
//! use dashmap::mapref::entry::Entry;
//!
//! // 1. Attempt to claim the dispatch slot atomically.
//! match dispatching.entry(dispatch_key.clone()) {
//!     Entry::Occupied(existing) => {
//!         let existing_id = existing.get().clone();
//!         drop(existing); // release shard lock before logging
//!         if DispatchGuard::task_id(&existing_id) == task.id.0 {
//!             tracing::debug!(task_id = %task.id.0, "task already dispatching, skipping duplicate");
//!         } else {
//!             tracing::warn!(
//!                 task_id = %task.id.0,
//!                 existing_task_id = %existing_id,
//!                 dispatch_key,
//!                 "dispatch key collision: unexpected task already holds this key"
//!             );
//!         }
//!         continue;
//!     }
//!     Entry::Vacant(slot) => {
//!         let claim = DispatchGuard::claim_for(&task.id.0);
//!         slot.insert(claim.clone());
//!         let guard = DispatchGuard::from_claim(Arc::clone(&dispatching), dispatch_key, claim);
//!     }
//! }
//!
//! // 3. Move the guard into the spawned task.
//! tokio::spawn(async move {
//!     let _guard = guard; // key removed on drop, even on panic
//!     // ... do work ...
//! });
//! ```

use dashmap::DashMap;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;
use tokio::sync::watch;

/// Separates the task id from the generation in a claim token
const CLAIM_SEP: char = '\u{1f}';

/// Removes one claim from a shared [`DashMap<String, String>`] when dropped.
///
/// Create this guard only after the key has been inserted and before `tokio::spawn`.
/// Moving the guard into the spawned task removes that claim when the task ends or panics.
/// A newer claim for the same key stays, so recovery can free a stale claim and dispatch again.
#[derive(Debug)]
pub struct DispatchGuard {
    map: Arc<DashMap<String, String>>,
    key: String,
    claim: String,
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

fn runs() -> &'static DashMap<String, (String, watch::Sender<bool>)> {
    static RUNS: OnceLock<DashMap<String, (String, watch::Sender<bool>)>> = OnceLock::new();
    RUNS.get_or_init(DashMap::new)
}

impl DispatchGuard {
    /// A claim token for `task_id`. Two claims for one task compare unequal.
    pub fn claim_for(task_id: &str) -> String {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let generation = NEXT.fetch_add(1, Ordering::Relaxed);
        format!(
            "{task_id}{CLAIM_SEP}{generation}{CLAIM_SEP}{}",
            now_millis()
        )
    }

    /// How long ago `claim` was taken. None for a value with no timestamp
    pub fn claim_age(claim: &str) -> Option<Duration> {
        let taken: u64 = claim.rsplit(CLAIM_SEP).next()?.parse().ok()?;
        if claim.matches(CLAIM_SEP).count() != 2 {
            return None;
        }
        Some(Duration::from_millis(now_millis().saturating_sub(taken)))
    }

    /// Task id stored in `claim`. A value with no generation is the id itself.
    pub fn task_id(claim: &str) -> &str {
        claim.split(CLAIM_SEP).next().unwrap_or(claim)
    }

    /// Guard for a claim already stored at `key`. Drop removes only this claim.
    pub fn from_claim(map: Arc<DashMap<String, String>>, key: String, claim: String) -> Self {
        Self { map, key, claim }
    }

    /// Guard for the claim currently stored at `key`.
    ///
    /// The caller must have already inserted `key` into `map`.
    pub fn new(map: Arc<DashMap<String, String>>, key: String) -> Self {
        let claim = map.get(&key).map(|value| value.clone()).unwrap_or_default();
        Self::from_claim(map, key, claim)
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn claim(&self) -> &str {
        &self.claim
    }

    /// True when this claim is the one stored for the key
    pub fn holds(&self) -> bool {
        self.map
            .get(&self.key)
            .is_some_and(|value| value.as_str() == self.claim)
    }

    /// True when a newer claim is stored for the key
    pub fn replaced(&self) -> bool {
        self.map
            .get(&self.key)
            .is_some_and(|value| value.as_str() != self.claim)
    }

    /// Remember `tx` as the cancel signal for this claim. A replaced claim is cancelled.
    pub fn track(key: &str, claim: &str, tx: watch::Sender<bool>) {
        if let Some((_, old)) = runs().insert(key.to_string(), (claim.to_string(), tx)) {
            let _ = old.send(true);
        }
    }

    /// Wake the run that holds `claim`, when one was tracked
    pub fn end_claim(key: &str, claim: &str) {
        if let Some((_, (_, tx))) = runs().remove_if(key, |_, (held, _)| held == claim) {
            let _ = tx.send(true);
        }
    }

    /// Cancel the run for `task_id` and remove its claim. A newer claim is left in place.
    pub fn end_task_run(dispatching: &DashMap<String, String>, repo: &str, task_id: &str) {
        let key = format!("{repo}/{task_id}");
        let Some(claim) = dispatching.get(&key).map(|value| value.clone()) else {
            return;
        };
        Self::end_claim(&key, &claim);
        if dispatching
            .remove_if(&key, |_, value| value == &claim)
            .is_some()
        {
            tracing::info!(dispatch_key = %key, "dispatch guard released");
        }
    }
}

impl Drop for DispatchGuard {
    fn drop(&mut self) {
        runs().remove_if(&self.key, |_, (claim, _)| claim == &self.claim);
        // Logged when this claim is the one still in the map (issue #3526). The default
        // filter is orch=info, so a debug line never showed whether the guard was held.
        if self
            .map
            .remove_if(&self.key, |_, value| value == &self.claim)
            .is_some()
        {
            tracing::info!(dispatch_key = %self.key, "dispatch guard released");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::sync::watch;

    fn make_map(entries: &[(&str, &str)]) -> Arc<DashMap<String, String>> {
        let map = DashMap::new();
        for (k, v) in entries {
            map.insert(k.to_string(), v.to_string());
        }
        Arc::new(map)
    }

    #[test]
    fn drop_removes_key() {
        let map = make_map(&[("owner/repo/1", "1"), ("owner/repo/2", "2")]);
        let guard = DispatchGuard::new(Arc::clone(&map), "owner/repo/1".to_string());
        drop(guard);
        assert!(
            !map.contains_key("owner/repo/1"),
            "key must be removed on drop"
        );
        assert!(
            map.contains_key("owner/repo/2"),
            "unrelated key must be untouched"
        );
    }

    #[test]
    fn drop_is_idempotent_when_key_absent() {
        let map = make_map(&[]);
        // Key not present — should not panic
        let guard = DispatchGuard::new(Arc::clone(&map), "missing".to_string());
        drop(guard);
        assert!(map.is_empty());
    }

    #[tokio::test]
    async fn drop_runs_on_task_panic() {
        let map = make_map(&[("owner/repo/42", "42")]);
        let key = "owner/repo/42".to_string();
        let guard = DispatchGuard::new(Arc::clone(&map), key.clone());

        let handle = tokio::spawn(async move {
            let _guard = guard;
            panic!("simulated panic");
        });
        let _ = handle.await; // absorb JoinError

        assert!(
            !map.contains_key(&key),
            "key must be removed even when spawned task panics"
        );
    }

    #[test]
    fn claim_token_keeps_the_task_id() {
        let claim = DispatchGuard::claim_for("internal:9");
        assert_eq!(DispatchGuard::task_id(&claim), "internal:9");
        assert_ne!(claim, DispatchGuard::claim_for("internal:9"));
        assert_eq!(DispatchGuard::task_id("42"), "42");
        assert!(DispatchGuard::claim_age(&claim).is_some_and(|age| age < Duration::from_secs(5)));
        assert!(DispatchGuard::claim_age("42").is_none());
    }

    #[test]
    fn a_replaced_claim_survives_the_old_guard() {
        let map = make_map(&[]);
        let key = "owner/repo/7".to_string();
        let first = DispatchGuard::claim_for("7");
        map.insert(key.clone(), first.clone());
        let (tx, rx) = watch::channel(false);
        DispatchGuard::track(&key, &first, tx);
        let guard = DispatchGuard::from_claim(Arc::clone(&map), key.clone(), first);

        let second = DispatchGuard::claim_for("7");
        map.insert(key.clone(), second.clone());
        let (tx2, rx2) = watch::channel(false);
        DispatchGuard::track(&key, &second, tx2);

        assert!(*rx.borrow(), "replacing the run cancels the old one");
        assert!(!guard.holds());
        assert!(guard.replaced());
        drop(guard);
        assert_eq!(
            map.get(&key).map(|value| value.clone()).as_deref(),
            Some(second.as_str())
        );
        assert!(!*rx2.borrow());
    }

    #[test]
    fn end_task_run_cancels_the_claim_and_removes_the_key() {
        let map = make_map(&[]);
        let key = "owner/repo/9".to_string();
        let claim = DispatchGuard::claim_for("9");
        map.insert(key.clone(), claim.clone());
        let (tx, rx) = watch::channel(false);
        DispatchGuard::track(&key, &claim, tx);
        let guard = DispatchGuard::from_claim(Arc::clone(&map), key.clone(), claim);

        DispatchGuard::end_task_run(&map, "owner/repo", "9");

        assert!(*rx.borrow(), "ending the run cancels it");
        assert!(!map.contains_key(&key), "the claim is removed");
        assert!(!guard.holds());
        drop(guard);
        assert!(
            !map.contains_key(&key),
            "the old guard must not remove a key that is already gone"
        );
    }
}
