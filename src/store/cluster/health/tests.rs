use super::*;

const MIN: Duration = Duration::from_secs(60);

fn view(leader: bool, failures: &[(NodeId, Failure)]) -> View {
    View {
        leader,
        me: 1,
        voters: vec![
            (1, "node-a".into()),
            (2, "node-b".into()),
            (3, "node-c".into()),
        ],
        failures: failures.iter().cloned().collect(),
    }
}

const LOST: Option<Quorum> = Some(Quorum {
    ready: 1,
    voters: 3,
});

const HELD: Option<Quorum> = Some(Quorum {
    ready: 3,
    voters: 3,
});

#[test]
fn a_rejected_entry_waits_longer_than_a_timeout_and_the_wait_doubles_to_the_cap() {
    let waits = Waits::default();
    let rejected: Vec<u64> = waits
        .after(Some(&Failure::Rejects { status: 422 }))
        .take(5)
        .map(|d| d.as_secs())
        .collect();
    assert_eq!(rejected, [5, 10, 20, 30, 30], "rejected waits");
    let timeout: Vec<u64> = waits
        .after(Some(&Failure::Timeout))
        .take(7)
        .map(|d| d.as_secs())
        .collect();
    assert_eq!(timeout, [1, 2, 4, 8, 16, 30, 30], "timeout waits");
}

#[test]
fn health_forgets_a_failure_after_a_success() {
    let health = Health::default();
    health.record(2, Some(Failure::Rejects { status: 422 }));
    health.record(3, Some(Failure::Timeout));
    health.record(3, None);
    assert_eq!(
        health.failures(),
        BTreeMap::from([(2, Failure::Rejects { status: 422 })]),
        "only node 2 still fails"
    );
}

#[test]
fn a_leader_without_a_majority_logs_one_waiting_line_until_the_reasons_change() {
    let mut watch = Watch::new(Duration::from_secs(600));
    let t0 = Instant::now();
    let failing = [(2, Failure::Timeout), (3, Failure::Rejects { status: 422 })];

    let (quorum, lines) = watch.step(&view(true, &failing), t0);
    assert_eq!(quorum, LOST, "one of three voters is ready");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(
        lines[0].to_string(),
        "waiting for the other machines: node-b does not answer, node-c rejects entries (422). 1 of 3 voters ready, 2 needed"
    );
    assert!(lines[0].warns(), "the waiting line is a warning");

    // Every attempt fails the same way, and none of them logs
    for s in 1..300 {
        let (_, lines) = watch.step(&view(true, &failing), t0 + Duration::from_secs(s));
        assert!(lines.is_empty(), "second {s}: {lines:?}");
    }

    let changed = [(2, Failure::Refused), (3, Failure::Rejects { status: 422 })];
    let (_, lines) = watch.step(&view(true, &changed), t0 + Duration::from_secs(300));
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0]
            .to_string()
            .contains("node-b refuses the connection"),
        "{}",
        lines[0]
    );

    let (_, lines) = watch.step(&view(true, &changed), t0 + Duration::from_secs(899));
    assert!(
        lines.is_empty(),
        "no reminder before ten minutes: {lines:?}"
    );
    let (_, lines) = watch.step(&view(true, &changed), t0 + Duration::from_secs(900));
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0]
            .to_string()
            .starts_with("still waiting for the other machines after 15m"),
        "{}",
        lines[0]
    );

    let (quorum, lines) = watch.step(
        &view(true, &[(3, Failure::Rejects { status: 422 })]),
        t0 + Duration::from_secs(901),
    );
    assert_eq!(
        quorum,
        Some(Quorum {
            ready: 2,
            voters: 3
        }),
        "two voters are ready"
    );
    assert_eq!(
        lines.iter().map(ToString::to_string).collect::<Vec<_>>(),
        ["the cluster has a majority again: 2 of 3 voters ready"]
    );
    assert!(!lines[0].warns(), "the majority line is info");
}

#[test]
fn one_failing_peer_under_a_majority_logs_once_when_it_starts_and_once_when_it_ends() {
    let mut watch = Watch::new(Duration::from_secs(600));
    let t0 = Instant::now();
    let (_, lines) = watch.step(&view(true, &[]), t0);
    assert!(lines.is_empty(), "{lines:?}");

    let failing = [(3, Failure::Timeout)];
    let (_, lines) = watch.step(&view(true, &failing), t0 + Duration::from_secs(1));
    assert_eq!(
        lines.iter().map(ToString::to_string).collect::<Vec<_>>(),
        ["node-c does not answer, the majority holds"]
    );
    for s in 2..100 {
        let (_, lines) = watch.step(&view(true, &failing), t0 + Duration::from_secs(s));
        assert!(lines.is_empty(), "second {s}: {lines:?}");
    }

    let (_, lines) = watch.step(&view(true, &[]), t0 + Duration::from_secs(100));
    assert_eq!(
        lines.iter().map(ToString::to_string).collect::<Vec<_>>(),
        ["node-c takes entries again"]
    );
}

#[test]
fn a_follower_logs_nothing_and_reports_no_quorum() {
    let mut watch = Watch::new(Duration::from_secs(600));
    let (quorum, lines) = watch.step(&view(false, &[(2, Failure::Timeout)]), Instant::now());
    assert_eq!(quorum, None, "a follower has no quorum to report");
    assert!(lines.is_empty(), "{lines:?}");
}

#[test]
fn the_channels_hear_once_per_loss_and_once_per_recovery() {
    let mut alerts = Alerts::new(MIN, 30 * MIN);
    let t0 = Instant::now();
    assert_eq!(alerts.step(HELD, t0), None, "a healthy start says nothing");
    assert_eq!(alerts.step(LOST, t0), None, "a short loss says nothing yet");
    assert_eq!(
        alerts.step(LOST, t0 + Duration::from_secs(59)),
        None,
        "still inside the grace"
    );
    assert!(
        matches!(
            alerts.step(LOST, t0 + MIN),
            Some(Alert::Lost { changes: 1, .. })
        ),
        "the loss is sent after a minute"
    );
    for s in 61..600 {
        assert_eq!(alerts.step(LOST, t0 + Duration::from_secs(s)), None, "{s}");
    }

    assert!(
        matches!(
            alerts.step(HELD, t0 + 10 * MIN),
            Some(Alert::Back { changes: 1, .. })
        ),
        "the recovery is sent at once"
    );
    assert_eq!(alerts.step(HELD, t0 + 11 * MIN), None, "sent once");

    assert_eq!(alerts.step(LOST, t0 + 41 * MIN), None, "grace again");
    assert!(
        matches!(
            alerts.step(LOST, t0 + 42 * MIN),
            Some(Alert::Lost { changes: 1, .. })
        ),
        "a later loss is sent again"
    );
    assert!(
        matches!(alerts.step(HELD, t0 + 43 * MIN), Some(Alert::Back { .. })),
        "and its recovery"
    );
}

#[test]
fn a_majority_lost_and_regained_ten_times_in_a_minute_sends_two_messages() {
    let mut alerts = Alerts::new(MIN, 30 * MIN);
    let t0 = Instant::now();
    let mut sent = Vec::new();
    let at = |alerts: &mut Alerts, q: Option<Quorum>, secs: u64, sent: &mut Vec<Alert>| {
        sent.extend(alerts.step(q, t0 + Duration::from_secs(secs)));
    };

    // The first loss outlasts the grace, then nine more come and go within the next minute
    at(&mut alerts, LOST, 0, &mut sent);
    at(&mut alerts, LOST, 60, &mut sent);
    at(&mut alerts, HELD, 61, &mut sent);
    for i in 0..9 {
        at(&mut alerts, LOST, 62 + i * 6, &mut sent);
        at(&mut alerts, LOST, 64 + i * 6, &mut sent);
        at(&mut alerts, HELD, 65 + i * 6, &mut sent);
    }
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(matches!(sent[0], Alert::Lost { .. }), "{sent:?}");
    assert!(matches!(sent[1], Alert::Back { .. }), "{sent:?}");

    // Once the wait is over, the next message counts the changes in between
    at(&mut alerts, LOST, 31 * 60 + 61, &mut sent);
    at(&mut alerts, LOST, 32 * 60 + 61, &mut sent);
    assert_eq!(sent.len(), 3, "{sent:?}");
    let Alert::Lost { changes, .. } = &sent[2] else {
        panic!("{sent:?}");
    };
    assert_eq!(*changes, 19, "{sent:?}");
    assert!(
        sent[2].body().contains("lost or regained 19 times"),
        "{}",
        sent[2].body()
    );
}

#[test]
fn a_follower_changes_no_alert_state() {
    let mut alerts = Alerts::new(MIN, 30 * MIN);
    let t0 = Instant::now();
    assert_eq!(alerts.step(LOST, t0), None, "grace");
    assert_eq!(
        alerts.step(None, t0 + 2 * MIN),
        None,
        "a follower says nothing"
    );
    assert!(
        alerts.step(LOST, t0 + 3 * MIN).is_some(),
        "the loss kept counting"
    );
}

#[test]
fn a_write_fails_at_once_only_after_the_majority_is_gone_for_the_grace() {
    let health = Health::default();
    let t0 = Instant::now();
    let grace = Duration::from_secs(10);
    health.set_quorum(LOST, t0);
    assert_eq!(health.no_majority(grace, t0 + Duration::from_secs(9)), None);
    assert_eq!(health.no_majority(grace, t0 + grace), LOST);

    // A loss that keeps going keeps its start, a majority clears it
    health.set_quorum(LOST, t0 + Duration::from_secs(5));
    assert_eq!(health.no_majority(grace, t0 + grace), LOST);
    health.set_quorum(HELD, t0 + grace);
    health.set_quorum(LOST, t0 + grace);
    assert_eq!(health.no_majority(grace, t0 + grace), None);
}
