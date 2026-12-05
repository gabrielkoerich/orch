+++
title = "Copy-on-write worktrees"
description = "How task worktrees share files with a per-project template"
weight = 13
aliases = ["/cow-worktrees/"]

[extra]
group = "Concepts"
+++

## What it is

Orch keeps one template checkout per project at `~/.orch/state/templates/<project>`. A new task worktree gets its files from a copy-on-write clone of the template. Clones share disk blocks with the template until one side writes. The worktree stays at `~/.orch/worktrees/<project>/<branch>/` and is a normal linked git worktree.

Implementation: the [git-cow](https://github.com/gabrielkoerich/git-cow) crate does the cloning. `src/engine/git/cow.rs` wraps it with orch's template folder, start point, `ORCH_COW_WORKTREES` switch and the bare-repository rule for warming, called from `setup_worktree()`.

## How it works

1. Probe once per process whether the template dir and the worktrees dir can clone files. If not, use `git worktree add`.
2. Under a per-template lock, move the template to `origin/<default>` (`git checkout --detach --force`). Create it with `git worktree add --detach` if missing or broken.
3. Warm the template. Clone each gitignored directory of the operator's checkout, at any depth (`git ls-files --others --ignored --exclude-standard --directory`), into a staging dir beside the template, then swap it into the same relative path in the template. A path with a hidden component (a name starting with `.`) is skipped. Loose ignored files such as `.env` are not copied. Bare clones have no checkout and skip this step.
4. `git worktree add --no-checkout <dir> <branch>` creates the gitdir entry and the `.git` file.
5. Clone every top-level template entry except `.git` into `<dir>`. macOS runs `cp -cRp` (`clonefile`). Linux runs `cp -a --reflink=always` (`FICLONE`).
6. Copy the template index into the new gitdir, run `git update-index --refresh`, then `git reset --hard`. Only files where the task branch differs from the template commit are rewritten.

After a task PR merges and before its worktree is removed, projects that are bare clones warm the template from that worktree the same way (`warm_from_merged()`, called from the cleanup path for `done` tasks). Failed or blocked tasks never warm the template, since they can leave broken output.

The agent then runs its usual install or build. The tool sees most output as current and rewrites only what changed, so only those blocks are copied. `git checkout --detach --force` keeps ignored files and orch never runs `git clean`.

Any failure removes the half-built worktree and falls back to `git worktree add`. Resume, saved branch, parent branch inheritance, corrupted index recovery and cleanup are unchanged. They only see an existing directory with a valid gitdir.

## After the merge

When a task is done or its PR merged, cleanup warms the template, fetches the default branch into `refs/orch/landed-base` and asks git-cow to remove the task worktree (`cow::remove_landed()`, which runs git-cow's `cleanup::plan_worktree` and `cleanup::execute`). git-cow removes the worktree and deletes the local branch when the work is in that ref, merged or squash-merged. The ref is orch's own because a bare clone has no fetch refspec, so its `main` never moves. It needs git 2.40 to see a squash merge.

When git-cow keeps the worktree, and in the other places orch drops a worktree (a broken gitdir, a corrupted index, a discarded resume), orch renames the folder into `~/.orch/trash` and runs `git worktree prune` (`src/engine/git/trash.rs`). One thread empties the trash, one entry at a time, and startup empties what an earlier run left. A worktree holds its own `target/` or `node_modules`, so a delete in place is hundreds of thousands of file events, and several tasks that finish together used to delete at once while other agents build. A folder on another volume than `~/.orch` cannot be renamed there and is deleted in place as before.

## Decisions

| Decision | Rejected alternative |
|----------|---------------------|
| Call `cp`, one code path per OS | Direct `clonefile` and `ioctl` calls need `libc` and unsafe code for no gain |
| Template is a linked worktree of the project repo | A separate clone doubles the object store and needs its own fetch |
| Clone files, keep the gitdir per worktree | Cloning `.git` would share index and HEAD state |
| Probe by cloning a small file | Parsing filesystem names misses mount options like XFS without reflink |
| One lock file per template, from git-cow | A global lock lets one slow install stall every project, and an in-process lock misses a second process |
| Template holds the checkout's ignored directories | Orch runs no install or build. It reuses what the project's own tooling already produced, so `cow.rs` names no language or tool |
| Skip any path with a hidden component | Hidden ignored directories hold local tool and agent config, and a settings file there could change a task agent's permissions. The rule names no tool |
| Directories only, no loose ignored files | Keeps `.env` and similar files out of agent worktrees without naming any file |
| Warm from the checkout, fall back to merged tasks | Output from failed tasks can be broken |
| Remove a merged worktree with git-cow's cleanup | `git branch -D` after an ancestry check cannot see a squash merge, so the local branch of every squash-merged task stayed |
| Rename a dropped worktree into a trash folder, one delete thread | Deleting in the sync that finds it runs several large deletes at once. A limit of one removal per sync leaves finished worktrees waiting for many syncs |
| One clone per task, per-worktree build dirs | A shared build dir (e.g. `CARGO_TARGET_DIR`) names a tool, serialises builds on its lock and lets branches overwrite each other |

## Costs

- Clones share source files, dependencies and build output. Blocks stay shared until the agent's build rewrites them.
- Hidden dependency directories such as virtualenvs are not shared. They do not survive a move anyway.
- The template is warmed from the checkout at most once an hour (git-cow's default), so a task can start with build output up to an hour old and rebuild a little more.
- The operator may be building while orch clones, so the template can hold partial output. The agent's tooling must detect that and rebuild. Orch does not check.
- Output that embeds absolute paths (virtualenvs, some build caches) points at the checkout or template path. Whether it recovers depends on the tool, and orch does not special-case any. The agent reinstalls if needed.
- The template only grows with the checkout's ignored directories, and each refresh replaces them whole, so stale files do not pile up. Delete the template to reset it.
- Merged-task warming overwrites a directory with the one from the last merged task.
- Each deleted branch leaves a ref under `refs/git-cow/deleted/`, and `git gc` keeps its commits. Delete the refs to free them.
- Squash detection replays the branch onto the base, which costs a few git calls per merge.
- git-cow does not remove a worktree with uncommitted or untracked files. orch still moves it to the trash.
- The disk space of a dropped worktree comes back only when the trash thread reaches it. git-cow's own removal of a landed worktree still deletes in place.
- The first task per project pays for the template checkout. Later tasks for the same project wait on the lock while a refresh runs. Other projects are not blocked.
- The template is one more full checkout on disk, and it appears in `git worktree list`.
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

Method: template = linked worktree at `origin/main` plus clones of the checkout's non-hidden ignored top-level directories. Per task, the steps of `cow.rs`: `git worktree add --no-checkout`, `cp -cRp` of every template entry except `.git`, copy the template index, `update-index --refresh`, `reset --hard`. Plain = `git worktree add`. Disk is the bytes in files written after the clone (`find target -newer <marker>`). Cloned files keep their mtime and the build tool writes new files, so this is the space the task adds. `df` was too noisy on APFS (snapshots, purgeable space, other writers) and was dropped.

| | Plain worktree | Warmed clone |
|---|---|---|
| Create | under 1 s, 8 MB | 5 to 6 s, 3 to 50 MB |
| `cargo build` | 245 crates, 73 s, `target/` 2.4 GB | 1 crate (the workspace crate), 55 to 72 s |
| `cargo clippy --all-targets` + `cargo test --no-run` | 481 units, 164 s, 4.5 GB written | 227 units, 100 s, 3.5 GB written (11.5 GB shared with the template) |

The template itself cost about 20 MB. The checkout's `target/` (6.8 GB) is mostly old artifacts. A fresh build needs 2.4 to 4 GB.

Conclusion: for this project warming cuts build time by about 40% and saves about 1 GB per task. Most bytes a task writes are the workspace crate's own artifacts (binaries, test binaries, incremental cache), which every task rebuilds. Projects where dependencies outweigh the workspace code gain more. Create takes 5 to 6 s, so no warm-up skip is added. Add one only if a larger project measures a warm-up that dominates task start.

Not measured: end to end setup on a large JS repo and Linux timings.

CI coverage: the `test` job runs the whole suite with `TMPDIR` on an XFS loop volume with `reflink=1`, so the cow tests take the clone path. It sets `ORCH_COW_EXPECT_CLONE=1`, so the tests fail if the probe finds no clone support. No macOS job runs the cow tests, since git-cow's own CI tests `clonefile` on macOS. They also check that ignored directories from the checkout reach the template and the clone, that a merged task's ignored directories reach the template of a bare clone, and that `.git` and loose ignored files are never copied. Plain unit tests on ext4 take the fallback branch.

On Linux, `cp -a --reflink=always <template>/<entry> <dir>` copies the entry into the existing `<dir>` without nesting. `.git` is skipped, so the `.git` file is never overwritten. The tests check this through the resulting file contents and a clean `git status`.

## Operating

Set `ORCH_COW_WORKTREES=0` to disable the clone path. To reset a template, delete `~/.orch/state/templates/<project>`. The next task recreates it.
