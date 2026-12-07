use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use scroll_format::LeafUnit;

pub const POLL_TICK: Duration = Duration::from_secs(30);
const HELD_RETRY_CEILING: Duration = Duration::from_secs(15 * 60);

#[derive(Default)]
pub(crate) struct PollClock {
    last_polled: BTreeMap<Vec<String>, Instant>,
    requested: BTreeSet<Vec<String>>,
    held_retries: BTreeMap<Vec<String>, HeldRetry>,
}

#[derive(Default)]
struct HeldRetry {
    consecutive_holds: u32,
    ticks_to_skip: u64,
}

impl HeldRetry {
    fn held_again(&mut self, poll_secs: Option<u64>) {
        self.consecutive_holds = self.consecutive_holds.saturating_add(1);
        let doubling_gap = 1u64
            .checked_shl(self.consecutive_holds - 1)
            .unwrap_or(u64::MAX);
        let ceiling = poll_secs.map_or(HELD_RETRY_CEILING, |secs| {
            Duration::from_secs(secs).min(HELD_RETRY_CEILING)
        });
        let ceiling_gap = (ceiling.as_secs() / POLL_TICK.as_secs()).max(1);
        self.ticks_to_skip = doubling_gap.min(ceiling_gap) - 1;
    }

    fn ready(&mut self) -> bool {
        if self.ticks_to_skip == 0 {
            return true;
        }
        self.ticks_to_skip -= 1;
        false
    }
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct DueUnits {
    pub units: BTreeSet<Vec<String>>,
    requested: BTreeMap<Vec<String>, Option<u64>>,
}

impl DueUnits {
    pub fn is_empty(&self) -> bool {
        self.units.is_empty()
    }
}

impl PollClock {
    pub fn request(&mut self, units: Vec<Vec<String>>) {
        for path in units {
            self.held_retries.remove(&path);
            self.requested.insert(path);
        }
    }

    pub fn take_due(&mut self, units: &[LeafUnit<'_>], now: Instant) -> DueUnits {
        self.held_retries
            .retain(|path, _| units.iter().any(|unit| &unit.path == path));
        let mut due = DueUnits::default();
        for unit in units {
            if self.requested.contains(&unit.path) && self.held_retry_ready(&unit.path) {
                self.requested.remove(&unit.path);
                due.units.insert(unit.path.clone());
                due.requested.insert(unit.path.clone(), unit.poll_secs);
                continue;
            }
            let Some(interval) = unit.poll_secs.map(Duration::from_secs) else {
                continue;
            };
            match self.last_polled.get(&unit.path) {
                None => {
                    due.units.insert(unit.path.clone());
                }
                Some(last) if now.saturating_duration_since(*last) >= interval => {
                    due.units.insert(unit.path.clone());
                }
                Some(_) => {}
            }
        }
        due
    }

    fn held_retry_ready(&mut self, path: &[String]) -> bool {
        self.held_retries.get_mut(path).is_none_or(HeldRetry::ready)
    }

    pub fn return_unpolled(&mut self, due: DueUnits) {
        self.requested.extend(due.requested.into_keys());
    }

    pub fn return_held_requests(&mut self, due: &DueUnits, held_units: &[Vec<String>]) {
        for (path, poll_secs) in &due.requested {
            if held_units.contains(path) {
                self.requested.insert(path.clone());
                self.held_retries
                    .entry(path.clone())
                    .or_default()
                    .held_again(*poll_secs);
            }
        }
        for path in due.units.iter().filter(|path| !held_units.contains(path)) {
            self.held_retries.remove(path);
        }
    }

    pub fn forget_held_retries(&mut self) {
        self.held_retries.clear();
    }

    pub fn mark_polled(&mut self, due: &DueUnits, now: Instant) {
        for path in &due.units {
            self.last_polled.insert(path.clone(), now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scroll_format::Glyph;

    fn unit(name: &str, poll_secs: Option<u64>) -> LeafUnit<'static> {
        const NO_GLYPHS: &[Glyph] = &[];
        LeafUnit {
            path: vec!["h1".to_string(), name.to_string()],
            glyphs: NO_GLYPHS,
            policy_chain: vec![],
            notifies: vec![],
            poll_secs,
        }
    }

    fn paths(due: &DueUnits) -> Vec<Vec<String>> {
        due.units.iter().cloned().collect()
    }

    #[test]
    fn a_unit_new_to_the_manifest_is_due_on_the_next_tick() {
        let mut clock = PollClock::default();
        let t0 = Instant::now();
        let app = unit("app", Some(60));
        let due = clock.take_due(std::slice::from_ref(&app), t0);
        clock.mark_polled(&due, t0);

        let later = t0 + Duration::from_secs(30);
        let due = clock.take_due(&[app, unit("web", Some(60))], later);

        assert_eq!(paths(&due), vec![unit("web", None).path]);
    }

    #[test]
    fn only_held_requests_are_returned_and_held_interval_units_wait_their_interval() {
        let mut clock = PollClock::default();
        let t0 = Instant::now();
        let units = [unit("app", None), unit("web", Some(60))];
        clock.take_due(&units, t0);
        clock.request(vec![unit("app", None).path]);
        let due = clock.take_due(&units, t0 + Duration::from_secs(61));
        assert_eq!(
            paths(&due),
            vec![unit("app", None).path, unit("web", None).path]
        );

        clock.mark_polled(&due, t0 + Duration::from_secs(61));
        clock.return_held_requests(&due, &paths(&due));

        assert_eq!(
            paths(&clock.take_due(&units, t0 + Duration::from_secs(62))),
            vec![unit("app", None).path]
        );
    }

    fn ticks_due_while_held(clock: &mut PollClock, held: &LeafUnit<'_>, ticks: u64) -> Vec<u64> {
        let t0 = Instant::now();
        let mut due_ticks = Vec::new();
        for tick in 0..ticks {
            let now = t0 + POLL_TICK * tick as u32;
            let due = clock.take_due(std::slice::from_ref(held), now);
            if due.units.contains(&held.path) {
                due_ticks.push(tick);
                clock.mark_polled(&due, now);
                clock.return_held_requests(&due, std::slice::from_ref(&held.path));
            }
        }
        due_ticks
    }

    #[test]
    fn a_held_request_is_retried_next_tick_then_after_doubling_gaps() {
        let mut clock = PollClock::default();
        let app = unit("app", None);
        clock.request(vec![app.path.clone()]);

        assert_eq!(ticks_due_while_held(&mut clock, &app, 16), [0, 1, 3, 7, 15]);
    }

    #[test]
    fn held_retries_never_wait_longer_than_fifteen_minutes() {
        let mut clock = PollClock::default();
        let app = unit("app", None);
        clock.request(vec![app.path.clone()]);

        let due_ticks = ticks_due_while_held(&mut clock, &app, 200);

        let gaps: Vec<u64> = due_ticks.windows(2).map(|pair| pair[1] - pair[0]).collect();
        assert_eq!(gaps[..6], [1, 2, 4, 8, 16, 30]);
        assert!(gaps[5..].iter().all(|gap| *gap == 30), "{gaps:?}");
    }

    #[test]
    fn held_retries_never_wait_longer_than_the_units_poll_interval() {
        let mut clock = PollClock::default();
        let app = unit("app", Some(120));
        clock.request(vec![app.path.clone()]);

        let due_ticks = ticks_due_while_held(&mut clock, &app, 20);

        let gaps: Vec<u64> = due_ticks.windows(2).map(|pair| pair[1] - pair[0]).collect();
        assert_eq!(gaps[..4], [1, 2, 4, 4]);
        assert!(gaps[2..].iter().all(|gap| *gap == 4), "{gaps:?}");
    }

    #[test]
    fn a_new_request_resets_the_held_retry_backoff() {
        let mut clock = PollClock::default();
        let app = unit("app", None);
        clock.request(vec![app.path.clone()]);
        ticks_due_while_held(&mut clock, &app, 8);

        clock.request(vec![app.path.clone()]);

        assert!(!clock
            .take_due(std::slice::from_ref(&app), Instant::now())
            .is_empty());
    }

    #[test]
    fn forgetting_held_retries_makes_every_held_request_due_next_tick() {
        let mut clock = PollClock::default();
        let app = unit("app", None);
        clock.request(vec![app.path.clone()]);
        ticks_due_while_held(&mut clock, &app, 8);

        clock.forget_held_retries();

        assert!(!clock
            .take_due(std::slice::from_ref(&app), Instant::now())
            .is_empty());
    }

    #[test]
    fn a_requested_unit_that_resolves_is_not_requested_again() {
        let mut clock = PollClock::default();
        let app = unit("app", None);
        clock.request(vec![app.path.clone()]);
        ticks_due_while_held(&mut clock, &app, 4);
        let now = Instant::now();
        let mut resolved = None;
        for tick in 0..8u32 {
            let due = clock.take_due(std::slice::from_ref(&app), now + POLL_TICK * tick);
            if !due.is_empty() {
                clock.return_held_requests(&due, &[]);
                resolved = Some(tick);
                break;
            }
        }

        assert!(resolved.is_some());
        assert!(clock
            .take_due(std::slice::from_ref(&app), now + POLL_TICK * 9)
            .is_empty());
    }

    #[test]
    fn a_unit_gone_from_the_applied_scroll_forgets_its_held_retry() {
        let mut clock = PollClock::default();
        let app = unit("app", None);
        clock.request(vec![app.path.clone()]);
        ticks_due_while_held(&mut clock, &app, 4);
        let now = Instant::now();

        clock.take_due(&[unit("web", None)], now);

        assert!(clock.held_retries.is_empty());
        assert!(!clock.take_due(std::slice::from_ref(&app), now).is_empty());
    }

    #[test]
    fn a_request_for_a_unit_not_yet_applied_waits_for_it() {
        let mut clock = PollClock::default();
        clock.request(vec![unit("web", None).path]);
        let now = Instant::now();

        assert!(clock.take_due(&[unit("app", None)], now).is_empty());
        assert!(!clock.take_due(&[unit("web", None)], now).is_empty());
    }
}
