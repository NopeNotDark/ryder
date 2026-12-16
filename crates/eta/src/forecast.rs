//! The Ryder arrival predictor.
//!
//! A trip is a chain of stop-to-stop segments whose times come from [`TravelTimes`]
//! (history blended with live traffic). Then:
//! * a **moving** bus is placed between its previous and next stop and the chain is summed forward;
//! * a bus on **layover** departs at its scheduled time plus that terminal's usual lateness, never
//!   before now (MTA reports these buses as "early", which riders read as wrong);
//! * a bus **overdue** at its next stop (including one whose signal went quiet) slides the whole
//!   chain forward, so no prediction is ever in the past.

use serde::Serialize;

use bustime::service_time::UnixSecs;
use bustime::{Phase, StopCall, VehicleReport};

use crate::params::Params;
use crate::stop_sequence::{self, stop_before, SequencedStop};
use crate::travel_times::{Basis, Estimate, SegmentQuery, TravelTimes};

/// What a bus is doing, as riders are told.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// On its trip, with a fresh report.
    Live,
    /// No fresh report for a while; position and times are estimates.
    Stale,
    /// On layover at the origin terminal, waiting for its departure time.
    WaitingAtTerminal,
    /// Still finishing the previous trip; this trip hasn't started.
    FinishingPreviousTrip,
}

impl Status {
    /// Returns the name stored in the history database.
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Live => "live",
            Status::Stale => "stale",
            Status::WaitingAtTerminal => "waiting_at_terminal",
            Status::FinishingPreviousTrip => "finishing_previous_trip",
        }
    }
}

/// How well-supported a forecast's times are.
///
/// `high` when every segment has enough history (`high_confidence_samples`); `low` when the data
/// is stale or some segment was guessed from distance alone; otherwise `medium`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    High,
    Medium,
    Low,
}

/// Ryder's forecast for one vehicle report.
#[derive(Debug, Clone, PartialEq)]
pub struct Forecast {
    pub status: Status,
    /// Seconds from the report's recorded time to `now`; never negative.
    pub report_age_secs: f64,
    /// When a waiting bus leaves its terminal.
    pub departs_at: Option<UnixSecs>,
    /// Predicted lateness at the next stop against the schedule; `None` while waiting at a
    /// terminal, which MTA would otherwise report as early.
    pub delay_s: Option<f64>,
    pub confidence: Confidence,
    /// The bus has reached the last stop of its trip; MTA keeps listing it for a while, but
    /// there is nothing left to predict.
    pub finished: bool,
    /// Whether the trip data is fresh enough to show riders waiting at a stop.
    pub on_stop_boards: bool,
    /// Ryder's predicted arrival at each of the report's upcoming stops (`report.calls`), in order.
    pub etas: Vec<UnixSecs>,
}

/// Returns whether `report`'s bus has reached the last stop of its trip.
fn trip_finished(report: &VehicleReport, stops: &[SequencedStop], params: &Params) -> bool {
    match (report.calls.as_slice(), report.along_m) {
        ([], _) => true,
        ([last], Some(bus_m)) => last
            .along_m
            .is_some_and(|stop_m| bus_m >= stop_sequence::arrival_point(stops, stop_m, true, params)),
        _ => false,
    }
}

/// Tracks how well-supported the estimates along a trip are.
#[derive(Debug, Default)]
struct Support {
    min_history: Option<usize>,
    /// Some time had nothing behind it: no history, no MTA prediction, only distance or a guess.
    guessed: bool,
}

impl Support {
    fn note(&mut self, estimate: &Estimate) {
        self.note_history(estimate.history_samples);
        self.guessed |= estimate.basis == Basis::Distance && estimate.recent_samples == 0;
    }

    fn note_history(&mut self, samples: usize) {
        self.min_history = Some(self.min_history.map_or(samples, |min| min.min(samples)));
    }

    fn confidence(&self, status: Status, params: &Params) -> Confidence {
        if status == Status::Stale || self.guessed {
            Confidence::Low
        } else if self.min_history.unwrap_or(0) >= params.high_confidence_samples {
            Confidence::High
        } else {
            Confidence::Medium
        }
    }
}

/// Everything one forecast reads.
struct Inputs<'a> {
    report: &'a VehicleReport,
    stops: &'a [SequencedStop],
    travel_times: &'a TravelTimes,
    params: &'a Params,
    now: UnixSecs,
}

impl Inputs<'_> {
    fn status(&self, report_age_secs: f64) -> Status {
        match self.report.phase {
            // Checked first: riders must be told whenever data is old, parked buses included.
            _ if report_age_secs > self.params.stale_after_s => Status::Stale,
            Phase::Layover => Status::WaitingAtTerminal,
            Phase::PreviousTrip => Status::FinishingPreviousTrip,
            Phase::InProgress => Status::Live,
        }
    }

    fn estimate(&self, query: &SegmentQuery<'_>) -> Estimate {
        self.travel_times.estimate(query, self.now, self.params)
    }

    /// Returns when a waiting bus will leave, and when it reaches its first listed stop.
    fn waiting_start(&self, first: &StopCall) -> (UnixSecs, UnixSecs) {
        let report = self.report;
        let origin = stop_sequence::origin(self.stops, self.params);
        let departs = match report.origin_departure_scheduled {
            Some(scheduled) => {
                let lateness = origin.map_or(0.0, |o| {
                    self.travel_times.departure_delay(
                        &report.pattern,
                        &o.stop,
                        scheduled,
                        self.now,
                        self.params,
                    )
                });
                (scheduled + lateness).max(self.now)
            }
            None => first.scheduled.or(first.mta_expected).unwrap_or(self.now).max(self.now),
        };
        // A bus parked just past the origin has a later stop listed first: add the scheduled time
        // from the origin to it.
        let first_stop_is_origin = origin.is_some_and(|o| o.stop == first.stop);
        let reaches_first = match (first_stop_is_origin, first.scheduled, report.origin_departure_scheduled) {
            (false, Some(at_stop), Some(at_origin)) => departs + (at_stop - at_origin).max(0.0),
            _ => departs,
        };
        (departs, reaches_first)
    }

    /// Returns when a moving bus reaches its next stop.
    fn moving_start(&self, next: &StopCall, support: &mut Support) -> UnixSecs {
        let reported_at = self.report.recorded_at;
        let (Some(bus_m), Some(next_m)) = (self.report.along_m, next.along_m) else {
            // No distances: only MTA can say, and without it this leg is a guess.
            support.guessed |= next.mta_expected.is_none();
            return next.mta_expected.unwrap_or(reported_at);
        };
        let final_stop = stop_sequence::is_final(self.stops, &next.stop);
        if bus_m >= stop_sequence::arrival_point(self.stops, next_m, final_stop, self.params) {
            return reported_at;
        }
        let Some(previous) = stop_before(self.stops, next_m, self.params) else {
            support.guessed = true;
            return reported_at + (next_m - bus_m) / self.params.fallback_speed_mps;
        };
        let segment_m = (next_m - previous.along_m).max(1.0);
        let estimate = self.estimate(&SegmentQuery {
            distance_m: Some(segment_m),
            ..SegmentQuery::new(&self.report.pattern, &previous.stop, &next.stop, reported_at)
        });
        // MTA's prediction for the next stop already accounts for exactly where the bus is (and
        // that any dwell at the previous stop is over), which a stop-to-stop time can't. Use it at
        // cold start, or whenever the next stop is among `mta_lead_stops`.
        let cold =
            matches!(estimate.basis, Basis::Schedule | Basis::Distance) && estimate.recent_samples == 0;
        let use_mta = (cold && self.params.use_mta_prior) || self.params.mta_lead_stops > 0;
        if let Some(mta) = next.mta_expected.filter(|_| use_mta) {
            support.note_history(estimate.history_samples);
            return mta.max(reported_at);
        }
        support.note(&estimate);
        reported_at + ((next_m - bus_m) / segment_m).clamp(0.0, 1.0) * estimate.secs
    }
}

/// Predicts arrival at each upcoming stop of `report`.
///
/// `stops` is the report's pattern in route order. `now` is passed in, never read from the clock,
/// so backtests can replay history.
pub fn predict(
    report: &VehicleReport,
    stops: &[SequencedStop],
    travel_times: &TravelTimes,
    now: UnixSecs,
    params: &Params,
) -> Forecast {
    let inputs = Inputs { report, stops, travel_times, params, now };
    let waiting = report.phase.is_waiting();
    let report_age_secs = (now - report.recorded_at).max(0.0);
    let status = inputs.status(report_age_secs);
    let mut support = Support::default();
    let mut departs_at = None;
    let mut etas: Vec<UnixSecs> = Vec::with_capacity(report.calls.len());

    if let Some(first) = report.calls.first() {
        etas.push(if waiting {
            let (departs, reaches_first) = inputs.waiting_start(first);
            departs_at = Some(departs);
            reaches_first
        } else {
            inputs.moving_start(first, &mut support)
        });
    }
    for (index, pair) in report.calls.windows(2).enumerate() {
        let (from, to) = (&pair[0], &pair[1]);
        let leaves = etas.last().copied().unwrap_or(now);
        // Near stops: MTA's prediction (it wins at short range); farther out, Ryder's segments.
        if let Some(mta) = to.mta_expected.filter(|_| !waiting && index + 1 < params.mta_lead_stops) {
            etas.push(mta.max(leaves));
            continue;
        }
        let estimate = inputs.estimate(&SegmentQuery {
            scheduled_secs: from.scheduled.zip(to.scheduled).map(|(a, b)| b - a),
            mta_secs: from.mta_expected.zip(to.mta_expected).map(|(a, b)| b - a),
            distance_m: from.along_m.zip(to.along_m).map(|(a, b)| b - a),
            ..SegmentQuery::new(&report.pattern, &from.stop, &to.stop, leaves)
        });
        support.note(&estimate);
        etas.push(leaves + estimate.secs);
    }
    // A bus that hasn't reached its next stop can't arrive in the past: slide everything forward.
    if !waiting {
        if let Some(overdue) = etas.first().map(|first| now - first).filter(|d| *d > 0.0) {
            for eta in &mut etas {
                *eta += overdue;
            }
        }
    }

    let delay_s = match (waiting, report.calls.first().and_then(|c| c.scheduled), etas.first()) {
        (false, Some(scheduled), Some(eta)) => Some((eta - scheduled).round()),
        _ => None,
    };
    Forecast {
        status,
        report_age_secs,
        departs_at,
        delay_s,
        confidence: support.confidence(status, params),
        finished: trip_finished(report, stops, params),
        on_stop_boards: report_age_secs <= params.stop_board_cutoff_s,
        etas,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stop_crossings::fixtures::{call, report, stops};
    use crate::stop_crossings::{EventKind, StopEvent};

    const NOW: f64 = 1_797_341_856.0; // Tue 2026-12-15 08:37 New York

    #[test]
    fn moving_bus_is_placed_between_stops() {
        // Ryder's own model only: no MTA prior, next-stop or lead-stop predictions.
        let mut p = Params { use_mta_prior: false, mta_lead_stops: 0, ..Params::default() };
        let s = TravelTimes::default();
        let mut r = report(NOW, 150.0); // halfway from A (0 m) to B (300 m)
        r.calls = vec![call("B", 300.0, NOW + 60.0), call("C", 700.0, NOW + 160.0)];
        let pred = predict(&r, &stops(), &s, NOW, &p);
        assert_eq!(pred.status, Status::Live);
        // No history for A->B: half of 300 m at the fallback speed.
        assert!((pred.etas[0] - (NOW + 150.0 / p.fallback_speed_mps)).abs() < 1e-6);
        // B->C follows the 100 s schedule.
        assert!((pred.etas[1] - pred.etas[0] - 100.0).abs() < 1e-6);
        // The fixture's MTA prediction is the schedule plus 99 s.
        assert_eq!(r.calls[0].mta_expected, Some(NOW + 159.0));
        assert_eq!(pred.confidence, Confidence::Low);

        // Cold start with the MTA prior: MTA's next-stop prediction, then its segment time.
        p.use_mta_prior = true;
        let pred = predict(&r, &stops(), &s, NOW, &p);
        assert!((pred.etas[0] - (NOW + 159.0)).abs() < 1e-6);
        assert!((pred.etas[1] - (NOW + 259.0)).abs() < 1e-6);
        assert_eq!(pred.confidence, Confidence::Medium);
    }

    #[test]
    fn silent_bus_goes_stale_and_never_predicts_the_past() {
        let (p, s) = (Params::default(), TravelTimes::default());
        let mut r = report(NOW, 150.0);
        r.calls = vec![call("B", 300.0, NOW + 60.0), call("C", 700.0, NOW + 160.0)];
        let later = predict(&r, &stops(), &s, NOW + 600.0, &p);
        assert_eq!(later.status, Status::Stale);
        assert_eq!(later.confidence, Confidence::Low);
        assert!((later.etas[0] - (NOW + 600.0)).abs() < 1e-6);
        assert!((later.etas[1] - (NOW + 700.0)).abs() < 1e-6);
    }

    #[test]
    fn layover_bus_departs_on_schedule_never_early() {
        let p = Params::default();
        let mut s = TravelTimes::default();
        let mut r = report(NOW, 0.0);
        r.phase = Phase::Layover;
        r.origin_departure_scheduled = Some(NOW + 180.0);
        r.calls = vec![call("A", 0.0, NOW + 180.0), call("B", 300.0, NOW + 240.0)];

        let pred = predict(&r, &stops(), &s, NOW, &p);
        assert_eq!(pred.status, Status::WaitingAtTerminal);
        assert_eq!(pred.departs_at, Some(NOW + 180.0));
        assert!((pred.etas[1] - (NOW + 240.0)).abs() < 1e-6);

        // This terminal usually runs two minutes late at this hour.
        for week in 1..=4 {
            let left_at = NOW - f64::from(week) * 7.0 * 86400.0;
            let departure = StopEvent {
                trip: "d/t".into(),
                stop: "A".into(),
                kind: EventKind::Depart,
                at: left_at,
                vehicle: "V".into(),
                route: "R".into(),
                pattern: "P".into(),
                scheduled: Some(left_at - 120.0),
            };
            s.learn_event(&departure, &p);
        }
        assert_eq!(predict(&r, &stops(), &s, NOW, &p).departs_at, Some(NOW + 300.0));
        // Still parked after its time: it leaves "now", not in the past.
        assert_eq!(predict(&r, &stops(), &s, NOW + 900.0, &p).departs_at, Some(NOW + 900.0));
    }

    #[test]
    fn layover_just_past_the_first_stop_is_still_waiting() {
        let p = Params::default();
        let mut r = report(NOW, 9.0); // parked 9 m along, so MTA lists B as next
        r.phase = Phase::Layover;
        r.origin_departure_scheduled = Some(NOW + 420.0);
        r.calls = vec![call("B", 300.0, NOW + 480.0), call("C", 700.0, NOW + 600.0)];
        let pred = predict(&r, &stops(), &TravelTimes::default(), NOW, &p);
        assert_eq!(pred.status, Status::WaitingAtTerminal);
        assert_eq!(pred.departs_at, Some(NOW + 420.0));
    }

    #[test]
    fn silent_parked_bus_is_reported_stale() {
        let mut r = report(NOW, 0.0);
        r.phase = Phase::Layover;
        r.origin_departure_scheduled = Some(NOW + 900.0);
        r.calls = vec![call("A", 0.0, NOW + 900.0)];
        let pred = predict(&r, &stops(), &TravelTimes::default(), NOW + 300.0, &Params::default());
        assert_eq!(pred.status, Status::Stale);
        assert_eq!(pred.confidence, Confidence::Low);
    }

    #[test]
    fn empty_trip_predicts_nothing() {
        let mut r = report(NOW, 0.0);
        r.calls.clear();
        let forecast = predict(&r, &stops(), &TravelTimes::default(), NOW, &Params::default());
        assert!(forecast.etas.is_empty() && forecast.finished);
    }
}
