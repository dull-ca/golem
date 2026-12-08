use golem_hookd::{router_with_clock, Limits};
use reqwest::Url;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

mod support;
use support::{serve_as_if_reached_from, FakeGolemd, ManualClock};

const LOOPBACK_PEER: &str = "127.0.0.1:50000";
const GOOD_TOKEN: &str = "Bearer good";

struct Hookd {
    addr: SocketAddr,
    clock: Arc<ManualClock>,
}

async fn hookd_seen_from(peer: &str, upstream: Url, limits: Limits) -> Hookd {
    let clock = ManualClock::new();
    let app = router_with_clock(upstream, limits, clock.clone());
    Hookd {
        addr: serve_as_if_reached_from(peer, app).await,
        clock,
    }
}

async fn push_as(hookd: &Hookd, forwarded_for: Option<&str>, token: &str) -> u16 {
    let mut request = reqwest::Client::new()
        .post(format!("http://{}/hooks/web", hookd.addr))
        .header("authorization", token)
        .body(r#"{"version":"1.4.3"}"#);
    if let Some(forwarded_for) = forwarded_for {
        request = request.header("x-forwarded-for", forwarded_for);
    }
    request.send().await.unwrap().status().as_u16()
}

fn tight_budget() -> Limits {
    Limits {
        per_client_per_second: 1,
        per_client_burst: 2,
        ..Limits::default()
    }
}

#[tokio::test]
async fn a_junk_client_over_its_budget_does_not_spend_another_clients_budget() {
    let (golemd, upstream) = FakeGolemd::accepting_only(GOOD_TOKEN).await;
    let hookd = hookd_seen_from(LOOPBACK_PEER, upstream, tight_budget()).await;
    let junk = Some("198.51.100.7");
    let ci = Some("203.0.113.20");

    let junk_statuses = [
        push_as(&hookd, junk, GOOD_TOKEN).await,
        push_as(&hookd, junk, GOOD_TOKEN).await,
        push_as(&hookd, junk, GOOD_TOKEN).await,
    ];

    assert_eq!(junk_statuses, [202, 202, 429]);
    assert_eq!(push_as(&hookd, ci, GOOD_TOKEN).await, 202);
    assert_eq!(golemd.received().len(), 3);
}

#[tokio::test]
async fn a_client_budget_refills_with_time() {
    let (_golemd, upstream) = FakeGolemd::accepting_only(GOOD_TOKEN).await;
    let hookd = hookd_seen_from(LOOPBACK_PEER, upstream, tight_budget()).await;
    let ci = Some("203.0.113.20");

    assert_eq!(push_as(&hookd, ci, GOOD_TOKEN).await, 202);
    assert_eq!(push_as(&hookd, ci, GOOD_TOKEN).await, 202);
    assert_eq!(push_as(&hookd, ci, GOOD_TOKEN).await, 429);
    hookd.clock.advance(Duration::from_secs(1));
    assert_eq!(push_as(&hookd, ci, GOOD_TOKEN).await, 202);
}

fn generous_budget() -> Limits {
    Limits {
        per_client_per_second: 100,
        per_client_burst: 100,
        ..Limits::default()
    }
}

#[tokio::test]
async fn five_rejected_tokens_block_a_client_without_forwarding_while_a_good_client_still_gets_through(
) {
    let (golemd, upstream) = FakeGolemd::accepting_only(GOOD_TOKEN).await;
    let hookd = hookd_seen_from(LOOPBACK_PEER, upstream, generous_budget()).await;
    let guesser = Some("198.51.100.7");
    let ci = Some("203.0.113.20");

    for _ in 0..5 {
        assert_eq!(push_as(&hookd, guesser, "Bearer guess").await, 401);
    }
    assert_eq!(golemd.received().len(), 5);

    assert_eq!(push_as(&hookd, guesser, GOOD_TOKEN).await, 429);
    assert_eq!(golemd.received().len(), 5);
    assert_eq!(push_as(&hookd, ci, GOOD_TOKEN).await, 202);
}

#[tokio::test]
async fn a_blocked_client_is_let_back_in_after_the_block_lapses() {
    let (_golemd, upstream) = FakeGolemd::accepting_only(GOOD_TOKEN).await;
    let hookd = hookd_seen_from(LOOPBACK_PEER, upstream, generous_budget()).await;
    let guesser = Some("198.51.100.7");

    for _ in 0..5 {
        push_as(&hookd, guesser, "Bearer guess").await;
    }
    hookd.clock.advance(Duration::from_secs(9 * 60));
    assert_eq!(push_as(&hookd, guesser, GOOD_TOKEN).await, 429);
    hookd.clock.advance(Duration::from_secs(60));
    assert_eq!(push_as(&hookd, guesser, GOOD_TOKEN).await, 202);
}

#[tokio::test]
async fn failures_older_than_the_window_do_not_count() {
    let (_golemd, upstream) = FakeGolemd::accepting_only(GOOD_TOKEN).await;
    let hookd = hookd_seen_from(LOOPBACK_PEER, upstream, generous_budget()).await;
    let ci = Some("203.0.113.20");

    for _ in 0..4 {
        push_as(&hookd, ci, "Bearer stale").await;
    }
    hookd.clock.advance(Duration::from_secs(10 * 60 + 1));
    assert_eq!(push_as(&hookd, ci, "Bearer stale").await, 401);
    assert_eq!(push_as(&hookd, ci, GOOD_TOKEN).await, 202);
}

#[tokio::test]
async fn an_accepted_push_clears_the_client_failures() {
    let (_golemd, upstream) = FakeGolemd::accepting_only(GOOD_TOKEN).await;
    let hookd = hookd_seen_from(LOOPBACK_PEER, upstream, generous_budget()).await;
    let ci = Some("203.0.113.20");

    for _ in 0..4 {
        assert_eq!(push_as(&hookd, ci, "Bearer rotated").await, 401);
    }
    assert_eq!(push_as(&hookd, ci, GOOD_TOKEN).await, 202);
    for _ in 0..4 {
        assert_eq!(push_as(&hookd, ci, "Bearer rotated").await, 401);
    }

    assert_eq!(push_as(&hookd, ci, GOOD_TOKEN).await, 202);
}
