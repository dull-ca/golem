use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Router;
use golem_hookd::router;
use reqwest::Url;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;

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

async fn proxy_that_records_what_reaches_it() -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = seen.clone();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = vec![0; 4096];
            let read = stream.read(&mut bytes).await.unwrap_or(0);
            recorded
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&bytes[..read]).into_owned());
        }
    });
    (addr, seen)
}

#[tokio::test]
async fn the_hook_token_never_goes_through_a_proxy_from_the_environment() {
    let (proxy, reached_the_proxy) = proxy_that_records_what_reaches_it().await;
    for name in ["NO_PROXY", "no_proxy"] {
        std::env::remove_var(name);
    }
    for name in ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
        std::env::set_var(name, format!("http://{proxy}"));
    }
    let upstream_received = Arc::new(Mutex::new(Vec::<String>::new()));
    let upstream = serve(
        Router::new()
            .fallback(
                |State(received): State<Arc<Mutex<Vec<String>>>>, request: Request| async move {
                    received
                        .lock()
                        .unwrap()
                        .push(request.uri().path().to_string());
                    StatusCode::ACCEPTED.into_response()
                },
            )
            .with_state(upstream_received.clone()),
    )
    .await;
    let hookd = serve(router(Url::parse(&format!("http://{upstream}")).unwrap())).await;

    let response = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post(format!("http://{hookd}/hooks/app-release"))
        .header("authorization", "Bearer s3cret")
        .body(r#"{"version":"1.4.3"}"#)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(
        *upstream_received.lock().unwrap(),
        vec!["/pushes/app-release".to_string()]
    );
    assert!(
        reached_the_proxy.lock().unwrap().is_empty(),
        "{:?}",
        reached_the_proxy.lock().unwrap()
    );
}
