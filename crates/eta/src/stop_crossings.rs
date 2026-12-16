//! Turns periodic vehicle reports into observed stop events (arrivals, origin departures) and
//! stop-to-stop travel times, by interpolating when each bus crossed each stop's position.
//!
//! Guards learned from watching live buses:
//! * MTA keeps "moving" a silent bus along its route while re-serving the same report time, so a
//!   report whose time hasn't advanced is ignored entirely.
//! * Long gaps (signal loss at terminals) make interpolation meaningless: stops passed during a
//!   gap are marked passed without inventing arrival times.

use std::collections::{HashMap, HashSet};

use bustime::ids::{PatternId, RouteId, StopId, TripKey, VehicleId};
use bustime::service_time::UnixSecs;
use bustime::VehicleReport;

use crate::params::Params;
use crate::stop_sequence::{self, SequencedStop};

/// What a [`StopEvent`] records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    Arrive,
    /// Left the origin terminal.
    Depart,
}

impl EventKind {
    /// Returns the name stored in the history database.
    pub fn as_str(self) -> &'static str {
        match self {
            EventKind::Arrive => "arrive",
            EventKind::Depart => "depart",
        }
    }
}

/// A bus observed arriving at a stop or leaving its origin.
#[derive(Debug, Clone, PartialEq)]
pub struct StopEvent {
    pub trip: TripKey,
    pub stop: StopId,
    pub kind: EventKind,
    /// Interpolated between the two reports that straddle the crossing.
    pub at: UnixSecs,
    pub vehicle: VehicleId,
    pub route: RouteId,
    pub pattern: PatternId,
    /// The stop's scheduled time, as first reported for this trip.
    pub scheduled: Option<UnixSecs>,
}

/// Time between consecutive stop events of one trip (dwell at the first stop included).
#[derive(Debug, Clone, PartialEq)]
pub struct Traversal {
    pub pattern: PatternId,
    pub from: StopId,
    pub to: StopId,
    pub start: UnixSecs,
    pub end: UnixSecs,
    pub vehicle: VehicleId,
    pub trip: TripKey,
}

impl Traversal {
    pub fn secs(&self) -> f64 {
        self.end - self.start
    }
}

/// What one report revealed: new stop events and completed stop-to-stop times.
#[derive(Debug, Default, PartialEq)]
pub struct Crossings {
    pub events: Vec<StopEvent>,
    pub traversals: Vec<Traversal>,
}

#[derive(Debug)]
struct VehicleState {
    trip: TripKey,
    at: UnixSecs,
    along_m: f64,
    last_event: Option<(StopId, UnixSecs)>,
    passed: HashSet<StopId>,
    scheduled: HashMap<StopId, UnixSecs>,
}

impl VehicleState {
    fn start(r: &VehicleReport, along_m: f64) -> Self {
        Self {
            trip: r.trip.clone(),
            at: r.recorded_at,
            along_m,
            last_event: None,
            passed: HashSet::new(),
            scheduled: HashMap::new(),
        }
    }
}

/// Follows each bus between reports to detect when it crosses stops.
#[derive(Debug, Default)]
pub struct Tracker {
    vehicles: HashMap<VehicleId, VehicleState>,
}

impl Tracker {
    /// Feeds one report and returns the stop events and travel times it reveals.
    ///
    /// `stops` is the report's pattern in route order.
    pub fn observe(&mut self, r: &VehicleReport, stops: &[SequencedStop], p: &Params) -> Crossings {
        let mut out = Crossings::default();
        let Some(x1) = r.along_m else { return out };
        let t1 = r.recorded_at;

        if !self.vehicles.contains_key(r.vehicle.as_str()) {
            self.vehicles.insert(r.vehicle.clone(), VehicleState::start(r, x1));
        }
        let Some(st) = self.vehicles.get_mut(r.vehicle.as_str()) else { return out };
        if st.trip != r.trip {
            *st = VehicleState::start(r, x1);
        }
        for c in &r.calls {
            if let (Some(s), false) = (c.scheduled, st.scheduled.contains_key(c.stop.as_str())) {
                st.scheduled.insert(c.stop.clone(), s);
            }
        }
        if t1 <= st.at {
            return out; // same report re-served (possibly "projected"), or out of order
        }
        let (t0, x0) = (st.at, st.along_m);
        let (dt, dx) = (t1 - t0, x1 - x0);
        // Too long a gap, or re-matched backward: mark stops passed without inventing times.
        if dt > p.max_report_gap_s || dx < -p.max_backward_jump_m {
            for (i, s) in stops.iter().enumerate() {
                if stop_sequence::crossing(stops, i, p).0 <= x1 {
                    st.passed.insert(s.stop.clone());
                }
            }
            st.last_event = None;
            st.at = t1;
            st.along_m = x1;
            return out;
        }

        if dx > 0.0 {
            for (i, s) in stops.iter().enumerate() {
                let (thr, kind) = stop_sequence::crossing(stops, i, p);
                if !(x0 < thr && thr <= x1) || st.passed.contains(&s.stop) {
                    continue;
                }
                let at = t0 + (thr - x0) / dx * dt;
                if let (Some((prev, start)), Some(prev_stop)) =
                    (&st.last_event, i.checked_sub(1).map(|j| &stops[j]))
                {
                    if *prev == prev_stop.stop {
                        out.traversals.push(Traversal {
                            pattern: r.pattern.clone(),
                            from: prev.clone(),
                            to: s.stop.clone(),
                            start: *start,
                            end: at,
                            vehicle: r.vehicle.clone(),
                            trip: r.trip.clone(),
                        });
                    }
                }
                out.events.push(StopEvent {
                    trip: r.trip.clone(),
                    stop: s.stop.clone(),
                    kind,
                    at,
                    vehicle: r.vehicle.clone(),
                    route: r.route.clone(),
                    pattern: r.pattern.clone(),
                    scheduled: st.scheduled.get(&s.stop).copied(),
                });
                st.last_event = Some((s.stop.clone(), at));
                st.passed.insert(s.stop.clone());
            }
        }
        // Small backward jitter means the bus stood still, not that it reversed.
        st.at = t1;
        st.along_m = x0.max(x1);
        out
    }
}

#[cfg(test)]
pub(crate) mod fixtures {
    use bustime::{Phase, StopCall, VehicleReport};

    use crate::stop_sequence::SequencedStop;

    pub fn stops() -> Vec<SequencedStop> {
        [(0.0, "A"), (300.0, "B"), (700.0, "C")]
            .iter()
            .map(|&(along_m, id)| SequencedStop { along_m, stop: id.into(), name: id.into() })
            .collect()
    }

    pub fn call(id: &str, along_m: f64, scheduled: f64) -> StopCall {
        StopCall {
            stop: id.into(),
            name: id.into(),
            along_m: Some(along_m),
            scheduled: Some(scheduled),
            mta_expected: Some(scheduled + 99.0),
            distance_from_call_m: None,
            distance_text: None,
        }
    }

    pub fn report(at: f64, along_m: f64) -> VehicleReport {
        VehicleReport {
            recorded_at: at,
            vehicle: "V1".into(),
            route: "R".into(),
            line: "R".into(),
            trip: "d/T1".into(),
            pattern: "P".into(),
            direction: "0".into(),
            destination: "C".into(),
            block: None,
            position: None,
            bearing: None,
            along_m: Some(along_m),
            phase: Phase::InProgress,
            passengers: None,
            capacity: None,
            origin_departure_scheduled: None,
            calls: vec![call("B", 300.0, 100.0)],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{report, stops};
    use super::*;

    #[test]
    fn interpolates_departure_arrival_and_travel_time() {
        let (mut tr, s, p) = (Tracker::default(), stops(), Params::default());
        assert_eq!(tr.observe(&report(0.0, 0.0), &s, &p), Crossings::default());

        let o = tr.observe(&report(30.0, 100.0), &s, &p);
        assert_eq!(o.events.len(), 1);
        assert_eq!(o.events[0].kind, EventKind::Depart);
        assert!((o.events[0].at - 9.0).abs() < 1e-9); // crossed 30 m at 30% of the interval

        let o = tr.observe(&report(60.0, 400.0), &s, &p);
        let expected = 30.0 + (285.0 - 100.0) / 300.0 * 30.0;
        assert_eq!(o.events[0].stop.as_str(), "B");
        assert!((o.events[0].at - expected).abs() < 1e-9);
        assert_eq!(o.events[0].scheduled, Some(100.0));
        assert_eq!(o.traversals.len(), 1);
        assert!((o.traversals[0].secs() - (expected - 9.0)).abs() < 1e-9);
    }

    #[test]
    fn a_mid_route_first_stop_is_not_mistaken_for_the_origin() {
        let (mut tr, p) = (Tracker::default(), Params::default());
        let mid_route: Vec<SequencedStop> = stops().into_iter().skip(1).collect(); // B (300 m), C (700 m)
        tr.observe(&report(0.0, 200.0), &mid_route, &p);
        let o = tr.observe(&report(30.0, 320.0), &mid_route, &p);
        assert_eq!(o.events.len(), 1);
        assert_eq!(o.events[0].kind, EventKind::Arrive);
        assert!(o.events[0].at < 30.0, "arrival at -15 m, not a departure at +30 m");
    }

    #[test]
    fn bus_parked_short_of_the_terminal_has_arrived() {
        let (mut tr, s, p) = (Tracker::default(), stops(), Params::default());
        tr.observe(&report(0.0, 500.0), &s, &p);
        let o = tr.observe(&report(30.0, 660.0), &s, &p); // parks 40 m short of the final stop C
        assert_eq!(o.events.len(), 1);
        assert_eq!(o.events[0].stop.as_str(), "C");
    }

    #[test]
    fn ignores_re_served_reports_and_gaps() {
        let (mut tr, s, p) = (Tracker::default(), stops(), Params::default());
        tr.observe(&report(0.0, 0.0), &s, &p);
        // Same report time but "moved" 500 m: MTA projecting a silent bus. Not real movement.
        assert_eq!(tr.observe(&report(0.0, 500.0), &s, &p), Crossings::default());
        // 400 s gap: B was passed, but when is unknown.
        assert_eq!(tr.observe(&report(400.0, 500.0), &s, &p), Crossings::default());
        let o = tr.observe(&report(430.0, 800.0), &s, &p);
        assert_eq!(o.events.len(), 1);
        assert_eq!(o.events[0].stop.as_str(), "C");
        assert!(o.traversals.is_empty(), "no travel time across a gap");
    }
}
