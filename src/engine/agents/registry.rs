//! What orch knows about each agent name. A fact about a name is a row here, and a fact about
//! an output format is a method on its [`AgentRunner`]. A wrapper script around a CLI has no row:
//! the config names it as `runner:process`, such as `claude:kimi`

use super::AgentRunner;
use super::claude::ClaudeRunner;
use super::codex::CodexRunner;
use super::grok::GrokRunner;
use super::opencode::OpenCodeRunner;
use crate::config;
use crate::engine;
use std::path::{Path, PathBuf};

/// The runner type that builds an agent's command line and reads its output
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cli {
    Claude,
    Codex,
    OpenCode,
    Grok,
}

/// One agent name and the facts that belong to the name
#[derive(Debug, Clone, Copy)]
pub struct AgentSpec {
    name: &'static str,
    cli: Cli,
    /// Its runner takes a binary name, so a wrapper script can stand in for the CLI
    wraps: bool,
    /// The CLI takes `--session-id` for a new session and `--resume` to continue it
    pub sessions: bool,
    /// It runs Claude Code's CLI, and so honours a tool allowlist
    pub claude_compatible: bool,
    /// Env vars that hold the login, so a set one counts as signed in
    pub login_env: &'static [&'static str],
    /// Arguments of a status command that exits without opening a session
    pub login_status: Option<&'static [&'static str]>,
    /// Credential files, each as path segments under the home directory
    credential_files: &'static [&'static [&'static str]],
    /// A folder under `$XDG_DATA_HOME` and `$XDG_CONFIG_HOME` that also holds an `auth.json`
    pub xdg_auth_dir: Option<&'static str>,
}

const NO_LOGIN: AgentSpec = AgentSpec {
    name: "",
    cli: Cli::Claude,
    wraps: false,
    sessions: false,
    claude_compatible: false,
    login_env: &[],
    login_status: None,
    credential_files: &[],
    xdg_auth_dir: None,
};

const AGENTS: &[AgentSpec] = &[
    AgentSpec {
        name: "claude",
        wraps: true,
        sessions: true,
        claude_compatible: true,
        login_env: &["ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"],
        login_status: Some(&["auth", "status", "--text"]),
        credential_files: &[&[".claude", ".credentials.json"]],
        ..NO_LOGIN
    },
    AgentSpec {
        name: "codex",
        cli: Cli::Codex,
        login_env: &["OPENAI_API_KEY", "CODEX_API_KEY", "CODEX_ACCESS_TOKEN"],
        login_status: Some(&["login", "status"]),
        credential_files: &[&[".codex", "auth.json"]],
        ..NO_LOGIN
    },
    AgentSpec {
        name: "opencode",
        cli: Cli::OpenCode,
        credential_files: &[
            &[".local", "share", "opencode", "auth.json"],
            &[".config", "opencode", "auth.json"],
        ],
        xdg_auth_dir: Some("opencode"),
        ..NO_LOGIN
    },
    AgentSpec {
        name: "grok",
        cli: Cli::Grok,
        sessions: true,
        login_env: &["XAI_API_KEY"],
        credential_files: &[&[".grok", "auth.json"]],
        ..NO_LOGIN
    },
];

impl AgentSpec {
    /// The credential files under `home`
    pub fn credential_paths(&self, home: &Path) -> Vec<PathBuf> {
        self.credential_files
            .iter()
            .map(|segments| {
                segments
                    .iter()
                    .fold(home.to_path_buf(), |path, s| path.join(s))
            })
            .collect()
    }

    /// This row for a wrapper script, which holds its own login
    fn wrapped(&self) -> Self {
        Self {
            login_env: &[],
            login_status: None,
            credential_files: &[],
            xdg_auth_dir: None,
            ..*self
        }
    }
}

/// One entry of `agents:` in the config
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry<'a> {
    /// A name as written: a CLI orch knows, or an unknown name that runs as Claude Code
    Name(&'a str),
    /// `runner:process`, such as `claude:kimi`: the `kimi` binary driven as Claude Code
    Wrapper {
        runner: &'static str,
        process: &'a str,
    },
    /// An entry orch does not route to, with the reason for the log
    Invalid(String),
}

impl Entry<'_> {
    /// The agent's name everywhere outside the `agents:` list. `None` for an invalid entry
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Name(name) | Self::Wrapper { process: name, .. } => Some(name),
            Self::Invalid(_) => None,
        }
    }
}

/// A name is one word of letters, digits, `.`, `_` and `-`. It goes into a shell command as
/// written, a `:` would read as `agent:model` elsewhere, and a leading `-` would read as a flag
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Read one `agents:` entry
pub fn parse_entry(entry: &str) -> Entry<'_> {
    let entry = entry.trim();
    let Some((runner, process)) = entry.split_once(':') else {
        if valid_name(entry) {
            return Entry::Name(entry);
        }
        return Entry::Invalid(format!("`{entry}` is not an agent name"));
    };
    let Some(row) = AGENTS.iter().find(|row| row.name == runner) else {
        return Entry::Invalid(format!(
            "`{entry}`: `{runner}` is not a CLI orch knows, write `claude:<process>` for a wrapper"
        ));
    };
    if !row.wraps {
        return Entry::Invalid(format!(
            "`{entry}`: `{runner}` cannot be wrapped, only `claude` takes another binary"
        ));
    }
    if !valid_name(process) {
        return Entry::Invalid(format!("`{entry}`: `{process}` is not a process name"));
    }
    if process == row.name {
        return Entry::Name(row.name);
    }
    if AGENTS.iter().any(|other| other.name == process) {
        return Entry::Invalid(format!(
            "`{entry}`: `{process}` is a CLI orch knows, list it as `{process}`"
        ));
    }
    Entry::Wrapper {
        runner: row.name,
        process,
    }
}

/// The agent names in `entries`, each once, without the entries orch does not route to
pub fn names(entries: &[String]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for entry in entries {
        if let Some(name) = parse_entry(entry).name()
            && !names.iter().any(|have| have == name)
        {
            names.push(name.to_string());
        }
    }
    names
}

/// Why each invalid entry in `entries` is skipped, for one warning at startup and on reload
pub fn problems(entries: &[String]) -> Vec<String> {
    entries
        .iter()
        .filter_map(|entry| match parse_entry(entry) {
            Entry::Invalid(reason) => Some(reason),
            _ => None,
        })
        .collect()
}

/// What the registry takes from the config
#[derive(Debug, Default)]
struct Configured {
    /// The `agents:` entries as written
    entries: Vec<String>,
    /// `workflow.done_without_result`
    done_without_result: Vec<String>,
}

impl Configured {
    fn read() -> Self {
        Self {
            entries: engine::configured_agent_entries(),
            done_without_result: config::get_list("workflow.done_without_result")
                .unwrap_or_default(),
        }
    }

    /// Unit tests get an empty config here, so a test never depends on the operator's file.
    /// A test that needs entries passes its own `Configured`
    fn current() -> Self {
        if cfg!(test) {
            return Self::default();
        }
        Self::read()
    }

    /// The row of the runner that the config names for the process `name`
    fn wrapper(&self, name: &str) -> Option<AgentSpec> {
        let runner = self
            .entries
            .iter()
            .find_map(|entry| match parse_entry(entry) {
                Entry::Wrapper { runner, process } if process == name => Some(runner),
                _ => None,
            })?;
        AGENTS
            .iter()
            .find(|row| row.name == runner)
            .map(AgentSpec::wrapped)
    }

    fn spec(&self, name: &str) -> Option<AgentSpec> {
        if let Some(row) = AGENTS.iter().find(|row| row.name == name) {
            return Some(*row);
        }
        self.wrapper(name)
    }

    /**
     * Env vars that hold the agent's login. A wrapper has no row to list them, so its variable
     * is its process name in capitals with `_API_KEY`, which is what a wrapper script reads:
     * `kimi` keeps `KIMI_API_KEY`
     **/
    fn login_env(&self, name: &str) -> Vec<String> {
        if let Some(row) = AGENTS.iter().find(|row| row.name == name) {
            return row.login_env.iter().map(ToString::to_string).collect();
        }
        if self.wrapper(name).is_none() {
            return Vec::new();
        }
        let prefix: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect();
        vec![format!("{prefix}_API_KEY")]
    }

    /// The Claude Code runner for `binary`, lenient about a missing result line when the
    /// config lists the agent under `workflow.done_without_result`
    fn claude_runner(&self, binary: &str) -> ClaudeRunner {
        let lenient = self.done_without_result.iter().any(|agent| agent == binary);
        ClaudeRunner::new(binary).done_without_result(lenient)
    }

    /// The runner for `name`. An unknown name gets the Claude Code runner under its own name
    fn runner(&self, name: &str) -> Box<dyn AgentRunner> {
        let Some(spec) = self.spec(name) else {
            tracing::warn!(
                agent = name,
                "unknown agent, using claude-compatible runner"
            );
            return Box::new(self.claude_runner(name));
        };
        match spec.cli {
            Cli::Claude => Box::new(self.claude_runner(name)),
            Cli::Codex => Box::new(CodexRunner),
            Cli::OpenCode => Box::new(OpenCodeRunner::new()),
            Cli::Grok => Box::new(GrokRunner),
        }
    }
}

/// The facts for `name`: its own row, or its runner's row when the config lists it as a
/// wrapper. `None` for a name orch does not know
pub fn spec(name: &str) -> Option<AgentSpec> {
    if let Some(row) = AGENTS.iter().find(|row| row.name == name) {
        return Some(*row);
    }
    Configured::current().wrapper(name)
}

/// Env vars that hold an agent's login, so a set one counts as signed in
pub fn login_env(name: &str) -> Vec<String> {
    Configured::current().login_env(name)
}

/// The runner for `name`. An unknown name gets the Claude Code runner under its own name
pub fn runner(name: &str) -> Box<dyn AgentRunner> {
    Configured::current().runner(name)
}

/// [`runner`] from the config files, for the one test that checks the config keys are read
#[cfg(test)]
pub(crate) fn runner_from_config(name: &str) -> Box<dyn AgentRunner> {
    Configured::read().runner(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configured(entries: &[&str], done_without_result: &[&str]) -> Configured {
        Configured {
            entries: entries.iter().map(ToString::to_string).collect(),
            done_without_result: done_without_result
                .iter()
                .map(ToString::to_string)
                .collect(),
        }
    }

    #[test]
    fn every_name_is_listed_once() {
        for spec in AGENTS {
            let count = AGENTS
                .iter()
                .filter(|other| other.name == spec.name)
                .count();
            assert_eq!(count, 1, "{} is listed {count} times", spec.name);
            assert!(!spec.name.is_empty(), "a row has no name");
        }
    }

    #[test]
    fn a_known_name_gets_its_own_runner() {
        for spec in AGENTS {
            assert_eq!(runner(spec.name).name(), spec.name);
        }
        assert_eq!(runner("unknown-agent").name(), "unknown-agent");
    }

    #[test]
    fn an_unknown_name_has_no_row() {
        assert!(spec("unknown-agent").is_none());
        assert!(spec("").is_none());
    }

    #[test]
    fn an_entry_is_a_name_or_a_wrapper() {
        assert_eq!(parse_entry("claude"), Entry::Name("claude"));
        assert_eq!(parse_entry(" kimi "), Entry::Name("kimi"));
        assert_eq!(parse_entry("My_agent-2.1"), Entry::Name("My_agent-2.1"));
        assert_eq!(
            parse_entry("claude:kimi"),
            Entry::Wrapper {
                runner: "claude",
                process: "kimi"
            }
        );
        // A CLI that wraps itself is that CLI
        assert_eq!(parse_entry("claude:claude"), Entry::Name("claude"));
    }

    #[test]
    fn an_entry_orch_cannot_route_to_is_invalid() {
        for (entry, reason) in [
            ("codex:mine", "`codex` cannot be wrapped"),
            ("nothing:mine", "`nothing` is not a CLI orch knows"),
            ("claude:", "`` is not a process name"),
            ("claude:foo:bar", "`foo:bar` is not a process name"),
            ("claude:~/bin/kimi", "`~/bin/kimi` is not a process name"),
            ("claude:two words", "`two words` is not a process name"),
            ("claude:a;b", "`a;b` is not a process name"),
            ("claude:$(id)", "`$(id)` is not a process name"),
            ("claude:-rf", "`-rf` is not a process name"),
            ("kimi;ls", "is not an agent name"),
            (
                "claude:codex",
                "`codex` is a CLI orch knows, list it as `codex`",
            ),
            ("/usr/bin/claude", "is not an agent name"),
            ("", "is not an agent name"),
        ] {
            match parse_entry(entry) {
                Entry::Invalid(text) => assert!(text.contains(reason), "{entry}: {text}"),
                other => panic!("{entry} must be invalid, got {other:?}"),
            }
            assert_eq!(parse_entry(entry).name(), None, "{entry}");
        }
    }

    #[test]
    fn names_skip_invalid_entries_and_repeats() {
        let entries: Vec<String> = [
            "claude",
            "claude:kimi",
            "kimi",
            "claude:claude",
            "codex:mine",
            "grok",
        ]
        .iter()
        .map(ToString::to_string)
        .collect();
        assert_eq!(names(&entries), ["claude", "kimi", "grok"]);
        assert_eq!(problems(&entries).len(), 1);
        assert!(problems(&entries)[0].contains("codex:mine"));
    }

    #[test]
    fn a_wrapper_gets_its_runner_facts_and_no_login_files() {
        let config = configured(&["claude", "claude:kimi"], &[]);
        let kimi = config.spec("kimi").expect("the config lists kimi");
        assert!(kimi.sessions && kimi.claude_compatible);
        assert!(kimi.login_status.is_none());
        assert!(kimi.credential_paths(Path::new("/home/ada")).is_empty());
        assert_eq!(config.runner("kimi").name(), "kimi");

        // A bare name is not a wrapper
        assert!(configured(&["minimax"], &[]).spec("minimax").is_none());
    }

    #[test]
    fn a_wrapper_keeps_the_key_variable_named_after_it() {
        let config = configured(&["claude:kimi", "claude:my-glm"], &[]);
        assert_eq!(config.login_env("kimi"), ["KIMI_API_KEY"]);
        assert_eq!(config.login_env("my-glm"), ["MY_GLM_API_KEY"]);
        assert_eq!(
            config.login_env("claude"),
            ["ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"]
        );
        // An unknown bare name has no login orch knows
        assert!(config.login_env("minimax").is_empty());
    }

    const NO_RESULT: &str = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"looked at the code"}]}}"#;

    #[test]
    fn done_without_result_reaches_the_listed_agent_only() {
        let config = configured(&["claude", "claude:kimi"], &["kimi", "glm"]);
        assert!(config.runner("kimi").parse_response(NO_RESULT).is_ok());
        // A bare unknown name in the list gets it too
        assert!(config.runner("glm").parse_response(NO_RESULT).is_ok());
        assert!(config.runner("claude").parse_response(NO_RESULT).is_err());
        assert!(config.runner("other").parse_response(NO_RESULT).is_err());
    }

    #[test]
    fn a_unit_test_reads_no_config() {
        let current = Configured::current();
        assert!(current.entries.is_empty() && current.done_without_result.is_empty());
    }
}
