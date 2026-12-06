//! Dispatch of routed tasks to agents

use super::assign::{self, Assignment, Placement};
use super::display_status_for;
use crate::backends::github::GitHubBackend;
use crate::backends::outbox;
use crate::backends::{ExternalBackend, ExternalId, ExternalTask, Status};
use crate::channels::capture::CaptureService;
use crate::config;
use crate::cooldown::{is_agent_in_cooldown, is_model_in_cooldown};
use crate::engine;
use crate::engine::router::config as router_config;
use crate::engine::router::{
    RouteResult, RouteResultError, Router, RouterConfig, get_route_result,
};
use crate::engine::runner::{NoProjectDir, PreparationTimedOut, TaskRunner, WeightSignal};
use crate::engine::tasks;
use crate::engine::tasks::dependencies;
use crate::engine::tasks::dispatch_guard::DispatchGuard;
use crate::engine::tasks::priority;
use crate::engine::tasks::priority::Priority;
use crate::engine::tasks::{TaskManager, is_internal_id};
use crate::engine::tick::repo_context::REPO_CONTEXT;
use crate::store::Task;
use crate::store::TaskStatus;
use crate::store::TaskStatus as DbStatus;
use crate::store::TaskStore;
use crate::sys::tmux::TmuxManager;
use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::watch;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::time;

const COOLED_PIN_WAIT_PREFIX: &str = "waiting for cooled ";

/// Phase 3b of tick: spawn agents for all status:routed tasks up to the parallel limit.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DispatchMode {
    pub(crate) is_degraded: bool,
    pub(crate) healthy_agents: usize,
    pub(crate) threshold: usize,
}

pub(crate) fn dispatch_mode_from_router(router: &Router) -> DispatchMode {
    let threshold = router_config::min_healthy_agents_threshold();
    let healthy_agents = router.healthy_agent_count("simple");
    let is_degraded = router.is_degraded(threshold);
    DispatchMode {
        is_degraded,
        healthy_agents,
        threshold,
    }
}

/// Phase 3b of tick: spawn agents for all status:routed tasks up to the parallel limit.
#[expect(
    clippy::too_many_arguments,
    reason = "each argument is engine state the tick passes down"
)]
#[tracing::instrument(skip_all, name = "engine.tick.phase3b.dispatch")]
pub(crate) async fn tick_dispatch_tasks(
    backend: &Arc<dyn ExternalBackend>,
    tmux: &Arc<TmuxManager>,
    repo: &str,
    runner: &Arc<TaskRunner>,
    capture: &Arc<CaptureService>,
    semaphore: &Arc<Semaphore>,
    task_manager: &Arc<TaskManager>,
    weight_tx: &mpsc::Sender<WeightSignal>,
    dispatch_mode: DispatchMode,
    dispatching: &Arc<DashMap<String, String>>,
    store: &Arc<TaskStore>,
    session_map: &HashMap<String, bool>,
) -> anyhow::Result<()> {
    // Phase 3a already drops no-agent and owner:human, this filter stays as defense in depth
    let mut routed_tasks = task_manager.list_external_by_status(Status::Routed).await?;

    // Also include internal tasks in Routed status.
    let internal_routed = task_manager
        .list_internal_by_status(DbStatus::Routed)
        .await?;
    routed_tasks.extend(internal_routed);

    // Filter and collect owned tasks to avoid lifetime issues
    let dispatchable: Vec<ExternalTask> = routed_tasks
        .into_iter()
        .filter(|t| !skips_agent(&t.labels))
        .collect();

    dispatch_tasks_for_repo(
        backend,
        tmux,
        repo,
        runner,
        capture,
        semaphore,
        task_manager,
        weight_tx,
        dispatch_mode,
        dispatching,
        store,
        session_map,
        dispatchable,
    )
    .await
}

/// Dispatch a pre-fetched list of routed tasks for a single repo.
///
/// Shared by `tick_dispatch_tasks` (active-repo, per-tick dispatch) and
/// `dispatch_routed_tasks_global` (inactive-repo sweep) so both paths spawn
/// agents through the exact same worktree/tmux/runner logic.
#[expect(
    clippy::too_many_arguments,
    reason = "each argument is engine state the tick passes down"
)]
async fn dispatch_tasks_for_repo(
    backend: &Arc<dyn ExternalBackend>,
    tmux: &Arc<TmuxManager>,
    repo: &str,
    runner: &Arc<TaskRunner>,
    capture: &Arc<CaptureService>,
    semaphore: &Arc<Semaphore>,
    task_manager: &Arc<TaskManager>,
    weight_tx: &mpsc::Sender<WeightSignal>,
    dispatch_mode: DispatchMode,
    dispatching: &Arc<DashMap<String, String>>,
    store: &Arc<TaskStore>,
    session_map: &HashMap<String, bool>,
    dispatchable: Vec<ExternalTask>,
) -> anyhow::Result<()> {
    if dispatchable.is_empty() {
        tracing::debug!(count = 0, "dispatchable tasks found");
        return Ok(());
    }

    // In a cluster only the leader dispatches. A worker starts what it is assigned, see `worker`
    if !store.is_leader() {
        return Ok(());
    }

    tracing::info!(count = dispatchable.len(), "dispatchable tasks found");
    if dispatch_mode.is_degraded {
        tracing::warn!(
            healthy_agents = dispatch_mode.healthy_agents,
            threshold = dispatch_mode.threshold,
            "degraded mode: using sequential dispatch"
        );
    }

    let sequential_delay = if dispatch_mode.is_degraded {
        router_config::sequential_dispatch_delay_ms()
    } else {
        0
    };

    let mut ranked: Vec<(Priority, ExternalTask)> = Vec::with_capacity(dispatchable.len());
    for task in dispatchable {
        let has_pr = match store.resolve_id_by_external(repo, &task.id.0).await {
            Ok(Some(id)) => store.get(id).await.is_ok_and(|t| t.pr_number.is_some()),
            _ => false,
        };
        ranked.push((Priority::from_labels(&task.labels).with_pr(has_pr), task));
    }
    priority::sort_by_priority(&mut ranked, |t| t.0);

    for (idx, (priority, task)) in ranked.into_iter().enumerate() {
        if dependencies::dispatch_is_waiting(store, repo, &task.id.0).await {
            continue;
        }
        // In degraded mode, add delay between dispatches to pace the system
        if idx > 0 && dispatch_mode.is_degraded {
            let delay_ms = sequential_delay;
            tracing::debug!(
                task_id = task.id.0,
                delay_ms = delay_ms,
                "sequential dispatch: waiting before dispatch"
            );
            time::sleep(Duration::from_millis(delay_ms)).await;
        }
        // In-memory guard: prevents double-dispatch due to GitHub API eventual consistency.
        // After update_status(InProgress), the label removal fires a webhook that can
        // trigger an immediate tick. GitHub's search index may not yet reflect the label
        // change, so list_by_status(Routed) can still return this task. The tmux session
        // does not exist until the runner completes worktree setup (~10s later), so the
        // session_exists check alone is insufficient.
        // Atomically claim the dispatch slot. The value is a claim token, so a stale
        // claim can be removed without dropping the claim a newer run just took.
        let Some(dispatch_guard) = claim_dispatch(dispatching, store, repo, &task.id.0).await
        else {
            continue;
        };
        let task_id = task.id.0.clone();

        // Load routing result from store (stored during Phase 3a). Loaded before the
        // tmux/semaphore/in_progress steps so a stale cooldown can bail out cheaply.
        let route_result = match get_route_result(store, repo, &task_id).await {
            Ok(r) => Some(r),
            Err(RouteResultError::NoAgent { .. }) => {
                tracing::warn!(
                    task_id,
                    "routed task missing agent — resetting to new for re-routing (#1604)"
                );
                if let Err(e2) = task_manager.update_task_status(&task.id, Status::New).await {
                    tracing::error!(task_id, error = %e2, "failed to reset task to new");
                }
                continue; // dispatch_guard drops here, removing the key
            }
            Err(e) => {
                tracing::warn!(task_id, error = %e, "get_route_result failed — dispatching without route info");
                None
            }
        };

        // An empty model starts the CLI with no `--model` flag. If this agent has a
        // pool, send the task back to routing so the next pass picks one (#4314)
        if let Some(route) = route_result.as_ref() {
            let missing_model = route.model.as_deref().is_none_or(str::is_empty);
            if missing_model && RouterConfig::from_config().agent_has_model_pool(&route.agent) {
                reset_empty_model_route_to_new(task_manager, &task.id, route).await;
                continue;
            }
        }

        // A cooldown after routing would burn a run (#3599). An unpinned task goes
        // back to New so the next route pass picks a live agent (#4203), a label pin waits
        if let Some(route) = route_result.as_ref() {
            let agent_cooled = is_agent_in_cooldown(&route.agent);
            let model_cooled = route
                .model
                .as_deref()
                .is_some_and(|model| is_model_in_cooldown(&route.agent, model));
            if agent_cooled || model_cooled {
                if route_is_pinned(&route.reason) {
                    log_pinned_cooled_wait(store, repo, &task_id, route).await;
                } else {
                    reset_cooled_route_to_new(task_manager, &task.id, route).await;
                }
                continue; // dispatch_guard drops here, removing the key
            }
        }

        // In a cluster the leader picks the node that runs it
        let agent = route_result.as_ref().map(|r| r.agent.as_str());
        let pinned = assign::pinned_node(store, repo, &task_id).await;
        let placement = assign::place(
            store,
            repo,
            agent,
            TaskStatus::InProgress,
            pinned.as_deref(),
        )
        .await;
        let assignment = match placement {
            Placement::Single => None,
            Placement::Here(a) => Some(a),
            Placement::There(a) => {
                assign_elsewhere(task_manager, &task.id, &a).await;
                continue; // dispatch_guard drops here, removing the key
            }
            Placement::Waiting(reason) => {
                assign::note_wait(store, repo, &task_id, &reason).await;
                continue; // dispatch_guard drops here, removing the key
            }
        };

        // Check if already running (has active session)
        let session_name = tmux.session_name(repo, &task_id);
        if tmux
            .session_blocks_dispatch(&session_name, Some(session_map))
            .await
        {
            tracing::warn!(
                task_id,
                session_name,
                "task has existing tmux session, skipping dispatch"
            );
            continue; // dispatch_guard drops here, removing the key
        }

        // Try to acquire a slot
        let Some(permit) = priority::acquire_dispatch_slot(semaphore, priority) else {
            tracing::debug!("all parallel slots busy, skipping remaining tasks");
            break; // dispatch_guard drops here, removing the key
        };

        // Mark in_progress BEFORE spawning to prevent double dispatch.
        let set_in_progress_result = match &assignment {
            None => {
                task_manager
                    .update_task_status(&task.id, Status::InProgress)
                    .await
            }
            Some(a) => {
                task_manager
                    .update_task_status_and_result(&task.id, Status::InProgress, &a.fields())
                    .await
            }
        };
        if let Err(e) = set_in_progress_result {
            tracing::error!(task_id, ?e, "failed to set in_progress, skipping dispatch");
            drop(permit);
            continue; // dispatch_guard drops here, removing the key
        }
        tracing::info!(task_id, "dispatching task");
        let run = Run {
            backend: Arc::clone(backend),
            tmux: Arc::clone(tmux),
            runner: Arc::clone(runner),
            capture: Arc::clone(capture),
            task_manager: Arc::clone(task_manager),
            weight_tx: weight_tx.clone(),
            store: Arc::clone(store),
            repo: repo.to_string(),
        };
        start_run(run, task, route_result, dispatch_guard, permit).await;
    }
    Ok(())
}

/// A claim this young may belong to a dispatch that has not yet set `in_progress`
const STALE_CLAIM_AFTER: Duration = Duration::from_secs(60);

/// Claim `repo/task_id`. A claim held for a task that is not running is released, once,
/// and the claim is tried again. A live claim is left alone.
async fn claim_dispatch(
    dispatching: &Arc<DashMap<String, String>>,
    store: &TaskStore,
    repo: &str,
    task_id: &str,
) -> Option<DispatchGuard> {
    let key = format!("{repo}/{task_id}");
    for _ in 0..2 {
        let claim = match dispatching.entry(key.clone()) {
            Entry::Occupied(existing) => existing.get().clone(),
            Entry::Vacant(slot) => {
                let claim = DispatchGuard::claim_for(task_id);
                slot.insert(claim.clone());
                // info, paired with "dispatch guard released" (issue #3526). Both were
                // debug and never reached orch.log under the default orch=info filter.
                tracing::info!(task_id, dispatch_key = key, "dispatch guard claimed");
                return Some(DispatchGuard::from_claim(
                    Arc::clone(dispatching),
                    key,
                    claim,
                ));
            }
        };
        if DispatchGuard::task_id(&claim) != task_id {
            tracing::warn!(
                task_id,
                existing_task_id = DispatchGuard::task_id(&claim),
                dispatch_key = key,
                "dispatch key collision: unexpected task already holds this key"
            );
            return None;
        }
        let young = DispatchGuard::claim_age(&claim).is_some_and(|age| age < STALE_CLAIM_AFTER);
        if young || claim_is_live(store, repo, task_id).await {
            tracing::debug!(task_id, "task already dispatching, skipping duplicate");
            return None;
        }
        tracing::warn!(
            task_id,
            dispatch_key = key,
            "stale dispatch claim for a task that is not in_progress, releasing it"
        );
        DispatchGuard::end_claim(&key, &claim);
        dispatching.remove_if(&key, |_, value| value == &claim);
    }
    None
}

/// True when the task is `in_progress` and still owns the claim. A store error keeps it.
async fn claim_is_live(store: &TaskStore, repo: &str, task_id: &str) -> bool {
    match store.resolve_task_id(repo, task_id).await {
        Ok(Some(id)) => match store.get(id).await {
            Ok(task) => task.status == TaskStatus::InProgress,
            Err(e) => {
                tracing::warn!(task_id, err = %e, "cannot read task status, keeping the dispatch claim");
                true
            }
        },
        Ok(None) => false,
        Err(e) => {
            tracing::warn!(task_id, err = %e, "cannot read task status, keeping the dispatch claim");
            true
        }
    }
}

/// What a task run needs from the engine, on the leader and on a worker alike
pub(super) struct Run {
    pub(super) backend: Arc<dyn ExternalBackend>,
    pub(super) tmux: Arc<TmuxManager>,
    pub(super) runner: Arc<TaskRunner>,
    pub(super) capture: Arc<CaptureService>,
    pub(super) task_manager: Arc<TaskManager>,
    pub(super) weight_tx: mpsc::Sender<WeightSignal>,
    pub(super) store: Arc<TaskStore>,
    pub(super) repo: String,
}

/// Start the agent for a task already in `in_progress` and apply its result when it ends. The
/// guard and the permit are held until then
pub(super) async fn start_run(
    run: Run,
    task: ExternalTask,
    route_result: Option<RouteResult>,
    dispatch_guard: DispatchGuard,
    permit: OwnedSemaphorePermit,
) {
    let Run {
        backend,
        tmux,
        runner,
        capture,
        task_manager,
        weight_tx,
        store,
        repo,
    } = run;
    let task_id = task.id.0.clone();
    let session_name = tmux.session_name(&repo, &task_id);

    // Register session for capture
    capture
        .register_session(&repo, &task_id, &session_name)
        .await;

    let task_id_for_cleanup = task_id.clone();
    let task_owned = task;
    let repo_owned = repo;
    let task_manager_for_spawn = task_manager;
    let store_for_spawn = store;

    // Tracked before spawn, so a cancel that lands first is already set when the run polls
    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    DispatchGuard::track(dispatch_guard.key(), dispatch_guard.claim(), cancel_tx);

    let repo_ctx = repo_owned.clone();
    tokio::spawn(REPO_CONTEXT.scope(repo_ctx, async move {
        let dispatch_start = Instant::now();
        // The claim can be released before this task is polled. A replacement keeps its session
        if !dispatch_guard.holds() {
            if !dispatch_guard.replaced() {
                capture
                    .unregister_session(&repo_owned, &task_id_for_cleanup)
                    .await;
            }
            drop(permit);
            return;
        }
        // Boxed so the run future stays off this frame (large_futures)
        let outcome = tokio::select! {
            biased;
            _ = cancel_rx.wait_for(|stop| *stop) => {
                tracing::info!(task_id, "dispatch run cancelled");
                None
            }
            outcome = Box::pin(runner.run_with_context(
                &task_owned,
                &backend,
                &tmux,
                route_result.as_ref(),
            )) => Some(outcome),
        };
        let Some(outcome) = outcome else {
            if !dispatch_guard.replaced() {
                capture
                    .unregister_session(&repo_owned, &task_id_for_cleanup)
                    .await;
            }
            drop(permit);
            return;
        };
        // A failed lookup applies nothing either, the task may belong to another node now
        let keep = match store_for_spawn
            .moved_away_by_ref(&repo_owned, &task_id)
            .await
        {
            Ok(true) => {
                tracing::info!(task_id, "the task moved to another node, its status stays as is");
                true
            }
            Ok(false) => false,
            Err(e) => {
                tracing::warn!(task_id, err = %e, "cannot tell if the task moved to another node, its status stays as is");
                true
            }
        };
        match outcome {
            _ if keep => {}
            Ok(signal) => {
                tracing::info!(task_id, "task runner completed");

                let duration = dispatch_start.elapsed().as_secs_f64();

                // Derive a display status from the weight signal.
                // When review agent is enabled, successful tasks go through
                // review before being marked done — UNLESS the response
                // handler already marked the task done (no-op tasks with
                // no PR and no commits should not enter the review cycle).
                let enable_review = config::get("workflow.enable_review_agent")
                    .map_or(true, |v| v != "false");
                // Only a successful run can reach the no-PR shortcut, so only then read the PR.
                let has_pr = if enable_review && matches!(signal, WeightSignal::Success { .. })
                {
                    match store_for_spawn.resolve_task_id(&repo_owned, &task_id).await {
                        Ok(Some(store_id)) => match store_for_spawn.get(store_id).await {
                            Ok(t) => t.pr_number.is_some(),
                            Err(e) => {
                                tracing::warn!(task_id, err = %e, "store.get() failed — defaulting to needs_review");
                                true
                            }
                        },
                        Ok(None) => false,
                        Err(e) => {
                            tracing::warn!(task_id, err = %e, "failed to check PR status — defaulting to needs_review");
                            true
                        }
                    }
                } else {
                    false
                };
                let display_status = display_status_for(&signal, enable_review, has_pr);

                if display_status == "done" {
                    tracing::info!(
                        task_id,
                        "marking done: the run succeeded with no PR to review"
                    );
                }
                tracing::info!(task_id, display_status, "task run finished, applying status");

                let lost_claim = !dispatch_guard.holds();
                if lost_claim {
                    tracing::info!(
                        task_id,
                        "dispatch run lost its claim, leaving status unchanged"
                    );
                } else {
                // Send weight signal back to the router
                let _ = weight_tx.send(signal).await;

                // All tasks: if needs_review, trigger the review agent.
                // Status updates go through task_manager so internal tasks
                // hit SQLite while external tasks hit GitHub labels.
                if display_status == "needs_review" {
                    // Transition to NeedsReview — emits event so the review subscriber
                    // fires with the correct duration before the review agent starts.
                    if let Err(e) = task_manager_for_spawn
                        .update_task_status_with_duration(
                            &ExternalId(task_id.clone()),
                            Status::NeedsReview,
                            Some(duration),
                        )
                        .await
                    {
                        tracing::error!(task_id, err = %e, "update_task_status(NeedsReview) failed — task may be stuck");
                    }
                    // Review agent dispatch is handled by the event-driven subscriber.
                } else {
                    // done, blocked, or new (rate-limited): update status directly.
                    let final_status = match display_status {
                        "done" => Status::Done,
                        "blocked" => Status::Blocked,
                        _ => Status::New,
                    };
                    if let Err(e) = task_manager_for_spawn
                        .update_task_status_with_duration(
                            &ExternalId(task_id.clone()),
                            final_status,
                            Some(duration),
                        )
                        .await
                    {
                        tracing::warn!(task_id, ?e, "failed to update task status after completion");
                    }
                }
                }
            }
            Err(e) => {
                let timeout = e.downcast_ref::<PreparationTimedOut>().map(|timed_out| {
                    (timed_out.step.clone(), timed_out.attempts)
                });
                if let Some((step, attempts)) = timeout {
                    if dispatch_guard.holds() {
                        restore_routed_after_prep_timeout(
                            &task_manager_for_spawn,
                            &task_id,
                            &step,
                            attempts,
                        )
                        .await;
                    }
                } else if dispatch_guard.holds() {
                tracing::error!(task_id, ?e, "task runner failed");
                let duration = dispatch_start.elapsed().as_secs_f64();
                if e.downcast_ref::<NoProjectDir>().is_some() {
                    // The run failed before any agent started, so nothing exists to review
                    block_task_without_project(
                        &task_manager_for_spawn,
                        &store_for_spawn,
                        &repo_owned,
                        &task_id,
                    )
                    .await;
                } else if is_internal_id(&task_id) {
                    // Internal tasks have no GitHub issue to comment on.
                    if let Err(ue) = task_manager_for_spawn
                        .update_task_status_with_duration(
                            &ExternalId(task_id.clone()),
                            Status::NeedsReview,
                            Some(duration),
                        )
                        .await
                    {
                        tracing::error!(task_id, err = %ue, "update_task_status(NeedsReview) failed — task may be stuck");
                    }
                } else {
                    // Post comment (best-effort)
                    if let Err(comment_err) = backend
                        .post_comment(
                            &ExternalId(task_id.clone()),
                            &format!(
                                "[{}] error: task runner failed: {e}{}",
                                chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ"),
                                engine::orch_footer()
                            ),
                        )
                        .await
                    {
                        tracing::warn!(
                            task_id,
                            ?comment_err,
                            "failed to post error comment to GitHub"
                        );
                    }
                    // Update status immediately to NeedsReview so external tasks
                    // don't remain stuck in InProgress until the no-session timeout.
                    // The notify subscriber will send the channel notification with duration.
                    if let Err(ue) = task_manager_for_spawn
                        .update_task_status_with_duration(
                            &ExternalId(task_id.clone()),
                            Status::NeedsReview,
                            Some(duration),
                        )
                        .await
                    {
                        tracing::error!(task_id, err = %ue, "update_task_status(NeedsReview) failed — task may be stuck");
                    }
                }
                }
            }
        }

        // A replacement registered its own session. Dropping this claim must not remove it
        if !dispatch_guard.replaced() {
            capture
                .unregister_session(&repo_owned, &task_id_for_cleanup)
                .await;
        }

        // Release the semaphore permit
        drop(permit);
        // dispatch_guard drops here, removing this claim when it is still the one stored
    }));
}

/// Preparation did not start the agent. The task goes back to routed, the attempt count is
/// restored, and no agent or model is cooled
async fn restore_routed_after_prep_timeout(
    task_manager: &TaskManager,
    task_id: &str,
    step: &str,
    attempts: Option<u32>,
) {
    tracing::warn!(
        task_id,
        step,
        "preparation timed out, returning the task to routed"
    );
    let message = format!("preparation timed out at step {step}");
    let mut fields = vec![("last_error", serde_json::json!(message))];
    if let Some(attempts) = attempts {
        fields.push(("attempts", serde_json::json!(attempts)));
    }
    if let Err(e) = task_manager
        .update_task_status_and_result(&ExternalId(task_id.to_string()), Status::Routed, &fields)
        .await
    {
        tracing::error!(
            task_id,
            err = %e,
            "failed to return task to routed after preparation timeout"
        );
    }
}

/// Hand a routed task to another node: one command moves it to `in_progress` with the owner and
/// the term, and that node's worker starts it
async fn assign_elsewhere(task_manager: &TaskManager, task_id: &ExternalId, a: &Assignment) {
    tracing::info!(task_id = %task_id.0, node = %a.node, term = a.term, "assigning task to node");
    if let Err(e) = task_manager
        .update_task_status_and_result(task_id, Status::InProgress, &a.fields())
        .await
    {
        tracing::error!(task_id = %task_id.0, node = %a.node, err = %e, "failed to assign task");
    }
}

/// Block a task whose repo has no project directory. Nothing exists to review, so
/// `NeedsReview` would only feed the refire and rebroadcast loop (#4024)
pub(super) async fn block_task_without_project(
    task_manager: &Arc<TaskManager>,
    store: &Arc<TaskStore>,
    repo: &str,
    task_id: &str,
) {
    let store_id = match store.resolve_task_id(repo, task_id).await {
        Ok(Some(id)) => id,
        Ok(None) => {
            tracing::error!(
                task_id,
                repo,
                "cannot block task without project: not in the store"
            );
            return;
        }
        Err(e) => {
            tracing::error!(task_id, repo, err = %e, "cannot block task without project: store lookup failed");
            return;
        }
    };
    let fields = [
        (
            "block_reason",
            serde_json::json!(NoProjectDir::BLOCK_REASON),
        ),
        (
            "last_error",
            serde_json::json!(format!("no project directory for repo {repo}")),
        ),
    ];
    if let Err(e) = task_manager
        .update_task_status_and_result_by_store_id(
            store_id,
            repo,
            &ExternalId(task_id.to_string()),
            Status::Blocked,
            &fields,
        )
        .await
    {
        tracing::error!(task_id, repo, err = %e, "failed to block task without project");
    }
}

pub(super) fn skips_agent(labels: &[String]) -> bool {
    labels
        .iter()
        .any(|label| label == "no-agent" || label == "owner:human")
}

/// True when the stored route came from an `agent:` label or `retry --agent`
pub(super) fn route_is_pinned(reason: &str) -> bool {
    reason.starts_with("label agent:") || reason.starts_with("forced via retry --agent")
}

async fn log_pinned_cooled_wait(store: &TaskStore, repo: &str, task_id: &str, route: &RouteResult) {
    let wait_msg = format!(
        "{COOLED_PIN_WAIT_PREFIX}{}:{} (label pin)",
        route.agent,
        route.model.as_deref().unwrap_or("")
    );
    let already_logged = match store.resolve_id_by_external(repo, task_id).await {
        Ok(Some(id)) => match store.get(id).await {
            Ok(task) => {
                let already = task.last_error.starts_with(COOLED_PIN_WAIT_PREFIX);
                if !already
                    && let Err(e) = store
                        .set_fields_silent(id, &[("last_error", serde_json::json!(wait_msg))])
                        .await
                {
                    tracing::debug!(
                        task_id,
                        error = %e,
                        "failed to record cooled label-pin wait"
                    );
                }
                already
            }
            Err(_) => false,
        },
        _ => false,
    };
    if already_logged {
        tracing::debug!(
            task_id,
            agent = %route.agent,
            model = route.model.as_deref().unwrap_or(""),
            "routed agent/model entered cooldown after routing — label pin, waiting"
        );
    } else {
        tracing::warn!(
            task_id,
            agent = %route.agent,
            model = route.model.as_deref().unwrap_or(""),
            "routed agent/model entered cooldown after routing — label pin, waiting until cooldown ends"
        );
    }
}

async fn reset_cooled_route_to_new(
    task_manager: &TaskManager,
    task_id: &ExternalId,
    route: &RouteResult,
) {
    reset_route_to_new(
        task_manager,
        task_id,
        route,
        "routed agent/model entered cooldown after routing — resetting to new for re-route",
    )
    .await;
}

async fn reset_empty_model_route_to_new(
    task_manager: &TaskManager,
    task_id: &ExternalId,
    route: &RouteResult,
) {
    reset_route_to_new(
        task_manager,
        task_id,
        route,
        "routed task has no model — resetting to new for re-routing",
    )
    .await;
}

async fn reset_route_to_new(
    task_manager: &TaskManager,
    task_id: &ExternalId,
    route: &RouteResult,
    message: &str,
) {
    tracing::info!(
        task_id = %task_id.0,
        agent = %route.agent,
        model = route.model.as_deref().unwrap_or(""),
        "{message}"
    );
    if let Err(e) = task_manager
        .update_task_status_and_result(
            task_id,
            Status::New,
            &[
                ("agent", serde_json::json!(null)),
                ("model", serde_json::json!(null)),
                ("route_reason", serde_json::json!("")),
                ("agent_profile", serde_json::json!("")),
            ],
        )
        .await
    {
        tracing::error!(
            task_id = %task_id.0,
            error = %e,
            "failed to reset route to new"
        );
    }
}

/// Filter routed tasks down to those belonging to a repo outside `active_repos`,
/// drop `no-agent` and `owner:human` tasks, and group the rest by repo.
///
/// Pure/side-effect-free so it can be unit tested without touching real tmux
/// sessions or spawning a runner — see `dispatch_routed_tasks_global`, which is
/// the only caller and does the actual (side-effectful) dispatch.
pub(super) fn group_orphaned_routed_tasks(
    all_routed: Vec<Task>,
    active_repos: &HashSet<String>,
) -> HashMap<String, Vec<Task>> {
    let mut by_repo: HashMap<String, Vec<Task>> = HashMap::new();
    for task in all_routed
        .into_iter()
        .filter(|t| !active_repos.contains(&t.repo))
        .filter(|t| !skips_agent(&t.labels))
    {
        by_repo.entry(task.repo.clone()).or_default().push(task);
    }
    by_repo
}

/// Global dispatch sweep: dispatch status:routed tasks from inactive or removed repos.
///
/// `tick_dispatch_tasks` is scoped to the active repo per-tick (its `task_manager`
/// only queries that repo's tasks) and never processes tasks whose `repo` field
/// differs from the current project. When a project is removed from the orch
/// config, tasks that reach `routed` for it — including ones routed by the
/// `route_new_tasks_global` sweep — have no code path left to dispatch them, so
/// they stay `routed` forever. This sweep covers all repos so orphaned routed
/// tasks are eventually dispatched.
///
/// `active_repos` must be the full set of currently-configured project repos,
/// not just one project's repo; passing only that project's own repo would make
/// every other active repo's routed tasks look "orphaned" too and dispatch them
/// a second time through this fallback path, racing the real per-repo dispatch.
///
/// `TaskRunner::resolve_project_dir` already falls back to the deterministic
/// `~/.orch/projects/<owner>/<repo>.git` bare-clone convention when a repo is
/// not listed in the active config, so dispatch works without a `ProjectEngine`.
#[expect(
    clippy::too_many_arguments,
    reason = "each argument is engine state the tick passes down"
)]
pub(crate) async fn dispatch_routed_tasks_global(
    tmux: &Arc<TmuxManager>,
    capture: &Arc<CaptureService>,
    semaphore: &Arc<Semaphore>,
    weight_tx: &mpsc::Sender<WeightSignal>,
    dispatch_mode: DispatchMode,
    dispatching: &Arc<DashMap<String, String>>,
    store: &Arc<TaskStore>,
    session_map: &HashMap<String, bool>,
    active_repos: &HashSet<String>,
) -> anyhow::Result<()> {
    let all_routed = store.list_all_by_status_global(TaskStatus::Routed).await?;
    let by_repo = group_orphaned_routed_tasks(all_routed, active_repos);

    if by_repo.is_empty() {
        return Ok(());
    }

    tracing::info!(
        repos = by_repo.len(),
        "global dispatch sweep: found routed tasks from inactive repos"
    );

    for (repo, tasks) in by_repo {
        let backend: Arc<dyn ExternalBackend> = match GitHubBackend::new(repo.clone()) {
            Ok(b) => outbox::wrap(Arc::new(b), store, &repo),
            Err(e) => {
                tracing::warn!(repo = %repo, err = %e, "global sweep: failed to construct backend, skipping repo");
                continue;
            }
        };
        let task_manager = Arc::new(TaskManager::with_store(
            Arc::clone(&backend),
            Arc::clone(store),
            repo.clone(),
        ));
        let runner = Arc::new(TaskRunner::new(repo.clone()).with_store(Arc::clone(store)));

        // Without a project directory the runner bails before any agent starts, so
        // block now instead of taking a dispatch slot first. In a cluster another node may host it
        if store.node().is_none()
            && let Err(e) = runner.resolve_project_dir().await
            && e.downcast_ref::<NoProjectDir>().is_some()
        {
            tracing::warn!(repo = %repo, count = tasks.len(), "global sweep: repo has no project directory, blocking its routed tasks");
            for task in &tasks {
                let ext = task
                    .external_id
                    .clone()
                    .unwrap_or_else(|| format!("internal:{}", task.id));
                block_task_without_project(&task_manager, store, &repo, &ext).await;
            }
            continue;
        }

        let dispatchable: Vec<ExternalTask> =
            tasks.iter().map(tasks::store_task_to_external).collect();

        if let Err(e) = dispatch_tasks_for_repo(
            &backend,
            tmux,
            &repo,
            &runner,
            capture,
            semaphore,
            &task_manager,
            weight_tx,
            dispatch_mode,
            dispatching,
            store,
            session_map,
            dispatchable,
        )
        .await
        {
            tracing::warn!(repo = %repo, err = %e, "global sweep: dispatch failed for repo");
        }
    }

    Ok(())
}
