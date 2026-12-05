//! At service start, give the database's free pages back to the disk with `VACUUM` when most of
//! the file is free. It is local to this machine and never goes through the Raft log

use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;
use std::time::{Duration, Instant};

use tokio::fs;

use super::TaskStore;
use crate::sys::disk;

const MIB: u64 = 1024 * 1024;

/// When `VACUUM` runs, and how much disk it must leave free
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    /// The free pages must hold more than this many bytes, and more than half the file
    pub min_free_bytes: u64,
    /// Free disk beyond twice the live data. In WAL mode the copy is written to a temp file and
    /// to the WAL, so each needs about the live size
    pub disk_margin_bytes: u64,
}

impl Limits {
    pub(crate) const DEFAULT: Self = Self {
        min_free_bytes: 500 * MIB,
        disk_margin_bytes: 512 * MIB,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Under the limits, the file is left alone
    Kept { free_bytes: u64, file_bytes: u64 },
    /// The disk has less free space than the copy needs, or `df` did not answer
    LowDisk { needed: u64, available: Option<u64> },
    Vacuumed {
        before: u64,
        after: u64,
        took: Duration,
    },
}

/// Page size, page count and free page count
async fn pages(store: &TaskStore) -> anyhow::Result<(u64, u64, u64)> {
    let pool = &store.pool;
    let (size,): (i64,) = sqlx::query_as("PRAGMA page_size").fetch_one(pool).await?;
    let (count,): (i64,) = sqlx::query_as("PRAGMA page_count").fetch_one(pool).await?;
    let (free,): (i64,) = sqlx::query_as("PRAGMA freelist_count")
        .fetch_one(pool)
        .await?;
    let u = |v: i64| u64::try_from(v).unwrap_or(0);
    Ok((u(size), u(count), u(free)))
}

/// Bytes on disk of the database and its WAL
async fn file_bytes(db_path: &Path) -> u64 {
    let mut wal = db_path.as_os_str().to_owned();
    wal.push("-wal");
    let mut total = 0;
    for path in [db_path, Path::new(&wal)] {
        total += fs::metadata(path).await.map_or(0, |m| m.len());
    }
    total
}

/// Run `VACUUM` on the store when the limits call for it. `disk_free` is the free space on the
/// database's volume
pub(crate) async fn reclaim(
    store: &TaskStore,
    db_path: &Path,
    limits: Limits,
    disk_free: Option<u64>,
) -> anyhow::Result<Outcome> {
    let (page_size, page_count, free_pages) = pages(store).await?;
    let free_bytes = free_pages * page_size;
    let file = page_count * page_size;
    if free_pages * 2 <= page_count || free_bytes <= limits.min_free_bytes {
        return Ok(Outcome::Kept {
            free_bytes,
            file_bytes: file,
        });
    }

    let live = file - free_bytes;
    let needed = live * 2 + limits.disk_margin_bytes;
    if disk_free.is_none_or(|f| f < needed) {
        return Ok(Outcome::LowDisk {
            needed,
            available: disk_free,
        });
    }

    let before = file_bytes(db_path).await;
    let started = Instant::now();
    sqlx::query("VACUUM").execute(&store.pool).await?;
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(&store.pool)
        .await?;
    Ok(Outcome::Vacuumed {
        before,
        after: file_bytes(db_path).await,
        took: started.elapsed(),
    })
}

/// The check at service start. A failure is logged and the service starts anyway
pub(crate) async fn at_start(store: &TaskStore, db_path: &Path) {
    let disk_free = match db_path.parent() {
        Some(dir) => disk::free_bytes(dir).await,
        None => None,
    };
    match reclaim(store, db_path, Limits::DEFAULT, disk_free).await {
        Ok(Outcome::Kept { .. }) => {}
        Ok(Outcome::LowDisk { needed, available }) => tracing::warn!(
            needed_bytes = needed,
            available_bytes = ?available,
            "most of the database file is free pages, but the disk has too little free space to VACUUM it"
        ),
        Ok(Outcome::Vacuumed {
            before,
            after,
            took,
        }) => tracing::info!(
            before_bytes = before,
            after_bytes = after,
            took_ms = u64::try_from(took.as_millis()).unwrap_or(u64::MAX),
            "vacuumed the database"
        ),
        Err(e) => tracing::warn!(err = %e, "database VACUUM at start failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SMALL: Limits = Limits {
        min_free_bytes: MIB,
        disk_margin_bytes: 0,
    };

    /// A store whose file is mostly free pages: about 8 MiB written, then deleted
    async fn mostly_free(dir: &Path) -> (TaskStore, PathBuf) {
        let path = dir.join("orch.db");
        let store = TaskStore::open(&path).await.unwrap();
        sqlx::query("CREATE TABLE filler (b BLOB)")
            .execute(&store.pool)
            .await
            .unwrap();
        for _ in 0..2000 {
            sqlx::query("INSERT INTO filler (b) VALUES (zeroblob(4096))")
                .execute(&store.pool)
                .await
                .unwrap();
        }
        sqlx::query("DELETE FROM filler")
            .execute(&store.pool)
            .await
            .unwrap();
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&store.pool)
            .await
            .unwrap();
        (store, path)
    }

    #[tokio::test]
    async fn a_mostly_free_file_over_the_limit_shrinks() {
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = mostly_free(dir.path()).await;
        let before = file_bytes(&path).await;

        let outcome = reclaim(&store, &path, SMALL, Some(u64::MAX)).await.unwrap();
        let Outcome::Vacuumed { after, .. } = outcome else {
            panic!("expected a VACUUM, got {outcome:?}");
        };
        assert!(after < before / 2, "{after} not under half of {before}");
        assert!(file_bytes(&path).await < before);
    }

    #[tokio::test]
    async fn a_file_under_the_limits_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = mostly_free(dir.path()).await;
        let before = file_bytes(&path).await;

        let limits = Limits {
            min_free_bytes: 100 * MIB,
            disk_margin_bytes: 0,
        };
        let outcome = reclaim(&store, &path, limits, Some(u64::MAX))
            .await
            .unwrap();
        assert!(matches!(outcome, Outcome::Kept { .. }), "{outcome:?}");
        assert_eq!(file_bytes(&path).await, before);
    }

    #[tokio::test]
    async fn a_file_with_few_free_pages_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("orch.db");
        let store = TaskStore::open(&path).await.unwrap();
        let outcome = reclaim(
            &store,
            &path,
            Limits {
                min_free_bytes: 0,
                disk_margin_bytes: 0,
            },
            Some(u64::MAX),
        )
        .await
        .unwrap();
        assert!(matches!(outcome, Outcome::Kept { .. }), "{outcome:?}");
    }

    #[tokio::test]
    async fn low_disk_space_skips_the_vacuum() {
        let dir = tempfile::tempdir().unwrap();
        let (store, path) = mostly_free(dir.path()).await;
        let before = file_bytes(&path).await;

        for disk_free in [Some(0), None] {
            let outcome = reclaim(&store, &path, SMALL, disk_free).await.unwrap();
            assert!(matches!(outcome, Outcome::LowDisk { .. }), "{outcome:?}");
        }
        assert_eq!(file_bytes(&path).await, before);
    }
}
