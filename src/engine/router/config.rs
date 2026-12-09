//! Router configuration — loading, defaults, and model map.

use std::collections::HashMap;
use std::collections::HashSet;
use std::env;
use std::sync::OnceLock;

use super::weights::{AgentWeights, default_missing_weight};
use crate::config;
use crate::cooldown;
use crate::engine;
use crate::engine::agents::opencode;
use crate::engine::router::selection;
use serde::{Deserialize, Serialize};

/// Model tiers in ascending order
const COMPLEXITY_TIERS: [&str; 3] = ["simple", "medium", "complex"];

/// Minimum healthy agents threshold for graceful degradation.
/// When healthy agents fall below this number, dispatch switches to sequential mode.
pub fn min_healthy_agents_threshold() -> usize {
    config::get("dispatch.min_healthy_agents")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2)
}

/// Base delay in milliseconds between dispatches in sequential (degraded) mode.
pub fn sequential_dispatch_delay_ms() -> u64 {
    config::get("dispatch.sequential_delay_ms")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1000)
}

/// Lookback window (in hours) for the pre-emptive agent health check.
///
/// The health check queries `rate_limits` for events within this window.
/// Configurable via `dispatch.health_check_window_hours` (default: 6).
pub fn health_check_window_hours() -> u32 {
    config::get("dispatch.health_check_window_hours")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(cooldown::DEFAULT_HEALTH_CHECK_WINDOW_HOURS)
}

/// Minimum number of rate-limit events within the health check window to
/// consider an agent degraded.
///
/// A single transient 429 error shouldn't mark an agent degraded; we need
/// a pattern of repeated failures to detect genuine degradation. This
/// threshold is compared against the count of rate_limit events in the
/// `rate_limits` table within the health check window.
///
/// IMPORTANT: An agent with `rate_limit_count == 0` is NOT degraded by this
/// criterion — it must meet or exceed the threshold. The threshold should
/// be set to a value >= 2 to avoid false positives when there are no events.
///
/// Configurable via `dispatch.degraded_rate_limit_threshold` (default: 3).
pub fn degraded_rate_limit_threshold() -> i64 {
    config::get("dispatch.degraded_rate_limit_threshold")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(cooldown::DEFAULT_DEGRADED_RATE_LIMIT_THRESHOLD)
}

/// Base delay in milliseconds for exponential backoff between fallback retries.
pub fn retry_base_delay_ms() -> u64 {
    config::get("dispatch.retry_base_delay_ms")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10_000)
}

/// Maximum delay in milliseconds for exponential backoff between fallback retries.
pub fn retry_max_delay_ms() -> u64 {
    config::get("dispatch.retry_max_delay_ms")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(120_000)
}

/// Upper bound for router LLM timeout (seconds).
///
/// Routing is a short classification step and should fail fast so a single
/// slow model does not stall fallback to other healthy agents.
pub const MAX_ROUTER_TIMEOUT_SECS: u64 = 45;

/// With weighted round robin, an agent whose routing weight decays below this
/// value is skipped during pre-emptive routability checks.
pub const SKIP_LIMITED_THRESHOLD: f64 = 0.3;

/// Maximum number of tasks to route per tick. Prevents blocking the tick loop
/// when multiple tasks are queued simultaneously (e.g., cron jobs). Each routing
/// operation involves an LLM call taking 10-45 seconds, so routing N tasks
/// sequentially would block for N×LLM-latency seconds.
///
/// Configurable via `router.max_tasks_per_tick` (default: 1).
pub fn max_tasks_per_routing_tick() -> usize {
    config::get("router.max_tasks_per_tick")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

/// Default agents to check in PATH. An agent that is not installed is skipped during routing,
/// and `agents:` in `config.yml` replaces this list
pub const DEFAULT_AGENTS: &[&str] = &["claude", "codex", "opencode", "grok"];

/// Router configuration.
#[derive(Debug, Clone)]
pub struct RouterConfig {
    /// Routing mode: "llm", "local", "round_robin", or "profile"
    ///
    /// - "llm": Use cloud LLMs for routing (default, supports pool-based routing)
    /// - "local": Use local Ollama model for routing
    /// - "round_robin": Distribute tasks evenly across available agents
    /// - "profile": Select a named profile, with ordinary round-robin fallback
    pub mode: String,
    /// Named agent/model/effort choices used by profile mode.
    pub profiles: HashMap<String, NamedProfile>,
    pub profiles_error: Option<String>,
    /// Which agent performs routing (default: "claude")
    pub router_agent: String,
    /// Model for routing (default: "haiku")
    pub router_model: String,
    /// Timeout for routing LLM call in seconds
    pub timeout_seconds: u64,
    /// Fallback executor if routing fails
    pub fallback_executor: String,
    /// Configurable agent list (checked against PATH at runtime)
    pub agents: Vec<String>,
    /// Max LLM routing attempts before falling back to round-robin
    pub max_route_attempts: u32,
    /// Default tools allowed
    pub allowed_tools: Vec<String>,
    /// Model map for complexity levels.
    /// Each entry is a pool of models; one is selected randomly (skipping cooled ones) per dispatch.
    /// A single-model pool `vec!["model"]` behaves identically to the old string format.
    pub model_map: HashMap<String, HashMap<String, Vec<String>>>,
    /// Enable weighted round-robin routing based on rate limit capacity.
    /// When true, agents that hit rate limits get fewer tasks.
    pub weighted_round_robin: bool,
    /// Pool of `agent:model` entries to round-robin the router LLM call.
    /// When empty, a single-entry pool is derived from `router_agent:router_model`.
    /// Special value `opencode:free` is expanded at startup via `opencode models`.
    pub pool: Vec<String>,
    /// Fallback `agent:model` when all pool entries are cooled or fail.
    /// When empty, defaults to `router_agent:router_model`.
    pub fallback: String,
    /// Penalty weight applied when the LLM routes a task to itself (the routing agent).
    ///
    /// Range: `0.0` (always redirect away from router agent) to `1.0` (no penalty, default).
    /// When `< 1.0` and the LLM selects its own agent, the router probabilistically
    /// redirects to another available agent, reducing self-routing bias.
    ///
    /// Example: `0.5` means ~50% of self-routed tasks are redirected to another agent.
    pub self_routing_penalty: f64,
    /// Configurable base weights per agent.
    ///
    /// Higher weight = more tasks routed to this agent. Agents without an explicit
    /// weight default to 1.0. The weighted selection normalizes these into
    /// probabilities, so `{claude: 0.6, grok: 0.03}` means claude gets ~95%
    /// of tasks when both are available.
    ///
    /// Set in `config.yml` under `router.weights`:
    /// ```yaml
    /// router:
    ///   weights:
    ///     claude: 0.6
    ///     codex: 0.2
    ///     opencode: 0.15
    ///     grok: 0.05
    /// ```
    pub weights: HashMap<String, f64>,
    /// Per-agent base backoff overrides (seconds). Agents not listed use the
    /// default BACKOFF_BASE_SECS (5 minutes). Configure as `router.backoff_base.{agent}`.
    ///
    /// Example: set `router.backoff_base.opencode: 600` for a 10-minute base
    /// instead of the default 5-minute base (useful for agents with higher
    /// failure rates like opencode at 24.8%).
    pub agent_backoff_bases: HashMap<String, i64>,
    /// Maximum number of tasks to route per tick. Prevents blocking the tick loop
    /// when multiple tasks are queued simultaneously (e.g., cron jobs). Each routing
    /// operation involves an LLM call taking 10-45 seconds, so routing N tasks
    /// sequentially would block for N×LLM-latency seconds.
    ///
    /// Configurable via `router.max_tasks_per_tick` (default: 1).
    pub max_tasks_per_tick: usize,
    /// Ollama base URL for local routing (default: "http://localhost:11434").
    pub ollama_url: String,
    /// Ollama model name for routing (default: "qwen2.5-coder:3b-instruct").
    pub ollama_model: String,
    /// Timeout for Ollama HTTP call in seconds (default: 30).
    pub ollama_timeout_seconds: u64,
}

/// Parse an `agent:model` pool entry string, splitting on the first colon.
///
/// Examples:
/// - `"claude:haiku"` → `("claude", "haiku")`
/// - `"opencode:github-copilot/gpt-5-mini"` → `("opencode", "github-copilot/gpt-5-mini")`
/// - `"claude"` → `("claude", "")`
pub fn parse_pool_entry(entry: &str) -> (String, String) {
    if let Some(colon_pos) = entry.find(':') {
        let agent = entry[..colon_pos].to_string();
        let model = entry[colon_pos + 1..].to_string();
        // Normalize trailing slashes in model part (defense-in-depth for bug #1507)
        let model = RouterConfig::normalize_model_identifier(&model);
        (agent, model)
    } else {
        (entry.to_string(), String::new())
    }
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self {
            mode: "round_robin".to_string(),
            profiles: HashMap::new(),
            profiles_error: None,
            router_agent: "claude".to_string(),
            // Empty passes no `--model`, so the router agent's CLI uses its own default
            router_model: String::new(),
            timeout_seconds: 45,
            fallback_executor: "codex".to_string(),
            agents: DEFAULT_AGENTS.iter().map(ToString::to_string).collect(),
            max_route_attempts: 3,
            pool: vec![],
            fallback: String::new(),
            self_routing_penalty: 1.0,
            weights: HashMap::new(),
            allowed_tools: vec![
                "yq".to_string(),
                "jq".to_string(),
                "bash".to_string(),
                "just".to_string(),
                "git".to_string(),
                "rg".to_string(),
                "sed".to_string(),
                "awk".to_string(),
                "python3".to_string(),
                "node".to_string(),
                "npm".to_string(),
                "bun".to_string(),
            ],
            // model_map is intentionally empty — config.yml is the sole source of truth.
            // Hardcoded models cause "Model not found" failures when the model does not
            // exist for a particular agent (e.g. anthropic/ prefixed models for opencode).
            model_map: HashMap::new(),
            weighted_round_robin: false,
            agent_backoff_bases: HashMap::new(),
            max_tasks_per_tick: 1,
            ollama_url: "http://localhost:11434".to_string(),
            ollama_model: "qwen2.5-coder:3b-instruct".to_string(),
            ollama_timeout_seconds: 30,
        }
    }
}

impl RouterConfig {
    pub fn has_agents(&self) -> bool {
        !self.agents.is_empty()
    }

    pub fn has_agent(&self, agent: &str) -> bool {
        self.agents.iter().any(|a| a == agent)
    }

    pub fn has_weights(&self) -> bool {
        !self.weights.is_empty()
    }

    /// The fallback executor routes round-robin instead of naming an agent
    pub fn falls_back_to_round_robin(&self) -> bool {
        self.fallback_executor == "round_robin"
    }

    /// `agent` when it is configured, else the fallback executor, else the first configured agent
    pub fn executor_for(&self, agent: String) -> String {
        if self.has_agent(&agent) {
            agent
        } else if self.fallback_executor.is_empty() {
            self.agents.first().cloned().unwrap_or_default()
        } else {
            self.fallback_executor.clone()
        }
    }

    /// The named routing profile, checked against the configured agents
    pub fn profile(&self, name: &str) -> anyhow::Result<&NamedProfile> {
        let selection = self
            .profiles
            .get(name)
            .ok_or_else(|| anyhow::anyhow!("unknown routing profile: {name}"))?;
        selection
            .validate(&self.agents)
            .map_err(|err| anyhow::anyhow!("routing profile {name}: {err}"))?;
        Ok(selection)
    }

    /// Routing weights seeded with the configured weights for `available` agents
    pub fn agent_weights(&self, available: &[String]) -> AgentWeights {
        let mut weights = AgentWeights {
            base_weights: self.weights.clone(),
            ..Default::default()
        };
        weights.ensure_agents_with_weights(available, &self.weights);
        if self.has_weights() {
            tracing::info!(weights = ?self.weights, "configured agent routing weights");
        }
        weights
    }

    /// The agent list and weights the routing prompt shows, for `agents` or the configured ones
    pub fn prompt_agents(&self, agents: Option<&[String]>) -> (String, String) {
        let agents = agents.unwrap_or(&self.agents);
        let weights = if self.weights.is_empty() {
            "No weights configured — distribute evenly.".to_string()
        } else {
            agents
                .iter()
                .map(|a| {
                    let w = self
                        .weights
                        .get(a)
                        .copied()
                        .unwrap_or_else(|| default_missing_weight(&self.weights));
                    format!("{a}: {w}")
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        (agents.join(", "), weights)
    }

    /// Load configuration from config files.
    pub fn from_config() -> Self {
        let mut config = Self::default();

        // Try to load from config
        if let Ok(mode) = config::get("router.mode")
            && (mode == "round_robin" || mode == "llm" || mode == "local" || mode == "profile")
        {
            config.mode = mode;
        }

        if let Ok(raw) = config::get("profiles") {
            match serde_norway::from_str(&raw) {
                Ok(profiles) => config.profiles = profiles,
                Err(err) => config.profiles_error = Some(err.to_string()),
            }
        }

        if let Ok(agent) = config::get("router.agent")
            && !agent.is_empty()
        {
            config.router_agent = agent;
        }

        if let Ok(model) = config::get("router.model")
            && !model.is_empty()
        {
            config.router_model = RouterConfig::normalize_model_identifier(&model);
        }

        if let Ok(timeout) = config::get("router.timeout_seconds")
            && let Ok(secs) = timeout.parse::<u64>()
        {
            let clamped = secs.min(MAX_ROUTER_TIMEOUT_SECS);
            if clamped != secs {
                static TIMEOUT_CLAMP_WARNED: OnceLock<()> = OnceLock::new();
                TIMEOUT_CLAMP_WARNED.get_or_init(|| {
                    tracing::warn!(
                        configured_secs = secs,
                        applied_secs = clamped,
                        max_secs = MAX_ROUTER_TIMEOUT_SECS,
                        "router.timeout_seconds is too high; clamping to keep routing responsive"
                    );
                });
            }
            config.timeout_seconds = clamped;
        }

        if let Ok(fallback) = config::get("router.fallback_executor")
            && !fallback.is_empty()
        {
            config.fallback_executor = fallback;
        }

        // Parse agents list from top-level `agents:` config key
        config.agents = engine::configured_agents();

        // Temporary operational toggle: allow disabling agents without editing
        // config files. Controlled by ORCH_EXCLUDE_AGENTS env var (comma-separated
        // list of agent names to exclude from routing). This keeps changes reversible
        // (unset the env var to restore behavior) and avoids editing user config files.
        // Example: ORCH_EXCLUDE_AGENTS=codex,some-other-agent
        let exclude_agents = env::var("ORCH_EXCLUDE_AGENTS")
            .map(|v| {
                v.split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if !exclude_agents.is_empty() {
            let original_len = config.agents.len();
            config.agents.retain(|a| !exclude_agents.contains(a));
            let removed_count = original_len - config.agents.len();
            if removed_count > 0 {
                tracing::warn!(
                    "ORCH_EXCLUDE_AGENTS={}: temporarily removing {} agent(s) from router",
                    exclude_agents.join(","),
                    removed_count
                );
            }
        }

        if let Ok(max_attempts) = config::get("router.max_route_attempts")
            && let Ok(n) = max_attempts.parse::<u32>()
        {
            config.max_route_attempts = n;
        }

        // Parse allowed_tools as comma-separated or YAML array
        if let Ok(tools_str) = config::get("router.allowed_tools")
            && !tools_str.is_empty()
            && tools_str != "[]"
        {
            // Try to parse as JSON/YAML array first
            if let Ok(tools_arr) = serde_json::from_str::<Vec<String>>(&tools_str) {
                config.allowed_tools = tools_arr;
            } else {
                // Fall back to comma-separated
                config.allowed_tools = tools_str
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
        }

        // Parse weighted_round_robin
        if let Ok(val) = config::get("router.weighted_round_robin") {
            config.weighted_round_robin = val == "true" || val == "1";
        }

        // Parse self_routing_penalty
        if let Ok(val) = config::get("router.self_routing_penalty")
            && let Ok(penalty) = val.parse::<f64>()
        {
            config.self_routing_penalty = penalty.clamp(0.0, 1.0);
        }

        // Parse per-agent weights from router.weights.<agent>
        for agent in &config.agents {
            let key = format!("router.weights.{agent}");
            if let Ok(val) = config::get(&key)
                && let Ok(w) = val.parse::<f64>()
            {
                config.weights.insert(agent.clone(), w.max(0.0));
            }
        }

        // Parse per-agent backoff base seconds from router.backoff_base.<agent>
        for agent in &config.agents {
            let key = format!("router.backoff_base.{agent}");
            if let Ok(val) = config::get(&key)
                && let Ok(secs) = val.parse::<i64>()
            {
                config.agent_backoff_bases.insert(agent.clone(), secs);
            }
        }

        // Parse max_tasks_per_tick
        if let Ok(val) = config::get("router.max_tasks_per_tick")
            && let Ok(n) = val.parse::<usize>()
            && n > 0
        {
            config.max_tasks_per_tick = n;
        }

        // Parse pool: list of "agent:model" entries.
        // `config::get_list()` returns Ok(vec![]) when the key is missing, so we
        // can't rely on `is_ok()` to indicate presence.
        match config::get_list("router.pool") {
            Ok(pool_list) if !pool_list.is_empty() => {
                config.pool = pool_list;
            }
            _ => {
                // Accept comma-separated string lists: "a,b,c"
                if let Ok(pool_raw) = config::get("router.pool") {
                    let parsed = pool_raw
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>();
                    if !parsed.is_empty() {
                        config.pool = parsed;
                    }
                }
            }
        }

        // Parse fallback: single "agent:model" entry
        if let Ok(fallback) = config::get("router.fallback")
            && !fallback.is_empty()
        {
            config.fallback = fallback;
        }

        // Load top-level model shorthand from config (models.{agent}).
        //
        // These candidates apply to every complexity tier by default. More
        // specific model_map.{complexity}.{agent} entries below override the
        // shorthand for that one tier.
        let known_agents = engine::configured_agents();
        let known_complexities = ["simple", "medium", "complex", "review"];
        for agent in &known_agents {
            let key = format!("models.{agent}");
            if let Some(models) = Self::read_model_pool_from_config(&key) {
                for complexity in known_complexities {
                    config
                        .model_map
                        .entry(complexity.to_string())
                        .or_default()
                        .insert(agent.clone(), models.clone());
                }
            }
        }

        // Load model_map overrides from config (model_map.{complexity}.{agent})
        // Value may be a single string ("model-name") or a JSON array (["m1","m2"]).
        // Iterate over all known complexity tiers regardless of what is in model_map —
        // the Default impl has no hardcoded entries, so iterating over keys() would be a no-op.
        for complexity in known_complexities {
            for agent in &known_agents {
                let key = format!("model_map.{complexity}.{agent}");
                if let Some(models) = Self::read_model_pool_from_config(&key) {
                    config
                        .model_map
                        .entry(complexity.to_string())
                        .or_default()
                        .insert(agent.clone(), models);
                }
            }
        }

        // Startup config hygiene: warn about and prune opencode model_map entries that
        // the provider catalog does not currently list.  Running this at load time avoids
        // dispatching unavailable models during routing — the dynamic filter in
        // `expanded_model_pool` also catches these, but fails open when discovery returns
        // empty (e.g. during a background cache refresh), allowing stale models through.
        // Reading the catalog costs an `opencode models` run, so only configs that can
        // reach opencode pay for it
        let discovered_opencode = if config.uses_opencode() {
            opencode::discover_opencode_models()
        } else {
            Vec::new()
        };
        if !discovered_opencode.is_empty() {
            let discovered: HashSet<String> = discovered_opencode.into_iter().collect();
            for complexity in known_complexities {
                if let Some(agent_models) = config.model_map.get(complexity)
                    && let Some(models) = agent_models.get("opencode")
                {
                    for model in models {
                        if model != "opencode:free" && !discovered.contains(model) {
                            tracing::warn!(
                                complexity,
                                model,
                                "opencode model from config not present in provider model list; pruning from dispatch pool"
                            );
                        }
                    }
                }
            }
            let pruned =
                Self::prune_unavailable_opencode_models(&mut config.model_map, &discovered);
            if pruned > 0 {
                tracing::info!(
                    pruned_count = pruned,
                    "model_pruned_unavailable: removed opencode models absent from provider catalog"
                );
            }
        }

        // Parse Ollama-specific config for local routing mode
        if let Ok(url) = config::get("router.ollama_url")
            && !url.is_empty()
        {
            config.ollama_url = url;
        }
        if let Ok(model) = config::get("router.ollama_model")
            && !model.is_empty()
        {
            config.ollama_model = model;
        }
        if let Ok(timeout) = config::get("router.ollama_timeout_seconds")
            && let Ok(secs) = timeout.parse::<u64>()
            && secs > 0
        {
            config.ollama_timeout_seconds = secs;
        }

        config
    }

    /// Return the effective pool — the configured pool, or a single-entry pool from `router_agent:router_model`.
    pub fn effective_pool(&self) -> Vec<String> {
        if self.pool.is_empty() {
            vec![format!("{}:{}", self.router_agent, self.router_model)]
        } else {
            self.pool.clone()
        }
    }

    /// Return the effective fallback entry — the configured fallback, or `router_agent:router_model`.
    pub fn effective_fallback(&self) -> String {
        if self.fallback.is_empty() {
            format!("{}:{}", self.router_agent, self.router_model)
        } else {
            self.fallback.clone()
        }
    }

    /// Check if a model identifier looks syntactically valid.
    /// Rejects empty strings, strings ending with slash, and strings with whitespace.
    fn is_valid_model_identifier(model: &str) -> bool {
        if model.is_empty() {
            return false;
        }
        // Reject trailing slash (e.g., "opus/")
        if model.ends_with('/') {
            return false;
        }
        // Reject whitespace
        if model.chars().any(char::is_whitespace) {
            return false;
        }
        // Ensure that if there is a slash, both parts are non-empty
        if let Some(slash_pos) = model.find('/') {
            let before = &model[..slash_pos];
            let after = &model[slash_pos + 1..];
            if before.is_empty() || after.is_empty() {
                return false;
            }
        }
        true
    }

    /// Normalize a model identifier by stripping trailing slashes.
    /// This is a defense-in-depth measure to handle edge cases where
    /// a model string might have been incorrectly formatted.
    pub fn normalize_model_identifier(model: &str) -> String {
        model.trim_end_matches('/').to_string()
    }

    /// The models listed for the agent under `models:` in the config, empty when it has none.
    pub fn configured_models(agent: &str) -> Vec<String> {
        Self::read_model_pool_from_config(&format!("models.{agent}")).unwrap_or_default()
    }

    fn read_model_pool_from_config(key: &str) -> Option<Vec<String>> {
        match config::get_list(key) {
            Ok(list) => {
                if !list.is_empty() {
                    return Some(
                        list.iter()
                            .map(|m| RouterConfig::normalize_model_identifier(m))
                            .collect(),
                    );
                }
            }
            _ => {
                if let Ok(val) = config::get(key)
                    && !val.is_empty()
                {
                    return Some(vec![RouterConfig::normalize_model_identifier(&val)]);
                }
            }
        }

        None
    }

    fn expanded_model_pool(&self, agent: &str, complexity: &str) -> Option<Vec<String>> {
        let pool = self.model_map.get(complexity)?.get(agent)?;
        if pool.is_empty() {
            return Some(Vec::new());
        }

        let mut expanded_pool = Vec::new();
        let mut has_free = false;

        for model in pool {
            // Normalize the model identifier first to handle edge cases like trailing slashes
            let normalized = Self::normalize_model_identifier(model);
            if normalized == "opencode:free" {
                has_free = true;
            } else if Self::is_valid_model_identifier(&normalized) {
                expanded_pool.push(normalized);
            } else {
                tracing::debug!(agent, model, "skipping invalid model identifier in config");
            }
        }

        if has_free {
            expanded_pool.extend(opencode::discover_free_opencode_models());
        }

        // Also filter out invalid discovered free models (should be valid but just in case)
        expanded_pool.retain(|m| Self::is_valid_model_identifier(m));

        // For opencode, filter configured entries against the provider model catalog
        // when available. This proactively avoids dispatching non-existent model IDs.
        if agent == "opencode" {
            let discovered = opencode::discover_opencode_models();
            if !discovered.is_empty() {
                let discovered_set: HashSet<String> = discovered.into_iter().collect();
                expanded_pool.retain(|m| discovered_set.contains(m));
            }
        }

        Some(expanded_pool)
    }

    pub(crate) fn model_pool_for_complexity(
        &self,
        agent: &str,
        complexity: &str,
    ) -> Option<Vec<String>> {
        self.expanded_model_pool(agent, complexity)
    }

    /// True when any complexity tier lists at least one model for `agent`
    pub(crate) fn agent_has_model_pool(&self, agent: &str) -> bool {
        ["simple", "medium", "complex", "review"]
            .iter()
            .any(|tier| {
                self.model_pool_for_complexity(agent, tier)
                    .is_some_and(|pool| !pool.is_empty())
            })
    }

    pub fn has_available_model_for_complexity(&self, agent: &str, complexity: &str) -> bool {
        match self.expanded_model_pool(agent, complexity) {
            None => false,
            Some(pool) => pool
                .iter()
                .any(|model| !cooldown::is_model_in_cooldown(agent, model)),
        }
    }

    /// True when `complexity` or any adjacent tier has a model out of cooldown, the same search
    /// `model_for_complexity_or_adjacent` runs
    pub fn has_available_model_in_any_tier(&self, agent: &str, complexity: &str) -> bool {
        Self::tier_search_order(complexity)
            .into_iter()
            .any(|tier| self.has_available_model_for_complexity(agent, tier))
    }

    /// Get the model for a given agent and complexity level.
    ///
    /// When the complexity tier has a pool of models, selects randomly using
    /// `task_id` as an entropy source and skips models currently in cooldown.
    /// Falls back to `pool[0]` if all models are cooled.
    ///
    /// Backward-compatible: a single-model pool always returns that model.
    pub fn model_for_complexity(
        &self,
        agent: &str,
        complexity: &str,
        task_id: &str,
    ) -> Option<String> {
        let expanded_pool = self.expanded_model_pool(agent, complexity)?;
        if expanded_pool.is_empty() {
            return None;
        }
        // Random starting index — varies per task_id to distribute across the pool
        let start = selection::simple_hash_index_for(expanded_pool.len(), task_id);
        // Walk the pool from start, skipping cooled and invalid models
        for i in 0..expanded_pool.len() {
            let model = &expanded_pool[(start + i) % expanded_pool.len()];
            // Safety check: skip invalid identifiers (should already be filtered)
            if !Self::is_valid_model_identifier(model) {
                tracing::debug!(
                    agent,
                    model,
                    "invalid model identifier slipped through validation"
                );
                continue;
            }
            if !cooldown::is_model_in_cooldown(agent, model) {
                // Normalize the model identifier to handle edge cases like trailing slashes
                return Some(Self::normalize_model_identifier(model));
            }
        }
        // All models cooled — return None so the caller can fall back to a different agent
        None
    }

    /// Tiers to try for `complexity`, in order: its own, the higher tiers nearest first, then the
    /// lower tiers nearest first. A tier outside simple, medium and complex has only itself
    fn tier_search_order(complexity: &str) -> Vec<&str> {
        let Some(idx) = COMPLEXITY_TIERS.iter().position(|t| *t == complexity) else {
            return vec![complexity];
        };
        let mut order = vec![COMPLEXITY_TIERS[idx]];
        order.extend(&COMPLEXITY_TIERS[idx + 1..]);
        order.extend(COMPLEXITY_TIERS[..idx].iter().rev());
        order
    }

    /// Like `model_for_complexity`, but when the task's own tier has no available model it takes
    /// one from the tiers above, then below. Returns the model and the tier it came from
    pub fn model_for_complexity_or_adjacent(
        &self,
        agent: &str,
        complexity: &str,
        task_id: &str,
    ) -> Option<(String, String)> {
        Self::tier_search_order(complexity)
            .into_iter()
            .find_map(|tier| {
                self.model_for_complexity(agent, tier, task_id)
                    .map(|model| (model, tier.to_string()))
            })
    }

    /// The tier `model` runs from for a task of `complexity`: the first tier in the search order
    /// whose pool lists it, or `complexity` itself when none does
    pub fn tier_of_model(&self, agent: &str, model: &str, complexity: &str) -> String {
        Self::tier_search_order(complexity)
            .into_iter()
            .find(|tier| {
                self.expanded_model_pool(agent, tier)
                    .is_some_and(|pool| pool.iter().any(|m| m == model))
            })
            .unwrap_or(complexity)
            .to_string()
    }

    /// True when this config can reach opencode: a `model_map` tier lists it, or the
    /// effective router pool or fallback names it. Those are the only entries read out of
    /// `opencode models`, so every other config can skip the call
    pub(crate) fn uses_opencode(&self) -> bool {
        fn names_opencode(entry: &str) -> bool {
            entry == "opencode" || entry.starts_with("opencode:")
        }

        if self
            .model_map
            .values()
            .any(|by_agent| by_agent.contains_key("opencode"))
        {
            return true;
        }

        self.effective_pool().iter().any(|e| names_opencode(e))
            || names_opencode(&self.effective_fallback())
    }

    /// Remove `model_map` entries for the `opencode` agent whose identifiers do not
    /// appear in `discovered`.  The sentinel value `"opencode:free"` is never pruned
    /// because it is expanded at routing time and is not dispatched as a literal model ID.
    ///
    /// Returns the total number of model entries removed across all complexity tiers.
    fn prune_unavailable_opencode_models(
        model_map: &mut HashMap<String, HashMap<String, Vec<String>>>,
        discovered: &HashSet<String>,
    ) -> usize {
        let mut pruned = 0;
        for agent_models in model_map.values_mut() {
            if let Some(models) = agent_models.get_mut("opencode") {
                let before = models.len();
                models.retain(|m| m == "opencode:free" || discovered.contains(m));
                pruned += before - models.len();
            }
        }
        pruned
    }
}

/// A local CLI selection. This is not a worker identity or a remote host binding.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NamedProfile {
    pub agent: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

impl NamedProfile {
    pub fn validate(&self, agents: &[String]) -> anyhow::Result<()> {
        anyhow::ensure!(
            agents.contains(&self.agent),
            "profile agent is not configured"
        );
        anyhow::ensure!(
            !self.model.trim().is_empty(),
            "profile model must not be empty"
        );
        if let Some(effort) = &self.effort {
            anyhow::ensure!(
                !effort.trim().is_empty(),
                "profile effort must not be empty"
            );
            anyhow::ensure!(
                matches!(self.agent.as_str(), "claude" | "codex" | "opencode"),
                "profile effort is unsupported for this agent"
            );
        }
        Ok(())
    }

    /// Failover can change agent/model without rerunning the router. Never carry
    /// another selection's effort into that replacement invocation.
    pub fn matches_route(&self, agent: &str, model: Option<&str>) -> bool {
        self.agent == agent && model == Some(self.model.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_ROUTER_TIMEOUT_SECS, RouterConfig};
    use crate::cooldown;
    use crate::engine;
    use crate::engine::agents::registry;
    use crate::engine::runner::fallback;
    use serial_test::serial;
    use std::collections::HashMap;
    use std::collections::HashSet;
    use std::env;
    use std::fs;
    use std::path::Path;
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock};

    struct CurrentDirGuard {
        original: PathBuf,
    }

    impl CurrentDirGuard {
        fn set(path: &Path) -> Self {
            let original = env::current_dir().unwrap();
            env::set_current_dir(path).unwrap();
            Self { original }
        }
    }

    impl Drop for CurrentDirGuard {
        fn drop(&mut self) {
            env::set_current_dir(&self.original).unwrap();
        }
    }

    fn cwd_mutex() -> &'static Mutex<()> {
        static CWD_MUTEX: OnceLock<Mutex<()>> = OnceLock::new();
        CWD_MUTEX.get_or_init(|| Mutex::new(()))
    }

    #[serial(cooldown_state)]
    #[tokio::test]
    async fn model_for_complexity_returns_none_when_all_models_cooled() {
        cooldown::reset_global_state().await;
        let mut config = RouterConfig::default();
        // Inject a two-model pool for a unique agent name to avoid cross-test pollution
        config
            .model_map
            .entry("complex".to_string())
            .or_default()
            .insert(
                "testagent_allcooled".to_string(),
                vec![
                    "cooldown-model-a".to_string(),
                    "cooldown-model-b".to_string(),
                ],
            );

        // Put both models into cooldown
        cooldown::record_model_failure("testagent_allcooled", "cooldown-model-a").await;
        cooldown::record_model_failure("testagent_allcooled", "cooldown-model-b").await;

        let result = config.model_for_complexity("testagent_allcooled", "complex", "task-0");
        assert!(
            result.is_none(),
            "should return None when all models in pool are in cooldown, got {result:?}"
        );
    }

    fn tiered_config(agent: &str, tiers: &[(&str, &str)]) -> RouterConfig {
        let mut config = RouterConfig::default();
        config.model_map.clear();
        for (tier, model) in tiers {
            config
                .model_map
                .entry((*tier).to_string())
                .or_default()
                .insert(agent.to_string(), vec![(*model).to_string()]);
        }
        config
    }

    #[serial(cooldown_state)]
    #[tokio::test]
    async fn adjacent_tier_prefers_higher_over_lower() {
        cooldown::reset_global_state().await;
        let agent = "tieragent_higher";
        let config = tiered_config(
            agent,
            &[("simple", "t-s"), ("medium", "t-m"), ("complex", "t-c")],
        );
        cooldown::record_model_failure(agent, "t-m").await;

        let got = config.model_for_complexity_or_adjacent(agent, "medium", "t");
        assert_eq!(got, Some(("t-c".to_string(), "complex".to_string())));
        assert_eq!(config.tier_of_model(agent, "t-c", "medium"), "complex");
    }

    #[serial(cooldown_state)]
    #[tokio::test]
    async fn simple_task_tries_medium_then_complex_before_lower() {
        cooldown::reset_global_state().await;
        let agent = "tieragent_simple";
        let config = tiered_config(
            agent,
            &[("simple", "u-s"), ("medium", "u-m"), ("complex", "u-c")],
        );
        cooldown::record_model_failure(agent, "u-s").await;
        cooldown::record_model_failure(agent, "u-m").await;

        let got = config.model_for_complexity_or_adjacent(agent, "simple", "t");
        assert_eq!(got, Some(("u-c".to_string(), "complex".to_string())));
    }

    #[serial(cooldown_state)]
    #[tokio::test]
    async fn adjacent_tier_falls_back_to_lower_when_higher_tiers_are_unavailable() {
        cooldown::reset_global_state().await;
        let agent = "tieragent_lower";
        let config = tiered_config(agent, &[("simple", "v-s"), ("medium", "v-m")]);
        cooldown::record_model_failure(agent, "v-m").await;

        let got = config.model_for_complexity_or_adjacent(agent, "complex", "t");
        assert_eq!(got, Some(("v-s".to_string(), "simple".to_string())));
    }

    #[serial(cooldown_state)]
    #[tokio::test]
    async fn adjacent_tier_returns_none_when_every_tier_is_cooled() {
        cooldown::reset_global_state().await;
        let agent = "tieragent_allcooled";
        let config = tiered_config(
            agent,
            &[("simple", "w-s"), ("medium", "w-m"), ("complex", "w-c")],
        );
        for m in ["w-s", "w-m", "w-c"] {
            cooldown::record_model_failure(agent, m).await;
        }

        assert_eq!(
            config.model_for_complexity_or_adjacent(agent, "medium", "t"),
            None
        );
    }

    #[serial(cooldown_state)]
    #[tokio::test]
    async fn model_for_complexity_returns_none_when_single_model_cooled() {
        cooldown::reset_global_state().await;
        let mut config = RouterConfig::default();
        config
            .model_map
            .entry("complex".to_string())
            .or_default()
            .insert(
                "testagent_singlecooled".to_string(),
                vec!["single-cooled-model".to_string()],
            );

        cooldown::record_model_failure("testagent_singlecooled", "single-cooled-model").await;

        let result = config.model_for_complexity("testagent_singlecooled", "complex", "task-0");
        assert!(
            result.is_none(),
            "should return None when the only model in pool is in cooldown, got {result:?}"
        );
    }

    #[serial(cooldown_state)]
    #[test]
    fn model_for_complexity_returns_model_when_not_cooled() {
        let mut config = RouterConfig::default();
        config
            .model_map
            .entry("complex".to_string())
            .or_default()
            .insert(
                "testagent_notcooled".to_string(),
                vec!["healthy-model".to_string()],
            );

        // Ensure no cooldown is active for this specific model
        let result = config.model_for_complexity("testagent_notcooled", "complex", "task-0");
        assert_eq!(
            result.as_deref(),
            Some("healthy-model"),
            "should return the model when it is not in cooldown"
        );
    }

    #[serial(cooldown_state)]
    #[test]
    fn has_available_model_returns_false_when_no_pool_configured() {
        let mut config = RouterConfig::default();
        // Simulate olm agent with only simple and medium configured (missing complex and review)
        config
            .model_map
            .entry("simple".to_string())
            .or_default()
            .insert("olm".to_string(), vec!["qwen3.5".to_string()]);
        config
            .model_map
            .entry("medium".to_string())
            .or_default()
            .insert("olm".to_string(), vec!["gemma4".to_string()]);
        // Note: complex and review tiers are NOT configured for olm

        // has_available_model_for_complexity should return false when no pool exists
        assert!(
            config.has_available_model_for_complexity("olm", "simple"),
            "should return true when model pool exists and is configured"
        );
        assert!(
            config.has_available_model_for_complexity("olm", "medium"),
            "should return true when model pool exists and is configured"
        );
        assert!(
            !config.has_available_model_for_complexity("olm", "complex"),
            "should return false when no model pool is configured for agent+complexity"
        );
        assert!(
            !config.has_available_model_for_complexity("olm", "review"),
            "should return false when no model pool is configured for agent+complexity"
        );
    }

    #[serial(cooldown_state)]
    #[test]
    fn default_self_routing_penalty_is_one() {
        let config = RouterConfig::default();
        assert!(
            (config.self_routing_penalty - 1.0).abs() < f64::EPSILON,
            "default penalty must be 1.0 (no penalty = full self-routing allowed)"
        );
    }

    #[serial(cooldown_state)]
    #[test]
    fn from_config_reads_self_routing_penalty() {
        let _lock = cwd_mutex().lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(".orch.yml"),
            "router:\n  self_routing_penalty: 0.5\n",
        )
        .unwrap();
        let _guard = CurrentDirGuard::set(dir.path());

        let config = RouterConfig::from_config();
        assert!((config.self_routing_penalty - 0.5).abs() < f64::EPSILON);
    }

    #[serial(cooldown_state)]
    #[test]
    fn wrapper_entries_and_done_without_result_are_read_from_the_config() {
        let _lock = cwd_mutex().lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(".orch.yml"),
            "agents:\n  - claude\n  - claude:kimi\n  - codex:mine\n  - kimi\n\
             workflow:\n  done_without_result:\n    - kimi\n",
        )
        .unwrap();
        let _guard = CurrentDirGuard::set(dir.path());

        // The wrapper is known by its process name, once, and the invalid entry is dropped
        assert_eq!(engine::configured_agents(), ["claude", "kimi"]);
        assert_eq!(RouterConfig::from_config().agents, ["claude", "kimi"]);

        let no_result =
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"done here"}]}}"#;
        let kimi = registry::runner_from_config("kimi");
        assert_eq!(kimi.name(), "kimi");
        assert!(kimi.parse_response(no_result).is_ok());
        assert!(
            registry::runner_from_config("claude")
                .parse_response(no_result)
                .is_err()
        );
    }

    #[serial(cooldown_state)]
    #[test]
    fn default_config_model_map_is_empty() {
        // model_map must be empty — config.yml is the sole source of truth for models.
        // Hardcoded defaults (especially anthropic/ prefixed opencode models) cause
        // "Model not found" failures when the model does not exist for a given agent.
        let config = RouterConfig::default();
        assert!(
            config.model_map.is_empty(),
            "Default RouterConfig must have no hardcoded models; got {:?}",
            config.model_map
        );
    }

    #[serial(cooldown_state)]
    #[test]
    fn from_config_reads_router_pool_yaml_array() {
        let _lock = cwd_mutex().lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(".orch.yml"),
            "router:\n  pool:\n    - opencode:free\n    - opencode:github-copilot/gpt-5-mini\n    - kimi:k2p5\n    - claude:haiku\n",
        )
        .unwrap();
        let _guard = CurrentDirGuard::set(dir.path());

        let config = RouterConfig::from_config();

        assert_eq!(
            config.pool,
            vec![
                "opencode:free",
                "opencode:github-copilot/gpt-5-mini",
                "kimi:k2p5",
                "claude:haiku",
            ]
        );
    }

    #[serial(cooldown_state)]
    #[test]
    fn from_config_clamps_router_timeout_to_max() {
        let _lock = cwd_mutex().lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(".orch.yml"),
            "router:\n  timeout_seconds: 90\n",
        )
        .unwrap();
        let _guard = CurrentDirGuard::set(dir.path());

        let config = RouterConfig::from_config();
        assert_eq!(config.timeout_seconds, MAX_ROUTER_TIMEOUT_SECS);
    }

    #[serial(cooldown_state)]
    #[test]
    fn normalize_model_identifier_strips_trailing_slash() {
        // Bug #1507: model assignment was producing "opus/" instead of "opus"
        assert_eq!(
            RouterConfig::normalize_model_identifier("opus/"),
            "opus",
            "trailing slash should be stripped from model identifier"
        );
        assert_eq!(
            RouterConfig::normalize_model_identifier("sonnet/"),
            "sonnet",
            "trailing slash should be stripped from model identifier"
        );
        assert_eq!(
            RouterConfig::normalize_model_identifier("github-copilot/gpt-5-mini/"),
            "github-copilot/gpt-5-mini",
            "trailing slash should be stripped from model identifier with internal slash"
        );
        // Edge cases: multiple trailing slashes
        assert_eq!(
            RouterConfig::normalize_model_identifier("opus//"),
            "opus",
            "multiple trailing slashes should be stripped"
        );
        // Edge cases: no trailing slash
        assert_eq!(
            RouterConfig::normalize_model_identifier("opus"),
            "opus",
            "model without trailing slash should remain unchanged"
        );
    }

    #[serial(cooldown_state)]
    #[test]
    fn is_valid_model_identifier_rejects_trailing_slash() {
        // Ensure validation correctly rejects models with trailing slashes
        assert!(
            !RouterConfig::is_valid_model_identifier("opus/"),
            "model with trailing slash should be invalid"
        );
        assert!(
            RouterConfig::is_valid_model_identifier("opus"),
            "model without trailing slash should be valid"
        );
        assert!(
            RouterConfig::is_valid_model_identifier("github-copilot/gpt-5-mini"),
            "model with internal slash should be valid"
        );
        assert!(
            !RouterConfig::is_valid_model_identifier("github-copilot/"),
            "model ending with slash after prefix should be invalid"
        );
    }

    #[serial(cooldown_state)]
    #[test]
    fn model_failover_list_comes_from_the_config_tier() {
        let _lock = cwd_mutex().lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(".orch.yml"),
            "agents:\n  - olm\nmodel_map:\n  medium:\n    olm: [gemma4, qwen3.5]\n  complex:\n    olm: llama4\n",
        )
        .unwrap();
        let _guard = CurrentDirGuard::set(dir.path());

        assert_eq!(
            fallback::config_failover_models("olm", None),
            ["gemma4", "qwen3.5"]
        );
        assert_eq!(
            fallback::config_failover_models("olm", Some("complex")),
            ["llama4"]
        );
        assert!(fallback::config_failover_models("olm", Some("simple")).is_empty());
        assert!(fallback::config_failover_models("unlisted-agent", None).is_empty());
    }

    #[serial(cooldown_state)]
    #[test]
    fn from_config_loads_model_map_for_custom_agents() {
        let _lock = cwd_mutex().lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        // Simulate a config with a custom agent (olm) in both agents and model_map
        fs::write(
            dir.path().join(".orch.yml"),
            r"
agents:
  - claude
  - olm
model_map:
  simple:
    claude: haiku
    olm: qwen3.5
  medium:
    claude: sonnet
    olm: gemma4
  complex:
    claude: opus
    olm: gemma4
",
        )
        .unwrap();
        let _guard = CurrentDirGuard::set(dir.path());

        let config = RouterConfig::from_config();

        // olm models should be loaded from the model_map
        assert_eq!(
            config.model_for_complexity("olm", "simple", "test-task"),
            Some("qwen3.5".to_string()),
            "custom agent olm should have simple model from config"
        );
        assert_eq!(
            config.model_for_complexity("olm", "medium", "test-task"),
            Some("gemma4".to_string()),
            "custom agent olm should have medium model from config"
        );
        // claude should also work
        assert_eq!(
            config.model_for_complexity("claude", "simple", "test-task"),
            Some("haiku".to_string()),
        );
    }

    #[serial(cooldown_state)]
    #[test]
    fn from_config_loads_models_shorthand_for_all_complexities() {
        let _lock = cwd_mutex().lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(".orch.yml"),
            r"
agents:
  - shorthand
models:
  shorthand:
    - gpt-5.2
    - gpt-5.5
",
        )
        .unwrap();
        let _guard = CurrentDirGuard::set(dir.path());

        let config = RouterConfig::from_config();

        for complexity in ["simple", "medium", "complex", "review"] {
            assert_eq!(
                config.model_map[complexity]["shorthand"],
                vec!["gpt-5.2".to_string(), "gpt-5.5".to_string()],
                "models.shorthand should populate {complexity}"
            );
        }
    }

    #[serial(cooldown_state)]
    #[test]
    fn from_config_loads_single_model_shorthand_for_all_complexities() {
        let _lock = cwd_mutex().lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(".orch.yml"),
            r"
agents:
  - shorthand
models:
  shorthand: gpt-5.2
",
        )
        .unwrap();
        let _guard = CurrentDirGuard::set(dir.path());

        let config = RouterConfig::from_config();

        for complexity in ["simple", "medium", "complex", "review"] {
            assert_eq!(
                config.model_map[complexity]["shorthand"],
                vec!["gpt-5.2".to_string()],
                "models.shorthand should populate {complexity}"
            );
        }
    }

    #[serial(cooldown_state)]
    #[test]
    fn from_config_model_map_overrides_models_shorthand_per_tier() {
        let _lock = cwd_mutex().lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(".orch.yml"),
            r"
agents:
  - shorthand
models:
  shorthand:
    - gpt-5.2
    - gpt-5.5
model_map:
  review:
    shorthand: gpt-5.6-review
",
        )
        .unwrap();
        let _guard = CurrentDirGuard::set(dir.path());

        let config = RouterConfig::from_config();

        assert_eq!(
            config.model_map["simple"]["shorthand"],
            vec!["gpt-5.2".to_string(), "gpt-5.5".to_string()]
        );
        assert_eq!(
            config.model_map["medium"]["shorthand"],
            vec!["gpt-5.2".to_string(), "gpt-5.5".to_string()]
        );
        assert_eq!(
            config.model_map["complex"]["shorthand"],
            vec!["gpt-5.2".to_string(), "gpt-5.5".to_string()]
        );
        assert_eq!(
            config.model_map["review"]["shorthand"],
            vec!["gpt-5.6-review".to_string()]
        );
    }

    #[serial(cooldown_state)]
    #[test]
    fn model_for_complexity_normalizes_trailing_slash_from_pool() {
        // Bug #1507: full path test - model identifiers with trailing slashes
        // should be normalized (not dropped) when loading from model_map pool
        let mut config = RouterConfig::default();
        config
            .model_map
            .entry("complex".to_string())
            .or_default()
            .insert(
                "testagent_trailing".to_string(),
                vec![
                    "opus/".to_string(),
                    "sonnet//".to_string(),
                    "github-copilot/gpt-5-mini/".to_string(),
                ],
            );

        // Should return normalized "opus" instead of dropping it as invalid
        let result = config.model_for_complexity("testagent_trailing", "complex", "task-0");
        assert!(
            result.is_some(),
            "should return a model from pool with trailing slashes normalized, got None"
        );
        let model = result.unwrap();
        // The model returned should be one of the normalized versions
        assert!(
            model == "opus" || model == "sonnet" || model == "github-copilot/gpt-5-mini",
            "returned model should be normalized (no trailing slash), got: {model}"
        );
        // Verify no trailing slashes in the returned model
        assert!(
            !model.ends_with('/'),
            "returned model should not have trailing slash, got: {model}"
        );
    }

    // --- prune_unavailable_opencode_models regression tests (bug #3169) ---

    #[serial(cooldown_state)]
    #[test]
    fn prune_unavailable_opencode_models_removes_missing_models() {
        let mut model_map: HashMap<String, HashMap<String, Vec<String>>> = HashMap::new();
        model_map.entry("complex".to_string()).or_default().insert(
            "opencode".to_string(),
            vec![
                "available-model".to_string(),
                "unavailable-model".to_string(),
                "opencode:free".to_string(), // sentinel — must survive pruning
            ],
        );

        let mut discovered = HashSet::new();
        discovered.insert("available-model".to_string());
        // "unavailable-model" intentionally absent

        let pruned = RouterConfig::prune_unavailable_opencode_models(&mut model_map, &discovered);

        assert_eq!(pruned, 1, "should prune exactly the one unavailable model");

        let remaining = model_map["complex"]["opencode"].as_slice();
        assert!(
            remaining.contains(&"available-model".to_string()),
            "available model should remain"
        );
        assert!(
            remaining.contains(&"opencode:free".to_string()),
            "opencode:free sentinel should never be pruned"
        );
        assert!(
            !remaining.contains(&"unavailable-model".to_string()),
            "unavailable model should be removed"
        );
    }

    #[serial(cooldown_state)]
    #[test]
    fn prune_unavailable_opencode_models_noop_when_all_available() {
        let mut model_map: HashMap<String, HashMap<String, Vec<String>>> = HashMap::new();
        model_map.entry("simple".to_string()).or_default().insert(
            "opencode".to_string(),
            vec!["model-a".to_string(), "model-b".to_string()],
        );

        let discovered: HashSet<String> = ["model-a", "model-b"]
            .iter()
            .map(ToString::to_string)
            .collect();

        let pruned = RouterConfig::prune_unavailable_opencode_models(&mut model_map, &discovered);

        assert_eq!(pruned, 0, "nothing to prune when all models are available");
        assert_eq!(
            model_map["simple"]["opencode"].len(),
            2,
            "both models should remain"
        );
    }

    #[serial(cooldown_state)]
    #[test]
    fn prune_unavailable_opencode_models_preserves_non_opencode_agents() {
        let mut model_map: HashMap<String, HashMap<String, Vec<String>>> = HashMap::new();
        model_map
            .entry("complex".to_string())
            .or_default()
            .insert("claude".to_string(), vec!["some-model".to_string()]);

        // discovered is empty — irrelevant for non-opencode agents
        let discovered: HashSet<String> = HashSet::new();

        let pruned = RouterConfig::prune_unavailable_opencode_models(&mut model_map, &discovered);

        assert_eq!(pruned, 0, "non-opencode agents must not be touched");
        assert_eq!(
            model_map["complex"]["claude"].len(),
            1,
            "claude model should be unchanged"
        );
    }

    #[test]
    fn default_config_does_not_use_opencode() {
        assert!(!RouterConfig::default().uses_opencode());
    }

    #[test]
    fn uses_opencode_when_a_model_map_tier_lists_it() {
        let mut config = RouterConfig::default();
        config
            .model_map
            .entry("simple".to_string())
            .or_default()
            .insert("opencode".to_string(), vec!["some-model".to_string()]);
        assert!(config.uses_opencode());
    }

    #[test]
    fn uses_opencode_follows_the_effective_pool_and_fallback() {
        let config = RouterConfig {
            pool: vec!["opencode:free".to_string()],
            ..RouterConfig::default()
        };
        assert!(config.uses_opencode());

        let config = RouterConfig {
            pool: vec!["claude:haiku".to_string()],
            ..RouterConfig::default()
        };
        assert!(!config.uses_opencode());

        // An empty pool derives its single entry from router_agent:router_model
        let config = RouterConfig {
            pool: vec![],
            router_agent: "opencode".to_string(),
            router_model: "free".to_string(),
            ..RouterConfig::default()
        };
        assert!(config.uses_opencode());

        let config = RouterConfig {
            pool: vec!["claude:haiku".to_string()],
            fallback: "opencode:some/model".to_string(),
            ..RouterConfig::default()
        };
        assert!(config.uses_opencode());
    }

    #[serial(cooldown_state)]
    #[test]
    fn prune_unavailable_opencode_models_covers_all_complexity_tiers() {
        let mut model_map: HashMap<String, HashMap<String, Vec<String>>> = HashMap::new();
        for tier in ["simple", "medium", "complex", "review"] {
            model_map
                .entry(tier.to_string())
                .or_default()
                .insert("opencode".to_string(), vec!["gone-model".to_string()]);
        }

        // "gone-model" is not in discovered
        let discovered: HashSet<String> = HashSet::new();

        let pruned = RouterConfig::prune_unavailable_opencode_models(&mut model_map, &discovered);

        assert_eq!(pruned, 4, "should prune one entry per complexity tier");
        for tier in ["simple", "medium", "complex", "review"] {
            assert!(
                model_map[tier]["opencode"].is_empty(),
                "all entries for {tier} should be removed"
            );
        }
    }
}
