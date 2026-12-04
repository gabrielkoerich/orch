//! What a node resets when it stops. A node touches only the runs it holds, and only the leader
//! moves labels, see "When a machine goes down" in `docs/content/docs/cluster.md`

use crate::backends::{ExternalId, Status};
use crate::engine::ProjectEngine;
use crate::store::TaskStatus;

/// What `reset_own_runs` did
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Resets {
    /// `in_progress` tasks moved to `routed`
    pub(crate) tasks: u32,
    /// `in_review` tasks moved to `needs_review`
    pub(crate) reviews: u32,
    /// Leases a cluster worker ended on the runs it keeps
    pub(crate) leases: u64,
}

impl Resets {
    pub(crate) fn log(&self) {
        if self.tasks > 0 {
            tracing::info!(
                reset_count = self.tasks,
                "reset in_progress tasks to routed for re-dispatch"
            );
        }
        if self.reviews > 0 {
            tracing::info!(
                review_reset_count = self.reviews,
                "reset in_review tasks to needs_review for re-dispatch"
            );
        }
        if self.leases > 0 {
            tracing::info!(
                leases = self.leases,
                "ended the leases on this node's runs, it resumes them on restart"
            );
        }
    }
}

/**
 * Reset the runs this node holds before it stops, since their tmux sessions end with it. The
 * leader, or one machine, moves its `in_progress` tasks to `routed` and its `in_review` tasks to
 * `needs_review`, labels included. A cluster worker keeps its runs and ends its leases, so the
 * leader shows them waiting for it at once, and it resumes them from their worktrees on restart.
 * It writes no status and no label
 **/
pub(crate) async fn reset_own_runs(engines: &[ProjectEngine]) -> Resets {
    let Some(store) = engines.first().map(|e| &e.store) else {
        return Resets::default();
    };
    match store.node() {
        Some(node) if !store.is_leader() => {
            let name = node.name().to_string();
            for status in [TaskStatus::InProgress, TaskStatus::InReview] {
                for task in store.list_owned(&name, status).await.unwrap_or_default() {
                    if let Err(e) = store
                        .finalize_incomplete_runs(
                            task.id,
                            "aborted",
                            "graceful shutdown: the node stopped, it resumes the run on restart",
                        )
                        .await
                    {
                        tracing::warn!(
                            task_id = task.id,
                            ?e,
                            "failed to finalize incomplete runs on shutdown"
                        );
                    }
                }
            }
            let leases = match store.renew_leases(0).await {
                Ok(n) => n,
                Err(e) => {
                    tracing::warn!(err = %e, "failed to end this node's leases on shutdown");
                    0
                }
            };
            Resets {
                leases,
                ..Resets::default()
            }
        }
        _ => reset_leader_runs(engines).await,
    }
}

/// True when this node runs the task. A failed lookup counts as elsewhere, so a run is never reset
/// on a guess
async fn runs_here(engine: &ProjectEngine, task_id: &str) -> bool {
    match engine
        .store
        .runs_elsewhere_by_ref(&engine.repo, task_id)
        .await
    {
        Ok(elsewhere) => !elsewhere,
        Err(e) => {
            tracing::warn!(task_id, err = %e, "cannot tell which node runs the task, leaving it on shutdown");
            false
        }
    }
}

async fn reset_leader_runs(engines: &[ProjectEngine]) -> Resets {
    let mut reset_count = 0u32;
    let mut review_reset_count = 0u32;
    for engine in engines {
        if let Ok(tasks) = engine
            .task_manager
            .list_external_by_status(Status::InProgress)
            .await
        {
            for task in &tasks {
                // A run on another node keeps going while this one stops
                if !runs_here(engine, &task.id.0).await {
                    continue;
                }
                if let Err(e) = engine
                    .task_manager
                    .update_task_status(&task.id, Status::Routed)
                    .await
                {
                    tracing::warn!(task_id = task.id.0, ?e, "failed to reset task on shutdown");
                } else {
                    if let Ok(Some(store_id)) =
                        engine.store.resolve_task_id(&engine.repo, &task.id.0).await
                        && let Err(e) = engine
                            .store
                            .finalize_incomplete_runs(
                                store_id,
                                "aborted",
                                "graceful shutdown: reset in_progress task to routed",
                            )
                            .await
                    {
                        tracing::warn!(
                            task_id = task.id.0,
                            ?e,
                            "failed to finalize incomplete runs on shutdown"
                        );
                    }
                    reset_count += 1;
                }
            }
        }
        // Also reset internal in_progress tasks
        if let Ok(tasks) = engine
            .store
            .list_internal_by_status(&engine.repo, TaskStatus::InProgress)
            .await
        {
            for task in tasks.iter().filter(|t| !engine.store.runs_elsewhere(t)) {
                let task_id = format!("internal:{}", task.id);
                if let Err(e) = engine
                    .task_manager
                    .update_task_status(&ExternalId(task_id.clone()), Status::Routed)
                    .await
                {
                    tracing::warn!(task_id, ?e, "failed to reset internal task on shutdown");
                } else {
                    if let Err(e) = engine
                        .store
                        .finalize_incomplete_runs(
                            task.id,
                            "aborted",
                            "graceful shutdown: reset in_progress task to routed",
                        )
                        .await
                    {
                        tracing::warn!(
                            task_id,
                            ?e,
                            "failed to finalize incomplete internal runs on shutdown"
                        );
                    }
                    reset_count += 1;
                }
            }
        }
        // Reset in_review tasks — review agent sessions die on shutdown
        if let Ok(tasks) = engine
            .task_manager
            .list_external_by_status(Status::InReview)
            .await
        {
            for task in &tasks {
                if !runs_here(engine, &task.id.0).await {
                    continue;
                }
                if let Err(e) = engine
                    .task_manager
                    .update_task_status(&task.id, Status::NeedsReview)
                    .await
                {
                    tracing::warn!(
                        task_id = task.id.0,
                        ?e,
                        "failed to reset in_review task on shutdown"
                    );
                } else {
                    if let Ok(Some(store_id)) =
                        engine.store.resolve_task_id(&engine.repo, &task.id.0).await
                        && let Err(e) = engine
                            .store
                            .finalize_incomplete_runs(
                                store_id,
                                "aborted",
                                "graceful shutdown: reset in_review task to needs_review",
                            )
                            .await
                    {
                        tracing::warn!(
                            task_id = task.id.0,
                            ?e,
                            "failed to finalize incomplete review runs on shutdown"
                        );
                    }
                    review_reset_count += 1;
                }
            }
        }
        // Also reset internal in_review tasks
        if let Ok(tasks) = engine
            .store
            .list_internal_by_status(&engine.repo, TaskStatus::InReview)
            .await
        {
            for task in tasks.iter().filter(|t| !engine.store.runs_elsewhere(t)) {
                let task_id = format!("internal:{}", task.id);
                if let Err(e) = engine
                    .task_manager
                    .update_task_status(&ExternalId(task_id.clone()), Status::NeedsReview)
                    .await
                {
                    tracing::warn!(
                        task_id,
                        ?e,
                        "failed to reset internal in_review task on shutdown"
                    );
                } else {
                    if let Err(e) = engine
                        .store
                        .finalize_incomplete_runs(
                            task.id,
                            "aborted",
                            "graceful shutdown: reset in_review task to needs_review",
                        )
                        .await
                    {
                        tracing::warn!(
                            task_id,
                            ?e,
                            "failed to finalize incomplete internal review runs on shutdown"
                        );
                    }
                    review_reset_count += 1;
                }
            }
        }
    }
    Resets {
        tasks: reset_count,
        reviews: review_reset_count,
        leases: 0,
    }
}
