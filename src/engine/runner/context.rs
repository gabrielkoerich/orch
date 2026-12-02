//! Context building for task execution.
//!
//! Assembles all contextual information needed for the agent prompt:
//! - Task-specific context files
//! - Parent task context (for subtasks)
//! - Project instructions (CLAUDE.md, AGENTS.md, README.md)
//! - Repository file tree
//! - Git diff (for retries)
//! - Issue comments

use crate::backends::Mention;
use crate::backends::{ExternalBackend, ExternalId, ExternalTask};
use crate::store;
use crate::store::MemoryEntry;
use crate::store::TaskStore;
use crate::store::cluster::progress::{self, Record};
use crate::sys::cmd::CommandErrorContext;
use crate::sys::home;
use futures::future::join_all;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;
use tokio::fs;
use tokio::process::Command;

/// All assembled context for a task execution.
#[derive(Debug, Default)]
pub struct TaskContext {
    /// Task-specific context from previous runs
    pub task_context: String,
    /// Parent issue summary + sibling summaries
    pub parent_context: String,
    /// Project instructions (CLAUDE.md + AGENTS.md + README.md)
    pub project_instructions: String,
    /// Repository file tree (git ls-files, capped at 200 lines)
    pub repo_tree: String,
    /// Git diff from base branch (only for retries)
    pub git_diff: String,
    /// Recent issue comments
    pub issue_comments: String,
    /// PR review context (for re-dispatching after review changes requested)
    pub pr_review_context: String,
    /// Memory from previous attempts (capped at last 3)
    pub memory: Vec<MemoryEntry>,
    /// `orch progress` records, so a run on another node knows where the last one stopped
    pub progress: String,
}

/// Load task-specific context from context file.
pub async fn load_task_context(task_id: &str) -> String {
    let contexts_dir = home::contexts_dir().unwrap_or_default();

    let path = contexts_dir.join(format!("task-{task_id}.md"));
    fs::read_to_string(&path).await.unwrap_or_default()
}

/// Build parent task context for subtasks.
pub async fn build_parent_context(
    task: &ExternalTask,
    backend: &dyn ExternalBackend,
    store: &Option<Arc<TaskStore>>,
    repo: &str,
) -> String {
    // Check if task has a parent via store
    let parent_id = match store::opt_store_get_task(store, repo, &task.id.0)
        .await
        .and_then(|t| t.parent_id)
    {
        Some(id) => id.to_string(),
        None => return String::new(),
    };

    let mut ctx = String::new();

    // Get parent issue details
    let Ok(parent) = backend.get_task(&ExternalId(parent_id.clone())).await else {
        return String::new();
    };

    let _ = writeln!(
        ctx,
        "## Parent Task #{}\n\n**Title**: {}\n\n{}\n",
        parent.id.0, parent.title, parent.body
    );

    // Get sibling tasks — fetch remote task objects and store summaries in parallel
    if let Ok(siblings) = backend.get_sub_issues(&ExternalId(parent_id)).await {
        // Filter out self early
        let siblings: Vec<ExternalId> = siblings.into_iter().filter(|s| s.0 != task.id.0).collect();

        if !siblings.is_empty() {
            ctx.push_str("## Sibling Tasks\n\n");

            // Fetch ExternalTask objects concurrently
            let task_futs = siblings.iter().map(|id| backend.get_task(id));
            let task_results = join_all(task_futs).await;

            // Fetch store task records concurrently (may be None for missing tasks)
            let store_futs = siblings
                .iter()
                .map(|id| store::opt_store_get_task(store, repo, &id.0));
            let store_results = join_all(store_futs).await;

            for (i, maybe_task_res) in task_results.into_iter().enumerate() {
                if let Ok(sib) = maybe_task_res {
                    let status = sib
                        .labels
                        .iter()
                        .find(|l| l.starts_with("status:"))
                        .map_or_else(|| "unknown".to_string(), |s| s.replace("status:", ""));
                    let _ = writeln!(ctx, "- #{} [{}]: {}", sib.id.0, status, sib.title);

                    // Include summary if available from the store result at same index
                    if let Some(Some(task_rec)) = store_results.get(i) {
                        let summary = &task_rec.summary;
                        if !summary.is_empty() {
                            let _ = writeln!(ctx, "  Summary: {summary}");
                        }
                    }
                }
            }

            ctx.push('\n');
        }
    }

    ctx
}

/// Build project instructions from CLAUDE.md, AGENTS.md, README.md.
pub async fn build_project_instructions(project_dir: &Path) -> String {
    let mut instructions = String::new();
    let mut seen = HashSet::new();

    for filename in &["CLAUDE.md", "AGENTS.md", "README.md"] {
        let path = project_dir.join(filename);
        // CLAUDE.md is often a symlink to AGENTS.md, reading both put the same file in every prompt twice
        let Ok(real) = fs::canonicalize(&path).await else {
            continue;
        };

        if !seen.insert(real) {
            continue;
        }

        if let Ok(content) = fs::read_to_string(&path).await
            && !content.is_empty()
        {
            let _ = writeln!(instructions, "## {filename}\n\n{content}\n");
        }
    }

    instructions
}

/// Build repository file tree (git ls-files, capped at 200 lines).
pub async fn build_repo_tree(project_dir: &Path) -> String {
    let output = Command::new("git")
        .args(["ls-files"])
        .current_dir(project_dir)
        .output_with_context()
        .await;

    match output {
        Ok(o) if o.status.success() => {
            let full = String::from_utf8_lossy(&o.stdout);
            let all_lines: Vec<&str> = full.lines().collect();
            let total = all_lines.len();
            if total > 200 {
                format!(
                    "{}\n... (truncated, {} total files)",
                    all_lines[..200].join("\n"),
                    total
                )
            } else {
                all_lines.join("\n")
            }
        }
        _ => String::new(),
    }
}

/// Build git diff from base branch (only for retries).
pub async fn build_git_diff(project_dir: &Path, default_branch: &str) -> String {
    let output = Command::new("git")
        .args(["diff", &format!("origin/{default_branch}...HEAD")])
        .current_dir(project_dir)
        .output_with_context()
        .await;

    match output {
        Ok(o) if o.status.success() => {
            let diff = String::from_utf8_lossy(&o.stdout);
            // Cap diff at 10000 chars to avoid blowing up context
            if diff.len() > 10000 {
                // Find safe UTF-8 boundary
                let mut boundary = 10000;
                while !diff.is_char_boundary(boundary) {
                    boundary -= 1;
                }
                format!("{}...\n(diff truncated at 10000 chars)", &diff[..boundary])
            } else {
                diff.to_string()
            }
        }
        _ => String::new(),
    }
}

/// Build git log from base branch to HEAD.
/// Shows commit history for the feature branch.
pub async fn build_git_log(project_dir: &Path, default_branch: &str) -> String {
    let output = Command::new("git")
        .args([
            "log",
            "--oneline",
            &format!("origin/{default_branch}..HEAD"),
        ])
        .current_dir(project_dir)
        .output_with_context()
        .await;

    match output {
        Ok(o) if o.status.success() => {
            let log = String::from_utf8_lossy(&o.stdout);
            let all_lines: Vec<&str> = log.lines().collect();
            let total = all_lines.len();
            if total > 100 {
                format!(
                    "{}\n... (truncated, {} total commits)",
                    all_lines[..100].join("\n"),
                    total
                )
            } else {
                all_lines.join("\n")
            }
        }
        _ => String::new(),
    }
}

/// Returns true if the comment is from an automated bot and should be skipped.
fn is_bot_comment(mention: &Mention) -> bool {
    // Skip GitHub Actions bots and other automated accounts
    if mention.author.ends_with("[bot]") {
        return true;
    }
    // Skip automated review comments posted by orch itself
    if mention.body.starts_with("## Automated Review") {
        return true;
    }
    false
}

/// Fetch issue comments for agent context.
///
/// Fetches all comments for the specific issue using the per-issue API endpoint,
/// then returns the last `limit` non-bot comments formatted for the prompt.
pub async fn fetch_issue_comments(
    backend: &dyn ExternalBackend,
    task_id: &str,
    limit: usize,
) -> String {
    let id = ExternalId(task_id.to_string());
    let all_comments = match backend.list_issue_comments(&id).await {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!(task_id, error = %e, "failed to fetch issue comments");
            return String::new();
        }
    };

    // Filter bot comments, then take the last `limit` entries
    let human_comments: Vec<_> = all_comments
        .into_iter()
        .filter(|c| !is_bot_comment(c))
        .collect();

    let start = human_comments.len().saturating_sub(limit);
    let mut formatted = String::new();
    for comment in &human_comments[start..] {
        let _ = writeln!(
            formatted,
            "**@{}** ({}):\n{}\n",
            comment.author, comment.created_at, comment.body
        );
    }

    formatted
}

/// Build memory context from previous attempts.
/// Returns formatted memory context string and the raw memory entries.
pub async fn build_memory_context(
    task_id: &str,
    store: &Option<Arc<TaskStore>>,
    repo: &str,
) -> (String, Vec<MemoryEntry>) {
    const MAX_MEMORY_ENTRIES: usize = 3;

    let memory = match store::get_recent_memory_result(store, repo, task_id, MAX_MEMORY_ENTRIES)
        .await
    {
        Ok(Some(entries)) => entries,
        Ok(None) => Vec::new(),
        Err(e) => {
            tracing::warn!(task_id, error = %e, "build_memory_context: failed to read memory from store — proceeding without prior learnings");
            Vec::new()
        }
    };

    if memory.is_empty() {
        return (String::new(), vec![]);
    }

    let mut context = String::new();
    context.push_str("## Previous Attempts Memory\n\n");
    context.push_str("Learnings from previous task attempts:\n\n");

    for entry in &memory {
        let _ = write!(
            context,
            "### Attempt #{} (Agent: {})",
            entry.attempt, entry.agent
        );

        if let Some(ref model) = entry.model {
            let _ = write!(context, ", Model: {model}");
        }
        context.push('\n');

        if !entry.approach.is_empty() {
            let _ = writeln!(context, "**Approach**: {}", entry.approach);
        }

        if !entry.learnings.is_empty() {
            context.push_str("**Key Learnings**:\n");
            for learning in &entry.learnings {
                let _ = writeln!(context, "- {learning}");
            }
        }

        if let Some(ref error) = entry.error {
            let _ = writeln!(context, "**Error**: {error}");
        }

        if !entry.files_modified.is_empty() {
            let _ = writeln!(
                context,
                "**Files Modified**: {}",
                entry.files_modified.join(", ")
            );
        }

        context.push('\n');
    }

    (context, memory)
}

/// The task's `orch progress` records, oldest first, as prompt text
pub async fn build_progress_context(
    task_id: &str,
    store: &Option<Arc<TaskStore>>,
    repo: &str,
) -> String {
    let Some(s) = store.as_ref() else {
        return String::new();
    };
    let Ok(Some(id)) = s.resolve_task_id(repo, task_id).await else {
        return String::new();
    };
    match progress::list(s, id).await {
        Ok(records) => format_progress(&records),
        Err(e) => {
            tracing::warn!(task_id, error = %e, "failed to read the progress records");
            String::new()
        }
    }
}

pub(crate) fn format_progress(records: &[Record]) -> String {
    let mut out = String::new();
    for r in records {
        let commit: String = r.commit.chars().take(12).collect();
        let _ = writeln!(out, "- {} on {}, commit {commit}", r.ts, r.node);
        for (label, text) in [("Done", &r.done), ("Left", &r.left), ("State", &r.state)] {
            if !text.is_empty() {
                let _ = writeln!(out, "  - {label}: {text}");
            }
        }
    }

    out
}

/// Load PR review context from store.
pub async fn load_pr_review_context(
    task_id: &str,
    store: &Option<Arc<TaskStore>>,
    repo: &str,
) -> String {
    store::opt_store_get_task(store, repo, task_id)
        .await
        .map(|t| t.pr_review_context)
        .unwrap_or_default()
}

/// Build the full task context.
pub async fn build_full_context(
    task: &ExternalTask,
    backend: Option<&dyn ExternalBackend>,
    project_dir: &Path,
    default_branch: &str,
    attempts: u32,
    store: &Option<Arc<TaskStore>>,
    repo: &str,
) -> TaskContext {
    let (
        task_context,
        parent_context,
        project_instructions,
        repo_tree,
        git_diff,
        issue_comments,
        pr_review_context,
        (_, memory),
        progress,
    ) = tokio::join!(
        load_task_context(&task.id.0),
        async {
            if let Some(b) = backend {
                build_parent_context(task, b, store, repo).await
            } else {
                String::new()
            }
        },
        build_project_instructions(project_dir),
        build_repo_tree(project_dir),
        async {
            if attempts > 0 {
                build_git_diff(project_dir, default_branch).await
            } else {
                String::new()
            }
        },
        async {
            if let Some(b) = backend {
                fetch_issue_comments(b, &task.id.0, 10).await
            } else {
                String::new()
            }
        },
        load_pr_review_context(&task.id.0, store, repo),
        build_memory_context(&task.id.0, store, repo),
        build_progress_context(&task.id.0, store, repo),
    );

    TaskContext {
        task_context,
        parent_context,
        project_instructions,
        repo_tree,
        git_diff,
        issue_comments,
        pr_review_context,
        memory,
        progress,
    }
}

#[cfg(test)]
mod tests {
    use std::env;
    #[cfg(unix)]
    use std::fs as std_fs;
    #[cfg(unix)]
    use std::os::unix::fs as unix_fs;

    use super::*;

    #[tokio::test]
    async fn test_build_memory_context_empty() {
        let (context, memory) = build_memory_context("nonexistent-task-12345", &None, "").await;
        assert_eq!(context, "");
        assert!(memory.is_empty(), "{memory:?}");
    }

    #[tokio::test]
    async fn test_build_project_instructions_empty_dir() {
        let dir = env::temp_dir().join("orch_test_nonexistent");
        let instructions = build_project_instructions(&dir).await;
        assert_eq!(instructions, "");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn project_instructions_read_a_symlinked_file_once() {
        let dir = tempfile::tempdir().unwrap();
        std_fs::write(dir.path().join("AGENTS.md"), "agent rules").unwrap();
        unix_fs::symlink("AGENTS.md", dir.path().join("CLAUDE.md")).unwrap();
        std_fs::write(dir.path().join("README.md"), "readme").unwrap();

        let instructions = build_project_instructions(dir.path()).await;
        assert_eq!(instructions.matches("agent rules").count(), 1);
        assert!(instructions.contains("## CLAUDE.md"));
        assert!(!instructions.contains("## AGENTS.md"));
        assert!(instructions.contains("readme"));
    }

    #[test]
    fn test_task_context_default_values() {
        let ctx = TaskContext {
            task_context: String::new(),
            parent_context: String::new(),
            project_instructions: String::new(),
            repo_tree: String::new(),
            git_diff: String::new(),
            issue_comments: String::new(),
            pr_review_context: String::new(),
            memory: vec![],
            progress: String::new(),
        };

        assert_eq!(ctx.task_context, "");
        assert!(ctx.memory.is_empty(), "{:?}", ctx.memory);
    }

    #[tokio::test]
    async fn the_agent_message_carries_the_progress_records() {
        let store = Arc::new(TaskStore::open_memory().await.unwrap());
        let task = ExternalTask {
            id: ExternalId("5".into()),
            title: "Moved".into(),
            body: "do it".into(),
            state: "open".into(),
            labels: vec![],
            author: "u".into(),
            created_at: String::new(),
            updated_at: String::new(),
            url: String::new(),
        };
        let id = store
            .upsert_external(&store::UpsertExternal::from((&task, "o/r")))
            .await
            .unwrap();
        progress::append(
            &store,
            id,
            &Record {
                node: "m4".into(),
                ts: "2026-12-01T10:00:00Z".into(),
                branch: "gh-issue-5-moved".into(),
                commit: "0123456789abcdef".into(),
                committed_by: "agent".into(),
                pushed_by: "orch".into(),
                error: None,
                done: "parser handles quoted args".into(),
                left: "wire into CLI".into(),
                state: "tests fail on empty input".into(),
            },
        )
        .await
        .unwrap();

        let progress = build_progress_context("5", &Some(Arc::clone(&store)), "o/r").await;
        let ctx = TaskContext {
            progress,
            ..TaskContext::default()
        };
        let message = super::super::agent::build_agent_message(&task, &ctx, 0);
        assert!(message.contains("## Progress So Far"), "{message}");
        for text in [
            "on m4, commit 0123456789ab",
            "Done: parser handles quoted args",
            "Left: wire into CLI",
            "State: tests fail on empty input",
        ] {
            assert!(message.contains(text), "{text}: {message}");
        }
        assert!(
            build_progress_context("6", &Some(store), "o/r")
                .await
                .is_empty()
        );
    }
}
