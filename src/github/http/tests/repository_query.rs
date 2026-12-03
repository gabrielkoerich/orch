use super::super::*;
use std::env;
use std::ffi::OsString;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct EnvVarGuard {
    key: &'static str,
    previous: Option<OsString>,
}

impl EnvVarGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let previous = env::var_os(key);
        // SAFETY: nextest runs each test in its own process, so no other test touches the environment
        unsafe { env::set_var(key, value) };
        Self { key, previous }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match self.previous.take() {
            // SAFETY: nextest runs each test in its own process, so no other test touches the environment
            Some(value) => unsafe { env::set_var(self.key, value) },
            // SAFETY: nextest runs each test in its own process, so no other test touches the environment
            None => unsafe { env::remove_var(self.key) },
        }
    }
}

fn client(server: &MockServer) -> (GhHttp, EnvVarGuard) {
    let guard = EnvVarGuard::set("GH_TOKEN", "test_token");
    (GhHttp::for_test(server.uri(), None), guard)
}

async fn mock_graphql(server: &MockServer, body: serde_json::Value) {
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

async fn sent_bodies(server: &MockServer) -> Vec<serde_json::Value> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

fn wrapped(aliases: &str) -> String {
    format!(
        "query($owner: String!, $name: String!) {{ repository(owner: $owner, name: $name) {{ {aliases} }} }}"
    )
}

#[tokio::test]
async fn batch_get_pr_states_parses_merged_and_lowercase_state_and_omits_missing_prs() {
    let server = MockServer::start().await;
    mock_graphql(
        &server,
        serde_json::json!({ "data": { "repository": {
            "pr1": { "merged": true, "state": "MERGED" },
            "pr2": { "merged": false, "state": "OPEN" }
        } } }),
    )
    .await;
    let (gh, _guard) = client(&server);

    let states = gh.batch_get_pr_states("o/r", &[1, 2, 3]).await.unwrap();

    assert_eq!(states.len(), 2);
    assert_eq!(states[&1], (true, "merged".to_string()));
    assert_eq!(states[&2], (false, "open".to_string()));
    let bodies = sent_bodies(&server).await;
    assert_eq!(bodies.len(), 1);
    assert_eq!(
        bodies[0]["query"],
        wrapped(
            "pr1: pullRequest(number: 1) { merged state }\n  pr2: pullRequest(number: 2) { merged state }\n  pr3: pullRequest(number: 3) { merged state }"
        )
    );
    assert_eq!(
        bodies[0]["variables"],
        serde_json::json!({ "owner": "o", "name": "r" })
    );
}

#[tokio::test]
async fn batch_get_pr_states_chunks_at_fifty() {
    let server = MockServer::start().await;
    mock_graphql(&server, serde_json::json!({ "data": { "repository": {} } })).await;
    let (gh, _guard) = client(&server);
    let numbers: Vec<u64> = (1..=51).collect();

    gh.batch_get_pr_states("o/r", &numbers).await.unwrap();

    let bodies = sent_bodies(&server).await;
    assert_eq!(bodies.len(), 2);
    let second = bodies[1]["query"].as_str().unwrap();
    assert_eq!(
        second,
        wrapped("pr51: pullRequest(number: 51) { merged state }")
    );
}

#[tokio::test]
async fn batch_get_pr_states_with_no_numbers_sends_nothing() {
    let server = MockServer::start().await;
    let (gh, _guard) = client(&server);

    let states = gh.batch_get_pr_states("o/r", &[]).await.unwrap();

    assert!(states.is_empty());
    assert!(sent_bodies(&server).await.is_empty());
}

#[tokio::test]
async fn batch_get_pr_states_rejects_a_repo_without_a_slash() {
    let server = MockServer::start().await;
    let (gh, _guard) = client(&server);

    let err = gh
        .batch_get_pr_states("not-a-slug", &[1])
        .await
        .unwrap_err();

    assert!(err.to_string().contains("invalid repo format: not-a-slug"));
    assert!(sent_bodies(&server).await.is_empty());
}

#[tokio::test]
async fn batch_get_pr_states_fails_without_data_repository() {
    let server = MockServer::start().await;
    mock_graphql(&server, serde_json::json!({ "data": {} })).await;
    let (gh, _guard) = client(&server);

    let err = gh.batch_get_pr_states("o/r", &[1]).await.unwrap_err();

    assert!(
        err.to_string()
            .contains("missing /data/repository in GraphQL response")
    );
}

#[tokio::test]
async fn batch_get_issue_states_parses_state_and_labels_and_drops_issue_zero() {
    let server = MockServer::start().await;
    mock_graphql(
        &server,
        serde_json::json!({ "data": { "repository": {
            "issue5": { "state": "OPEN", "labels": { "nodes": [ { "name": "bug" }, { "name": "agent:claude" } ] } },
            "issue7": { "state": "CLOSED", "labels": { "nodes": [] } }
        } } }),
    )
    .await;
    let (gh, _guard) = client(&server);

    let states = gh
        .batch_get_issue_states("o/r", &[0, 5, 7, 9], "test")
        .await
        .unwrap();

    assert_eq!(states.len(), 2);
    assert_eq!(
        states["5"],
        (
            "open".to_string(),
            vec!["bug".to_string(), "agent:claude".to_string()]
        )
    );
    assert_eq!(states["7"], ("closed".to_string(), Vec::new()));
    let bodies = sent_bodies(&server).await;
    assert_eq!(bodies.len(), 1);
    assert_eq!(
        bodies[0]["query"],
        wrapped(
            "issue5: issue(number: 5) { state labels(first: 100) { nodes { name } } } issue7: issue(number: 7) { state labels(first: 100) { nodes { name } } } issue9: issue(number: 9) { state labels(first: 100) { nodes { name } } }"
        )
    );
    assert_eq!(
        bodies[0]["variables"],
        serde_json::json!({ "owner": "o", "name": "r" })
    );
}

#[tokio::test]
async fn batch_get_issue_states_with_no_valid_numbers_sends_nothing() {
    let server = MockServer::start().await;
    let (gh, _guard) = client(&server);

    assert!(
        gh.batch_get_issue_states("o/r", &[], "test")
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        gh.batch_get_issue_states("o/r", &[0], "test")
            .await
            .unwrap()
            .is_empty()
    );
    assert!(sent_bodies(&server).await.is_empty());
}

#[tokio::test]
async fn batch_get_issue_states_rejects_a_repo_without_a_slash() {
    let server = MockServer::start().await;
    let (gh, _guard) = client(&server);

    let err = gh
        .batch_get_issue_states("not-a-slug", &[1], "test")
        .await
        .unwrap_err();

    assert!(err.to_string().contains("invalid repo format: not-a-slug"));
}

#[tokio::test]
async fn batch_get_issue_states_fails_without_data_repository() {
    let server = MockServer::start().await;
    mock_graphql(&server, serde_json::json!({ "data": {} })).await;
    let (gh, _guard) = client(&server);

    let err = gh
        .batch_get_issue_states("o/r", &[1], "test")
        .await
        .unwrap_err();

    assert!(
        err.to_string()
            .contains("missing /data/repository in GraphQL response")
    );
}

#[tokio::test]
async fn batch_fetch_pr_review_data_wraps_the_aliases_in_the_repository_query() {
    let server = MockServer::start().await;
    mock_graphql(&server, serde_json::json!({ "data": { "repository": {} } })).await;
    let (gh, _guard) = client(&server);

    let data = gh.batch_fetch_pr_review_data("o/r", &[4, 8]).await.unwrap();

    assert!(data.is_empty());
    let bodies = sent_bodies(&server).await;
    assert_eq!(bodies.len(), 1);
    let aliases = format!(
        "{}\n{}",
        super::super::pulls::build_pr_review_alias(4),
        super::super::pulls::build_pr_review_alias(8)
    );
    assert_eq!(bodies[0]["query"], wrapped(&aliases));
    assert_eq!(
        bodies[0]["variables"],
        serde_json::json!({ "owner": "o", "name": "r" })
    );
}

#[tokio::test]
async fn batch_fetch_pr_review_data_errors_keep_their_text() {
    let server = MockServer::start().await;
    mock_graphql(&server, serde_json::json!({ "data": {} })).await;
    let (gh, _guard) = client(&server);

    let err = gh
        .batch_fetch_pr_review_data("not-a-slug", &[1])
        .await
        .unwrap_err();
    assert!(err.to_string().contains("invalid repo format: not-a-slug"));

    let err = gh
        .batch_fetch_pr_review_data("o/r", &[1])
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("missing /data/repository in GraphQL response")
    );
    assert!(
        gh.batch_fetch_pr_review_data("o/r", &[])
            .await
            .unwrap()
            .is_empty()
    );
}

#[test]
fn repository_query_keeps_the_aliases_unchanged() {
    let aliases = "pr1: pullRequest(number: 1) { merged state }\n  pr2: pullRequest(number: 2) { merged state }";

    let query = repository_query(aliases);

    assert!(query.contains("$owner"));
    assert!(query.contains("$name"));
    assert!(query.contains(aliases));
    assert_eq!(query, wrapped(aliases));
}

#[tokio::test]
async fn graphql_repository_returns_the_repository_object() {
    let server = MockServer::start().await;
    mock_graphql(
        &server,
        serde_json::json!({ "data": { "repository": { "a": 1 } } }),
    )
    .await;
    let (gh, _guard) = client(&server);

    let repo = gh.graphql_repository("o/r", "a: id").await.unwrap();

    assert_eq!(repo, serde_json::json!({ "a": 1 }));
    let bodies = sent_bodies(&server).await;
    assert_eq!(bodies[0]["query"], wrapped("a: id"));
    assert_eq!(
        bodies[0]["variables"],
        serde_json::json!({ "owner": "o", "name": "r" })
    );
}

#[tokio::test]
async fn graphql_repository_rejects_a_repo_without_a_slash() {
    let server = MockServer::start().await;
    let (gh, _guard) = client(&server);

    let err = gh
        .graphql_repository("not-a-slug", "a: id")
        .await
        .unwrap_err();

    assert!(err.to_string().contains("invalid repo format: not-a-slug"));
    assert!(sent_bodies(&server).await.is_empty());
}

#[tokio::test]
async fn graphql_repository_fails_without_data_repository() {
    let server = MockServer::start().await;
    mock_graphql(&server, serde_json::json!({ "data": {} })).await;
    let (gh, _guard) = client(&server);

    let err = gh.graphql_repository("o/r", "a: id").await.unwrap_err();

    assert!(
        err.to_string()
            .contains("missing /data/repository in GraphQL response")
    );
}
