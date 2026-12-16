//! Each route pattern's stops in order, learned from the feed itself (SIRI reports every
//! upcoming stop's distance along the route).

use std::collections::HashMap;

use bustime::ids::{PatternId, StopId};
use bustime::VehicleReport;

use crate::params::Params;
use crate::stop_crossings::EventKind;

/// A stop and its position along one pattern's route.
#[derive(Debug, Clone, PartialEq)]
pub struct SequencedStop {
    /// Distance from the start of the route, meters.
    pub along_m: f64,
    pub stop: StopId,
    pub name: String,
}

/// The learned stop order of every pattern seen.
#[derive(Debug, Default)]
pub struct StopSequences {
    by_pattern: HashMap<PatternId, Vec<SequencedStop>>,
}

impl StopSequences {
    /// Returns the stops of `pattern` in route order; empty if unknown.
    pub fn stops(&self, pattern: &PatternId) -> &[SequencedStop] {
        self.by_pattern.get(pattern).map_or(&[], Vec::as_slice)
    }

    /// Records the position of every stop `report` lists and returns the stops that changed, so
    /// callers persist only those.
    pub fn observe_report(&mut self, report: &VehicleReport) -> Vec<SequencedStop> {
        let mut changed = Vec::new();
        for call in &report.calls {
            if let Some(along_m) = call.along_m {
                if self.observe(&report.pattern, &call.stop, along_m, &call.name) {
                    changed.push(SequencedStop { along_m, stop: call.stop.clone(), name: call.name.clone() });
                }
            }
        }
        changed
    }

    /// Records a stop's position and returns whether anything changed, so callers persist only then.
    pub fn observe(&mut self, pattern: &PatternId, stop: &StopId, along_m: f64, name: &str) -> bool {
        if !self.by_pattern.contains_key(pattern.as_str()) {
            self.by_pattern.insert(pattern.clone(), Vec::new());
        }
        let Some(stops) = self.by_pattern.get_mut(pattern.as_str()) else { return false };
        match stops.iter_mut().find(|s| &s.stop == stop) {
            Some(s) if (s.along_m - along_m).abs() < 0.5 && (name.is_empty() || s.name == name) => {
                return false
            }
            Some(s) => {
                s.along_m = along_m;
                if !name.is_empty() {
                    name.clone_into(&mut s.name);
                }
            }
            None => stops.push(SequencedStop { along_m, stop: stop.clone(), name: name.to_owned() }),
        }
        stops.sort_by(|a, b| a.along_m.total_cmp(&b.along_m));
        true
    }
}

/// Returns the last stop before `along_m`, by more than `position_tolerance_m`.
pub fn stop_before<'a>(stops: &'a [SequencedStop], along_m: f64, p: &Params) -> Option<&'a SequencedStop> {
    stops.iter().rev().find(|s| s.along_m < along_m - p.position_tolerance_m)
}

/// Returns the trip's origin, if the first known stop is at the start of the route.
pub fn origin<'a>(stops: &'a [SequencedStop], p: &Params) -> Option<&'a SequencedStop> {
    stops.first().filter(|s| p.is_origin(s))
}

/// Returns whether `stop` is the last stop of the pattern.
pub fn is_final(stops: &[SequencedStop], stop: &StopId) -> bool {
    stops.last().is_some_and(|s| &s.stop == stop)
}

/// Returns where along the route a bus counts as arrived at the stop `stop_m` along it.
///
/// That is within the arrival radius (wider at the final stop, where buses park short), but no
/// more than halfway back to the stop before, so close stops are still reached in order.
pub fn arrival_point(stops: &[SequencedStop], stop_m: f64, final_stop: bool, p: &Params) -> f64 {
    let before = stops.partition_point(|s| s.along_m < stop_m);
    let gap_m = before.checked_sub(1).map_or(f64::INFINITY, |i| stop_m - stops[i].along_m);
    stop_m - p.arrive_radius_m(final_stop).min(gap_m / 2.0)
}

/// Returns where along the route a bus crosses `stops[index]`, and what crossing it means.
///
/// At the origin, crossing means leaving: `depart_offset_m` past the stop. Elsewhere it means
/// arriving, at the [`arrival_point`].
///
/// # Panics
///
/// Panics if `index` is out of bounds.
pub fn crossing(stops: &[SequencedStop], index: usize, p: &Params) -> (f64, EventKind) {
    let stop = &stops[index];
    if index == 0 && p.is_origin(stop) {
        (stop.along_m + p.depart_offset_m, EventKind::Depart)
    } else {
        (arrival_point(stops, stop.along_m, index + 1 == stops.len(), p), EventKind::Arrive)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_stops_ordered_and_reports_changes() {
        let mut p = StopSequences::default();
        let pat = PatternId::from("P");
        assert!(p.observe(&pat, &"B".into(), 300.0, "B"));
        assert!(p.observe(&pat, &"A".into(), 0.0, "A"));
        assert!(!p.observe(&pat, &"A".into(), 0.2, ""));
        let ids: Vec<_> = p.stops(&pat).iter().map(|s| s.stop.as_str()).collect();
        assert_eq!(ids, ["A", "B"]);
        let params = Params::default();
        assert_eq!(stop_before(p.stops(&pat), 300.0, &params).unwrap().stop.as_str(), "A");
        assert!(stop_before(p.stops(&pat), 0.0, &params).is_none());
    }

    #[test]
    fn a_close_final_stop_is_crossed_after_the_one_before() {
        let stop = |along_m, id: &str| SequencedStop { along_m, stop: id.into(), name: String::new() };
        let stops = [stop(0.0, "A"), stop(1000.0, "B"), stop(1050.0, "C")];
        let p = Params::default();
        let (before_last, _) = crossing(&stops, 1, &p);
        let (last, kind) = crossing(&stops, 2, &p);
        assert_eq!(kind, EventKind::Arrive);
        assert!(last > before_last, "{last} should come after {before_last}");
    }
}
