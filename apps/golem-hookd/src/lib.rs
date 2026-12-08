use axum::body::Bytes;
use axum::extract::rejection::PathRejection;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, State};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use reqwest::{redirect, Client, Url};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

mod admission;
mod client_identity;

use admission::{ClientTable, Outcome, Verdict};
use client_identity::ClientId;

pub const PUSH_BODY_LIMIT: usize = 4 * 1024;
pub const LONGEST_PENALTY: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_in_flight: usize,
    pub per_client_per_second: u32,
    pub per_client_burst: u32,
    pub failures_before_block: u32,
    pub failure_window: Duration,
    pub block_duration: Duration,
    pub max_clients: usize,
    pub upstream_timeout: Duration,
}

pub trait Clock: Send + Sync + 'static {
    fn now(&self) -> Instant;
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_in_flight: 4,
            per_client_per_second: 2,
            per_client_burst: 4,
            failures_before_block: 5,
            failure_window: Duration::from_secs(600),
            block_duration: Duration::from_secs(600),
            max_clients: 10_000,
            upstream_timeout: Duration::from_secs(60),
        }
    }
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

#[derive(Clone)]
struct Forwarder {
    upstream: Url,
    client: Client,
    in_flight: Arc<Semaphore>,
    client_table: Arc<Mutex<ClientTable>>,
    clock: Arc<dyn Clock>,
}

pub fn router(upstream: Url) -> Router {
    router_with_limits(upstream, Limits::default())
}

pub fn router_with_limits(upstream: Url, limits: Limits) -> Router {
    router_with_clock(upstream, limits, Arc::new(SystemClock))
}

pub fn router_with_clock(upstream: Url, limits: Limits, clock: Arc<dyn Clock>) -> Router {
    let client = Client::builder()
        .no_proxy()
        .redirect(redirect::Policy::none())
        .timeout(limits.upstream_timeout)
        .build()
        .expect("an HTTP client with no proxy or TLS configuration always builds");
    let forwarder = Forwarder {
        upstream,
        client,
        in_flight: Arc::new(Semaphore::new(limits.max_in_flight)),
        client_table: Arc::new(Mutex::new(ClientTable::new(&limits))),
        clock,
    };
    Router::new()
        .route(
            "/hooks/:hook",
            post(forward_push).layer(DefaultBodyLimit::max(PUSH_BODY_LIMIT)),
        )
        .with_state(forwarder)
}

fn is_hook_name(hook: &str) -> bool {
    !hook.is_empty()
        && hook != "."
        && hook != ".."
        && hook
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

impl Forwarder {
    fn admit(&self, client: ClientId) -> Verdict {
        let now = self.clock.now();
        self.client_table.lock().unwrap().admit(client, now)
    }

    fn record(&self, client: ClientId, outcome: Outcome) {
        let now = self.clock.now();
        self.client_table
            .lock()
            .unwrap()
            .record(client, outcome, now);
    }

    fn push_url(&self, hook: &str) -> Url {
        let mut url = self.upstream.clone();
        url.path_segments_mut()
            .expect("an http upstream URL has a path")
            .pop_if_empty()
            .push("pushes")
            .push(hook);
        url
    }
}

async fn forward_push(
    State(forwarder): State<Forwarder>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    hook: Result<Path<String>, PathRejection>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Ok(Path(hook)) = hook else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !is_hook_name(&hook) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let client = ClientId::of(peer, &headers);
    if forwarder.admit(client) == Verdict::TooMany {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    let Ok(_slot) = forwarder.in_flight.clone().try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let mut request = forwarder.client.post(forwarder.push_url(&hook)).body(body);
    if let Some(authorization) = headers.get(AUTHORIZATION) {
        request = request.header(AUTHORIZATION, authorization);
    }
    match relay(request).await {
        Ok(response) => {
            forwarder.record(client, Outcome::of(response.status()));
            response
        }
        Err(error) if error.is_timeout() => StatusCode::GATEWAY_TIMEOUT.into_response(),
        Err(_) => StatusCode::BAD_GATEWAY.into_response(),
    }
}

async fn relay(request: reqwest::RequestBuilder) -> reqwest::Result<Response> {
    let upstream = request.send().await?;
    let status = upstream.status();
    let content_type = upstream.headers().get(CONTENT_TYPE).cloned();
    let body = upstream.bytes().await?;
    let mut response = (status, body).into_response();
    if let Some(content_type) = content_type {
        response.headers_mut().insert(CONTENT_TYPE, content_type);
    }
    Ok(response)
}
