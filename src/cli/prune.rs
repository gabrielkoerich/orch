use crate::cli;
use crate::engine::git::cleanup::cleanup_orphaned_worktree;
use crate::engine::git::cleanup::state;
use crate::sys::home;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Remove worktrees no task owns and the task state folders the daily cleanup pass removes,
/// without a prompt. `--dry-run` lists them with their sizes
pub async fn run(dry_run: bool) -> anyhow::Result<()> {
    let store = Arc::new(cli::init_store().await?);
    let all_tasks = store.list_all_global().await?;

    let worktrees_dir = home::worktrees_dir()?;

    // Build a set of owned worktree paths for O(1) lookup.
    let owned: HashSet<String> = all_tasks
        .iter()
        .filter(|t| !t.worktree.is_empty())
        .map(|t| t.worktree.clone())
        .collect();

    prune_worktrees(&worktrees_dir, &owned, dry_run).await;
    prune_state_folders(&state::collect(&store).await?, dry_run).await;
    Ok(())
}

/// Worktree folders `<project>/<branch>` under `worktrees_dir` that no task owns
pub(crate) fn orphaned_worktrees(worktrees_dir: &Path, owned: &HashSet<String>) -> Vec<PathBuf> {
    let project_dirs = match fs::read_dir(worktrees_dir) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("cannot read worktrees directory: {e}");
            return Vec::new();
        }
    };

    let mut orphans = Vec::new();
    for project_entry in project_dirs {
        let project_entry = match project_entry {
            Ok(e) => e,
            Err(e) => {
                eprintln!("error reading worktrees directory entry: {e}");
                continue;
            }
        };
        if !project_entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Ok(branch_dirs) = fs::read_dir(project_entry.path()) else {
            continue;
        };
        for branch_entry in branch_dirs {
            let branch_entry = match branch_entry {
                Ok(e) => e,
                Err(e) => {
                    eprintln!("error reading project directory entry: {e}");
                    continue;
                }
            };
            if !branch_entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let wt_path = branch_entry.path();
            if !owned.contains(&wt_path.to_string_lossy().to_string()) {
                orphans.push(wt_path);
            }
        }
    }
    orphans.sort();
    orphans
}

async fn prune_worktrees(worktrees_dir: &Path, owned: &HashSet<String>, dry_run: bool) {
    let mut removed = 0usize;
    let mut failed = 0usize;

    for wt_path in orphaned_worktrees(worktrees_dir, owned) {
        let shown = wt_path.display();
        if dry_run {
            println!("would remove: {shown}");
            removed += 1;
            continue;
        }

        if cleanup_orphaned_worktree("prune", &wt_path).await {
            println!("removed: {shown}");
            removed += 1;
        } else {
            eprintln!("failed to remove: {shown}");
            failed += 1;
        }
    }

    if removed == 0 && failed == 0 {
        println!("No orphaned worktrees found.");
        return;
    }

    if dry_run {
        println!("\n{removed} orphaned worktree(s) would be removed (dry run)");
    } else {
        println!(
            "\nRemoved {} orphaned worktree(s){}",
            removed,
            if failed > 0 {
                format!(", {failed} failed")
            } else {
                String::new()
            }
        );
    }
}

async fn prune_state_folders(removals: &[state::Removal], dry_run: bool) {
    println!();
    if removals.is_empty() {
        println!("No task state folders to remove.");
        return;
    }

    let total: u64 = removals.iter().map(|r| r.bytes).sum();
    let verb = if dry_run { "would remove" } else { "removing" };
    for r in removals {
        println!(
            "{verb}: {} ({}, {})",
            r.path.display(),
            human_bytes(r.bytes),
            r.why.as_str()
        );
    }

    if dry_run {
        println!(
            "\n{} task state folder(s), {} would be removed (dry run)",
            removals.len(),
            human_bytes(total)
        );
        return;
    }

    let (removed, failed) = state::remove(removals).await;
    let failed_note = if failed > 0 {
        format!(", {failed} failed")
    } else {
        String::new()
    };
    println!(
        "\nRemoved {removed} task state folder(s), {}{failed_note}",
        human_bytes(total)
    );
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["K", "M", "G", "T"];
    let mut scale = 1024u64;
    let mut unit = None;
    for u in UNITS {
        if bytes < scale {
            break;
        }
        unit = Some((u, scale));
        scale = scale.saturating_mul(1024);
    }
    match unit {
        Some((u, scale)) => {
            let tenths = bytes / (scale / 10).max(1);
            format!("{}.{} {u}", tenths / 10, tenths % 10)
        }
        None => format!("{bytes} B"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orphaned_worktrees_lists_the_folders_no_task_owns() {
        let dir = tempfile::tempdir().unwrap();
        let owned_path = dir.path().join("proj").join("owned");
        let orphan = dir.path().join("proj").join("orphan");
        fs::create_dir_all(&owned_path).unwrap();
        fs::create_dir_all(&orphan).unwrap();
        fs::write(dir.path().join("proj").join("file"), "").unwrap();
        let owned = HashSet::from([owned_path.to_string_lossy().to_string()]);

        assert_eq!(orphaned_worktrees(dir.path(), &owned), vec![orphan]);
    }

    #[test]
    fn human_bytes_picks_a_unit() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.5 K");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.0 G");
    }
}
