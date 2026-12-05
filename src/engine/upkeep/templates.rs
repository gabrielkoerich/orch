//! Old build output in the git-cow project templates, in the way `cargo sweep --time` works

use std::collections::BTreeMap;
use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::{Configured, Entry, Kind, Outcome, Settings, days_ago, discard, log_unconfigured, usage};

// Cargo writes this file in its target folder, so the walk sweeps build output only
const CACHE_TAG: &str = "CACHEDIR.TAG";
// Each child of these folders is one build unit, which Cargo builds again when it is gone
const UNIT_DIRS: [&str; 5] = ["deps", "build", ".fingerprint", "incremental", "examples"];

// git-cow keeps `.<name>.lock` and `.<name>.warmed` next to each template
fn beside(template: &Path, ext: &str) -> PathBuf {
    let name = template.file_name().unwrap_or_default().to_string_lossy();
    template.with_file_name(format!(".{name}.{ext}"))
}

/// The lock git-cow holds while it clones or warms the template. None while it is held
pub(super) fn try_lock(template: &Path) -> io::Result<Option<File>> {
    let file = File::options().write(true).open(beside(template, "lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

// The templates git-cow made, with the lock file beside them
fn templates(root: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = rd
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .filter(|p| {
            !p.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .starts_with('.')
                && beside(p, "lock").is_file()
        })
        .collect();
    out.sort();
    out
}

pub(super) fn plan(
    root: &Path,
    configured: Option<&Configured>,
    settings: Settings,
    now: SystemTime,
) -> Vec<Entry> {
    let mut out = Vec::new();
    for template in templates(root) {
        let name = template.file_name().unwrap_or_default().to_string_lossy();
        if configured.is_some_and(|c| !c.names.contains(name.as_ref())) {
            log_unconfigured(&template, "template");
            let (bytes, _) = usage(&template);
            let last = [&template, &beside(&template, "warmed"), &beside(&template, "lock")]
                .iter()
                .filter_map(|p| fs::metadata(p).and_then(|m| m.modified()).ok())
                .max()
                .unwrap_or(SystemTime::UNIX_EPOCH);
            if last < days_ago(now, settings.unconfigured_days) {
                out.push(Entry {
                    kind: Kind::UnconfiguredTemplate,
                    path: template.clone(),
                    scope: template.clone(),
                    bytes,
                });
            }
            continue;
        }
        let cutoff = days_ago(now, settings.template_artifact_days);
        let mut stale = Vec::new();
        let total = walk(&template, &template, false, cutoff, &mut stale);
        let freed: u64 = stale.iter().map(|e| e.bytes).sum();
        out.extend(stale);
        let left = total.saturating_sub(freed);
        if left > settings.template_max_bytes {
            out.push(Entry {
                kind: Kind::TemplateRebuild,
                path: template.clone(),
                scope: template.clone(),
                bytes: left,
            });
        }
    }
    out
}

// Bytes under `dir`, with each unit no build used since `cutoff` added to `stale`
fn walk(
    template: &Path,
    dir: &Path,
    in_cache: bool,
    cutoff: SystemTime,
    stale: &mut Vec<Entry>,
) -> u64 {
    let Ok(rd) = fs::read_dir(dir) else {
        return 0;
    };
    let in_cache = in_cache || dir.join(CACHE_TAG).is_file();
    let units = in_cache
        && dir
            .file_name()
            .is_some_and(|n| UNIT_DIRS.iter().any(|u| n == *u));
    let mut total = 0;
    for child in rd.filter_map(Result::ok) {
        let path = child.path();
        let Ok(ft) = child.file_type() else {
            continue;
        };
        if path == template.join(".git") {
            continue;
        }
        if units {
            let (bytes, used) = usage(&path);
            total += bytes;
            if used < cutoff {
                stale.push(Entry {
                    kind: Kind::TemplateArtifact,
                    path,
                    scope: template.to_path_buf(),
                    bytes,
                });
            }
        } else if ft.is_dir() {
            total += walk(template, &path, in_cache, cutoff, stale);
        } else {
            total += usage(&path).0;
        }
    }
    total
}

pub(super) fn execute(entries: &[Entry], settings: Settings, now: SystemTime) -> Outcome {
    let mut out = Outcome::default();
    let mut by_template: BTreeMap<&Path, Vec<&Entry>> = BTreeMap::new();
    for e in entries {
        if matches!(
            e.kind,
            Kind::TemplateArtifact | Kind::TemplateRebuild | Kind::UnconfiguredTemplate
        ) {
            by_template.entry(e.scope.as_path()).or_default().push(e);
        }
    }
    let cutoff = days_ago(now, settings.template_artifact_days);
    for (template, list) in by_template {
        sweep(template, &list, cutoff, &mut out);
        for e in list
            .iter()
            .filter(|e| e.kind != Kind::TemplateArtifact)
        {
            if remove_template(template) {
                out.removed += 1;
                out.bytes += e.bytes;
            } else {
                out.skipped += 1;
            }
        }
    }
    out
}

// The units go under the template lock, so no clone or warm-up runs while they move
fn sweep(template: &Path, list: &[&Entry], cutoff: SystemTime, out: &mut Outcome) {
    let units: Vec<&&Entry> = list
        .iter()
        .filter(|e| e.kind == Kind::TemplateArtifact)
        .collect();
    if units.is_empty() {
        return;
    }
    let lock = match try_lock(template) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            tracing::debug!(template = %template.display(), "template in use, cleanup waits");
            out.skipped += units.len();
            return;
        }
        Err(e) => {
            tracing::warn!(template = %template.display(), err = %e, "cannot lock the template");
            out.skipped += units.len();
            return;
        }
    };
    for e in units {
        // A warm-up since the plan put fresh output at this path
        if usage(&e.path).1 >= cutoff {
            out.skipped += 1;
            continue;
        }
        match discard(&e.path) {
            Ok(()) => {
                out.removed += 1;
                out.bytes += e.bytes;
            }
            Err(err) => {
                tracing::warn!(path = %e.path.display(), %err, "could not remove template build output");
                out.skipped += 1;
            }
        }
    }
    drop(lock);
}

// git-cow makes a removed template again from the default branch on the next task
fn remove_template(template: &Path) -> bool {
    match try_lock(template) {
        Ok(Some(lock)) => drop(lock),
        Ok(None) => {
            tracing::debug!(template = %template.display(), "template in use, removal waits");
            return false;
        }
        Err(e) => {
            tracing::warn!(template = %template.display(), err = %e, "cannot lock the template");
            return false;
        }
    }
    let repo = git_cow::git(template, &["rev-parse", "--git-common-dir"])
        .ok()
        .map(|p| template.join(p.trim()))
        .filter(|p| p.exists());
    let res = match repo {
        Some(repo) => git_cow::remove_template(&repo, template),
        // The repo is gone, so no registration is left to remove
        None => discard(template).and_then(|()| {
            for ext in ["warmed", "lock"] {
                let _ = fs::remove_file(beside(template, ext));
            }
            Ok(())
        }),
    };
    match res {
        Ok(()) => {
            tracing::info!(template = %template.display(), "template removed");
            true
        }
        Err(e) => {
            tracing::warn!(template = %template.display(), err = %e, "could not remove the template");
            false
        }
    }
}
