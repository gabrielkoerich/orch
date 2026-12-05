//! Artifact folders under `state/<owner>/<repo>/tasks/<key>/` of tasks done long ago, or gone

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::store::upkeep::TaskAge;

use super::{Configured, Entry, Kind, Settings, days_ago, log_unconfigured, usage};

// `orch task` reads these from the newest attempt of a done task
const KEEP: [&str; 2] = ["result.json", "exit.txt"];

fn dirs(path: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(path) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = rd
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    out.sort();
    out
}

fn name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

pub(super) fn plan(
    state: &Path,
    tasks: &[TaskAge],
    configured: Option<&Configured>,
    settings: Settings,
    now: SystemTime,
) -> Vec<Entry> {
    let by_key: HashMap<(&str, &str), &TaskAge> = tasks
        .iter()
        .map(|t| ((t.repo.as_str(), t.key.as_str()), t))
        .collect();
    let cutoff = days_ago(now, settings.task_artifact_days);
    let mut out = Vec::new();
    for owner in dirs(state) {
        for repo_dir in dirs(&owner) {
            let tasks_dir = repo_dir.join("tasks");
            if !tasks_dir.is_dir() {
                continue;
            }
            let repo = format!("{}/{}", name(&owner), name(&repo_dir));
            if configured.is_some_and(|c| !c.repos.contains(&repo)) {
                log_unconfigured(&repo_dir, "task artifacts");
            }
            for task_dir in dirs(&tasks_dir) {
                let key = name(&task_dir);
                let base = key.strip_suffix("-review").unwrap_or(&key);
                match by_key.get(&(repo.as_str(), base)) {
                    Some(t) if t.status == "done" => {
                        if t.done_at.is_some_and(|at| SystemTime::from(at) < cutoff) {
                            trim(&task_dir, &mut out);
                        }
                    }
                    // Blocked, waiting and running tasks keep everything
                    Some(_) => {}
                    // An empty store says nothing about which tasks exist
                    None if by_key.is_empty() => {}
                    None => {
                        let (bytes, used) = usage(&task_dir);
                        if used < cutoff {
                            out.push(Entry {
                                kind: Kind::MissingTask,
                                path: task_dir.clone(),
                                scope: task_dir,
                                bytes,
                            });
                        }
                    }
                }
            }
        }
    }
    out
}

// Everything in the task folder except the result and exit code of the newest attempt
fn trim(task_dir: &Path, out: &mut Vec<Entry>) {
    let attempts = task_dir.join("attempts");
    let newest = dirs(&attempts)
        .into_iter()
        .filter_map(|p| name(&p).parse::<u32>().ok().map(|n| (n, p)))
        .max_by_key(|(n, _)| *n)
        .map(|(_, p)| p);
    let mut push = |path: PathBuf| {
        let (bytes, _) = usage(&path);
        out.push(Entry {
            kind: Kind::TaskArtifact,
            path,
            scope: task_dir.to_path_buf(),
            bytes,
        });
    };
    let Ok(rd) = fs::read_dir(task_dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = rd.filter_map(Result::ok).map(|e| e.path()).collect();
    children.sort();
    for child in children {
        if child != attempts || newest.is_none() {
            push(child);
            continue;
        }
        for attempt in dirs(&attempts) {
            if Some(&attempt) != newest.as_ref() {
                push(attempt);
                continue;
            }
            let Ok(files) = fs::read_dir(&attempt) else {
                continue;
            };
            let mut files: Vec<PathBuf> = files.filter_map(Result::ok).map(|e| e.path()).collect();
            files.sort();
            for f in files {
                if !KEEP.iter().any(|k| name(&f) == *k) {
                    push(f);
                }
            }
        }
    }
}
