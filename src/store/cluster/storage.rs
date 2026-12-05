#![expect(
    clippy::result_large_err,
    reason = "openraft's trait methods return its own StorageError, so its size is not ours to change"
)]

use std::collections::BTreeMap;
use std::error;
use std::fmt;
use std::fmt::Debug;
use std::fmt::Formatter;
use std::io;
use std::io::Cursor;
use std::ops::{Bound, RangeBounds};
use std::path::Path;
use std::sync::Arc;

use openraft::storage::{LogState, RaftLogReader, RaftSnapshotBuilder, Snapshot};
use openraft::{
    BasicNode, Entry, EntryPayload, LogId, OptionalSend, RaftLogId, RaftStorage, SnapshotMeta,
    StorageError, StorageIOError, StoredMembership, Vote,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sqlx::sqlite::SqliteJournalMode;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
use sqlx::{Acquire, SqliteConnection};

use super::version::{Version, Versions, may_apply};
use super::{NodeId, Reply, TypeConfig};
use crate::store;
use crate::store::{KvRow, TaskStore};

type Err = StorageError<NodeId>;

const APPLIED_KEY: &str = "raft:applied";
const MEMBERSHIP_KEY: &str = "raft:membership";
/// In `raft.db`: the version an entry or snapshot needed when this node stopped applying
const NEEDS_UPGRADE_KEY: &str = "needs_upgrade";

fn io<E: error::Error + 'static>(e: E) -> Err {
    StorageIOError::read(&e).into()
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "map_err passes the error by value"
)]
fn io_any(e: anyhow::Error) -> Err {
    io(io::Error::other(format!("{e:#}")))
}

/// The replicated rows plus the Raft position they reflect
#[derive(Serialize, Deserialize)]
struct SnapshotData {
    last_applied: Option<LogId<NodeId>>,
    membership: StoredMembership<NodeId, BasicNode>,
    tasks: Vec<serde_json::Value>,
    tables: BTreeMap<String, Vec<serde_json::Value>>,
    kv: Vec<KvRow>,
    /// The version of the node that built it. None on a single node, or a snapshot from before stamps
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<Version>,
}

#[derive(Serialize, Deserialize)]
struct StoredSnapshot {
    meta: SnapshotMeta<NodeId, BasicNode>,
    data: Vec<u8>,
}

/**
 * The log and vote live in `raft.db`, the state machine is orch's own database. Apply writes
 * each entry and `raft:applied` in one transaction on `orch.db`, so a crash never applies an
 * entry twice, and a log that runs ahead of the state is normal for Raft
 **/
#[derive(Clone)]
pub struct RaftStore {
    log: SqlitePool,
    store: TaskStore,
    versions: Arc<Versions>,
}

impl Debug for RaftStore {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("RaftStore")
            .field("log", &self.log)
            .finish_non_exhaustive()
    }
}

impl RaftStore {
    /// A store that checks no version, as a single node does
    pub async fn open(raft_db: &Path, store: TaskStore) -> anyhow::Result<Self> {
        Self::open_with(raft_db, store, Arc::new(Versions::new(None))).await
    }

    /// A node that stopped applying stays stopped across restarts until it runs the version it needed
    pub async fn open_with(
        raft_db: &Path,
        store: TaskStore,
        versions: Arc<Versions>,
    ) -> anyhow::Result<Self> {
        let options = SqliteConnectOptions::new()
            .filename(raft_db)
            .journal_mode(SqliteJournalMode::Wal)
            .create_if_missing(true);
        let log = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS log (idx INTEGER PRIMARY KEY, entry TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )
        .execute(&log)
        .await?;
        let me = Self {
            log,
            store,
            versions,
        };
        if let Some(mine) = me.versions.mine() {
            match me.get::<Version>(NEEDS_UPGRADE_KEY).await? {
                Some(needed) if needed > mine => me.versions.hold(needed),
                Some(_) => {
                    sqlx::query("DELETE FROM meta WHERE key = ?")
                        .bind(NEEDS_UPGRADE_KEY)
                        .execute(&me.log)
                        .await?;
                }
                None => {}
            }
        }

        Ok(me)
    }

    /// Stop applying until this node runs `needed`. Raft keeps running, so the node stays a member
    async fn hold(&self, needed: Version) -> Result<(), Err> {
        tracing::warn!(
            mine = ?self.versions.mine().map(|v| v.to_string()),
            needed = %needed,
            "the log holds an entry from a newer orch, this node stops applying until it is upgraded"
        );
        self.versions.hold(needed);
        self.put(NEEDS_UPGRADE_KEY, &needed).await
    }

    fn skipped(&self, needed: Version) -> Reply {
        let mine = self
            .versions
            .mine()
            .map_or_else(String::new, |v| v.to_string());
        Reply::Err(format!(
            "this node runs orch {mine} and needs {needed} to apply this entry"
        ))
    }

    /**
     * Make a node that may not lead come back as a follower. openraft restores a leader from its
     * own committed vote when it starts and never reads `enable_elect` there, so a leader that
     * restarts as a witness would keep the lead. Without the committed flag the node only voted for
     * itself in that term, which is how plain Raft restarts a leader, and the others elect in a
     * later term. Returns true when the vote was changed
     **/
    pub(crate) async fn forget_own_lead(&self, id: NodeId) -> Result<bool, Err> {
        let Some(vote) = self.get::<Vote<NodeId>>("vote").await? else {
            return Ok(false);
        };
        if !vote.is_committed() || vote.leader_id().voted_for() != Some(id) {
            return Ok(false);
        }

        self.put("vote", &Vote::new(vote.leader_id().get_term(), id))
            .await?;
        Ok(true)
    }

    async fn get<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>, Err> {
        let v: Option<(String,)> = sqlx::query_as("SELECT value FROM meta WHERE key = ?")
            .bind(key)
            .fetch_optional(&self.log)
            .await
            .map_err(io)?;
        v.map(|(s,)| serde_json::from_str(&s).map_err(io))
            .transpose()
    }

    async fn put<T: Serialize>(&self, key: &str, value: &T) -> Result<(), Err> {
        let s = serde_json::to_string(value).map_err(io)?;
        sqlx::query("INSERT OR REPLACE INTO meta (key, value) VALUES (?, ?)")
            .bind(key)
            .bind(s)
            .execute(&self.log)
            .await
            .map_err(io)?;
        Ok(())
    }

    async fn state_get<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>, Err> {
        let v = self.store.kv_get(key).await.map_err(io_any)?;
        v.map(|s| serde_json::from_str(&s).map_err(io)).transpose()
    }
}

async fn state_put<T: Serialize>(
    conn: &mut SqliteConnection,
    now: &str,
    key: &str,
    value: &T,
) -> Result<(), Err> {
    let s = serde_json::to_string(value).map_err(io)?;
    store::put_kv(conn, now, key, &s).await.map_err(io_any)
}

impl RaftLogReader<TypeConfig> for RaftStore {
    async fn try_get_log_entries<RB: RangeBounds<u64> + Clone + Debug + OptionalSend>(
        &mut self,
        range: RB,
    ) -> Result<Vec<Entry<TypeConfig>>, Err> {
        let start = match range.start_bound() {
            Bound::Included(&s) => s,
            Bound::Excluded(&s) => s + 1,
            Bound::Unbounded => 0,
        };
        let end = match range.end_bound() {
            Bound::Included(&e) => e.saturating_add(1),
            Bound::Excluded(&e) => e,
            Bound::Unbounded => u64::MAX,
        };
        // SQLite integers are i64, so the open end is clamped
        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT entry FROM log WHERE idx >= ? AND idx < ? ORDER BY idx")
                .bind(i64::try_from(start).unwrap_or(i64::MAX))
                .bind(i64::try_from(end).unwrap_or(i64::MAX))
                .fetch_all(&self.log)
                .await
                .map_err(io)?;
        rows.into_iter()
            .map(|(s,)| serde_json::from_str(&s).map_err(io))
            .collect()
    }
}

impl RaftSnapshotBuilder<TypeConfig> for RaftStore {
    async fn build_snapshot(&mut self) -> Result<Snapshot<TypeConfig>, Err> {
        // A held node's state does not move, so the snapshot it already has stays current
        if self.versions.needs_upgrade().is_some()
            && let Some(s) = self.get::<StoredSnapshot>("snapshot").await?
        {
            return Ok(Snapshot {
                meta: s.meta,
                snapshot: Box::new(Cursor::new(s.data)),
            });
        }

        let (tables, tasks, kv) = self.store.snapshot_rows().await.map_err(io_any)?;

        let snap = SnapshotData {
            tables,
            last_applied: self.state_get(APPLIED_KEY).await?,
            membership: self.state_get(MEMBERSHIP_KEY).await?.unwrap_or_default(),
            tasks,
            kv,
            version: self.versions.mine(),
        };
        let data = serde_json::to_vec(&snap).map_err(io)?;
        let last = snap.last_applied;
        let meta = SnapshotMeta {
            last_log_id: last,
            last_membership: snap.membership,
            snapshot_id: last
                .map(|l| format!("{}-{}", l.leader_id, l.index))
                .unwrap_or_default(),
        };
        self.put(
            "snapshot",
            &StoredSnapshot {
                meta: meta.clone(),
                data: data.clone(),
            },
        )
        .await?;
        Ok(Snapshot {
            meta,
            snapshot: Box::new(Cursor::new(data)),
        })
    }
}

impl RaftStorage<TypeConfig> for RaftStore {
    type LogReader = Self;
    type SnapshotBuilder = Self;

    async fn save_vote(&mut self, vote: &Vote<NodeId>) -> Result<(), Err> {
        self.put("vote", vote).await
    }

    async fn read_vote(&mut self) -> Result<Option<Vote<NodeId>>, Err> {
        self.get("vote").await
    }

    async fn save_committed(&mut self, committed: Option<LogId<NodeId>>) -> Result<(), Err> {
        // A restart re-applies up to the saved index, and a held node may lack the logs past its state
        let committed = if self.versions.needs_upgrade().is_some() {
            let applied: Option<LogId<NodeId>> = self.state_get(APPLIED_KEY).await?;
            committed.min(applied)
        } else {
            committed
        };
        self.put("committed", &committed).await
    }

    async fn read_committed(&mut self) -> Result<Option<LogId<NodeId>>, Err> {
        Ok(self
            .get::<Option<LogId<NodeId>>>("committed")
            .await?
            .flatten())
    }

    async fn get_log_state(&mut self) -> Result<LogState<TypeConfig>, Err> {
        let purged = self.get::<Option<LogId<NodeId>>>("purged").await?.flatten();
        let last: Option<(String,)> =
            sqlx::query_as("SELECT entry FROM log ORDER BY idx DESC LIMIT 1")
                .fetch_optional(&self.log)
                .await
                .map_err(io)?;
        let last = match last {
            Some((s,)) => Some(
                *serde_json::from_str::<Entry<TypeConfig>>(&s)
                    .map_err(io)?
                    .get_log_id(),
            ),
            None => purged,
        };
        Ok(LogState {
            last_purged_log_id: purged,
            last_log_id: last,
        })
    }

    async fn get_log_reader(&mut self) -> Self::LogReader {
        self.clone()
    }

    async fn append_to_log<I>(&mut self, entries: I) -> Result<(), Err>
    where
        I: IntoIterator<Item = Entry<TypeConfig>> + OptionalSend,
    {
        let rows = entries
            .into_iter()
            .map(|e| {
                Ok((
                    i64::try_from(e.log_id.index).map_err(io)?,
                    serde_json::to_string(&e).map_err(io)?,
                ))
            })
            .collect::<Result<Vec<_>, Err>>()?;
        let mut tx = self.log.begin().await.map_err(io)?;
        for (idx, s) in rows {
            sqlx::query("INSERT OR REPLACE INTO log (idx, entry) VALUES (?, ?)")
                .bind(idx)
                .bind(s)
                .execute(&mut *tx)
                .await
                .map_err(io)?;
        }

        tx.commit().await.map_err(io)
    }

    async fn delete_conflict_logs_since(&mut self, log_id: LogId<NodeId>) -> Result<(), Err> {
        sqlx::query("DELETE FROM log WHERE idx >= ?")
            .bind(i64::try_from(log_id.index).map_err(io)?)
            .execute(&self.log)
            .await
            .map_err(io)?;
        Ok(())
    }

    async fn purge_logs_upto(&mut self, log_id: LogId<NodeId>) -> Result<(), Err> {
        // The upgraded node applies these entries, so a held node keeps them
        if self.versions.needs_upgrade().is_some() {
            return Ok(());
        }

        self.put("purged", &Some(log_id)).await?;
        sqlx::query("DELETE FROM log WHERE idx <= ?")
            .bind(i64::try_from(log_id.index).map_err(io)?)
            .execute(&self.log)
            .await
            .map_err(io)?;
        Ok(())
    }

    async fn last_applied_state(
        &mut self,
    ) -> Result<(Option<LogId<NodeId>>, StoredMembership<NodeId, BasicNode>), Err> {
        Ok((
            self.state_get(APPLIED_KEY).await?,
            self.state_get(MEMBERSHIP_KEY).await?.unwrap_or_default(),
        ))
    }

    async fn apply_to_state_machine(
        &mut self,
        entries: &[Entry<TypeConfig>],
    ) -> Result<Vec<Reply>, Err> {
        if let Some(needed) = self.versions.needs_upgrade() {
            return Ok(entries.iter().map(|_| self.skipped(needed)).collect());
        }

        let mut tx = self.store.begin_write().await.map_err(io)?;
        let mut out = Vec::with_capacity(entries.len());
        let mut stopped = None;
        for e in entries {
            // `raft:applied` stays before this entry, so a restart on the newer version applies it
            if let (Some(mine), EntryPayload::Normal(req)) = (self.versions.mine(), &e.payload)
                && !may_apply(mine, req.version)
            {
                stopped = req.version;
                break;
            }

            let reply = match &e.payload {
                EntryPayload::Blank => Reply::Done,
                EntryPayload::Normal(req) => {
                    // A savepoint per entry, so a failed command rolls back alone
                    let mut sp = tx.begin().await.map_err(io)?;
                    match super::apply::run(req.cmd.clone(), &mut sp, &req.now, true).await {
                        Ok(reply) => {
                            sp.commit().await.map_err(io)?;
                            reply
                        }
                        Err(err) => {
                            sp.rollback().await.map_err(io)?;
                            Reply::Err(format!("{err:#}"))
                        }
                    }
                }
                EntryPayload::Membership(m) => {
                    let stored = StoredMembership::new(Some(e.log_id), m.clone());
                    state_put(&mut tx, "", MEMBERSHIP_KEY, &stored).await?;
                    Reply::Done
                }
            };
            state_put(&mut tx, "", APPLIED_KEY, &e.log_id).await?;
            out.push(reply);
        }

        tx.commit().await.map_err(io)?;
        if let Some(needed) = stopped {
            self.hold(needed).await?;
            out.resize_with(entries.len(), || self.skipped(needed));
        }

        Ok(out)
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        self.clone()
    }

    async fn begin_receiving_snapshot(&mut self) -> Result<Box<Cursor<Vec<u8>>>, Err> {
        Ok(Box::new(Cursor::new(Vec::new())))
    }

    async fn install_snapshot(
        &mut self,
        meta: &SnapshotMeta<NodeId, BasicNode>,
        snapshot: Box<Cursor<Vec<u8>>>,
    ) -> Result<(), Err> {
        let data = snapshot.into_inner();
        let snap: SnapshotData = serde_json::from_slice(&data).map_err(io)?;
        if let Some(mine) = self.versions.mine()
            && let Some(needed) = snap.version.filter(|_| !may_apply(mine, snap.version))
        {
            return self.hold(needed).await;
        }

        let mut tx = self.store.begin_write().await.map_err(io)?;
        store::replace_snapshot_rows(&mut tx, &snap.tables, &snap.tasks, &snap.kv)
            .await
            .map_err(io_any)?;
        state_put(&mut tx, "", APPLIED_KEY, &meta.last_log_id).await?;
        state_put(&mut tx, "", MEMBERSHIP_KEY, &meta.last_membership).await?;
        tx.commit().await.map_err(io)?;
        self.put(
            "snapshot",
            &StoredSnapshot {
                meta: meta.clone(),
                data,
            },
        )
        .await
    }

    async fn get_current_snapshot(&mut self) -> Result<Option<Snapshot<TypeConfig>>, Err> {
        let s: Option<StoredSnapshot> = self.get("snapshot").await?;
        Ok(s.map(|s| Snapshot {
            meta: s.meta,
            snapshot: Box::new(Cursor::new(s.data)),
        }))
    }
}
