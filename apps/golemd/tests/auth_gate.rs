//! The whole of golemd's authorization contract (ADR 0042): with a token
//! configured, every route needs `Authorization: Bearer <token>` and anything
//! else is a typed 401; with none, the routes are open.

use golemd::testing::serve_fresh;
use scroll_format::testing::{self, apt, leaf};

fn manifest_bytes() -> Vec<u8> {
    testing::manifest_bytes(leaf("h1", vec![apt("ok")]))
}

#[tokio::test]
async fn no_header_is_401_when_token_configured() {
    let base = serve_fresh("h1", Some("secret")).await;

    let resp = reqwest::get(format!("{base}/status")).await.unwrap();

    assert_eq!(resp.status().as_u16(), 401);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["kind"], "unauthorized");
}

#[tokio::test]
async fn wrong_token_is_401() {
    let base = serve_fresh("h1", Some("secret")).await;

    let resp = reqwest::Client::new()
        .get(format!("{base}/status"))
        .header("Authorization", "Bearer nope")
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status().as_u16(), 401);
}

#[tokio::test]
async fn correct_token_reaches_status_and_manifest() {
    let base = serve_fresh("h1", Some("secret")).await;

    let status_resp = reqwest::Client::new()
        .get(format!("{base}/status"))
        .header("Authorization", "Bearer secret")
        .send()
        .await
        .unwrap();
    assert_eq!(status_resp.status().as_u16(), 200);

    let manifest_resp = reqwest::Client::new()
        .post(format!("{base}/manifest"))
        .header("Authorization", "Bearer secret")
        .header("content-type", "application/octet-stream")
        .body(manifest_bytes())
        .send()
        .await
        .unwrap();
    assert_eq!(manifest_resp.status().as_u16(), 202);
}

#[tokio::test]
async fn no_token_configured_leaves_routes_open() {
    let base = serve_fresh("h1", None).await;

    let resp = reqwest::get(format!("{base}/status")).await.unwrap();

    assert_eq!(resp.status().as_u16(), 200);
}
