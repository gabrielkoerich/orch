//! Free disk space and folder sizes, for the cleanup pass and the database check at start

use std::fs;
use std::path::Path;
use std::time::SystemTime;

use tokio::process::Command;

use crate::sys::cmd::CommandErrorContext;

/// Bytes free to this user on the volume that holds `path`. `df -P` prints the same columns on
/// macOS and Linux, so no platform call is needed
pub async fn free_bytes(path: &Path) -> Option<u64> {
    let output = Command::new("df")
        .arg("-Pk")
        .arg(path)
        .output_with_context()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_df(&String::from_utf8_lossy(&output.stdout))
}

// The second line holds the volume, and its fourth column is the free 1K blocks
fn parse_df(out: &str) -> Option<u64> {
    let line = out.lines().nth(1)?;
    let kib: u64 = line.split_whitespace().nth(3)?.parse().ok()?;
    kib.checked_mul(1024)
}

/// Total size of the files under `path` and the newest change time of any entry in it, the folder
/// included. Symlinks count as entries and are never followed
pub fn size_and_newest(path: &Path) -> (u64, Option<SystemTime>) {
    let mut bytes = 0;
    let mut newest = None;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&dir) else {
            continue;
        };
        note(&mut newest, meta.modified().ok());
        if !meta.is_dir() {
            bytes += meta.len();
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                bytes += meta.len();
                note(&mut newest, meta.modified().ok());
            }
        }
    }
    (bytes, newest)
}

fn note(newest: &mut Option<SystemTime>, time: Option<SystemTime>) {
    if let Some(t) = time
        && newest.is_none_or(|n| t > n)
    {
        *newest = Some(t);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    #[test]
    fn parse_df_reads_the_free_column() {
        let out = "Filesystem 1024-blocks Used Available Capacity Mounted on\n\
                   /dev/disk3s1 971350180 500000000 400000000 56% /\n";
        assert_eq!(parse_df(out), Some(400_000_000 * 1024));
        assert_eq!(parse_df("Filesystem\n"), None);
    }

    #[tokio::test]
    async fn free_bytes_reports_the_temp_volume() {
        assert!(free_bytes(&env::temp_dir()).await.is_some_and(|b| b > 0));
    }

    #[test]
    fn size_and_newest_sums_nested_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("a/b")).unwrap();
        fs::write(dir.path().join("a/b/x"), [0u8; 100]).unwrap();
        fs::write(dir.path().join("y"), [0u8; 20]).unwrap();
        let (bytes, newest) = size_and_newest(dir.path());
        assert_eq!(bytes, 120);
        assert!(newest.is_some());
    }
}
