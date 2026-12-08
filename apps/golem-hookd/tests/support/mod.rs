#![allow(dead_code)]

use axum::extract::connect_info::MockConnectInfo;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Router;
use golem_hookd::Clock;
use reqwest::Url;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::Notify;

pub async fn serve(app: Router) -> SocketAddr {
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

pub async fn serve_as_if_reached_from(peer: &str, app: Router) -> SocketAddr {
    let app = app.layer(MockConnectInfo(peer.parse::<SocketAddr>().unwrap()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

#[derive(Clone, Debug, PartialEq)]
pub struct Received {
    pub path: String,
    pub authorization: Option<String>,
    pub body: Vec<u8>,
}

pub enum Answer {
    Reply(StatusCode, String),
    Hang,
}

type AnswerRule = dyn Fn(&Received) -> Answer + Send + Sync;

#[derive(Clone)]
pub struct FakeGolemd {
    answer: Arc<AnswerRule>,
    received: Arc<Mutex<Vec<Received>>>,
    arrived: Arc<Notify>,
}

impl FakeGolemd {
    pub async fn answering(
        answer: impl Fn(&Received) -> Answer + Send + Sync + 'static,
    ) -> (FakeGolemd, Url) {
        let fake = FakeGolemd {
            answer: Arc::new(answer),
            received: Arc::default(),
            arrived: Arc::default(),
        };
        let addr = serve(
            Router::new()
                .fallback(record_and_answer)
                .with_state(fake.clone()),
        )
        .await;
        (fake, Url::parse(&format!("http://{addr}")).unwrap())
    }

    pub async fn replying(status: StatusCode, body: &str) -> (FakeGolemd, Url) {
        let body = body.to_string();
        FakeGolemd::answering(move |_| Answer::Reply(status, body.clone())).await
    }

    pub async fn hanging() -> (FakeGolemd, Url) {
        FakeGolemd::answering(|_| Answer::Hang).await
    }

    pub async fn accepting_only(authorization: &'static str) -> (FakeGolemd, Url) {
        FakeGolemd::answering(move |received| {
            if received.authorization.as_deref() == Some(authorization) {
                Answer::Reply(StatusCode::ACCEPTED, "{}".to_string())
            } else {
                Answer::Reply(StatusCode::UNAUTHORIZED, "bad token".to_string())
            }
        })
        .await
    }

    pub fn received(&self) -> Vec<Received> {
        self.received.lock().unwrap().clone()
    }

    pub async fn until_received(&self, count: usize) {
        while self.received.lock().unwrap().len() < count {
            self.arrived.notified().await;
        }
    }
}

async fn record_and_answer(State(fake): State<FakeGolemd>, request: Request) -> Response {
    let path = request.uri().path().to_string();
    let authorization = request
        .headers()
        .get("authorization")
        .map(|value| value.to_str().unwrap().to_string());
    let body = axum::body::to_bytes(request.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    let received = Received {
        path,
        authorization,
        body,
    };
    let answer = (fake.answer)(&received);
    fake.received.lock().unwrap().push(received);
    fake.arrived.notify_one();
    match answer {
        Answer::Reply(status, body) => (status, body).into_response(),
        Answer::Hang => std::future::pending().await,
    }
}

pub struct ManualClock {
    started_at: Instant,
    elapsed: Mutex<Duration>,
}

impl ManualClock {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            started_at: Instant::now(),
            elapsed: Mutex::new(Duration::ZERO),
        })
    }

    pub fn advance(&self, by: Duration) {
        *self.elapsed.lock().unwrap() += by;
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        self.started_at + *self.elapsed.lock().unwrap()
    }
}
