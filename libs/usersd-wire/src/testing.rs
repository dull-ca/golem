use std::collections::BTreeMap;
use std::ops::Deref;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use crate::{AccountKind, CheckAnswer, CheckVerdict, ClientError, Request, Response, UsersdClient};

pub struct Canned(pub Result<Response, ClientError>);

impl Canned {
    pub fn answering(response: Response) -> Self {
        Self(Ok(response))
    }

    pub fn check(verdicts: &[(&str, CheckVerdict)]) -> Self {
        let verdicts: BTreeMap<String, CheckVerdict> = verdicts
            .iter()
            .map(|(file, verdict)| (file.to_string(), verdict.clone()))
            .collect();
        Self::answering(Response::Check(CheckAnswer { verdicts }))
    }

    pub fn unreachable() -> Self {
        Self(Err(connection_refused()))
    }
}

impl UsersdClient for Canned {
    fn call(&self, _request: &Request) -> Result<Response, ClientError> {
        self.0.clone()
    }
}

pub fn connection_refused() -> ClientError {
    ClientError(format!(
        "usersd socket {}: Connection refused",
        crate::SOCKET_PATH
    ))
}

type SyncHook = Box<dyn Fn() + Send + Sync>;

pub struct Recorded<C> {
    inner: C,
    requests: Mutex<Vec<Request>>,
    unreachable: AtomicBool,
    watched: Vec<String>,
    seen_at_syncs: Mutex<Vec<BTreeMap<String, bool>>>,
    before_each_sync: Option<SyncHook>,
}

impl<C: UsersdClient> Recorded<C> {
    pub fn new(inner: C) -> Self {
        Self {
            inner,
            requests: Mutex::new(Vec::new()),
            unreachable: AtomicBool::new(false),
            watched: Vec::new(),
            seen_at_syncs: Mutex::new(Vec::new()),
            before_each_sync: None,
        }
    }

    pub fn watching(mut self, paths: &[&str]) -> Self {
        self.watched = paths.iter().map(|path| path.to_string()).collect();
        self
    }

    pub fn before_each_sync(mut self, hook: impl Fn() + Send + Sync + 'static) -> Self {
        self.before_each_sync = Some(Box::new(hook));
        self
    }

    pub fn set_unreachable(&self, unreachable: bool) {
        self.unreachable.store(unreachable, Ordering::SeqCst);
    }

    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }

    pub fn syncs(&self) -> usize {
        self.count(&Request::Sync)
    }

    pub fn checks(&self) -> usize {
        self.count(&Request::Check)
    }

    pub fn id_requests(&self) -> Vec<(String, AccountKind, bool)> {
        self.requests()
            .into_iter()
            .filter_map(|request| match request {
                Request::Id { name, kind, assign } => Some((name, kind, assign)),
                _ => None,
            })
            .collect()
    }

    pub fn seen_at_sync(&self, sync: usize, path: &str) -> bool {
        self.seen_at_syncs.lock().unwrap()[sync][path]
    }

    fn count(&self, wanted: &Request) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| *request == wanted)
            .count()
    }
}

impl<C> Deref for Recorded<C> {
    type Target = C;

    fn deref(&self) -> &C {
        &self.inner
    }
}

impl<C: UsersdClient> UsersdClient for Recorded<C> {
    fn call(&self, request: &Request) -> Result<Response, ClientError> {
        self.requests.lock().unwrap().push(request.clone());
        if self.unreachable.load(Ordering::SeqCst) {
            return Err(connection_refused());
        }
        if *request == Request::Sync {
            let seen = self
                .watched
                .iter()
                .map(|path| (path.clone(), Path::new(path).exists()))
                .collect();
            self.seen_at_syncs.lock().unwrap().push(seen);
            if let Some(hook) = &self.before_each_sync {
                hook();
            }
        }
        self.inner.call(request)
    }
}
