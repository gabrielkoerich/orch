//! Copy-on-write task worktrees cloned from a per-project template by the git-cow crate, see docs/content/docs/cow-worktrees.md

use crate::cli::parse_github_slug;
use crate::engine::git::worktree;
use crate::sys::home;
use std::path::{Path, PathBuf};
use std::{env, fs, io};

use git_cow::cleanup::{self, Action, Done, Options};
use tokio::task;

fn template_dir(project: &str) -> anyhow::Result<PathBuf> {
    Ok(home::state_dir()?.join("templates").join(project))
}

// Called after a task PR merges and before its worktree is removed.
// Only a bare clone has a template, a project with a checkout is not warmed
pub async fn warm_from_merged(repo_root: &Path, project: &str, wt_dir: &Path) {
    let (repo, wt) = (repo_root.to_path_buf(), wt_dir.to_path_buf());
    let Ok(template) = template_dir(project) else {
        return;
    };
    let res = task::spawn_blocking(move || {
        let bare =
            git_cow::git(&repo, &["rev-parse", "--is-bare-repository"]).is_ok_and(|v| v == "true");
        let wt_parent = wt.parent().unwrap_or(&wt);
        let templates = template.parent().unwrap_or(&template);
        if !bare || !template.join(".git").exists() || !git_cow::can_clone(templates, wt_parent) {
            return Ok(());
        }
        git_cow::warm(&wt, &template)
    })
    .await;
    if let Ok(Err(e)) = res {
        tracing::debug!(error = %e, "template warm-up from merged task failed");
    }
}

// The step after a merge: git-cow removes the worktree and its local branch when the work is in
// `base`, merged or squash-merged. False when the worktree stays, so the caller removes it
pub async fn remove_landed(repo_root: &Path, wt_dir: &Path, base: Option<&str>) -> bool {
    let (repo, wt) = (repo_root.to_path_buf(), wt_dir.to_path_buf());
    let opts = Options {
        base: base.map(String::from),
        ..Options::default()
    };
    let res = task::spawn_blocking(move || {
        let plan = cleanup::plan_worktree(&repo, &wt, &opts)?;
        for item in plan.items() {
            if let Action::Keep(why) = item.action() {
                tracing::debug!(worktree = %wt.display(), state = item.state().label(), %why, "git-cow keeps the worktree");
            }
        }
        let mut removed = false;
        for done in cleanup::execute(&plan) {
            match done {
                Done::Removed(path) => {
                    removed = true;
                    tracing::info!(worktree = %path.display(), "landed worktree removed");
                }
                Done::Deleted { branch, backup, .. } => {
                    tracing::info!(%branch, %backup, "landed local branch deleted");
                }
                Done::Failed { what, why } => {
                    tracing::warn!(%what, %why, "git-cow cleanup left an item");
                }
                _ => {}
            }
        }
        anyhow::Ok(removed)
    })
    .await;
    match res {
        Ok(Ok(removed)) => removed,
        Ok(Err(e)) => {
            tracing::debug!(error = %e, "git-cow cleanup plan failed");
            false
        }
        Err(e) => {
            tracing::warn!(error = %e, "git-cow cleanup task failed");
            false
        }
    }
}

// Create `wt_dir` as a worktree of `branch`, an existing local branch. A project with a checkout
// is cloned from it, a bare clone from its template checked out at `start`. False when the caller
// falls back to `git worktree add`, an error when the path is refused and nothing may run there
pub async fn create_worktree(
    main_dir: &Path,
    project: &str,
    wt_dir: &Path,
    branch: &str,
    start: &str,
) -> anyhow::Result<bool> {
    if env::var("ORCH_COW_WORKTREES").is_ok_and(|v| v == "0") {
        tracing::debug!("copy-on-write worktrees disabled by ORCH_COW_WORKTREES=0");
        return Ok(false);
    }
    let template = template_dir(project)?;
    let (repo, wt, branch, start) = (
        main_dir.to_path_buf(),
        wt_dir.to_path_buf(),
        branch.to_string(),
        start.to_string(),
    );
    task::spawn_blocking(move || {
        if is_bare(&repo) {
            return match git_cow::add(&repo, &template, &start, &wt, None, Some(&branch)) {
                Ok(()) => Ok(true),
                Err(e) => {
                    tracing::debug!(error = %e, "template clone failed, using git worktree add");
                    Ok(false)
                }
            };
        }
        match clone_checkout(&repo, &wt, &branch) {
            Ok(()) => Ok(true),
            Err(e) if git_cow::is_refused(&e) => Err(e.into()),
            Err(e) if git_cow::is_unsupported(&e) => {
                tracing::debug!(error = %e, "checkout cannot be cloned, using git worktree add");
                Ok(false)
            }
            Err(e) => {
                tracing::warn!(error = %e, "checkout clone failed, using git worktree add");
                Ok(false)
            }
        }
    })
    .await?
}

fn is_bare(repo: &Path) -> bool {
    git_cow::git(repo, &["rev-parse", "--is-bare-repository"]).is_ok_and(|v| v == "true")
}

// An empty share list keeps every hidden directory out, so local tool and agent settings never
// reach the agent. git-cow makes a detached worktree, so the task branch is checked out after
fn clone_checkout(repo: &Path, wt: &Path, branch: &str) -> io::Result<()> {
    let opts = git_cow::Options {
        share: Vec::new(),
        ..git_cow::Options::default()
    };
    git_cow::add_from_checkout(repo, wt, &format!("refs/heads/{branch}"), &opts)?;
    let res = git_cow::git(wt, &["checkout", "-q", branch]).and_then(|_| drop_hidden_in_shared(wt));
    if res.is_err() {
        let _ = git_cow::git(
            repo,
            &["worktree", "remove", "--force", &wt.to_string_lossy()],
        );
        let _ = fs::remove_dir_all(wt);
    }
    res
}

// git-cow shares whole a directory git reports ignored because each file in it is, hidden
// entries included. A directory an ignore rule names is build output and stays whole
fn drop_hidden_in_shared(wt: &Path) -> io::Result<()> {
    let out = git_cow::git(
        wt,
        &[
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ],
    )?;
    for dir in out.lines().filter_map(|l| l.strip_suffix('/')) {
        if dir.split('/').any(|c| c.starts_with('.'))
            || git_cow::git(wt, &["check-ignore", "-q", dir]).is_ok()
        {
            continue;
        }
        remove_hidden(&wt.join(dir))?;
    }
    Ok(())
}

fn remove_hidden(dir: &Path) -> io::Result<()> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries {
        let entry = entry?;
        let kind = entry.file_type()?;
        if entry.file_name().to_string_lossy().starts_with('.') {
            if kind.is_dir() {
                fs::remove_dir_all(entry.path())?;
            } else {
                fs::remove_file(entry.path())?;
            }
        } else if kind.is_dir() {
            remove_hidden(&entry.path())?;
        }
    }
    Ok(())
}

enum Owner {
    Repo(PathBuf),
    // The worktree entry the template's `.git` names was pruned, so no repository owns it
    Pruned,
}

// The template was made from whichever clone of the project orch used then, which may not be the
// configured checkout. `git worktree remove` only works in the repository that registered it
fn template_owner(repo: &Path, template: &Path) -> Owner {
    let dot = template.join(".git");
    if !dot.is_file() {
        return Owner::Repo(repo.to_path_buf());
    }
    let common = |dir: &Path| {
        git_cow::git(
            dir,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .ok()
        .and_then(|p| fs::canonicalize(p).ok())
    };
    let Some(gitdir) = fs::read_to_string(&dot).ok().and_then(|s| {
        s.trim()
            .strip_prefix("gitdir:")
            .map(|g| template.join(g.trim()))
    }) else {
        return Owner::Repo(repo.to_path_buf());
    };
    if !gitdir.exists() {
        return Owner::Pruned;
    }
    match common(template) {
        Some(owner) if common(repo).as_ref() != Some(&owner) => Owner::Repo(owner),
        _ => Owner::Repo(repo.to_path_buf()),
    }
}

// Two clones of one repository share their origin, another repository with the same folder name
// does not
fn same_repository(a: &Path, b: &Path) -> bool {
    let origin = |dir: &Path| {
        let url = git_cow::git(dir, &["remote", "get-url", "origin"]).ok()?;
        Some(match parse_github_slug(&url) {
            Some((owner, name)) => format!("{owner}/{name}").to_lowercase(),
            None => url
                .trim_end_matches('/')
                .trim_end_matches(".git")
                .to_string(),
        })
    };
    matches!((origin(a), origin(b)), (Some(x), Some(y)) if x == y)
}

// Only a template git-cow made has its lock beside it, anything else is left alone as git-cow does
fn remove_pruned_template(template: &Path) -> io::Result<()> {
    let name = template.file_name().unwrap_or_default().to_string_lossy();
    let beside = |ext: &str| template.with_file_name(format!(".{name}.{ext}"));
    if !beside("lock").exists() {
        return Err(io::Error::other(format!(
            "{} names a pruned worktree and git-cow did not make it",
            template.display()
        )));
    }
    fs::remove_dir_all(template)?;
    for dir in ["warm", "trash"] {
        if beside(dir).is_dir() {
            fs::remove_dir_all(beside(dir))?;
        }
    }
    for ext in ["warmed", "lock"] {
        match fs::remove_file(beside(ext)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

// A project with a checkout keeps no template, so one left by an older orch is removed. Runs at
// startup, before any task can clone, and does nothing once the template is gone
pub async fn remove_checkout_template(repo_root: &Path, project: &str) {
    remove_own_template(repo_root, project, false).await;
}

// Older orch versions keyed templates by the project folder name, which projects with the same
// folder name share. This project's template there is removed, a bare clone makes a new one
pub async fn remove_legacy_template(repo_root: &Path, legacy: &str, project: &str) {
    if legacy != project {
        remove_own_template(repo_root, legacy, true).await;
    }
}

async fn remove_own_template(repo_root: &Path, project: &str, bare_too: bool) {
    let Ok(template) = template_dir(project) else {
        return;
    };
    if fs::symlink_metadata(&template).is_err() {
        return;
    }
    let other = worktree::belongs_to_other_repo(&template, repo_root).await;
    let theirs = worktree::worktree_common_dir(&template).await;
    let repo = repo_root.to_path_buf();
    let res = task::spawn_blocking(move || {
        if !bare_too && is_bare(&repo) {
            return Ok(None);
        }
        if other && theirs.is_some_and(|t| t.exists() && !same_repository(&repo, &t)) {
            tracing::debug!(template = %template.display(), repo = %repo.display(), "template of another repository, leaving it");
            return Ok(None);
        }
        match template_owner(&repo, &template) {
            Owner::Repo(owner) => git_cow::remove_template(&owner, &template)?,
            Owner::Pruned => remove_pruned_template(&template)?,
        }
        io::Result::Ok(Some(template))
    })
    .await;
    match res {
        Ok(Ok(Some(path))) => {
            tracing::info!(template = %path.display(), "removed a template orch no longer uses");
        }
        Ok(Ok(None)) => {}
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "could not remove a template orch no longer uses");
        }
        Err(e) => tracing::warn!(error = %e, "template removal task failed"),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::process::Command;

    use super::*;

    fn sh(dir: &Path, args: &[&str]) {
        let mut cmd = Command::new("git");
        cmd.current_dir(dir);
        // Global commit.gpgsign calls the operator's signer (1Password)
        if args.first() == Some(&"commit") {
            cmd.args(["-c", "commit.gpgsign=false"]);
        }
        let st = cmd.args(args).status().unwrap();
        assert!(st.success(), "git {args:?}");
    }

    // CI jobs on a clone-capable volume set this so a failed probe fails the test
    fn expect_clone() -> bool {
        env::var("ORCH_COW_EXPECT_CLONE").is_ok_and(|v| v == "1")
    }

    fn repo_with_origin() -> (tempfile::TempDir, tempfile::TempDir, tempfile::TempDir) {
        let remote = tempfile::tempdir().unwrap();
        sh(remote.path(), &["init", "--bare", "-b", "main"]);
        let project = tempfile::tempdir().unwrap();
        sh(
            project.path(),
            &["clone", remote.path().to_str().unwrap(), "."],
        );
        sh(project.path(), &["config", "user.email", "t@t.com"]);
        sh(project.path(), &["config", "user.name", "T"]);
        fs::write(project.path().join("a.txt"), "a\n").unwrap();
        fs::write(project.path().join("d.txt"), "d\n").unwrap();
        sh(project.path(), &["add", "."]);
        sh(project.path(), &["commit", "-m", "init"]);
        sh(project.path(), &["push", "origin", "HEAD:main"]);
        sh(project.path(), &["fetch", "origin"]);
        let home = tempfile::tempdir().unwrap();
        (remote, project, home)
    }

    fn git_out(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    // Whether the checkout in `project` clones into the parent of `wt_dir`
    fn checkout_clones(project: &Path, wt_dir: &Path) -> bool {
        fs::create_dir_all(wt_dir.parent().unwrap()).unwrap();
        let supported = git_cow::can_clone(&project.join(".git"), wt_dir.parent().unwrap());
        if expect_clone() {
            assert!(
                supported,
                "ORCH_COW_EXPECT_CLONE is set but the volume cannot clone"
            );
        }
        supported
    }

    fn assert_on_branch(wt: &Path, branch: &str) {
        assert_eq!(git_out(wt, &["symbolic-ref", "--short", "HEAD"]), branch);
        assert!(
            git_out(wt, &["status", "--porcelain"]).is_empty(),
            "clone must have a clean index"
        );
    }

    #[tokio::test]
    #[serial_test::serial(orch_home)]
    async fn checkout_clone_is_on_the_task_branch_with_no_template() {
        let (_remote, project, home) = repo_with_origin();
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::set_var("ORCH_HOME", home.path()) };
        let wt_dir = home.path().join("worktrees/p/task-1");
        sh(project.path(), &["branch", "task-1", "origin/main"]);

        // Volumes without clone support (ext4, HFS+) fall back to git worktree add
        let supported = checkout_clones(project.path(), &wt_dir);
        let cloned = create_worktree(project.path(), "p", &wt_dir, "task-1", "origin/main")
            .await
            .unwrap();
        assert_eq!(cloned, supported);
        if supported {
            assert_eq!(fs::read_to_string(wt_dir.join("a.txt")).unwrap(), "a\n");
            assert_on_branch(&wt_dir, "task-1");
            assert!(super::super::worktree::validate_worktree_gitdir(&wt_dir).await);
        } else {
            assert!(!wt_dir.exists(), "failed clone must leave no directory");
        }
        assert!(
            !home.path().join("state/templates").exists(),
            "a project with a checkout gets no template"
        );
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::remove_var("ORCH_HOME") };
    }

    #[tokio::test]
    #[serial_test::serial(orch_home)]
    async fn checkout_clone_gets_the_files_of_the_task_branch() {
        let (_remote, project, home) = repo_with_origin();
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::set_var("ORCH_HOME", home.path()) };
        let wt_dir = home.path().join("worktrees/p/task-3");

        // Task branch: a.txt changed, b.txt added, d.txt deleted
        sh(
            project.path(),
            &["checkout", "-q", "-b", "task-3", "origin/main"],
        );
        fs::write(project.path().join("a.txt"), "changed\n").unwrap();
        fs::write(project.path().join("b.txt"), "b\n").unwrap();
        fs::remove_file(project.path().join("d.txt")).unwrap();
        sh(project.path(), &["add", "-A"]);
        sh(project.path(), &["commit", "-m", "task"]);
        sh(project.path(), &["checkout", "-q", "main"]);

        if checkout_clones(project.path(), &wt_dir) {
            assert!(
                create_worktree(project.path(), "p", &wt_dir, "task-3", "origin/main")
                    .await
                    .unwrap()
            );
            assert_eq!(
                fs::read_to_string(wt_dir.join("a.txt")).unwrap(),
                "changed\n"
            );
            assert_eq!(fs::read_to_string(wt_dir.join("b.txt")).unwrap(), "b\n");
            assert!(!wt_dir.join("d.txt").exists());
            assert_on_branch(&wt_dir, "task-3");
        }
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::remove_var("ORCH_HOME") };
    }

    #[tokio::test]
    #[serial_test::serial(orch_home)]
    async fn checkout_clone_shares_ignored_dirs_and_nothing_else() {
        let (_remote, project, home) = repo_with_origin();
        let root = project.path();
        fs::write(
            root.join(".gitignore"),
            "out/\n.env\n.local/\nnode/\n*.log\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("pkg")).unwrap();
        fs::write(root.join("pkg/keep.txt"), "k\n").unwrap();
        sh(root, &["add", "."]);
        sh(root, &["commit", "-m", "ignore"]);
        sh(root, &["push", "origin", "HEAD:main"]);
        sh(root, &["fetch", "origin"]);
        // Build output, at the top and nested
        fs::create_dir_all(root.join("out/sub")).unwrap();
        fs::write(root.join("out/sub/dep.bin"), "dep\n").unwrap();
        fs::create_dir_all(root.join("pkg/node")).unwrap();
        fs::write(root.join("pkg/node/dep.bin"), "nested\n").unwrap();
        // Hidden ignored dirs, at the top and inside a tracked dir
        fs::create_dir_all(root.join(".local")).unwrap();
        fs::write(root.join(".local/settings"), "x\n").unwrap();
        fs::create_dir_all(root.join("pkg/.hidden/node")).unwrap();
        fs::write(root.join("pkg/.hidden/node/x"), "x\n").unwrap();
        // A dir git reports ignored because each file in it is, with a hidden dir inside
        fs::create_dir_all(root.join("logs/.private")).unwrap();
        fs::write(root.join("logs/run.log"), "log\n").unwrap();
        fs::write(root.join("logs/.private/key.log"), "key\n").unwrap();
        // Not on the branch: an edit, an untracked file and loose ignored files
        fs::write(root.join("a.txt"), "edited\n").unwrap();
        fs::write(root.join("untracked.txt"), "u\n").unwrap();
        fs::write(root.join(".env"), "local\n").unwrap();
        fs::write(root.join("loose.log"), "l\n").unwrap();

        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::set_var("ORCH_HOME", home.path()) };
        let wt = home.path().join("worktrees/p/task-4");
        sh(root, &["branch", "task-4", "origin/main"]);

        if checkout_clones(root, &wt) {
            assert!(
                create_worktree(root, "p", &wt, "task-4", "origin/main")
                    .await
                    .unwrap()
            );
            assert_eq!(
                fs::read_to_string(wt.join("out/sub/dep.bin")).unwrap(),
                "dep\n"
            );
            assert_eq!(
                fs::read_to_string(wt.join("pkg/node/dep.bin")).unwrap(),
                "nested\n"
            );
            assert_eq!(
                fs::read_to_string(wt.join("logs/run.log")).unwrap(),
                "log\n"
            );
            assert_eq!(fs::read_to_string(wt.join("a.txt")).unwrap(), "a\n");
            assert!(!wt.join("untracked.txt").exists(), "untracked file copied");
            assert!(!wt.join(".env").exists(), "loose ignored file copied");
            assert!(!wt.join("loose.log").exists(), "loose ignored file copied");
            assert!(!wt.join(".local").exists(), "hidden dir copied");
            assert!(!wt.join("pkg/.hidden").exists(), "nested hidden dir copied");
            assert!(
                !wt.join("logs/.private").exists(),
                "hidden dir inside an ignored dir copied"
            );
            assert_on_branch(&wt, "task-4");
            assert!(!home.path().join("state/templates").exists());
            // The checkout keeps its own files
            assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "edited\n");
            assert!(root.join("logs/.private/key.log").exists());
        }
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::remove_var("ORCH_HOME") };
    }

    #[tokio::test]
    #[serial_test::serial(orch_home)]
    async fn checkout_clone_keeps_hidden_entries_of_a_dir_an_ignore_rule_names() {
        let (_remote, project, home) = repo_with_origin();
        let root = project.path();
        fs::write(root.join(".gitignore"), "target/\n").unwrap();
        sh(root, &["add", "."]);
        sh(root, &["commit", "-m", "ignore"]);
        sh(root, &["push", "origin", "HEAD:main"]);
        sh(root, &["fetch", "origin"]);
        // Build tools keep state in hidden entries of their output, such as cargo's .fingerprint
        fs::create_dir_all(root.join("target/debug/.fingerprint")).unwrap();
        fs::write(root.join("target/debug/.fingerprint/f"), "f\n").unwrap();

        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::set_var("ORCH_HOME", home.path()) };
        let wt = home.path().join("worktrees/p/task-10");
        sh(root, &["branch", "task-10", "origin/main"]);
        if checkout_clones(root, &wt) {
            assert!(
                create_worktree(root, "p", &wt, "task-10", "origin/main")
                    .await
                    .unwrap()
            );
            assert!(wt.join("target/debug/.fingerprint/f").exists());
        }
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::remove_var("ORCH_HOME") };
    }

    #[tokio::test]
    #[serial_test::serial(orch_home)]
    async fn checkout_clone_without_ignored_dirs_writes_no_template_when_done() {
        let (_remote, project, home) = repo_with_origin();
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::set_var("ORCH_HOME", home.path()) };
        let wt = home.path().join("worktrees/p/task-11");
        sh(project.path(), &["branch", "task-11", "origin/main"]);
        if checkout_clones(project.path(), &wt) {
            assert!(
                create_worktree(project.path(), "p", &wt, "task-11", "origin/main")
                    .await
                    .unwrap()
            );
            assert_on_branch(&wt, "task-11");
            fs::create_dir_all(wt.join("out")).unwrap();
            fs::write(wt.join("out/dep.bin"), "dep\n").unwrap();
            warm_from_merged(project.path(), "p", &wt).await;
            assert!(!home.path().join("state/templates").exists());
        }
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::remove_var("ORCH_HOME") };
    }

    #[tokio::test]
    #[serial_test::serial(orch_home)]
    async fn startup_removes_the_template_of_a_checkout_and_keeps_a_bare_one() {
        let (remote, project, home) = repo_with_origin();
        let bare = home.path().join("bare.git");
        sh(
            home.path(),
            &[
                "clone",
                "--bare",
                remote.path().to_str().unwrap(),
                "bare.git",
            ],
        );
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::set_var("ORCH_HOME", home.path()) };
        let templates = home.path().join("state/templates");
        fs::create_dir_all(&templates).unwrap();
        let wt_p = home.path().join("worktrees/p/old-p");
        let wt_b = home.path().join("worktrees/pb/old-b");
        fs::create_dir_all(wt_p.parent().unwrap()).unwrap();
        if git_cow::can_clone(&templates, wt_p.parent().unwrap()) {
            // The templates an older orch made for both kinds of project
            let (p, pb) = (templates.join("p"), templates.join("pb"));
            git_cow::add(
                project.path(),
                &p,
                "origin/main",
                &wt_p,
                Some("old-p"),
                None,
            )
            .unwrap();
            git_cow::add(&bare, &pb, "main", &wt_b, Some("old-b"), None).unwrap();
            assert!(p.join("a.txt").exists());

            remove_checkout_template(project.path(), "p").await;
            remove_checkout_template(&bare, "pb").await;
            assert!(!p.exists());
            assert!(pb.join("a.txt").exists());
            assert!(
                !git_out(project.path(), &["worktree", "list"]).contains("templates"),
                "the template's worktree entry must go too"
            );
            // A second start finds nothing to remove, and task worktrees stay
            remove_checkout_template(project.path(), "p").await;
            assert!(wt_p.join("a.txt").exists());
        }
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::remove_var("ORCH_HOME") };
    }

    /// Two projects with the same folder name share the legacy template path. The startup of one
    /// never removes the template of the other, and removes its own (#4349)
    #[tokio::test]
    #[serial_test::serial(orch_home)]
    async fn startup_removes_no_template_of_a_project_with_the_same_folder_name() {
        let (_remote_a, project_a, home) = repo_with_origin();
        let (remote_b, _project_b, _home_b) = repo_with_origin();
        let bare_b = home.path().join("bare.git");
        sh(
            home.path(),
            &[
                "clone",
                "--bare",
                remote_b.path().to_str().unwrap(),
                "bare.git",
            ],
        );
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::set_var("ORCH_HOME", home.path()) };
        let templates = home.path().join("state/templates");
        fs::create_dir_all(&templates).unwrap();
        let wt_b = home.path().join("worktrees/app/old-b");
        fs::create_dir_all(wt_b.parent().unwrap()).unwrap();
        if git_cow::can_clone(&templates, wt_b.parent().unwrap()) {
            let shared = templates.join("app");
            git_cow::add(&bare_b, &shared, "main", &wt_b, Some("old-b"), None).unwrap();

            remove_checkout_template(project_a.path(), "app").await;
            remove_legacy_template(project_a.path(), "app", "owner-a.app").await;
            assert!(shared.join("a.txt").exists(), "B's template stays");
            assert!(git_out(&bare_b, &["worktree", "list"]).contains("templates"));

            remove_legacy_template(&bare_b, "app", "owner-b.app").await;
            assert!(!shared.exists(), "B's own legacy template goes");
            assert!(wt_b.join("a.txt").exists(), "B's task worktree stays");
        }
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::remove_var("ORCH_HOME") };
    }

    #[tokio::test]
    #[serial_test::serial(orch_home)]
    async fn startup_removes_a_checkout_template_registered_in_another_clone() {
        let (remote, project, home) = repo_with_origin();
        let other = home.path().join("other");
        sh(
            home.path(),
            &["clone", remote.path().to_str().unwrap(), "other"],
        );
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::set_var("ORCH_HOME", home.path()) };
        let templates = home.path().join("state/templates");
        fs::create_dir_all(&templates).unwrap();
        let wt = home.path().join("worktrees/p/old");
        fs::create_dir_all(wt.parent().unwrap()).unwrap();
        if git_cow::can_clone(&templates, wt.parent().unwrap()) {
            // The template an older orch made from a second clone of the project
            let p = templates.join("p");
            git_cow::add(&other, &p, "origin/main", &wt, Some("old"), None).unwrap();
            assert!(git_out(&other, &["worktree", "list"]).contains("templates"));

            remove_checkout_template(project.path(), "p").await;
            assert!(!p.exists());
            assert!(
                !git_out(&other, &["worktree", "list"]).contains("templates"),
                "the other clone's worktree entry must go too"
            );
            assert!(wt.join("a.txt").exists());
        }
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::remove_var("ORCH_HOME") };
    }

    #[tokio::test]
    #[serial_test::serial(orch_home)]
    async fn startup_removes_a_checkout_template_whose_worktree_entry_was_pruned() {
        let (remote, project, home) = repo_with_origin();
        let other = home.path().join("other");
        sh(
            home.path(),
            &["clone", remote.path().to_str().unwrap(), "other"],
        );
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::set_var("ORCH_HOME", home.path()) };
        let templates = home.path().join("state/templates");
        fs::create_dir_all(&templates).unwrap();
        let wt = home.path().join("worktrees/p/old");
        fs::create_dir_all(wt.parent().unwrap()).unwrap();
        if git_cow::can_clone(&templates, wt.parent().unwrap()) {
            let p = templates.join("p");
            git_cow::add(&other, &p, "origin/main", &wt, Some("old"), None).unwrap();
            fs::remove_dir_all(other.join(".git/worktrees/p")).unwrap();

            remove_checkout_template(project.path(), "p").await;
            assert!(!p.exists());
            assert!(!templates.join(".p.lock").exists());
        }
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::remove_var("ORCH_HOME") };
    }

    #[test]
    fn a_pruned_template_git_cow_did_not_make_stays() {
        let dir = tempfile::tempdir().unwrap();
        let t = dir.path().join("p");
        fs::create_dir_all(&t).unwrap();
        fs::write(t.join(".git"), "gitdir: /nonexistent/.git/worktrees/p\n").unwrap();
        assert!(matches!(template_owner(dir.path(), &t), Owner::Pruned));
        assert!(remove_pruned_template(&t).is_err());
        assert!(t.join(".git").exists());
    }

    #[tokio::test]
    #[serial_test::serial(orch_home)]
    async fn merged_task_ignored_dirs_reach_template_of_bare_project() {
        let (remote, project, home) = repo_with_origin();
        fs::write(project.path().join(".gitignore"), "out/\n").unwrap();
        sh(project.path(), &["add", "."]);
        sh(project.path(), &["commit", "-m", "ignore"]);
        sh(project.path(), &["push", "origin", "HEAD:main"]);
        let bare = home.path().join("bare.git");
        sh(
            home.path(),
            &[
                "clone",
                "--bare",
                remote.path().to_str().unwrap(),
                "bare.git",
            ],
        );
        sh(&bare, &["branch", "task-6", "main"]);

        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::set_var("ORCH_HOME", home.path()) };
        let templates = home.path().join("state/templates");
        fs::create_dir_all(&templates).unwrap();
        let wt_dir = home.path().join("worktrees/pb/task-6");
        fs::create_dir_all(wt_dir.parent().unwrap()).unwrap();

        let supported = git_cow::can_clone(&templates, wt_dir.parent().unwrap());
        if expect_clone() {
            assert!(
                supported,
                "ORCH_COW_EXPECT_CLONE is set but the volume cannot clone"
            );
        }
        if supported {
            assert!(
                create_worktree(&bare, "pb", &wt_dir, "task-6", "main")
                    .await
                    .unwrap()
            );
            let tpl = templates.join("pb");
            assert!(!tpl.join("out").exists());

            fs::create_dir_all(wt_dir.join("out")).unwrap();
            fs::write(wt_dir.join("out/dep.bin"), "dep\n").unwrap();
            fs::write(wt_dir.join("loose.log"), "x\n").unwrap();

            // A project with a working checkout is not warmed from tasks
            warm_from_merged(project.path(), "pb", &wt_dir).await;
            assert!(!tpl.join("out").exists());

            warm_from_merged(&bare, "pb", &wt_dir).await;
            assert_eq!(
                fs::read_to_string(tpl.join("out/dep.bin")).unwrap(),
                "dep\n"
            );
            assert!(!tpl.join("loose.log").exists());
            assert!(tpl.join(".git").is_file());
        }
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::remove_var("ORCH_HOME") };
    }

    // A task worktree on `branch` with one commit, pushed, as a task leaves it before the merge
    fn task_worktree(project: &Path, home: &Path, branch: &str) -> PathBuf {
        let wt = home.join("worktrees/p").join(branch);
        fs::create_dir_all(wt.parent().unwrap()).unwrap();
        let wt_str = wt.to_str().unwrap();
        sh(
            project,
            &["worktree", "add", "-b", branch, wt_str, "origin/main"],
        );
        fs::write(wt.join("task.txt"), "work\n").unwrap();
        sh(&wt, &["add", "."]);
        sh(&wt, &["commit", "-m", "task work"]);
        sh(&wt, &["push", "origin", branch]);
        wt
    }

    fn squash_merge(project: &Path, branch: &str) {
        sh(project, &["merge", "--squash", branch]);
        sh(project, &["commit", "-m", "task work (#1)"]);
        sh(project, &["push", "origin", "HEAD:main"]);
    }

    fn ref_exists(project: &Path, name: &str) -> bool {
        let out = Command::new("git")
            .current_dir(project)
            .args(["for-each-ref", name])
            .output()
            .unwrap();
        !out.stdout.is_empty()
    }

    #[tokio::test]
    async fn remove_landed_removes_a_squash_merged_worktree_and_keeps_a_backup() {
        if !cleanup::squash_check_works() {
            return;
        }
        let (_remote, project, home) = repo_with_origin();
        let wt = task_worktree(project.path(), home.path(), "task-7");
        squash_merge(project.path(), "task-7");

        assert!(remove_landed(project.path(), &wt, None).await);
        assert!(!wt.exists());
        assert!(!ref_exists(project.path(), "refs/heads/task-7"));
        assert!(ref_exists(project.path(), "refs/git-cow/deleted/"));
    }

    #[tokio::test]
    async fn remove_landed_keeps_a_worktree_whose_work_is_not_in_the_base() {
        let (_remote, project, home) = repo_with_origin();
        let wt = task_worktree(project.path(), home.path(), "task-8");

        assert!(!remove_landed(project.path(), &wt, None).await);
        assert!(wt.join("task.txt").exists());
        assert!(ref_exists(project.path(), "refs/heads/task-8"));
    }

    #[tokio::test]
    async fn remove_landed_keeps_a_merged_worktree_with_an_untracked_file() {
        if !cleanup::squash_check_works() {
            return;
        }
        let (_remote, project, home) = repo_with_origin();
        let wt = task_worktree(project.path(), home.path(), "task-9");
        squash_merge(project.path(), "task-9");
        // Without the file git-cow removes this worktree, as the squash-merged test shows
        fs::write(wt.join("notes.txt"), "not committed\n").unwrap();

        assert!(!remove_landed(project.path(), &wt, None).await);
        assert!(wt.join("notes.txt").exists());
        assert!(ref_exists(project.path(), "refs/heads/task-9"));
    }

    #[tokio::test]
    #[serial_test::serial(orch_home)]
    async fn env_switch_disables_clone_path() {
        let (_remote, project, home) = repo_with_origin();
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::set_var("ORCH_HOME", home.path()) };
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::set_var("ORCH_COW_WORKTREES", "0") };
        let wt_dir = home.path().join("worktrees/p/task-2");
        let res = create_worktree(project.path(), "p", &wt_dir, "task-2", "main").await;
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::remove_var("ORCH_COW_WORKTREES") };
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::remove_var("ORCH_HOME") };
        assert!(!res.unwrap());
        assert!(!wt_dir.exists());
    }
}
