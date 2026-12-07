use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use golem_hookd::{router, router_with_limits, Limits};
use reqwest::Url;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone, Debug, PartialEq)]
struct Received {
    path: String,
    authorization: Option<String>,
    body: Vec<u8>,
}

#[derive(Clone)]
enum Behaviour {
    Reply(StatusCode, &'static str),
    Hang,
}

#[derive(Clone)]
struct FakeGolemd {
    behaviour: Behaviour,
    received: Arc<Mutex<Vec<Received>>>,
}

impl FakeGolemd {
    fn received(&self) -> Vec<Received> {
        self.received.lock().unwrap().clone()
    }
}

async fn record_and_answer(
    State(fake): State<FakeGolemd>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    let path = request.uri().path().to_string();
    let body = axum::body::to_bytes(request.into_body(), usize::MAX)
        .await
        .unwrap();
    fake.received.lock().unwrap().push(Received {
        path,
        authorization: headers
            .get("authorization")
            .map(|v| v.to_str().unwrap().to_string()),
        body: body.to_vec(),
    });
    match fake.behaviour {
        Behaviour::Reply(status, body) => (status, body).into_response(),
        Behaviour::Hang => std::future::pending().await,
    }
}

async fn serve(app: Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap()
    });
    addr
}

async fn fake_golemd(behaviour: Behaviour) -> (FakeGolemd, Url) {
    let fake = FakeGolemd {
        behaviour,
        received: Arc::default(),
    };
    let addr = serve(
        Router::new()
            .fallback(record_and_answer)
            .with_state(fake.clone()),
    )
    .await;
    (fake, Url::parse(&format!("http://{addr}")).unwrap())
}

async fn hookd_in_front_of(upstream: Url) -> SocketAddr {
    serve(router(upstream)).await
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

async fn push(hookd: SocketAddr, hook: &str, body: impl Into<reqwest::Body>) -> reqwest::Response {
    client()
        .post(format!("http://{hookd}/hooks/{hook}"))
        .header("authorization", "Bearer s3cret")
        .body(body)
        .send()
        .await
        .unwrap()
}

async fn raw_status(addr: SocketAddr, method: &str, path: &str) -> u16 {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: hookd\r\nAuthorization: Bearer s3cret\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response.split_whitespace().nth(1).unwrap().parse().unwrap()
}

#[tokio::test]
async fn forwards_authorization_and_body_verbatim() {
    let (fake, upstream) = fake_golemd(Behaviour::Reply(StatusCode::ACCEPTED, "{}")).await;
    let hookd = hookd_in_front_of(upstream).await;
    let body = br#"{"version":"1.4.3"}"#.to_vec();

    let response = push(hookd, "web-app_1.prod", body.clone()).await;

    assert_eq!(response.status(), 202);
    assert_eq!(
        fake.received(),
        vec![Received {
            path: "/pushes/web-app_1.prod".into(),
            authorization: Some("Bearer s3cret".into()),
            body,
        }]
    );
}

#[tokio::test]
async fn relays_upstream_status() {
    for (status, body) in [
        (StatusCode::ACCEPTED, r#"{"units":[["web"]]}"#),
        (StatusCode::BAD_REQUEST, "malformed"),
        (StatusCode::UNAUTHORIZED, "bad token"),
        (StatusCode::NOT_FOUND, "no such hook"),
        (StatusCode::UNPROCESSABLE_ENTITY, "out of range"),
        (StatusCode::INTERNAL_SERVER_ERROR, "boom"),
        (StatusCode::TEMPORARY_REDIRECT, "elsewhere"),
    ] {
        let (_fake, upstream) = fake_golemd(Behaviour::Reply(status, body)).await;
        let hookd = hookd_in_front_of(upstream).await;

        let response = push(hookd, "web", r#"{"version":"1.4.3"}"#).await;

        assert_eq!(response.status(), status);
        assert_eq!(response.text().await.unwrap(), body);
    }
}

#[tokio::test]
async fn other_paths_and_methods_are_404_405_and_never_forwarded() {
    let (fake, upstream) = fake_golemd(Behaviour::Reply(StatusCode::ACCEPTED, "{}")).await;
    let hookd = hookd_in_front_of(upstream).await;

    for (method, path, expected) in [
        ("GET", "/hooks/web", 405),
        ("PUT", "/hooks/web", 405),
        ("POST", "/", 404),
        ("POST", "/hooks", 404),
        ("POST", "/hooks/", 404),
        ("POST", "/pushes/web", 404),
        ("POST", "/hooks/web/extra", 404),
        ("POST", "/hooks/.", 404),
        ("POST", "/hooks/..", 404),
        ("POST", "/hooks/a%2Fb", 404),
        ("POST", "/hooks/a%2fb", 404),
        ("POST", "/hooks/sp%20ace", 404),
        ("POST", "/hooks/%2E%2E", 404),
        ("POST", "/hooks/caf%C3%A9", 404),
    ] {
        assert_eq!(
            raw_status(hookd, method, path).await,
            expected,
            "{method} {path}"
        );
    }
    assert_eq!(fake.received(), vec![]);
}

#[tokio::test]
async fn oversized_body_is_413_and_never_forwarded() {
    let (fake, upstream) = fake_golemd(Behaviour::Reply(StatusCode::ACCEPTED, "{}")).await;
    let hookd = hookd_in_front_of(upstream).await;

    let response = push(hookd, "web", vec![b'x'; 4097]).await;

    assert_eq!(response.status(), 413);
    assert_eq!(fake.received(), vec![]);
}

#[tokio::test]
async fn body_of_exactly_four_kib_is_forwarded() {
    let (fake, upstream) = fake_golemd(Behaviour::Reply(StatusCode::ACCEPTED, "{}")).await;
    let hookd = hookd_in_front_of(upstream).await;

    let response = push(hookd, "web", vec![b'x'; 4096]).await;

    assert_eq!(response.status(), 202);
    assert_eq!(fake.received()[0].body.len(), 4096);
}

#[tokio::test]
async fn upstream_down_is_502() {
    let vacated = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = Url::parse(&format!("http://{}", vacated.local_addr().unwrap())).unwrap();
    drop(vacated);
    let hookd = hookd_in_front_of(upstream).await;

    let response = push(hookd, "web", r#"{"version":"1.4.3"}"#).await;

    assert_eq!(response.status(), 502);
}

#[tokio::test]
async fn golemd_control_routes_are_unreachable_through_it() {
    let (fake, upstream) = fake_golemd(Behaviour::Reply(StatusCode::ACCEPTED, "{}")).await;
    let hookd = hookd_in_front_of(upstream).await;

    for path in [
        "/hooks/../apply",
        "/hooks/..%2Fapply",
        "/hooks/%2E%2E%2Fapply",
        "/hooks/web/../../apply",
        "/apply",
        "/state",
    ] {
        assert_eq!(raw_status(hookd, "POST", path).await, 404, "{path}");
    }
    assert_eq!(fake.received(), vec![]);
}

#[tokio::test]
async fn upstream_that_never_answers_times_out_as_504() {
    let (_fake, upstream) = fake_golemd(Behaviour::Hang).await;
    let hookd = serve(router_with_limits(
        upstream,
        Limits {
            upstream_timeout: Duration::from_millis(200),
            ..Limits::default()
        },
    ))
    .await;

    let response = push(hookd, "web", r#"{"version":"1.4.3"}"#).await;

    assert_eq!(response.status(), 504);
}

#[tokio::test]
async fn pushes_beyond_the_in_flight_limit_are_turned_away_with_503() {
    let (fake, upstream) = fake_golemd(Behaviour::Hang).await;
    let hookd = serve(router_with_limits(
        upstream,
        Limits {
            max_in_flight: 1,
            ..Limits::default()
        },
    ))
    .await;

    let _held = tokio::spawn(push(hookd, "web", r#"{"version":"1.4.3"}"#));
    tokio::time::timeout(Duration::from_secs(5), async {
        while fake.received().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the first push reaches golemd");

    let response = push(hookd, "web", r#"{"version":"1.4.4"}"#).await;

    assert_eq!(response.status(), 503);
    assert_eq!(fake.received().len(), 1);
}

#[tokio::test]
async fn pushes_beyond_a_clients_burst_are_turned_away_with_429() {
    let (fake, upstream) = fake_golemd(Behaviour::Reply(StatusCode::ACCEPTED, "{}")).await;
    let hookd = serve(router_with_limits(
        upstream,
        Limits {
            per_client_per_second: 1,
            per_client_burst: 2,
            ..Limits::default()
        },
    ))
    .await;

    let mut statuses = Vec::new();
    for _ in 0..3 {
        statuses.push(push(hookd, "web", r#"{"version":"1.4.3"}"#).await.status());
    }

    assert_eq!(statuses, [202, 202, 429]);
    assert_eq!(fake.received().len(), 2);
}
