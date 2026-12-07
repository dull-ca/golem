use axum::extract::connect_info::MockConnectInfo;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Router;
use golem_hookd::{router_with_clock, Clock, Limits};
use reqwest::Url;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;

const LOOPBACK_PEER: &str = "127.0.0.1:50000";
const GOOD_TOKEN: &str = "Bearer good";

struct ManualClock {
    started_at: Instant,
    elapsed: Mutex<Duration>,
}

impl ManualClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            started_at: Instant::now(),
            elapsed: Mutex::new(Duration::ZERO),
        })
    }

    fn advance(&self, by: Duration) {
        *self.elapsed.lock().unwrap() += by;
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        self.started_at + *self.elapsed.lock().unwrap()
    }
}

#[derive(Clone, Default)]
struct TokenCheckingGolemd {
    forwarded: Arc<Mutex<usize>>,
}

impl TokenCheckingGolemd {
    fn forwarded(&self) -> usize {
        *self.forwarded.lock().unwrap()
    }
}

async fn accept_only_the_good_token(
    State(golemd): State<TokenCheckingGolemd>,
    request: Request,
) -> Response {
    *golemd.forwarded.lock().unwrap() += 1;
    let authorized = request
        .headers()
        .get("authorization")
        .is_some_and(|value| value == GOOD_TOKEN);
    if authorized {
        (StatusCode::ACCEPTED, "{}").into_response()
    } else {
        (StatusCode::UNAUTHORIZED, "bad token").into_response()
    }
}

async fn serve(app: Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

async fn token_checking_golemd() -> (TokenCheckingGolemd, Url) {
    let golemd = TokenCheckingGolemd::default();
    let addr = serve(
        Router::new()
            .fallback(accept_only_the_good_token)
            .with_state(golemd.clone()),
    )
    .await;
    (golemd, Url::parse(&format!("http://{addr}")).unwrap())
}

struct Hookd {
    addr: SocketAddr,
    clock: Arc<ManualClock>,
}

async fn hookd_seen_from(peer: &str, upstream: Url, limits: Limits) -> Hookd {
    let clock = ManualClock::new();
    let app = router_with_clock(upstream, limits, clock.clone())
        .layer(MockConnectInfo(peer.parse::<SocketAddr>().unwrap()));
    Hookd {
        addr: serve(app).await,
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
    let (golemd, upstream) = token_checking_golemd().await;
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
    assert_eq!(golemd.forwarded(), 3);
}

#[tokio::test]
async fn a_client_budget_refills_with_time() {
    let (_golemd, upstream) = token_checking_golemd().await;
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
    let (golemd, upstream) = token_checking_golemd().await;
    let hookd = hookd_seen_from(LOOPBACK_PEER, upstream, generous_budget()).await;
    let guesser = Some("198.51.100.7");
    let ci = Some("203.0.113.20");

    for _ in 0..5 {
        assert_eq!(push_as(&hookd, guesser, "Bearer guess").await, 401);
    }
    assert_eq!(golemd.forwarded(), 5);

    assert_eq!(push_as(&hookd, guesser, GOOD_TOKEN).await, 429);
    assert_eq!(golemd.forwarded(), 5);
    assert_eq!(push_as(&hookd, ci, GOOD_TOKEN).await, 202);
}

#[tokio::test]
async fn a_blocked_client_is_let_back_in_after_the_block_lapses() {
    let (_golemd, upstream) = token_checking_golemd().await;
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
    let (_golemd, upstream) = token_checking_golemd().await;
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
    let (_golemd, upstream) = token_checking_golemd().await;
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

#[tokio::test]
async fn not_found_and_unprocessable_answers_count_as_failures_too() {
    for status in [StatusCode::NOT_FOUND, StatusCode::UNPROCESSABLE_ENTITY] {
        let addr = serve(Router::new().fallback(move || async move { status })).await;
        let upstream = Url::parse(&format!("http://{addr}")).unwrap();
        let hookd = hookd_seen_from(LOOPBACK_PEER, upstream, generous_budget()).await;

        for _ in 0..5 {
            assert_eq!(push_as(&hookd, None, GOOD_TOKEN).await, status.as_u16());
        }

        assert_eq!(push_as(&hookd, None, GOOD_TOKEN).await, 429, "{status}");
    }
}

#[tokio::test]
async fn server_errors_are_not_held_against_the_client() {
    let addr = serve(Router::new().fallback(|| async { StatusCode::INTERNAL_SERVER_ERROR })).await;
    let upstream = Url::parse(&format!("http://{addr}")).unwrap();
    let hookd = hookd_seen_from(LOOPBACK_PEER, upstream, generous_budget()).await;

    for _ in 0..6 {
        assert_eq!(push_as(&hookd, None, GOOD_TOKEN).await, 500);
    }
}

#[tokio::test]
async fn a_spoofed_leftmost_forwarded_for_entry_does_not_change_identity() {
    let (_golemd, upstream) = token_checking_golemd().await;
    let hookd = hookd_seen_from(LOOPBACK_PEER, upstream, tight_budget()).await;

    assert_eq!(
        push_as(&hookd, Some("10.0.0.1, 198.51.100.7"), GOOD_TOKEN).await,
        202
    );
    assert_eq!(
        push_as(&hookd, Some("10.0.0.2, 198.51.100.7"), GOOD_TOKEN).await,
        202
    );
    assert_eq!(
        push_as(&hookd, Some("10.0.0.3, 198.51.100.7"), GOOD_TOKEN).await,
        429
    );
    assert_eq!(push_as(&hookd, Some("198.51.100.8"), GOOD_TOKEN).await, 202);
}

#[tokio::test]
async fn a_non_loopback_peer_is_keyed_by_its_own_address_whatever_it_forwards() {
    let (_golemd, upstream) = token_checking_golemd().await;
    let hookd = hookd_seen_from("192.0.2.9:40000", upstream, tight_budget()).await;

    assert_eq!(push_as(&hookd, Some("198.51.100.1"), GOOD_TOKEN).await, 202);
    assert_eq!(push_as(&hookd, Some("198.51.100.2"), GOOD_TOKEN).await, 202);
    assert_eq!(push_as(&hookd, Some("198.51.100.3"), GOOD_TOKEN).await, 429);
}

#[tokio::test]
async fn a_malformed_forwarded_for_falls_back_to_the_peer() {
    let (_golemd, upstream) = token_checking_golemd().await;
    let hookd = hookd_seen_from(LOOPBACK_PEER, upstream, tight_budget()).await;

    assert_eq!(
        push_as(&hookd, Some("not-an-address"), GOOD_TOKEN).await,
        202
    );
    assert_eq!(
        push_as(&hookd, Some("198.51.100.7, "), GOOD_TOKEN).await,
        202
    );
    assert_eq!(push_as(&hookd, None, GOOD_TOKEN).await, 429);
    assert_eq!(push_as(&hookd, Some("198.51.100.7"), GOOD_TOKEN).await, 202);
}

#[tokio::test]
async fn ipv6_clients_in_one_slash_64_share_an_identity() {
    let (_golemd, upstream) = token_checking_golemd().await;
    let hookd = hookd_seen_from(LOOPBACK_PEER, upstream, tight_budget()).await;

    assert_eq!(
        push_as(&hookd, Some("2001:db8:1:2::1"), GOOD_TOKEN).await,
        202
    );
    assert_eq!(
        push_as(&hookd, Some("2001:db8:1:2:ffff::9"), GOOD_TOKEN).await,
        202
    );
    assert_eq!(
        push_as(&hookd, Some("2001:db8:1:2:abcd::1"), GOOD_TOKEN).await,
        429
    );
    assert_eq!(
        push_as(&hookd, Some("2001:db8:1:3::1"), GOOD_TOKEN).await,
        202
    );
}

#[tokio::test]
async fn the_client_table_forgets_the_stalest_client_beyond_its_cap() {
    let (_golemd, upstream) = token_checking_golemd().await;
    let limits = Limits {
        per_client_per_second: 1,
        per_client_burst: 1,
        max_clients: 2,
        ..Limits::default()
    };
    let hookd = hookd_seen_from(LOOPBACK_PEER, upstream, limits).await;

    assert_eq!(push_as(&hookd, Some("198.51.100.1"), GOOD_TOKEN).await, 202);
    assert_eq!(push_as(&hookd, Some("198.51.100.1"), GOOD_TOKEN).await, 429);
    hookd.clock.advance(Duration::from_millis(1));
    assert_eq!(push_as(&hookd, Some("198.51.100.2"), GOOD_TOKEN).await, 202);
    hookd.clock.advance(Duration::from_millis(1));
    assert_eq!(push_as(&hookd, Some("198.51.100.3"), GOOD_TOKEN).await, 202);

    assert_eq!(push_as(&hookd, Some("198.51.100.1"), GOOD_TOKEN).await, 202);
}

#[tokio::test]
async fn the_rightmost_entry_of_the_last_forwarded_for_line_is_the_client() {
    let (_golemd, upstream) = token_checking_golemd().await;
    let hookd = hookd_seen_from(LOOPBACK_PEER, upstream, tight_budget()).await;
    let push_with_two_lines = |first_line: &'static str| {
        reqwest::Client::new()
            .post(format!("http://{}/hooks/web", hookd.addr))
            .header("authorization", GOOD_TOKEN)
            .header("x-forwarded-for", first_line)
            .header("x-forwarded-for", "10.0.0.9, 198.51.100.7")
            .body(r#"{"version":"1.4.3"}"#)
            .send()
    };

    assert_eq!(
        push_with_two_lines("192.0.2.1").await.unwrap().status(),
        202
    );
    assert_eq!(
        push_with_two_lines("192.0.2.2").await.unwrap().status(),
        202
    );
    assert_eq!(
        push_with_two_lines("192.0.2.3").await.unwrap().status(),
        429
    );
    assert_eq!(push_as(&hookd, Some("198.51.100.7"), GOOD_TOKEN).await, 429);
    assert_eq!(push_as(&hookd, Some("192.0.2.1"), GOOD_TOKEN).await, 202);
}

#[tokio::test]
async fn an_ipv4_mapped_loopback_peer_trusts_the_forwarded_for_header() {
    let (_golemd, upstream) = token_checking_golemd().await;
    let hookd = hookd_seen_from("[::ffff:127.0.0.1]:50000", upstream, tight_budget()).await;

    assert_eq!(push_as(&hookd, Some("198.51.100.1"), GOOD_TOKEN).await, 202);
    assert_eq!(push_as(&hookd, Some("198.51.100.1"), GOOD_TOKEN).await, 202);
    assert_eq!(push_as(&hookd, Some("198.51.100.1"), GOOD_TOKEN).await, 429);
    assert_eq!(push_as(&hookd, Some("198.51.100.2"), GOOD_TOKEN).await, 202);
}
