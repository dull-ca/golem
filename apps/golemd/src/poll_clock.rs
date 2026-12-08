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
    fn a_request_for_a_unit_not_yet_applied_waits_for_it() {
        let mut clock = PollClock::default();
        clock.request(vec![unit("web", None).path]);
        let now = Instant::now();

        assert!(clock.take_due(&[unit("app", None)], now).is_empty());
        assert!(!clock.take_due(&[unit("web", None)], now).is_empty());
    }
}
