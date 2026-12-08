use axum::http::StatusCode;
use golem_hookd::{router, router_with_limits, Limits};
use reqwest::Url;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

mod support;
use support::{serve, FakeGolemd, Received};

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
    let (fake, upstream) = FakeGolemd::replying(StatusCode::ACCEPTED, "{}").await;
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
        (StatusCode::UNAUTHORIZED, "bad token"),
        (StatusCode::INTERNAL_SERVER_ERROR, "boom"),
        (StatusCode::TEMPORARY_REDIRECT, "elsewhere"),
    ] {
        let (_fake, upstream) = FakeGolemd::replying(status, body).await;
        let hookd = hookd_in_front_of(upstream).await;

        let response = push(hookd, "web", r#"{"version":"1.4.3"}"#).await;

        assert_eq!(response.status(), status);
        assert_eq!(response.text().await.unwrap(), body);
    }
}

#[tokio::test]
async fn other_paths_and_methods_are_404_405_and_never_forwarded() {
    let (fake, upstream) = FakeGolemd::replying(StatusCode::ACCEPTED, "{}").await;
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
        ("POST", "/hooks/../apply", 404),
        ("POST", "/hooks/..%2Fapply", 404),
        ("POST", "/hooks/%2E%2E%2Fapply", 404),
        ("POST", "/hooks/web/../../apply", 404),
        ("POST", "/apply", 404),
        ("POST", "/state", 404),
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
async fn a_body_of_four_kib_is_forwarded_and_one_byte_more_is_413() {
    let (fake, upstream) = FakeGolemd::replying(StatusCode::ACCEPTED, "{}").await;
    let hookd = hookd_in_front_of(upstream).await;

    let oversized = push(hookd, "web", vec![b'x'; 4097]).await;
    let at_the_limit = push(hookd, "web", vec![b'x'; 4096]).await;

    assert_eq!(oversized.status(), 413);
    assert_eq!(at_the_limit.status(), 202);
    assert_eq!(
        fake.received()
            .iter()
            .map(|received| received.body.len())
            .collect::<Vec<_>>(),
        [4096]
    );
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
async fn upstream_that_never_answers_times_out_as_504() {
    let (_fake, upstream) = FakeGolemd::hanging().await;
    let hookd = serve(router_with_limits(
        upstream,
        Limits {
            upstream_timeout: Duration::from_millis(20),
            ..Limits::default()
        },
    ))
    .await;

    let response = push(hookd, "web", r#"{"version":"1.4.3"}"#).await;

    assert_eq!(response.status(), 504);
}

#[tokio::test]
async fn pushes_beyond_the_in_flight_limit_are_turned_away_with_503() {
    let (fake, upstream) = FakeGolemd::hanging().await;
    let hookd = serve(router_with_limits(
        upstream,
        Limits {
            max_in_flight: 1,
            ..Limits::default()
        },
    ))
    .await;

    let _held = tokio::spawn(push(hookd, "web", r#"{"version":"1.4.3"}"#));
    tokio::time::timeout(Duration::from_secs(5), fake.until_received(1))
        .await
        .expect("the first push reaches golemd");

    let response = push(hookd, "web", r#"{"version":"1.4.4"}"#).await;

    assert_eq!(response.status(), 503);
    assert_eq!(fake.received().len(), 1);
}
