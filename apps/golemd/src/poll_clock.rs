use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use scroll_format::LeafUnit;

pub const POLL_TICK: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(crate) struct PollClock {
    last_polled: BTreeMap<Vec<String>, Instant>,
    requested: BTreeSet<Vec<String>>,
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct DueUnits {
    pub units: BTreeSet<Vec<String>>,
    requested: BTreeSet<Vec<String>>,
}

impl DueUnits {
    pub fn is_empty(&self) -> bool {
        self.units.is_empty()
    }
}

impl PollClock {
    pub fn request(&mut self, units: Vec<Vec<String>>) {
        self.requested.extend(units);
    }

    pub fn take_due(&mut self, units: &[LeafUnit<'_>], now: Instant) -> DueUnits {
        let mut due = DueUnits::default();
        for unit in units {
            if self.requested.remove(&unit.path) {
                due.units.insert(unit.path.clone());
                due.requested.insert(unit.path.clone());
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

    pub fn return_unpolled(&mut self, due: DueUnits) {
        self.requested.extend(due.requested);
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
    fn a_unit_never_polled_is_due_on_the_first_tick() {
        let mut clock = PollClock::default();

        let due = clock.take_due(&[unit("app", Some(86400))], Instant::now());

        assert_eq!(paths(&due), vec![unit("app", None).path]);
    }

    #[test]
    fn every_restart_polls_the_unit_on_its_first_tick() {
        let units = [unit("app", Some(86400))];
        let t0 = Instant::now();

        for restart in 0..3 {
            let mut clock = PollClock::default();
            let due = clock.take_due(&units, t0 + Duration::from_secs(30 * restart));
            assert!(!due.is_empty());
        }
    }

    #[test]
    fn after_the_first_poll_the_unit_waits_a_full_interval() {
        let mut clock = PollClock::default();
        let units = [unit("app", Some(60))];
        let t0 = Instant::now();
        let due = clock.take_due(&units, t0);
        clock.mark_polled(&due, t0);

        assert!(clock
            .take_due(&units, t0 + Duration::from_secs(59))
            .is_empty());
        assert!(!clock
            .take_due(&units, t0 + Duration::from_secs(60))
            .is_empty());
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
    fn a_unit_not_marked_polled_stays_due() {
        let mut clock = PollClock::default();
        let t0 = Instant::now();
        let units = [unit("app", Some(60))];
        let first = clock.take_due(&units, t0);
        clock.mark_polled(&first, t0);

        let skipped = clock.take_due(&units, t0 + Duration::from_secs(61));
        clock.return_unpolled(skipped);

        assert!(!clock
            .take_due(&units, t0 + Duration::from_secs(62))
            .is_empty());
    }

    #[test]
    fn a_marked_poll_restarts_the_interval() {
        let mut clock = PollClock::default();
        let t0 = Instant::now();
        let units = [unit("app", Some(60))];
        let first = clock.take_due(&units, t0);
        clock.mark_polled(&first, t0);
        let due = clock.take_due(&units, t0 + Duration::from_secs(61));

        clock.mark_polled(&due, t0 + Duration::from_secs(61));

        assert!(clock
            .take_due(&units, t0 + Duration::from_secs(90))
            .is_empty());
    }

    #[test]
    fn a_returned_request_is_due_again() {
        let mut clock = PollClock::default();
        let units = [unit("app", None)];
        clock.request(vec![unit("app", None).path]);
        let now = Instant::now();

        let skipped = clock.take_due(&units, now);
        clock.return_unpolled(skipped);

        assert!(!clock.take_due(&units, now).is_empty());
    }

    #[test]
    fn a_request_for_a_unit_not_yet_applied_waits_for_it() {
        let mut clock = PollClock::default();
        clock.request(vec![unit("web", None).path]);
        let now = Instant::now();

        assert!(clock.take_due(&[unit("app", None)], now).is_empty());
        assert!(!clock.take_due(&[unit("web", None)], now).is_empty());
    }

    #[test]
    fn the_largest_interval_never_comes_due() {
        let mut clock = PollClock::default();
        let units = [unit("app", Some(u64::MAX))];
        let t0 = Instant::now();
        let first = clock.take_due(&units, t0);
        clock.mark_polled(&first, t0);

        assert!(clock
            .take_due(&units, t0 + Duration::from_secs(u32::MAX as u64))
            .is_empty());
    }
}
