//! Moving one task out of `blocked`, shared by `orch task unblock`, the `/unblock` owner command and the job scheduler

use crate::backends::{ExternalBackend, ExternalId, Status};
use crate::engine::tasks::status_to_task_status;
use crate::store::{TaskStatus, TaskStore};
use std::sync::Arc;

/// Where an unblocked task went
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unblocked {
    New,
    Waiting,
    /// The store holds the task in another status, so nothing changed
    NotBlocked(TaskStatus),
}

/// Store statuses `unblock` moves a task out of. A `status:` label can be stale, so the store decides
pub const UNBLOCKABLE: [TaskStatus; 2] = [TaskStatus::Blocked, TaskStatus::NeedsReview];

/// Store-first status update: writes SQLite, then mirrors to the backend
pub async fn update_status_store_first(
    store: Option<&Arc<TaskStore>>,
    backend: &Arc<dyn ExternalBackend>,
    repo: &str,
    id: &ExternalId,
    status: Status,
) -> anyhow::Result<()> {
    let db_status = status_to_task_status(status);
    if let Some(s) = store
        && let Ok(Some(store_id)) = s.resolve_task_id(repo, &id.0).await
    {
        s.update_status(store_id, db_status).await?;
    }
    if let Err(e) = backend.update_status(id, status).await {
        tracing::warn!(
            task_id = id.0,
            ?status,
            err = %e,
            "failed to mirror status to backend — store is authoritative"
        );
    }
    Ok(())
}

/// Reset the task's counters and move it to `new`, or to `waiting` while a dependency is open.
/// Only a task the store holds as blocked or needs_review moves. An internal task has no `backend`
pub async fn unblock_task(
    store: &TaskStore,
    backend: Option<&Arc<dyn ExternalBackend>>,
    repo: &str,
    external_id: &str,
    store_id: Option<i64>,
) -> anyhow::Result<Unblocked> {
    let store_id = match store_id {
        Some(id) => Some(id),
        None => store.resolve_task_id(repo, external_id).await?,
    };
    let current = match store_id {
        Some(id) => Some(store.get(id).await?.status),
        None => None,
    };
    if let Some(status) = current
        && !UNBLOCKABLE.contains(&status)
    {
        return Ok(Unblocked::NotBlocked(status));
    }

    if let Some(store_id) = store_id
        && let Err(e) = store.reset_counters(store_id).await
    {
        tracing::warn!(task_id = external_id, err = %e, "store reset_counters failed");
    }
    if let Some(store_id) = store_id
        && store.status_after_unblock(store_id).await? == TaskStatus::Waiting
    {
        if let Some(backend) = backend {
            let _ = backend
                .update_status(&ExternalId(external_id.to_string()), Status::Waiting)
                .await;
        }
        return Ok(Unblocked::Waiting);
    }

    let id = ExternalId(external_id.to_string());
    if let (Some(store_id), Some(expected)) = (store_id, current) {
        if !store
            .update_status_if(store_id, TaskStatus::New, expected)
            .await?
        {
            return Ok(Unblocked::NotBlocked(store.get(store_id).await?.status));
        }
        if let Some(backend) = backend
            && let Err(e) = backend.update_status(&id, Status::New).await
        {
            tracing::warn!(
                task_id = external_id,
                err = %e,
                "failed to mirror status to backend — store is authoritative"
            );
        }
    } else {
        // No store row to check, so the backend label is all there is
        let backend = backend
            .ok_or_else(|| anyhow::anyhow!("internal task {external_id} has no store id"))?;
        update_status_store_first(None, backend, repo, &id, Status::New).await?;
    }
    Ok(Unblocked::New)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::test_helpers::NoopBackend;
    use crate::store::UpsertExternal;

    async fn internal_task(store: &TaskStore, status: TaskStatus) -> i64 {
        let id = store
            .create_internal("owner/repo", "Task", "body", "test", "t:1", None)
            .await
            .unwrap();
        store.update_status(id, status).await.unwrap();
        store.increment(id, "attempts").await.unwrap();
        id
    }

    #[tokio::test]
    async fn unblock_leaves_a_task_the_store_holds_outside_blocked() {
        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        for status in [
            TaskStatus::Done,
            TaskStatus::InProgress,
            TaskStatus::InReview,
        ] {
            let id = internal_task(&store, status).await;

            let moved = unblock_task(
                &store,
                None,
                "owner/repo",
                &format!("internal:{id}"),
                Some(id),
            )
            .await
            .unwrap();

            assert_eq!(moved, Unblocked::NotBlocked(status));
            let task = store.get(id).await.unwrap();
            assert_eq!(task.status, status);
            assert_eq!(task.attempts, 1, "counters stay for {status:?}");
        }
    }

    #[tokio::test]
    async fn unblock_moves_a_blocked_task_to_new() {
        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        let id = internal_task(&store, TaskStatus::Blocked).await;

        let moved = unblock_task(
            &store,
            None,
            "owner/repo",
            &format!("internal:{id}"),
            Some(id),
        )
        .await
        .unwrap();

        assert_eq!(moved, Unblocked::New);
        let task = store.get(id).await.unwrap();
        assert_eq!(task.status, TaskStatus::New);
        assert_eq!(task.attempts, 0);
    }

    #[tokio::test]
    async fn unblock_reads_the_store_status_of_an_external_task_without_a_store_id() {
        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        let id = store
            .upsert_external(&UpsertExternal {
                repo: "owner/repo",
                ext_id: "42",
                title: "Task",
                body: "body",
                author: "",
                url: "",
                labels: &[],
                origin: "github",
            })
            .await
            .unwrap();
        store.update_status(id, TaskStatus::Done).await.unwrap();
        let backend: Arc<dyn ExternalBackend> = Arc::new(NoopBackend);

        let moved = unblock_task(&store, Some(&backend), "owner/repo", "42", None)
            .await
            .unwrap();

        assert_eq!(moved, Unblocked::NotBlocked(TaskStatus::Done));
        assert_eq!(store.get(id).await.unwrap().status, TaskStatus::Done);
    }
}
