use crate::client_identity::ClientId;
use crate::{Limits, LONGEST_PENALTY};
use axum::http::StatusCode;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Admit,
    TooMany,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Accepted,
    Refused,
    Neutral,
}

struct Client {
    tokens: f64,
    refilled_at: Instant,
    recent_failures: VecDeque<Instant>,
    blocked_since: Option<Instant>,
    last_seen: Instant,
}

pub struct ClientTable {
    burst: f64,
    refill_per_second: f64,
    failures_before_block: usize,
    failure_window: Duration,
    block_duration: Duration,
    max_clients: usize,
    clients: HashMap<ClientId, Client>,
    by_last_seen: BTreeSet<(Instant, ClientId)>,
}

impl ClientTable {
    pub fn new(limits: &Limits) -> Self {
        Self {
            burst: f64::from(limits.per_client_burst),
            refill_per_second: f64::from(limits.per_client_per_second),
            failures_before_block: limits.failures_before_block as usize,
            failure_window: limits.failure_window.min(LONGEST_PENALTY),
            block_duration: limits.block_duration.min(LONGEST_PENALTY),
            max_clients: limits.max_clients,
            clients: HashMap::new(),
            by_last_seen: BTreeSet::new(),
        }
    }

    pub fn admit(&mut self, id: ClientId, now: Instant) -> Verdict {
        let (burst, refill_per_second, block_duration) =
            (self.burst, self.refill_per_second, self.block_duration);
        let client = self.seen(id, now);
        if client
            .blocked_since
            .is_some_and(|since| now.saturating_duration_since(since) < block_duration)
        {
            return Verdict::TooMany;
        }
        client.blocked_since = None;
        let elapsed = now
            .saturating_duration_since(client.refilled_at)
            .as_secs_f64();
        client.tokens = (client.tokens + elapsed * refill_per_second).min(burst);
        client.refilled_at = now;
        if client.tokens >= 1.0 {
            client.tokens -= 1.0;
            Verdict::Admit
        } else {
            Verdict::TooMany
        }
    }

    pub fn record(&mut self, id: ClientId, outcome: Outcome, now: Instant) {
        match outcome {
            Outcome::Accepted => {
                if let Some(client) = self.clients.get_mut(&id) {
                    client.recent_failures.clear();
                }
            }
            Outcome::Neutral => {}
            Outcome::Refused => self.record_failure(id, now),
        }
    }

    fn record_failure(&mut self, id: ClientId, now: Instant) {
        let (failures_before_block, failure_window) =
            (self.failures_before_block, self.failure_window);
        let client = self.seen(id, now);
        while client
            .recent_failures
            .front()
            .is_some_and(|&failed_at| now.saturating_duration_since(failed_at) >= failure_window)
        {
            client.recent_failures.pop_front();
        }
        client.recent_failures.push_back(now);
        if client.recent_failures.len() >= failures_before_block {
            client.recent_failures.clear();
            client.blocked_since = Some(now);
        }
    }

    fn seen(&mut self, id: ClientId, now: Instant) -> &mut Client {
        match self.clients.get(&id) {
            Some(client) => {
                self.by_last_seen.remove(&(client.last_seen, id));
            }
            None if self.clients.len() >= self.max_clients => self.forget_the_stalest_client(),
            None => {}
        }
        self.by_last_seen.insert((now, id));
        let burst = self.burst;
        let client = self.clients.entry(id).or_insert_with(|| Client {
            tokens: burst,
            refilled_at: now,
            recent_failures: VecDeque::new(),
            blocked_since: None,
            last_seen: now,
        });
        client.last_seen = now;
        client
    }

    fn forget_the_stalest_client(&mut self) {
        if let Some((_, stalest)) = self.by_last_seen.pop_first() {
            self.clients.remove(&stalest);
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        debug_assert_eq!(self.clients.len(), self.by_last_seen.len());
        self.clients.len()
    }
}

impl Outcome {
    pub fn of(status: StatusCode) -> Self {
        if status.is_success() {
            Self::Accepted
        } else if matches!(
            status,
            StatusCode::UNAUTHORIZED | StatusCode::NOT_FOUND | StatusCode::UNPROCESSABLE_ENTITY
        ) {
            Self::Refused
        } else {
            Self::Neutral
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ClientTable, Outcome, Verdict};
    use crate::client_identity::ClientId;
    use crate::Limits;
    use axum::http::{HeaderMap, StatusCode};
    use std::net::{Ipv4Addr, SocketAddr};
    use std::time::{Duration, Instant};

    fn client(last_octet: u8) -> ClientId {
        let peer = SocketAddr::from((Ipv4Addr::new(198, 51, 100, last_octet), 443));
        ClientId::of(peer, &HeaderMap::new())
    }

    #[test]
    fn an_enormous_block_does_not_overflow_and_holds_for_the_longest_penalty() {
        let mut table = ClientTable::new(&Limits {
            failures_before_block: 1,
            failure_window: Duration::MAX,
            block_duration: Duration::MAX,
            ..Limits::default()
        });
        let now = Instant::now();
        let guesser = client(7);

        assert_eq!(table.admit(guesser, now), Verdict::Admit);
        table.record(guesser, Outcome::Refused, now);

        let just_inside = now + crate::LONGEST_PENALTY - Duration::from_secs(1);
        assert_eq!(table.admit(guesser, just_inside), Verdict::TooMany);
        assert_eq!(
            table.admit(guesser, now + crate::LONGEST_PENALTY),
            Verdict::Admit
        );
    }

    #[test]
    fn a_failure_is_kept_when_its_client_was_evicted_while_in_flight() {
        let mut table = ClientTable::new(&Limits {
            failures_before_block: 1,
            max_clients: 1,
            ..Limits::default()
        });
        let now = Instant::now();
        let (guesser, other) = (client(7), client(8));

        assert_eq!(table.admit(guesser, now), Verdict::Admit);
        assert_eq!(table.admit(other, now), Verdict::Admit);
        table.record(guesser, Outcome::Refused, now);

        assert_eq!(table.admit(guesser, now), Verdict::TooMany);
    }

    #[test]
    fn the_client_seen_longest_ago_is_evicted_not_the_first_inserted() {
        let mut table = ClientTable::new(&Limits {
            per_client_burst: 1,
            max_clients: 2,
            ..Limits::default()
        });
        let started_at = Instant::now();
        let at = |millis| started_at + Duration::from_millis(millis);
        let (first, second, third) = (client(1), client(2), client(3));

        table.admit(first, at(0));
        table.admit(second, at(1));
        assert_eq!(table.admit(first, at(2)), Verdict::TooMany);
        table.admit(third, at(3));

        assert_eq!(table.len(), 2);
        assert_eq!(table.admit(first, at(4)), Verdict::TooMany);
        assert_eq!(table.admit(second, at(5)), Verdict::Admit);
    }

    #[test]
    fn a_refused_answer_counts_against_the_client_and_a_server_error_does_not() {
        for (status, outcome) in [
            (StatusCode::OK, Outcome::Accepted),
            (StatusCode::ACCEPTED, Outcome::Accepted),
            (StatusCode::UNAUTHORIZED, Outcome::Refused),
            (StatusCode::NOT_FOUND, Outcome::Refused),
            (StatusCode::UNPROCESSABLE_ENTITY, Outcome::Refused),
            (StatusCode::BAD_REQUEST, Outcome::Neutral),
            (StatusCode::TOO_MANY_REQUESTS, Outcome::Neutral),
            (StatusCode::INTERNAL_SERVER_ERROR, Outcome::Neutral),
            (StatusCode::BAD_GATEWAY, Outcome::Neutral),
        ] {
            assert_eq!(Outcome::of(status), outcome, "{status}");
        }
    }
}
