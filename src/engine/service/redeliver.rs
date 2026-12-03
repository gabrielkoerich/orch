//! Asks GitHub to send again the App webhooks the relay never answered with a 2xx. GitHub never
//! retries a failed delivery, and the relay holds no App key, so orch reads the delivery log

use crate::config;
use crate::github::app;
use crate::github::app::{AppAuth, HookDelivery};
use crate::store::TaskStore;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Time of the last read that worked, where the next read stops
const SINCE_KEY: &str = "relay_redeliver_since";
/// Where a read that stopped at the page limit goes on, see `Resume`
const RESUME_KEY: &str = "relay_redeliver_resume";
const FIRST_READ: Duration = Duration::hours(1);
// A delivery that starts just before a read and fails after it is in the next read
const OVERLAP: Duration = Duration::minutes(5);
const MAX_PAGES: usize = 3;
const MAX_REDELIVERIES: usize = 20;
// The relay would answer the same again: bad payload, bad signature, payload too large
const REFUSED: [u16; 3] = [400, 401, 413];

/**
 * A read that stopped at the page limit before it reached `since`. The next pass reads on from
 * `cursor`, and once it reaches `since` the read after it starts at the newest webhook and goes
 * back to `until` less the overlap, or to `pending` when that is older. `pending` is the oldest
 * lost webhook seen above the cursor and not yet asked for. A redelivery shows at the top of the
 * log, which a read from the cursor never sees, so `from_id` skips the webhooks already asked for
 * that share their time with the first one left
 **/
#[derive(Debug, Serialize, Deserialize)]
struct Resume {
    cursor: String,
    until: DateTime<Utc>,
    #[serde(default)]
    from_id: u64,
    #[serde(default)]
    pending: Option<DateTime<Utc>>,
}

/// The pages of one read and the cursor of the page after the last, set when the read stopped at
/// the page limit before it reached `since`
struct Read {
    deliveries: Vec<HookDelivery>,
    rest: Option<String>,
}

// One pass at a time, a reconnect right after a reconciliation pass must not read the log twice
static RUNNING: AtomicBool = AtomicBool::new(false);

/// Starts one pass in the background, the leader calls it in each reconciliation pass
pub(crate) fn spawn(store: &Arc<TaskStore>) {
    if RUNNING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }

    let store = Arc::clone(store);
    tokio::spawn(async move {
        // The global config only, the same as the relay client
        let relay_url = config::get_global("relay.url").unwrap_or_default();
        let app = app::shared();
        run_if_set_up(app.as_deref(), &relay_url, &store).await;
        RUNNING.store(false, Ordering::Release);
    });
}

/// Runs one pass when the App and the relay are both set up, otherwise makes no request
pub(crate) async fn run_if_set_up(app: Option<&AppAuth>, relay_url: &str, store: &TaskStore) {
    let Some(app) = app else {
        return;
    };

    if relay_url.trim().is_empty() {
        return;
    }

    match run(app, store, Utc::now()).await {
        Ok(0) => tracing::debug!("no relay webhook to ask GitHub for again"),
        Ok(asked) => {
            tracing::info!(
                asked,
                "asked GitHub to send again webhooks the relay never answered"
            );
        }
        Err(e) => {
            tracing::warn!(err = %e, "could not read the GitHub App delivery log, the next pass tries again");
        }
    }
}

/// Reads the delivery log back to the stored time and asks for the lost webhooks, oldest first.
/// A failed read stores nothing. Returns how many were asked for again
pub(crate) async fn run(
    app: &AppAuth,
    store: &TaskStore,
    now: DateTime<Utc>,
) -> anyhow::Result<usize> {
    let since = store
        .kv_get(SINCE_KEY)
        .await?
        .and_then(|v| DateTime::parse_from_rfc3339(&v).ok())
        .map_or(now - FIRST_READ, |t| t.with_timezone(&Utc));
    let resume = store
        .kv_get(RESUME_KEY)
        .await?
        .and_then(|v| serde_json::from_str::<Resume>(&v).ok());
    let (start, until, from_id, pending) = match resume {
        Some(r) => (Some(r.cursor), r.until, r.from_id, r.pending),
        None => (None, now, 0, None),
    };

    let read = read_log(app, start.as_deref(), since).await?;
    let mut lost = lost(&read.deliveries, since);
    lost.retain(|d| (d.delivered_at, d.id) >= (since, from_id));
    let left = lost.get(MAX_REDELIVERIES).map(|d| (d.delivered_at, d.id));
    // Each case keeps everything after `next` for a later pass
    let (next, resume) = match (read.rest, left) {
        // Older webhooks lie past the cursor, so `since` stays and the ones left wait in `pending`
        (Some(cursor), left) => {
            tracing::info!(
                pages = MAX_PAGES,
                "GitHub App delivery log read stopped at the page limit, the next pass reads on from there"
            );
            let left = left.map(|(at, _)| at);
            let resume = Resume {
                cursor,
                until,
                from_id: 0,
                pending: pending.into_iter().chain(left).min(),
            };
            (since, Some(resume))
        }
        // The read reached `since`, so nothing older than the first one left is lost
        (None, Some((at, id))) => {
            let resume = start.map(|cursor| Resume {
                cursor,
                until,
                from_id: id,
                pending,
            });
            (at, resume)
        }
        (None, None) => {
            let next = pending.map_or(until - OVERLAP, |p| p.min(until - OVERLAP));
            (next, None)
        }
    };
    lost.truncate(MAX_REDELIVERIES);

    let mut asked = 0;
    for delivery in &lost {
        match app.redeliver(delivery.id).await {
            Ok(()) => asked += 1,
            Err(e) => {
                tracing::warn!(err = %e, id = delivery.id, "GitHub refused to send a webhook again, the reconciliation pass covers it");
            }
        }
    }

    match resume {
        Some(resume) => {
            store
                .kv_set(RESUME_KEY, &serde_json::to_string(&resume)?)
                .await?;
        }
        None => store.kv_delete(RESUME_KEY).await?,
    }
    store.kv_set(SINCE_KEY, &next.to_rfc3339()).await?;
    Ok(asked)
}

/**
 * GitHub lists the log newest first. A page stops the read only when it is in that order and its
 * last entry is older than `since`, so a log in another order reads up to `MAX_PAGES`, never less
 **/
async fn read_log(
    app: &AppAuth,
    start: Option<&str>,
    since: DateTime<Utc>,
) -> anyhow::Result<Read> {
    let mut deliveries = Vec::new();
    let mut cursor = start.map(str::to_string);

    for _ in 0..MAX_PAGES {
        let (page, next) = app.hook_deliveries(cursor.as_deref()).await?;
        let newest_first = page
            .windows(2)
            .all(|pair| pair[0].delivered_at >= pair[1].delivered_at);
        let reached = newest_first && page.last().is_some_and(|d| d.delivered_at < since);
        deliveries.extend(page);

        match next {
            Some(next) if !reached => cursor = Some(next),
            _ => {
                return Ok(Read {
                    deliveries,
                    rest: None,
                });
            }
        }
    }

    Ok(Read {
        deliveries,
        rest: cursor,
    })
}

/// The first attempt of each webhook since `since` with no 2xx attempt, no redelivery and no
/// refusal the relay would repeat, oldest first
fn lost(deliveries: &[HookDelivery], since: DateTime<Utc>) -> Vec<HookDelivery> {
    let mut by_guid: HashMap<&str, Vec<&HookDelivery>> = HashMap::new();
    for delivery in deliveries {
        by_guid.entry(&delivery.guid).or_default().push(delivery);
    }

    let mut lost: Vec<HookDelivery> = by_guid
        .into_values()
        .filter(|attempts| {
            attempts.iter().all(|a| {
                !(200..300).contains(&a.status_code)
                    && !a.redelivery
                    && !REFUSED.contains(&a.status_code)
            })
        })
        .filter_map(|attempts| attempts.into_iter().min_by_key(|a| a.delivered_at))
        .filter(|first| first.delivered_at >= since)
        .cloned()
        .collect();
    lost.sort_by_key(|d| (d.delivered_at, d.id));
    lost
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::app::test_pem;
    use serde_json::{Value, json};
    use wiremock::matchers::{method, path, path_regex, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn app(server: &MockServer) -> AppAuth {
        AppAuth::new("12345".to_string(), test_pem().to_string(), server.uri())
    }

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-02T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn delivery(id: u64, guid: &str, minutes_ago: i64, status: u16, redelivery: bool) -> Value {
        json!({
            "id": id,
            "guid": guid,
            "delivered_at": (now() - Duration::minutes(minutes_ago)).to_rfc3339(),
            "redelivery": redelivery,
            "status_code": status,
            "event": "issues",
        })
    }

    async fn log_page(server: &MockServer, page: Vec<Value>) {
        Mock::given(method("GET"))
            .and(path("/app/hook/deliveries"))
            .respond_with(ResponseTemplate::new(200).set_body_json(page))
            .mount(server)
            .await;
    }

    async fn accept_redeliveries(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path_regex(r"^/app/hook/deliveries/\d+/attempts$"))
            .respond_with(ResponseTemplate::new(202))
            .mount(server)
            .await;
    }

    async fn requests(server: &MockServer, verb: &str) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.method.as_str() == verb)
            .map(|r| r.url.path().to_string())
            .collect()
    }

    async fn asked(server: &MockServer) -> Vec<u64> {
        requests(server, "POST")
            .await
            .iter()
            .filter_map(|p| {
                p.trim_start_matches("/app/hook/deliveries/")
                    .trim_end_matches("/attempts")
                    .parse()
                    .ok()
            })
            .collect()
    }

    async fn since(store: &TaskStore) -> Option<String> {
        store.kv_get(SINCE_KEY).await.unwrap()
    }

    #[tokio::test]
    async fn a_failed_delivery_with_no_other_attempt_is_asked_for_again() {
        let server = MockServer::start().await;
        log_page(&server, vec![delivery(1, "a", 5, 500, false)]).await;
        accept_redeliveries(&server).await;
        let store = TaskStore::open_memory().await.unwrap();

        assert_eq!(run(&app(&server), &store, now()).await.unwrap(), 1);
        assert_eq!(asked(&server).await, [1]);
        assert_eq!(since(&store).await, Some((now() - OVERLAP).to_rfc3339()));
    }

    #[tokio::test]
    async fn a_delivery_with_a_2xx_attempt_is_not_asked_for() {
        let server = MockServer::start().await;
        log_page(
            &server,
            vec![
                delivery(3, "b", 4, 200, false),
                delivery(2, "a", 4, 202, false),
                delivery(1, "a", 5, 500, false),
            ],
        )
        .await;
        accept_redeliveries(&server).await;
        let store = TaskStore::open_memory().await.unwrap();

        assert_eq!(run(&app(&server), &store, now()).await.unwrap(), 0);
        assert!(asked(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_delivery_with_a_redelivery_attempt_is_not_asked_for_whatever_its_status() {
        let server = MockServer::start().await;
        log_page(
            &server,
            vec![
                delivery(4, "b", 3, 0, true),
                delivery(3, "b", 4, 500, false),
                delivery(2, "a", 4, 503, true),
                delivery(1, "a", 5, 500, false),
            ],
        )
        .await;
        accept_redeliveries(&server).await;
        let store = TaskStore::open_memory().await.unwrap();

        assert_eq!(run(&app(&server), &store, now()).await.unwrap(), 0);
        assert!(asked(&server).await.is_empty());
    }

    #[tokio::test]
    async fn deliveries_the_relay_refused_with_400_401_or_413_are_not_asked_for() {
        let server = MockServer::start().await;
        log_page(
            &server,
            vec![
                delivery(4, "d", 2, 502, false),
                delivery(3, "c", 3, 413, false),
                delivery(2, "b", 4, 401, false),
                delivery(1, "a", 5, 400, false),
            ],
        )
        .await;
        accept_redeliveries(&server).await;
        let store = TaskStore::open_memory().await.unwrap();

        assert_eq!(run(&app(&server), &store, now()).await.unwrap(), 1);
        assert_eq!(asked(&server).await, [4]);
    }

    #[tokio::test]
    async fn the_read_stops_at_the_stored_time() {
        let server = MockServer::start().await;
        let next = format!(
            "<{}/app/hook/deliveries?per_page=100&cursor=v1_2>; rel=\"next\"",
            server.uri()
        );
        Mock::given(method("GET"))
            .and(path("/app/hook/deliveries"))
            .and(query_param("cursor", "v1_2"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(vec![delivery(1, "z", 90, 500, false)]),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/app/hook/deliveries"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("link", next.as_str())
                    .set_body_json(vec![
                        delivery(3, "b", 5, 500, false),
                        delivery(2, "a", 40, 500, false),
                    ]),
            )
            .mount(&server)
            .await;
        accept_redeliveries(&server).await;
        let store = TaskStore::open_memory().await.unwrap();
        store
            .kv_set(SINCE_KEY, &(now() - Duration::minutes(30)).to_rfc3339())
            .await
            .unwrap();

        assert_eq!(run(&app(&server), &store, now()).await.unwrap(), 1);
        assert_eq!(asked(&server).await, [3]);
        assert_eq!(
            requests(&server, "GET").await.len(),
            1,
            "the page that reached the stored time is the last"
        );
    }

    #[tokio::test]
    async fn a_log_out_of_order_is_read_to_the_page_limit() {
        let server = MockServer::start().await;
        let next = format!(
            "<{}/app/hook/deliveries?per_page=100&cursor=more>; rel=\"next\"",
            server.uri()
        );
        Mock::given(method("GET"))
            .and(path("/app/hook/deliveries"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("link", next.as_str())
                    .set_body_json(vec![
                        delivery(1, "a", 90, 500, false),
                        delivery(2, "b", 5, 500, false),
                    ]),
            )
            .mount(&server)
            .await;
        accept_redeliveries(&server).await;
        let store = TaskStore::open_memory().await.unwrap();
        store
            .kv_set(SINCE_KEY, &(now() - Duration::minutes(30)).to_rfc3339())
            .await
            .unwrap();

        run(&app(&server), &store, now()).await.unwrap();
        assert_eq!(requests(&server, "GET").await.len(), MAX_PAGES);
    }

    /// Four full pages, ids 400 to 1 newest first, page `p` from 0 delivered `10 * (p + 1)` minutes ago
    async fn four_pages(server: &MockServer, status: impl Fn(i64, u64) -> u16) {
        let pages: Vec<Vec<Value>> = (0..4_i64)
            .map(|page| {
                (0..100_i64)
                    .map(|i| {
                        let id = (400 - page * 100 - i).unsigned_abs();
                        let code = status(page, id);
                        delivery(id, &format!("g{id}"), 10 * (page + 1), code, false)
                    })
                    .collect()
            })
            .collect();
        for (page, body) in pages.iter().enumerate() {
            let mut response = ResponseTemplate::new(200).set_body_json(body);
            if page < 3 {
                let link = format!(
                    "<{}/app/hook/deliveries?per_page=100&cursor=p{}>; rel=\"next\"",
                    server.uri(),
                    page + 1
                );
                response = response.insert_header("link", link.as_str());
            }
            let mock = Mock::given(method("GET")).and(path("/app/hook/deliveries"));
            if page == 0 {
                mock.respond_with(response).mount(server).await;
            } else {
                mock.and(query_param("cursor", format!("p{page}")))
                    .respond_with(response)
                    .with_priority(1)
                    .mount(server)
                    .await;
            }
        }
    }

    #[tokio::test]
    async fn a_read_that_stops_at_the_page_limit_goes_on_from_there_in_the_next_pass() {
        let server = MockServer::start().await;
        four_pages(
            &server,
            |page, id| {
                if page == 3 && id <= 30 { 500 } else { 200 }
            },
        )
        .await;
        accept_redeliveries(&server).await;
        let store = TaskStore::open_memory().await.unwrap();

        assert_eq!(run(&app(&server), &store, now()).await.unwrap(), 0);
        assert_eq!(requests(&server, "GET").await.len(), MAX_PAGES);
        assert_eq!(
            since(&store).await,
            Some((now() - FIRST_READ).to_rfc3339()),
            "the start of the read stays until a pass reaches it"
        );

        let later = now() + Duration::minutes(10);
        assert_eq!(run(&app(&server), &store, later).await.unwrap(), 20);
        assert_eq!(asked(&server).await, (1..=20).collect::<Vec<u64>>());
        assert_eq!(requests(&server, "GET").await.len(), MAX_PAGES + 1);

        assert_eq!(run(&app(&server), &store, later).await.unwrap(), 10);
        assert_eq!(asked(&server).await, (1..=30).collect::<Vec<u64>>());
        assert_eq!(store.kv_get(RESUME_KEY).await.unwrap(), None);
        assert_eq!(since(&store).await, Some((now() - OVERLAP).to_rfc3339()));
    }

    #[tokio::test]
    async fn a_log_of_failures_past_the_page_limit_is_asked_for_in_later_passes() {
        let server = MockServer::start().await;
        four_pages(&server, |_, _| 500).await;
        accept_redeliveries(&server).await;
        let store = TaskStore::open_memory().await.unwrap();

        assert_eq!(run(&app(&server), &store, now()).await.unwrap(), 20);
        assert_eq!(asked(&server).await, (101..=120).collect::<Vec<u64>>());
        assert_eq!(
            since(&store).await,
            Some((now() - FIRST_READ).to_rfc3339()),
            "more than 20 lost must not move the start past the pages the read did not reach"
        );

        let later = now() + Duration::minutes(10);
        for _ in 0..5 {
            assert_eq!(run(&app(&server), &store, later).await.unwrap(), 20);
        }
        let mut all = asked(&server).await;
        all.sort_unstable();
        assert_eq!(all, (1..=120).collect::<Vec<u64>>());
        assert_eq!(store.kv_get(RESUME_KEY).await.unwrap(), None);
        assert_eq!(
            since(&store).await,
            Some((now() - Duration::minutes(30)).to_rfc3339()),
            "the next read goes back to the oldest lost webhook left above the cursor"
        );
    }

    #[tokio::test]
    async fn a_delivery_that_fails_just_before_a_pass_is_asked_for_in_the_next() {
        let server = MockServer::start().await;
        let store = TaskStore::open_memory().await.unwrap();
        Mock::given(method("GET"))
            .and(path("/app/hook/deliveries"))
            .respond_with(ResponseTemplate::new(200).set_body_json(Vec::<Value>::new()))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        log_page(
            &server,
            vec![json!({
                "id": 7,
                "guid": "late",
                "delivered_at": (now() - Duration::seconds(10)).to_rfc3339(),
                "redelivery": false,
                "status_code": 502,
                "event": "check_run",
            })],
        )
        .await;
        accept_redeliveries(&server).await;

        assert_eq!(run(&app(&server), &store, now()).await.unwrap(), 0);
        let later = now() + Duration::minutes(10);
        assert_eq!(run(&app(&server), &store, later).await.unwrap(), 1);
        assert_eq!(asked(&server).await, [7]);
    }

    #[tokio::test]
    async fn more_than_20_lost_asks_for_the_20_oldest_and_starts_the_next_read_at_the_21st() {
        let server = MockServer::start().await;
        let page: Vec<Value> = (1..=25_i64)
            .rev()
            .map(|id| delivery(id.unsigned_abs(), &format!("g{id}"), 60 - id, 500, false))
            .collect();
        log_page(&server, page).await;
        accept_redeliveries(&server).await;
        let store = TaskStore::open_memory().await.unwrap();

        assert_eq!(run(&app(&server), &store, now()).await.unwrap(), 20);
        assert_eq!(asked(&server).await, (1..=20).collect::<Vec<u64>>());
        assert_eq!(
            since(&store).await,
            Some((now() - Duration::minutes(60 - 21)).to_rfc3339())
        );
    }

    #[tokio::test]
    async fn a_failed_read_keeps_the_stored_time() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/app/hook/deliveries"))
            .respond_with(ResponseTemplate::new(502))
            .mount(&server)
            .await;
        accept_redeliveries(&server).await;
        let store = TaskStore::open_memory().await.unwrap();
        let stored = (now() - Duration::minutes(10)).to_rfc3339();
        store.kv_set(SINCE_KEY, &stored).await.unwrap();

        assert!(run(&app(&server), &store, now()).await.is_err());
        assert_eq!(since(&store).await, Some(stored));
        assert!(asked(&server).await.is_empty());
    }

    #[tokio::test]
    async fn without_the_app_or_the_relay_no_request_is_made() {
        let server = MockServer::start().await;
        let store = TaskStore::open_memory().await.unwrap();

        run_if_set_up(Some(&app(&server)), "", &store).await;
        run_if_set_up(None, "https://relay.example", &store).await;

        assert!(
            server
                .received_requests()
                .await
                .unwrap_or_default()
                .is_empty()
        );
        assert_eq!(since(&store).await, None);
    }
}
