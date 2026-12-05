//! Removed worktrees are renamed into a trash folder and deleted there one at a time, so several
//! tasks that finish together do not flood the file system with delete events while agents build

use crate::sys::home;
use std::collections::HashSet;
use std::env;
use std::fs as std_fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::fs;

// The trash folders a thread is deleting now
static REAPING: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);

fn trash_dir() -> anyhow::Result<PathBuf> {
    // Tests remove worktrees in temp dirs and must not write the operator's home
    if cfg!(test) {
        return Ok(env::temp_dir().join("orch-trash-test"));
    }
    Ok(home::orch_home()?.join("trash"))
}

/// Rename `path` into the trash folder and start the delete. Ok when the path is gone, an error
/// means it is still in place, for example on another volume, so the caller deletes it in place
pub async fn move_aside(path: &Path) -> io::Result<()> {
    let trash = trash_dir().map_err(io::Error::other)?;
    move_into(path, &trash).await?;
    reap(&trash);
    Ok(())
}

/// [`move_aside`] for a caller on a blocking thread
pub fn move_aside_blocking(path: &Path) -> io::Result<()> {
    let trash = trash_dir().map_err(io::Error::other)?;
    if std_fs::symlink_metadata(path).is_err() {
        return Ok(());
    }
    std_fs::create_dir_all(&trash)?;
    std_fs::rename(path, dest_in(path, &trash))?;
    reap(&trash);
    Ok(())
}

async fn move_into(path: &Path, trash: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path).await.is_err() {
        return Ok(());
    }
    fs::create_dir_all(trash).await?;
    fs::rename(path, dest_in(path, trash)).await
}

fn dest_in(path: &Path, trash: &Path) -> PathBuf {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let call = CALLS.fetch_add(1, Ordering::Relaxed);
    let leaf = path.file_name().unwrap_or_default().to_string_lossy();
    trash.join(format!("{secs}-{}-{call}-{leaf}", process::id()))
}

/// Delete what an earlier run left in the trash folder
pub fn reap_leftovers() {
    if let Ok(trash) = trash_dir()
        && trash.is_dir()
    {
        reap(&trash);
    }
}

// One thread at a time empties the folder, one entry after the other
fn reap(trash: &Path) {
    if !claim(trash) {
        return;
    }
    let dir = trash.to_path_buf();
    let spawned = thread::Builder::new()
        .name("orch-trash".into())
        .spawn(move || {
            let mut failed = HashSet::new();
            loop {
                empty(&dir, &mut failed);
                release(&dir);
                // An entry moved in after the last read and before the release is still ours
                if next_entry(&dir, &failed).is_none() || !claim(&dir) {
                    break;
                }
            }
        });
    if let Err(e) = spawned {
        release(trash);
        tracing::warn!(err = %e, "could not start the trash delete thread");
    }
}

fn claim(trash: &Path) -> bool {
    REAPING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(trash.to_path_buf())
}

fn release(trash: &Path) {
    REAPING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(trash);
}

fn empty(trash: &Path, failed: &mut HashSet<PathBuf>) {
    while let Some(entry) = next_entry(trash, failed) {
        let res = if entry.is_dir() && !entry.is_symlink() {
            std_fs::remove_dir_all(&entry)
        } else {
            std_fs::remove_file(&entry)
        };
        match res {
            Ok(()) => tracing::debug!(path = %entry.display(), "trash entry deleted"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(path = %entry.display(), err = %e, "could not delete trash entry");
                failed.insert(entry);
            }
        }
    }
}

fn next_entry(trash: &Path, failed: &HashSet<PathBuf>) -> Option<PathBuf> {
    std_fs::read_dir(trash)
        .ok()?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| !failed.contains(p))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn move_into_renames_the_folder_and_reap_deletes_it() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("worktrees").join("task-1");
        std_fs::create_dir_all(wt.join("target/debug")).unwrap();
        std_fs::write(wt.join("target/debug/bin"), "x").unwrap();
        let trash = tmp.path().join("trash");

        move_into(&wt, &trash).await.unwrap();
        assert!(!wt.exists());
        assert_eq!(std_fs::read_dir(&trash).unwrap().count(), 1);

        reap(&trash);
        let start = Instant::now();
        while std_fs::read_dir(&trash).unwrap().count() > 0 {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "trash not emptied"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[tokio::test]
    async fn move_into_a_missing_path_is_ok() {
        let tmp = tempfile::tempdir().unwrap();
        move_into(&tmp.path().join("gone"), &tmp.path().join("trash"))
            .await
            .unwrap();
        assert!(!tmp.path().join("trash").exists());
    }
}
