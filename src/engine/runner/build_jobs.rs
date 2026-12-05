//! Thread limits for the builds and tests an agent starts, so N runs do not each take every core

use crate::config;
use crate::engine::EngineConfig;
use std::env;
use std::num::NonZeroUsize;
use std::thread;

/// Tools whose thread limit never changes what they produce, so no `MAKEFLAGS`
pub const VARS: [&str; 4] = [
    "CARGO_BUILD_JOBS",
    "CMAKE_BUILD_PARALLEL_LEVEL",
    "NEXTEST_TEST_THREADS",
    "RUST_TEST_THREADS",
];

/// The cores of one run: `cpus` over every run the node may hold, task and review, at least 1
pub fn share(cpus: usize, max_parallel: usize) -> usize {
    let runs = max_parallel.max(1).saturating_mul(2);
    cpus.div_ceil(runs).max(1)
}

/// The variables to pass to a run. A variable set in the service's own environment wins
pub fn env_for_run() -> Vec<(String, String)> {
    let cpus = thread::available_parallelism().map_or(1, NonZeroUsize::get);
    let max_parallel = config::get("engine.max_parallel")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| EngineConfig::default().max_parallel);
    vars(share(cpus, max_parallel), |k| env::var_os(k).is_some())
}

fn vars(jobs: usize, is_set: impl Fn(&str) -> bool) -> Vec<(String, String)> {
    VARS.iter()
        .filter(|k| !is_set(k))
        .map(|k| ((*k).to_string(), jobs.to_string()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_splits_the_cores_over_task_and_review_runs() {
        assert_eq!(share(14, 6), 2);
        assert_eq!(share(14, 3), 3);
        assert_eq!(share(16, 4), 2);
        assert_eq!(share(8, 1), 4);
    }

    #[test]
    fn share_is_never_zero() {
        assert_eq!(share(2, 8), 1);
        assert_eq!(share(1, 0), 1);
        assert_eq!(share(0, 4), 1);
    }

    #[test]
    fn vars_keeps_a_value_the_operator_set() {
        let got = vars(3, |k| k == "CARGO_BUILD_JOBS");
        assert!(got.iter().all(|(k, _)| k != "CARGO_BUILD_JOBS"));
        assert!(got.contains(&("NEXTEST_TEST_THREADS".to_string(), "3".to_string())));
        assert_eq!(got.len(), VARS.len() - 1);
    }
}
