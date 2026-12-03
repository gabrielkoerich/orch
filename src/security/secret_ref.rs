//! Config values that name a secret instead of holding it, so the config file holds no secret.
//! `passbox:<name>` is read through passbox, `op://vault/item/field` through `op read`, `${NAME}`
//! reads an environment variable, any other value is used as written. A reference is the whole
//! value, never part of a longer one

use crate::config;
use std::collections::HashMap;
use std::env;
use std::io::ErrorKind;
use std::process::Command;
use std::process::Stdio;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;
use tokio::task;

/// Blocking, it waits on passbox Touch ID or 1Password approval, so call it from `spawn_blocking`.
/// `key` is the config key that holds `value`, named with the orch command in the passbox prompt
pub fn resolve(key: &str, value: &str) -> anyhow::Result<String> {
    resolve_for(&command(), key, value)
}

/// [`resolve`] for a caller that names its own command, blocking like it
pub fn resolve_for(command: &str, key: &str, value: &str) -> anyhow::Result<String> {
    resolve_as("passbox", "op", &agent(command, key), value)
}

/// What passbox shows as the caller in its approval prompt: the command and the key, never a value
pub(crate) fn agent(command: &str, key: &str) -> String {
    format!("{command} ({key})")
}

/// `orch` and its subcommand, such as `orch serve` or `orch notify`. No subcommand takes a global flag
fn command() -> String {
    static COMMAND: OnceLock<String> = OnceLock::new();
    COMMAND
        .get_or_init(|| {
            env::args()
                .skip(1)
                .find(|arg| !arg.starts_with('-'))
                .map_or_else(|| "orch".to_string(), |sub| format!("orch {sub}"))
        })
        .clone()
}

/// A config value resolved with [`resolve`], read once per daemon start: passbox waits on Touch ID
/// and `op read` on 1Password approval, so a secret read in two places must not prompt twice
pub async fn config_secret(key: &str) -> anyhow::Result<String> {
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);

    // The global config only: a project file must never point a secret at its own endpoint
    let value = config::get_global(key)?;
    if let Some(secret) = cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&value)
    {
        return Ok(secret.clone());
    }

    let raw = value.clone();
    let name = key.to_string();
    let secret = task::spawn_blocking(move || resolve(&name, &raw))
        .await?
        .inspect_err(|e| tracing::warn!(key, err = %e, "config secret unavailable"))?;
    cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(value, secret.clone());
    Ok(secret)
}

fn expand_env(value: &str) -> anyhow::Result<String> {
    let Some(name) = env_name(value) else {
        return Ok(value.to_string());
    };
    match env::var(name) {
        Ok(v) if !v.is_empty() => Ok(v),
        _ => anyhow::bail!("environment variable {name} is unset or empty"),
    }
}

/// `NAME` of a value that is exactly `${NAME}`
fn env_name(value: &str) -> Option<&str> {
    let name = value.trim().strip_prefix("${")?.strip_suffix('}')?;
    let valid = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    valid.then_some(name)
}

/// What kind of reference a value is, for errors that must name it without the value, None for a plain value
pub fn kind(value: &str) -> Option<&'static str> {
    if value.starts_with("passbox:") {
        Some("passbox reference")
    } else if value.starts_with("op://") {
        Some("1Password reference")
    } else if env_name(value).is_some() {
        Some("environment variable reference")
    } else {
        None
    }
}

pub(crate) fn resolve_as(
    passbox: &str,
    op: &str,
    agent: &str,
    value: &str,
) -> anyhow::Result<String> {
    if let Some(name) = value.strip_prefix("passbox:") {
        return read_passbox(passbox, agent, name);
    }
    if value.starts_with("op://") {
        return read_op(op, value);
    }
    expand_env(value)
}

fn read_passbox(passbox: &str, agent: &str, name: &str) -> anyhow::Result<String> {
    // `exec --stdin` hands the value to a child, so it works without a terminal and does not
    // depend on a flag of `get` that passbox versions differ on
    let out = Command::new(passbox)
        .args(["exec", "--stdin", name, "--", "/bin/cat"])
        .env("PASSBOX_AGENT", agent)
        .stdin(Stdio::null())
        .output()?;

    if !out.status.success() {
        let reason = String::from_utf8_lossy(&out.stderr);
        let reason = reason.lines().next().unwrap_or("no error output").trim();
        anyhow::bail!("passbox could not read {name}: {reason}");
    }

    // The first line is the secret, later `key: value` lines are fields
    let text = String::from_utf8(out.stdout)?;
    let secret = text.lines().next().unwrap_or_default().to_string();
    anyhow::ensure!(!secret.is_empty(), "passbox returned no value for {name}");
    Ok(secret)
}

fn read_op(op: &str, reference: &str) -> anyhow::Result<String> {
    // `--no-newline` keeps the CLI's trailing newline off tokens, a PEM keeps its own line breaks
    let out = match Command::new(op)
        .args(["read", "--no-newline", reference])
        .stdin(Stdio::null())
        .output()
    {
        Ok(out) => out,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            anyhow::bail!("op is not installed or not on PATH");
        }
        Err(err) => return Err(err.into()),
    };

    if !out.status.success() {
        let reason = String::from_utf8_lossy(&out.stderr);
        let reason = reason.lines().next().unwrap_or("no error output").trim();
        anyhow::bail!("op could not read {reference}: {reason}");
    }

    let secret = String::from_utf8(out.stdout)?;
    anyhow::ensure!(!secret.is_empty(), "op returned no value for {reference}");
    Ok(secret)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use super::*;

    const MISSING: &str = "/nonexistent";

    fn resolve_with(passbox: &str, op: &str, value: &str) -> anyhow::Result<String> {
        resolve_as(passbox, op, "orch test (test.key)", value)
    }

    fn stub(dir: &Path, name: &str, script: &str) -> String {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn a_plain_value_is_used_as_written() {
        assert_eq!(resolve_with(MISSING, MISSING, "plain").unwrap(), "plain");
        assert_eq!(resolve_with(MISSING, MISSING, "a${B}c").unwrap(), "a${B}c");
    }

    #[test]
    fn an_env_reference_reads_the_variable() {
        // A name no other test sets, so parallel tests cannot race on it
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::set_var("ORCH_SECRET_REF_TEST_SET", "from-env") };
        assert_eq!(
            resolve_with(MISSING, MISSING, "${ORCH_SECRET_REF_TEST_SET}").unwrap(),
            "from-env"
        );
        let err = resolve_with(MISSING, MISSING, "${ORCH_SECRET_REF_TEST_UNSET}")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("ORCH_SECRET_REF_TEST_UNSET is unset or empty"),
            "{err}"
        );
        assert_eq!(env_name("${A-B}"), None);
        assert_eq!(env_name("${}"), None);
    }

    #[test]
    fn a_passbox_reference_reads_the_first_line() {
        let dir = tempfile::tempdir().unwrap();
        let bin = stub(
            dir.path(),
            "passbox",
            r#"[ "$1 $2 $3 $4 $5" = "exec --stdin orch/relay-token -- /bin/cat" ] && printf 's3cret\nnote: x\n'"#,
        );
        assert_eq!(
            resolve_with(&bin, MISSING, "passbox:orch/relay-token").unwrap(),
            "s3cret"
        );
    }

    #[test]
    fn a_passbox_read_names_the_command_and_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let bin = stub(dir.path(), "passbox", r#"printf '%s\n' "$PASSBOX_AGENT""#);
        let agent = agent("orch notify", "channels.telegram.bot_token");
        assert_eq!(agent, "orch notify (channels.telegram.bot_token)");
        assert_eq!(
            resolve_as(&bin, MISSING, &agent, "passbox:orch/telegram").unwrap(),
            "orch notify (channels.telegram.bot_token)"
        );
    }

    #[test]
    fn a_failed_or_empty_passbox_read_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let err = resolve_with(
            &stub(dir.path(), "passbox", "echo 'error: denied' >&2; exit 1"),
            MISSING,
            "passbox:x",
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("passbox could not read x: error: denied"),
            "{err}"
        );
        let empty = tempfile::tempdir().unwrap();
        assert!(
            resolve_with(&stub(empty.path(), "passbox", "true"), MISSING, "passbox:x").is_err()
        );
    }

    #[test]
    fn an_op_reference_reads_the_field() {
        let dir = tempfile::tempdir().unwrap();
        let bin = stub(
            dir.path(),
            "op",
            r#"[ "$1 $2 $3" = "read --no-newline op://Private/orch-relay/credential" ] && printf s3cret"#,
        );
        assert_eq!(
            resolve_with(MISSING, &bin, "op://Private/orch-relay/credential").unwrap(),
            "s3cret"
        );
    }

    #[test]
    fn a_failed_or_missing_op_read_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let err = resolve_with(
            MISSING,
            &stub(dir.path(), "op", "echo 'error: not signed in' >&2; exit 1"),
            "op://Private/item/field",
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("op could not read op://Private/item/field: error: not signed in"),
            "{err}"
        );
        let empty = tempfile::tempdir().unwrap();
        assert!(
            resolve_with(
                MISSING,
                &stub(empty.path(), "op", "true"),
                "op://Private/item/field"
            )
            .is_err()
        );
        let missing = resolve_with(MISSING, MISSING, "op://Private/item/field")
            .unwrap_err()
            .to_string();
        assert!(
            missing.contains("op is not installed or not on PATH"),
            "{missing}"
        );
    }
}
