//! Time limit for the work a run does before its tmux session exists.
//!
//! A hang here used to hold the dispatch claim until the service restarted, and silence
//! detection cooled the agent for a session that was never created.

use std::error;
use std::fmt;
use std::future::Future;
use std::future::pending;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use tokio::task_local;

/// How long preparation may run before the agent session exists.
///
/// Past this, the run ends, the dispatch claim drops, and the task goes back to routed
/// with no attempt and no cooldown
pub(crate) const PREP_LIMIT: Duration = Duration::from_secs(180);

/// The step that runs `tmux new-session`. A timeout here can leave a session behind
pub(crate) const SPAWN_STEP: &str = "spawn";

/// A preparation step at least this long is logged at info, so a hang names its step
const SLOW_STEP: Duration = Duration::from_secs(2);

task_local! {
    static PREP: PrepProgress;
}

/// The preparation step the run is in. The time limit reads it when the run is cancelled
#[derive(Clone, Debug)]
pub(crate) struct PrepProgress {
    step: Arc<Mutex<String>>,
    attempts: Arc<Mutex<Option<u32>>>,
    hold: Option<String>,
}

impl PrepProgress {
    pub(crate) fn new(step: impl Into<String>) -> Self {
        Self {
            step: Arc::new(Mutex::new(step.into())),
            attempts: Arc::new(Mutex::new(None)),
            hold: None,
        }
    }

    /// Test seam. [`step`] waits forever when the step name matches
    pub(crate) fn with_hold(mut self, hold: Option<String>) -> Self {
        self.hold = hold;
        self
    }

    pub(crate) fn current(&self) -> String {
        self.step
            .lock()
            .map_or_else(|_| "start".to_string(), |step| step.clone())
    }

    /// Attempts read before preparation incremented them, when that read finished
    pub(crate) fn attempts(&self) -> Option<u32> {
        self.attempts.lock().ok().and_then(|attempts| *attempts)
    }

    fn set(&self, step: &str) {
        if let Ok(mut current) = self.step.lock() {
            *current = step.to_string();
        }
    }
}

/// Run `fut` with `progress` visible to [`step`]
pub(crate) async fn scope<T>(progress: PrepProgress, fut: impl Future<Output = T>) -> T {
    PREP.scope(progress, fut).await
}

/// Remember the attempt count from before preparation increments it
pub(crate) fn remember_attempts(attempts: u32) {
    let _ = PREP.try_with(|progress| {
        if let Ok(mut slot) = progress.attempts.lock() {
            *slot = Some(attempts);
        }
    });
}

/// Remember `name` as the current step and log it at debug
pub(crate) fn begin(name: &str) -> Instant {
    let _ = PREP.try_with(|progress| progress.set(name));
    tracing::debug!(step = name, "preparation step");
    Instant::now()
}

/// Log `name` at info when it took at least [`SLOW_STEP`]
pub(crate) fn finish(name: &str, started: Instant) {
    let elapsed = started.elapsed();
    if elapsed >= SLOW_STEP {
        let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        tracing::info!(step = name, elapsed_ms, "preparation step slow");
    }
}

/// Marks the current preparation step until dropped, including when the time limit cancels it
pub(crate) struct OpenStep {
    name: &'static str,
    started: Instant,
}

impl Drop for OpenStep {
    fn drop(&mut self) {
        finish(self.name, self.started);
    }
}

/// Name the current step. A test hold on this name waits here, after the name is stored
pub(crate) async fn step(name: &'static str) -> OpenStep {
    begin(name);
    let held = PREP
        .try_with(|progress| progress.hold.as_deref() == Some(name))
        .unwrap_or(false);
    if held {
        pending::<()>().await;
    }
    OpenStep {
        name,
        started: Instant::now(),
    }
}

/// Preparation did not create the agent session before [`PREP_LIMIT`]
#[derive(Debug)]
pub(crate) struct PreparationTimedOut {
    pub(crate) step: String,
    /// Attempt count from before preparation incremented it, when that read finished
    pub(crate) attempts: Option<u32>,
}

impl fmt::Display for PreparationTimedOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "preparation timed out at step {}", self.step)
    }
}

impl error::Error for PreparationTimedOut {}
