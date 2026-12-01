//! Leak detection for agent output before it is posted to GitHub. It uses the strict rules of
//! `secret-redact`, so a low-confidence pattern blocks a post as much as a known token does

pub mod passbox_grant;
pub mod secret_ref;

use secret_redact::Finding;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::sync::RwLock;

/// The rule named for a secret orch handed out itself, which no pattern would recognize
const KNOWN_RULE: &str = "orch-secret";

fn known() -> &'static RwLock<Vec<String>> {
    static KNOWN: OnceLock<RwLock<Vec<String>>> = OnceLock::new();
    KNOWN.get_or_init(Default::default)
}

/// Treat `value` as a secret from now on, for a token orch gives an agent, such as a passbox grant
pub fn register_secret(value: &str) {
    let mut values = known().write().unwrap_or_else(PoisonError::into_inner);
    if value.len() >= 8 && !values.iter().any(|v| v == value) {
        values.push(value.to_string());
    }
}

fn holds_known(text: &str) -> bool {
    known()
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .any(|v| text.contains(v.as_str()))
}

/// Every leaked secret in `text`, with its rule and line
pub fn scan(text: &str) -> Vec<Finding> {
    secret_redact::strict().scan(text)
}

/// Whether `text` holds anything that looks like a secret. Nothing is posted to GitHub when it does
pub fn has_leaks(text: &str) -> bool {
    secret_redact::strict().contains_secret(text) || holds_known(text)
}

/// `text` with every secret replaced by `[REDACTED:{rule}]`
pub fn redact(text: &str) -> String {
    let mut out = secret_redact::strict().redact(text).text;
    for value in known()
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
    {
        out = out.replace(value.as_str(), &format!("[REDACTED:{KNOWN_RULE}]"));
    }
    out
}

pub fn redact_posted_body(body: &str) -> String {
    if !has_leaks(body) {
        return body.to_string();
    }
    let leaks = scan(body);
    let mut rules: Vec<&str> = leaks.iter().map(|leak| leak.rule).collect();
    if holds_known(body) {
        rules.push(KNOWN_RULE);
    }
    let warning = format!(
        "\n\n> ⚠️ **Security Notice**: {} potential secret(s) detected and redacted: {}",
        rules.len(),
        rules.join(", ")
    );
    format!("{}{warning}", redact(body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_and_redacts_a_github_token() {
        let text = "export GITHUB_TOKEN=ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij";
        assert_eq!(scan(text)[0].rule, "github-pat");
        let redacted = redact(text);
        assert!(redacted.contains("[REDACTED:github-pat]"), "{redacted}");
        assert!(!redacted.contains("ghp_"), "{redacted}");
    }

    #[test]
    fn detects_private_keys_connection_strings_and_example_keys() {
        assert!(has_leaks(
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQ..."
        ));
        assert!(has_leaks(
            "DATABASE_URL=postgres://user:pass@host:5432/mydb"
        ));
        assert!(has_leaks("AWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE"));
    }

    #[test]
    fn clean_text_has_no_leaks() {
        let text = "This is normal agent output.\nFixed bug in parser.rs\nAll tests pass.";
        assert!(!has_leaks(text));
    }

    #[test]
    fn has_leaks_triggers_on_low_confidence_patterns() {
        let text = "password = \"some_long_config_value_that_is_16_chars\"";
        assert!(
            has_leaks(text),
            "generic_secret (low confidence) should trigger has_leaks"
        );

        let text = "Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0";
        assert!(
            has_leaks(text),
            "bearer_token (low confidence) should trigger has_leaks"
        );
    }
}
