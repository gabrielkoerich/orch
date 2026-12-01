//! A passbox grant for a scheduled job, so its unattended run reads the secrets the job lists with
//! one approval a day instead of a Touch ID prompt per read. The token opens those names alone

use crate::security;
use std::collections::HashMap;
use std::fmt;
use std::fmt::Debug;
use std::fmt::Formatter;
use std::process::Stdio;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::time::Duration;
use std::time::Instant;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::time;

const GRANT_SECS: u64 = 86_400;

/// A grant is renewed this long before it expires, so a run never starts with one about to lapse
const RENEW_BEFORE: Duration = Duration::from_secs(3_600);

/// Long enough to answer the approval on the Mac or on the phone
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);

const CHECK_TIMEOUT: Duration = Duration::from_secs(15);

/// A grant token, which `Debug` never prints, since the invocation that holds it is logged
#[derive(Clone, PartialEq, Eq)]
pub struct PassboxToken(String);

impl PassboxToken {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl Debug for PassboxToken {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("PassboxToken(<redacted>)")
    }
}

struct Cached {
    token: PassboxToken,
    expires: Instant,
}

type Key = (String, Vec<String>);

/// The grant of the job `job`, named `<repo>/<id>`, over `names`, minted once and kept in memory
/// until shortly before it expires. `None` when passbox is missing or the approval does not come
pub async fn token_for(job: &str, names: &[String]) -> Option<PassboxToken> {
    static CACHE: OnceLock<Mutex<HashMap<Key, Cached>>> = OnceLock::new();
    token_with(CACHE.get_or_init(Default::default), "passbox", job, names).await
}

async fn token_with(
    cache: &Mutex<HashMap<Key, Cached>>,
    program: &str,
    job: &str,
    names: &[String],
) -> Option<PassboxToken> {
    let first = names.first()?;
    let mut sorted = names.to_vec();
    sorted.sort();
    sorted.dedup();
    // Each job approves its own grant, so the prompt and the log always name the job that reads
    let key = (job.to_string(), sorted);

    let cached = cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
        .filter(|c| c.expires > Instant::now() + RENEW_BEFORE)
        .map(|c| c.token.clone());

    // A grant dies when the passbox broker restarts, so a cached one is tried before it is reused
    if let Some(token) = cached
        && alive(program, &token, first).await
    {
        return Some(token);
    }

    let token = mint(program, job, &key.1).await?;
    cache.lock().unwrap_or_else(PoisonError::into_inner).insert(
        key,
        Cached {
            token: token.clone(),
            expires: Instant::now() + Duration::from_secs(GRANT_SECS),
        },
    );
    Some(token)
}

async fn mint(program: &str, job: &str, names: &[String]) -> Option<PassboxToken> {
    let run = Command::new(program)
        .arg("grant")
        .args(names)
        .args(["--for", &GRANT_SECS.to_string()])
        .env("PASSBOX_AGENT", format!("orch job {job}"))
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();

    match time::timeout(APPROVAL_TIMEOUT, run).await {
        Ok(Ok(out)) if out.status.success() => {
            let token = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if token.is_empty() {
                tracing::warn!(job, "passbox grant printed no token");
                return None;
            }

            tracing::info!(
                job,
                secrets = names.len(),
                "minted a passbox grant for the job"
            );
            security::register_secret(&token);
            Some(PassboxToken(token))
        }
        Ok(Ok(out)) => {
            let err = String::from_utf8_lossy(&out.stderr);
            tracing::warn!(job, err = %err.trim(), "passbox grant refused, the job runs without one");
            None
        }
        Ok(Err(e)) => {
            tracing::warn!(job, err = %e, "passbox grant could not run, the job runs without one");
            None
        }
        Err(_) => {
            tracing::warn!(
                job,
                "passbox grant approval timed out, the job runs without one"
            );
            None
        }
    }
}

async fn alive(program: &str, token: &PassboxToken, name: &str) -> bool {
    let Ok(mut child) = Command::new(program)
        .args([
            "exec",
            "--token-stdin",
            "--env",
            &format!("ORCH_GRANT_CHECK={name}"),
            "--",
            "true",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    else {
        return false;
    };

    if let Some(mut stdin) = child.stdin.take() {
        let line = format!("{}\n", token.expose());
        if stdin.write_all(line.as_bytes()).await.is_err() {
            return false;
        }
    }

    matches!(time::timeout(CHECK_TIMEOUT, child.wait()).await, Ok(Ok(s)) if s.success())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    /// A stand-in for passbox that counts grants, and whose `exec` passes while `alive` exists
    fn fake_passbox(dir: &Path) -> String {
        let bin = dir.join("passbox");
        let grants = dir.join("grants");
        let alive = dir.join("alive");
        fs::write(
            &bin,
            format!(
                "#!/bin/sh\ncase \"$1\" in\n  grant) echo x >> '{g}'; echo \"grant-token-$(wc -l < '{g}' | tr -d ' ')\" ;;\n  exec) cat >/dev/null; [ -e '{a}' ] ;;\nesac\n",
                g = grants.display(),
                a = alive.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&bin, Permissions::from_mode(0o755)).unwrap();
        fs::write(&alive, "").unwrap();
        bin.display().to_string()
    }

    fn grants(dir: &Path) -> usize {
        fs::read_to_string(dir.join("grants")).map_or(0, |s| s.lines().count())
    }

    #[tokio::test]
    async fn a_grant_is_minted_once_and_reused() {
        let dir = tempfile::tempdir().unwrap();
        let program = fake_passbox(dir.path());
        let cache = Mutex::default();
        let names = vec!["b/two".to_string(), "a/one".to_string()];

        let first = token_with(&cache, &program, "job", &names).await.unwrap();
        let reordered = vec!["a/one".to_string(), "b/two".to_string()];
        let second = token_with(&cache, &program, "job", &reordered)
            .await
            .unwrap();

        assert_eq!(first.expose(), "grant-token-1");
        assert_eq!(first, second);
        assert_eq!(grants(dir.path()), 1);
    }

    #[tokio::test]
    async fn each_job_gets_its_own_grant_and_the_token_is_a_known_secret() {
        let dir = tempfile::tempdir().unwrap();
        let program = fake_passbox(dir.path());
        let cache = Mutex::default();
        let names = vec!["a/one".to_string()];

        let first = token_with(&cache, &program, "owner/repo/close", &names)
            .await
            .unwrap();
        let other = token_with(&cache, &program, "owner/other/close", &names)
            .await
            .unwrap();

        assert_ne!(first, other);
        assert_eq!(grants(dir.path()), 2);
        assert!(security::has_leaks(&format!("output {}", first.expose())));
        assert!(!security::redact(first.expose()).contains(first.expose()));
    }

    #[tokio::test]
    async fn a_dead_grant_is_minted_again() {
        let dir = tempfile::tempdir().unwrap();
        let program = fake_passbox(dir.path());
        let cache = Mutex::default();
        let names = vec!["a/one".to_string()];

        let _ = token_with(&cache, &program, "job", &names).await.unwrap();
        fs::remove_file(dir.path().join("alive")).unwrap();
        let again = token_with(&cache, &program, "job", &names).await.unwrap();

        assert_eq!(again.expose(), "grant-token-2");
        assert_eq!(grants(dir.path()), 2);
    }

    #[tokio::test]
    async fn no_names_or_no_passbox_gives_no_token() {
        let cache = Mutex::default();
        assert!(token_with(&cache, "passbox", "job", &[]).await.is_none());
        let names = vec!["a/one".to_string()];
        assert!(
            token_with(&cache, "/nonexistent/passbox", "job", &names)
                .await
                .is_none()
        );
    }

    #[test]
    fn debug_never_prints_the_token() {
        let token = PassboxToken("secret-value".to_string());
        assert_eq!(format!("{token:?}"), "PassboxToken(<redacted>)");
    }
}
