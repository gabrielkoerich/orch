+++
title = "Copy-on-write worktrees"
description = "How task worktrees share files with the project checkout, or with a template for a bare clone"
weight = 13
aliases = ["/cow-worktrees/"]

[extra]
group = "Concepts"
+++

## What it is

A new task worktree gets its files from a copy-on-write clone. Clones share disk blocks with their source until one side writes. The worktree stays at `~/.orch/worktrees/<owner>.<repo>/<branch>/` and is a normal linked git worktree. The source depends on the project:

| Project | Source of the clone | Template |
|---------|---------------------|----------|
| Has a checkout on the machine (`orch init`, `orch project add <path>`) | The checkout itself | None |
| Bare clone (`orch project add owner/repo`) | A template checkout at `~/.orch/state/templates/<owner>.<repo>` | One per project |

Implementation: the [git-cow](https://github.com/gabrielkoerich/git-cow) crate does the cloning. `src/engine/git/cow.rs` wraps it with orch's template folder, start point, `ORCH_COW_WORKTREES` switch and the rule on hidden paths, called from `setup_worktree()`.

## How it works

`setup_worktree()` first creates the task branch as before: a new branch from `origin/<default>`, the saved branch on resume (from `origin/<branch>` when the local branch is gone), or the parent task's branch for a child task. Then:

### A project with a checkout

1. `git_cow::add_from_checkout` probes once per process whether the checkout and the worktrees dir can clone files. If not, or the repository has submodules, orch runs `git worktree add`.
2. It creates a detached worktree at the task branch, clones every top-level tracked entry of the checkout into it, copies the checkout's index, then runs `git reset --hard` and `git clean -fdx`. Uncommitted edits, untracked files and loose ignored files of the checkout do not reach the worktree.
3. It keeps or clones each gitignored directory of the checkout, at any depth (`git ls-files --others --ignored --exclude-standard --directory`). orch passes an empty share list, so a directory with a hidden component in its path (a name starting with `.`) is skipped.
4. orch checks out the task branch in the worktree. HEAD only moves, since the detached commit is the branch tip.
5. A directory git reports as ignored only because each file in it is ignored is cloned whole, hidden entries included. orch removes the hidden entries of such a directory. A directory an ignore rule names, such as `target/` or `node_modules/`, is build output and stays whole, so `target/debug/.fingerprint` and `node_modules/.bin` stay.

No template is made or read. On the first start after an upgrade, startup removes the template an older orch left for each project with a checkout (`git_cow::remove_template`) and logs its path.

Older orch versions keyed the worktrees folder and the template by the project folder name, so two projects whose folders share a name shared both. Startup removes a project's template under the old name, for a bare clone too, which makes a new one under `<owner>.<repo>` on the next task. A template or worktree whose `.git` file points at another repository is never removed through this project (#4349).

### A bare clone

1. Probe once per process whether the template dir and the worktrees dir can clone files. If not, use `git worktree add`.
2. Under a per-template lock, move the template to `origin/<default>`. Create it with `git worktree add --detach` if missing or broken. A bare clone has no checkout to warm from.
3. `git worktree add --no-checkout <dir> <branch>` creates the gitdir entry and the `.git` file.
4. Clone every top-level template entry except `.git` into `<dir>`. macOS runs `clonefile`. Linux runs `cp -a --reflink=always` (`FICLONE`).
5. Copy the template index into the new gitdir, run `git update-index --refresh`, then `git reset --hard`. Only files where the task branch differs from the template commit are rewritten.

### Both

The agent then runs its usual install or build. The tool sees most output as current and rewrites only what changed, so only those blocks are copied.

A failed clone removes the half-built worktree and falls back to `git worktree add`. A path git-cow refuses (a non-empty folder where the worktree goes) is an error for a project with a checkout, since a plain worktree cannot go there either. Corrupted index recovery and cleanup only see an existing directory with a valid gitdir.

## After the merge

When a task is done or its PR merged, a bare clone's template is warmed from the task worktree (`warm_from_merged()`): each gitignored directory of the worktree replaces the template's copy. A project with a checkout has no template, so nothing is warmed. Failed or blocked tasks never warm a template, since they can leave broken output.

Cleanup then fetches the default branch into `refs/orch/landed-base` and asks git-cow to remove the task worktree (`cow::remove_landed()`, which runs git-cow's `cleanup::plan_worktree` and `cleanup::execute`). git-cow removes the worktree and deletes the local branch when the work is in that ref, merged or squash-merged. The ref is orch's own because a bare clone has no fetch refspec, so its `main` never moves. It needs git 2.40 to see a squash merge.

When git-cow keeps the worktree, and in the other places orch drops a worktree (a broken gitdir, a corrupted index, a discarded resume), orch renames the folder into `~/.orch/trash` and runs `git worktree prune` (`src/engine/git/trash.rs`). One thread empties the trash, one entry at a time, and startup empties what an earlier run left. A worktree holds its own `target/` or `node_modules`, so a delete in place is hundreds of thousands of file events, and several tasks that finish together used to delete at once while other agents build. A folder on another volume than `~/.orch` cannot be renamed there and is deleted in place as before.

## Decisions

| Decision | Rejected alternative |
|----------|---------------------|
| Clone a task worktree from the project's checkout, keep no template for it | A template for every project. It shares blocks with its source only until one side builds again, and warming from merged tasks only adds to it. One Rust project's template used 72 GB of real disk, all of it `target/`, where a full build is 10 to 14 GB |
| Keep a template for a bare clone | A bare clone has no checkout to clone from. Without a template each task starts with no build output |
| Call `cp`, one code path per OS | Direct `clonefile` and `ioctl` calls need `libc` and unsafe code for no gain |
| Template is a linked worktree of the project repo | A separate clone doubles the object store and needs its own fetch |
| Clone files, keep the gitdir per worktree | Cloning `.git` would share index and HEAD state |
| Probe by cloning a small file | Parsing filesystem names misses mount options like XFS without reflink |
| One lock file per template, from git-cow | A global lock lets one slow install stall every project, and an in-process lock misses a second process |
| Share the checkout's ignored directories | Orch runs no install or build. It reuses what the project's own tooling already produced, so `cow.rs` names no language or tool |
| Skip any path with a hidden component, with an empty git-cow share list | Hidden ignored directories hold local tool and agent config, and a settings file there could change a task agent's permissions. git-cow's default share list names build caches, and the rule names no tool |
| Remove hidden entries from a directory that is ignored only because each file in it is | That directory is not build output, so its hidden entries are config like any other. A directory an ignore rule names keeps them, since `.fingerprint` and `.bin` are part of the build |
| Directories only, no loose ignored files | Keeps `.env` and similar files out of agent worktrees without naming any file |
| Warm a bare clone's template from merged tasks only | Output from failed tasks can be broken |
| Remove a merged worktree with git-cow's cleanup | `git branch -D` after an ancestry check cannot see a squash merge, so the local branch of every squash-merged task stayed |
| Rename a dropped worktree into a trash folder, one delete thread | Deleting in the sync that finds it runs several large deletes at once. A limit of one removal per sync leaves finished worktrees waiting for many syncs |
| Key worktree and template folders by `<owner>.<repo>`, one level deep | The folder name alone, which two projects can share, so startup of one deleted the other's live worktrees (#4349). `<owner>/<repo>` adds a level that `orch service prune`, `doctor` and the log path filter read as `<project>/<branch>`. A GitHub owner has no dot, so the first dot splits the key. Cost: a bare clone builds its template once more after the upgrade |
| One clone per task, per-worktree build dirs | A shared build dir (e.g. `CARGO_TARGET_DIR`) names a tool, serialises builds on its lock and lets branches overwrite each other |

## Costs

- A task in a project with a checkout starts from whatever build output the checkout has. A checkout that nobody builds in has none, so the first build of each task is a full build, and its output is shared with nothing while the task runs. The worktree is removed when the task is done, and the space comes back then. To make task builds fast, keep a build in the checkout.
- The operator may be building while orch clones, so a worktree can hold partial output. The agent's tooling must detect that and rebuild. Orch does not check.
- `add_from_checkout` cleans the clone on every task, which takes longer in a repository with gitignored directories inside tracked ones.
- Clones share source files, dependencies and build output. Blocks stay shared until the agent's build rewrites them.
- Hidden dependency directories such as virtualenvs are not shared. They do not survive a move anyway.
- Output that embeds absolute paths (virtualenvs, some build caches) points at the checkout or template path. Whether it recovers depends on the tool, and orch does not special-case any. The agent reinstalls if needed.
- A bare clone's template is one more full checkout on disk, appears in `git worktree list`, and grows with each merged task's build output until it is deleted. Merged-task warming overwrites a directory with the one from the last merged task.
- The first task of a bare clone pays for the template checkout. Later tasks for the same project wait on the lock while a refresh runs. Other projects are not blocked.
- Each deleted branch leaves a ref under `refs/git-cow/deleted/`, and `git gc` keeps its commits. Delete the refs to free them.
- Squash detection replays the branch onto the base, which costs a few git calls per merge.
- git-cow does not remove a worktree with uncommitted or untracked files. orch still moves it to the trash.
- The disk space of a dropped worktree comes back only when the trash thread reaches it. git-cow's own removal of a landed worktree still deletes in place.
- Writes to a cloned file copy its blocks.
- `git update-index --refresh` re-hashes the cloned files, because the clones have new inodes.
- Projects with submodules always use the fallback.
- ext4, HFS+ and XFS without reflink always use the fallback, after one failed probe per process.

## Measurements

Apple Silicon, APFS, `cp` of a 1.9 GB directory (the `target/` of this repo):

| Method | Time | Extra disk |
|--------|------|-----------|
| `cp -cRp` (clone) | 0.7 s | about 0 (free space unchanged) |
| `cp -Rp` (plain copy) | 5.6 s | about 2.2 GB |

`git update-index --refresh` on 518 tracked files took under 10 ms. The cost grows with tracked file count, since every cloned file has a new inode and gets re-hashed.

### Plain vs warmed worktree (this repo, Rust, APFS)

Measured when every project had a template. Method: template = linked worktree at `origin/main` plus clones of the checkout's non-hidden ignored top-level directories. Per task, the steps of `cow.rs`: `git worktree add --no-checkout`, `cp -cRp` of every template entry except `.git`, copy the template index, `update-index --refresh`, `reset --hard`. Plain = `git worktree add`. Disk is the bytes in files written after the clone (`find target -newer <marker>`). Cloned files keep their mtime and the build tool writes new files, so this is the space the task adds. `df` was too noisy on APFS (snapshots, purgeable space, other writers) and was dropped.

| | Plain worktree | Warmed clone |
|---|---|---|
| Create | under 1 s, 8 MB | 5 to 6 s, 3 to 50 MB |
| `cargo build` | 245 crates, 73 s, `target/` 2.4 GB | 1 crate (the workspace crate), 55 to 72 s |
| `cargo clippy --all-targets` + `cargo test --no-run` | 481 units, 164 s, 4.5 GB written | 227 units, 100 s, 3.5 GB written (11.5 GB shared with the template) |

The template itself cost about 20 MB. The checkout's `target/` (6.8 GB) is mostly old artifacts. A fresh build needs 2.4 to 4 GB.

Conclusion: for this project warming cuts build time by about 40% and saves about 1 GB per task. Most bytes a task writes are the workspace crate's own artifacts (binaries, test binaries, incremental cache), which every task rebuilds. Projects where dependencies outweigh the workspace code gain more. Create takes 5 to 6 s, so no warm-up skip is added. Add one only if a larger project measures a warm-up that dominates task start.

Not measured: end to end setup on a large JS repo and Linux timings.

CI coverage: the `test` job runs the whole suite with `TMPDIR` on an XFS loop volume with `reflink=1`, so the cow tests take the clone path. It sets `ORCH_COW_EXPECT_CLONE=1`, so the tests fail if the probe finds no clone support. No macOS job runs the cow tests, since git-cow's own CI tests `clonefile` on macOS. They also check that a worktree of a project with a checkout is on the task branch, gets the checkout's ignored directories and none of its edits, untracked files, loose ignored files or hidden directories, and leaves no template, that startup removes such a project's old template and keeps a bare clone's, and that a merged task's ignored directories reach the template of a bare clone. Plain unit tests on ext4 take the fallback branch.

On Linux, `cp -a --reflink=always <template>/<entry> <dir>` copies the entry into the existing `<dir>` without nesting. `.git` is skipped, so the `.git` file is never overwritten. The tests check this through the resulting file contents and a clean `git status`.

## Operating

Set `ORCH_COW_WORKTREES=0` to disable the clone path. To reset a bare clone's template, delete `~/.orch/state/templates/<owner>.<repo>`. The next task recreates it. To make the tasks of a project with a checkout build fast, build in the checkout.
