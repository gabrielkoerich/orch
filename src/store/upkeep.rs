//! What the daily home cleanup reads from the store, and giving free database pages back to the file system

use chrono::{DateTime, NaiveDateTime, Utc};
use sqlx::Row;

use super::TaskStore;

// A database with this share of free pages and no incremental auto-vacuum gets one full VACUUM
const VACUUM_FREE_SHARE: f64 = 0.25;

/// A task as the artifact cleanup sees it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskAge {
    pub repo: String,
    /// The name of the task's artifact folder, the external id or `internal:<id>`
    pub key: String,
    pub status: String,
    /// When the task last entered `done`
    pub done_at: Option<DateTime<Utc>>,
}

/// Database pages, as `PRAGMA page_count` and `PRAGMA freelist_count` report them
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pages {
    pub size: u64,
    pub total: u64,
    pub free: u64,
    /// `PRAGMA auto_vacuum`: 0 none, 1 full, 2 incremental
    pub auto_vacuum: i64,
}

impl Pages {
    pub fn free_bytes(&self) -> u64 {
        self.free * self.size
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "a share of pages, precision past 2^52 pages does not matter"
    )]
    fn free_share(&self) -> f64 {
        if self.total == 0 {
            return 0.0;
        }
        self.free as f64 / self.total as f64
    }
}

fn parse_timestamp(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .map(|t| t.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S")
                .ok()
                .map(|t| t.and_utc())
        })
}

impl TaskStore {
    /// Every task with its artifact folder name and, for done tasks, when it entered `done`
    pub async fn task_ages(&self) -> anyhow::Result<Vec<TaskAge>> {
        let rows = sqlx::query(
            "SELECT t.id, t.external_id, t.repo, t.status,
                    (SELECT MAX(a.timestamp) FROM task_activity a
                     WHERE a.task_id = t.id
                       AND a.event_type = 'status_change'
                       AND a.to_status = 'done') AS done_at
             FROM tasks t",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let id: i64 = row.try_get("id")?;
            let external: Option<String> = row.try_get("external_id")?;
            let done_at: Option<String> = row.try_get("done_at")?;
            out.push(TaskAge {
                repo: row.try_get("repo")?,
                key: external
                    .filter(|e| !e.is_empty())
                    .unwrap_or_else(|| format!("internal:{id}")),
                status: row.try_get("status")?,
                done_at: done_at.as_deref().and_then(parse_timestamp),
            });
        }
        Ok(out)
    }

    /// True while an agent works on a task or reviews one
    pub async fn has_active_runs(&self) -> anyhow::Result<bool> {
        let (n,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM tasks WHERE status IN ('in_progress', 'in_review')",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(n > 0)
    }

    pub async fn pages(&self) -> anyhow::Result<Pages> {
        let (size, total, free, auto_vacuum): (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT s.page_size, c.page_count, f.freelist_count, v.auto_vacuum
             FROM pragma_page_size() s, pragma_page_count() c,
                  pragma_freelist_count() f, pragma_auto_vacuum() v",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(Pages {
            size: u64::try_from(size).unwrap_or(0),
            total: u64::try_from(total).unwrap_or(0),
            free: u64::try_from(free).unwrap_or(0),
            auto_vacuum,
        })
    }

    /**
     * Give free pages back to the file system and return how many bytes the file lost. With
     * incremental auto-vacuum this is `PRAGMA incremental_vacuum`, which only moves free pages.
     * A database made before that setting gets one `VACUUM` that turns it on, only when
     * `idle` and a quarter of its pages are free. That VACUUM rewrites the file and holds the
     * write lock until it ends, so other writers wait on the busy timeout
     **/
    pub async fn reclaim_free_pages(&self, idle: bool) -> anyhow::Result<u64> {
        let before = self.pages().await?;
        let mut conn = self.pool.acquire().await?;
        if before.auto_vacuum == 2 {
            if before.free == 0 {
                return Ok(0);
            }
            sqlx::query("PRAGMA incremental_vacuum")
                .execute(&mut *conn)
                .await?;
        } else if idle && before.free_share() >= VACUUM_FREE_SHARE {
            sqlx::query("PRAGMA auto_vacuum = INCREMENTAL")
                .execute(&mut *conn)
                .await?;
            sqlx::query("VACUUM").execute(&mut *conn).await?;
        } else {
            return Ok(0);
        }
        // WAL mode keeps the pages in the log until a checkpoint writes them back
        let _ = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&mut *conn)
            .await;
        drop(conn);
        let after = self.pages().await?;
        Ok(before.total.saturating_sub(after.total) * before.size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    async fn fill_and_prune(store: &TaskStore) {
        let blob = "x".repeat(64 * 1024);
        for i in 0..64 {
            sqlx::query("INSERT INTO kv (key, value) VALUES (?, ?)")
                .bind(format!("big:{i}"))
                .bind(&blob)
                .execute(&store.pool)
                .await
                .unwrap();
        }
        sqlx::query("DELETE FROM kv WHERE key LIKE 'big:%'")
            .execute(&store.pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_new_database_gives_pages_back_after_rows_are_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let store = TaskStore::open(&dir.path().join("orch.db")).await.unwrap();
        assert_eq!(store.pages().await.unwrap().auto_vacuum, 2, "new file is incremental");
        fill_and_prune(&store).await;
        let before = store.pages().await.unwrap();
        assert!(before.free > 0, "pruned rows leave free pages");

        let freed = store.reclaim_free_pages(false).await.unwrap();

        let after = store.pages().await.unwrap();
        assert!(freed > 0, "pages given back");
        assert_eq!(after.free, 0, "no free page is left");
        assert!(after.total < before.total, "the file is smaller");
    }

    #[tokio::test]
    async fn an_old_database_is_vacuumed_once_when_idle_and_turns_incremental() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("orch.db");
        // A file made before orch set auto_vacuum, with a table so the setting cannot change
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&path)
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        sqlx::query("CREATE TABLE legacy (x TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;

        let store = TaskStore::open(&path).await.unwrap();
        assert_eq!(store.pages().await.unwrap().auto_vacuum, 0, "old file has none");
        fill_and_prune(&store).await;

        assert_eq!(
            store.reclaim_free_pages(false).await.unwrap(),
            0,
            "no VACUUM while a run is active"
        );
        let freed = store.reclaim_free_pages(true).await.unwrap();

        let after = store.pages().await.unwrap();
        assert!(freed > 0, "VACUUM shrank the file");
        assert_eq!(after.free, 0, "no free page is left");
        assert_eq!(after.auto_vacuum, 2, "the file is incremental from now on");
    }

    #[tokio::test]
    async fn task_ages_names_the_artifact_folder_and_the_done_time() {
        let store = TaskStore::open_memory().await.unwrap();
        let id = store
            .create_internal("o/r", "t", "", "manual", "", None)
            .await
            .unwrap();
        let ages = store.task_ages().await.unwrap();
        let age = ages.iter().find(|a| a.key == format!("internal:{id}"));
        assert!(age.is_some_and(|a| a.repo == "o/r" && a.done_at.is_none()));
        assert_eq!(
            parse_timestamp("2026-01-02T03:04:05Z").map(|t| t.timestamp()),
            Some(1_767_323_045)
        );
    }
}
