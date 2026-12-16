//! Stop-to-stop travel times: history by day type and hour, blended with live traffic.
//!
//! Samples are bucketed by (day type, hour) and kept sorted by end time inside each bucket, so
//! "the last 20 minutes" and "older than the guard" are binary-searched slices, and a near-hour
//! history query touches only a few buckets. Maps are keyed so lookups borrow `&str`, never
//! allocating a key.

use std::collections::HashMap;

use bustime::ids::{PatternId, StopId};
use bustime::service_time::{self, DayType, UnixSecs, HOUR_S};

use crate::params::Params;
use crate::stop_crossings::{Crossings, EventKind, StopEvent, Traversal};

/// Returns the median of `values`, reordering them; `None` when empty.
pub fn median(values: &mut [f64]) -> Option<f64> {
    let len = values.len();
    if len == 0 {
        return None;
    }
    let (lower, upper_mid, _) = values.select_nth_unstable_by(len / 2, f64::total_cmp);
    let upper_mid = *upper_mid;
    if len % 2 == 1 {
        return Some(upper_mid);
    }
    let lower_mid = lower.iter().copied().max_by(f64::total_cmp).unwrap_or(upper_mid);
    Some((lower_mid + upper_mid) / 2.0)
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    end: UnixSecs,
    value: f64,
}

/// Samples of one quantity (a segment's travel time, a terminal's departure lateness).
#[derive(Debug, Default)]
struct Samples {
    buckets: HashMap<(DayType, u32), Vec<Sample>>,
}

impl Samples {
    fn add(&mut self, end: UnixSecs, value: f64) {
        let bucket = self.buckets.entry(service_time::day_and_hour(end)).or_default();
        // Samples arrive almost in order, so this nearly always appends.
        let at = bucket.partition_point(|s| s.end <= end);
        bucket.insert(at, Sample { end, value });
    }

    /// Returns every hour bucket `[from, to]` touches, by real time, so a range crosses midnight
    /// into the right day type; deduplicated because DST's repeated hour maps to one bucket.
    fn hour_keys(from: UnixSecs, to: UnixSecs) -> Vec<(DayType, u32)> {
        let mut keys = Vec::with_capacity(3);
        let mut t = from;
        // `t.min(to)` makes sure `to`'s own hour is included.
        while t < to + HOUR_S {
            let key = service_time::day_and_hour(t.min(to));
            if !keys.contains(&key) {
                keys.push(key);
            }
            t += HOUR_S;
        }
        keys
    }

    /// Returns the values of samples that ended in `(from, to]`.
    fn between(&self, from: UnixSecs, to: UnixSecs) -> Vec<f64> {
        Self::hour_keys(from, to)
            .iter()
            .filter_map(|k| self.buckets.get(k))
            .flat_map(|bucket| {
                let lo = bucket.partition_point(|s| s.end <= from);
                let hi = bucket.partition_point(|s| s.end <= to);
                bucket[lo..hi].iter().map(|s| s.value)
            })
            .collect()
    }

    /// Returns the median of samples that ended before `before`, on the same day type as `at` and
    /// within `p.history_hour_window` hours of it, and how many it used.
    ///
    /// `None` below `p.min_history_samples`.
    fn historical(&self, at: UnixSecs, before: UnixSecs, p: &Params) -> Option<(f64, usize)> {
        // Capped at half a day: wider would reach the same hours on other days.
        let window_s = f64::from(p.history_hour_window.min(11)) * HOUR_S;
        let mut values: Vec<f64> = Self::hour_keys(at - window_s, at + window_s)
            .iter()
            .filter_map(|key| self.buckets.get(key))
            .flat_map(|bucket| bucket[..bucket.partition_point(|s| s.end < before)].iter().map(|s| s.value))
            .collect();
        let n = values.len();
        if n < p.min_history_samples {
            return None;
        }
        median(&mut values).map(|m| (m, n))
    }

    fn forget_before(&mut self, cutoff: UnixSecs) -> usize {
        let mut dropped = 0;
        for bucket in self.buckets.values_mut() {
            let old = bucket.partition_point(|s| s.end < cutoff);
            bucket.drain(..old);
            dropped += old;
        }
        self.buckets.retain(|_, b| !b.is_empty());
        dropped
    }

    fn is_empty(&self) -> bool {
        self.buckets.is_empty()
    }
}

/// Where an estimate's base value came from, best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Basis {
    Historical,
    /// MTA's own prediction for the segment (cold start, before Ryder has history).
    Mta,
    Schedule,
    /// Segment length at [`Params::fallback_speed_mps`].
    Distance,
}

/// A segment travel-time estimate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Estimate {
    /// The base value blended with live traffic, seconds.
    pub secs: f64,
    pub basis: Basis,
    /// Live samples blended in.
    pub recent_samples: usize,
    /// Samples behind the historical median; 0 without one.
    pub history_samples: usize,
}

/// One stop-to-stop segment to estimate.
#[derive(Debug, Clone, Copy)]
pub struct SegmentQuery<'a> {
    pub pattern: &'a PatternId,
    pub from: &'a StopId,
    pub to: &'a StopId,
    /// When the bus is expected to start the segment (selects the history bucket).
    pub at: UnixSecs,
    /// Scheduled time for this segment, seconds.
    pub scheduled_secs: Option<f64>,
    /// MTA's predicted time for this segment (difference of its expected arrivals).
    pub mta_secs: Option<f64>,
    /// Segment length, meters.
    pub distance_m: Option<f64>,
}

impl<'a> SegmentQuery<'a> {
    /// Creates a query with no schedule, MTA or distance hints; fill those in with struct update
    /// syntax.
    pub fn new(pattern: &'a PatternId, from: &'a StopId, to: &'a StopId, at: UnixSecs) -> Self {
        Self { pattern, from, to, at, scheduled_secs: None, mta_secs: None, distance_m: None }
    }
}

/// Learned stop-to-stop travel times and terminal departure lateness.
#[derive(Debug, Default)]
pub struct TravelTimes {
    /// pattern -> from stop -> to stop -> samples.
    segments: HashMap<PatternId, HashMap<StopId, HashMap<StopId, Samples>>>,
    /// pattern -> origin stop -> departure lateness samples.
    departure_delays: HashMap<PatternId, HashMap<StopId, Samples>>,
}

impl TravelTimes {
    /// Learns from one report's crossings: stop-to-stop times and terminal departure lateness.
    pub fn learn(&mut self, crossings: &Crossings, p: &Params) {
        for event in &crossings.events {
            self.learn_event(event, p);
        }
        for traversal in &crossings.traversals {
            self.learn_traversal(traversal, p);
        }
    }

    /// Learns a terminal departure's lateness; other events carry nothing to learn.
    pub fn learn_event(&mut self, event: &StopEvent, p: &Params) {
        if let (EventKind::Depart, Some(scheduled)) = (event.kind, event.scheduled) {
            let delay = event.at - scheduled;
            if delay.abs() <= p.max_departure_delay_s {
                self.departure_delays
                    .entry(event.pattern.clone())
                    .or_default()
                    .entry(event.stop.clone())
                    .or_default()
                    .add(event.at, delay);
            }
        }
    }

    /// Learns one stop-to-stop time, unless it is implausible ([`Params::plausible_segment`]).
    pub fn learn_traversal(&mut self, t: &Traversal, p: &Params) {
        let secs = t.secs();
        if p.plausible_segment(secs) {
            self.segments
                .entry(t.pattern.clone())
                .or_default()
                .entry(t.from.clone())
                .or_default()
                .entry(t.to.clone())
                .or_default()
                .add(t.end, secs);
        }
    }

    fn segment(&self, pattern: &str, from: &str, to: &str) -> Option<&Samples> {
        self.segments.get(pattern)?.get(from)?.get(to)
    }

    /// Estimates a segment's travel time at `now`.
    ///
    /// The base is the first available of: history, MTA's prediction (if `use_mta_prior`), the
    /// schedule, and distance at the fallback speed. Live samples from the last `recent_window_s`
    /// then pull it toward their median, with weight growing with their number up to
    /// `max_recent_weight`.
    pub fn estimate(&self, q: &SegmentQuery<'_>, now: UnixSecs, p: &Params) -> Estimate {
        let samples = self.segment(q.pattern.as_str(), q.from.as_str(), q.to.as_str());
        let mut recent = samples.map(|s| s.between(now - p.recent_window_s, now)).unwrap_or_default();
        let recent_samples = recent.len();
        let history = samples.and_then(|s| s.historical(q.at, now - p.history_guard_s, p));

        let positive = |v: Option<f64>| v.filter(|s| *s > 0.0);
        let (base, basis) = history
            .map(|(h, _)| (h, Basis::Historical))
            .or_else(|| positive(q.mta_secs).filter(|_| p.use_mta_prior).map(|m| (m, Basis::Mta)))
            .or_else(|| positive(q.scheduled_secs).map(|s| (s, Basis::Schedule)))
            .unwrap_or_else(|| {
                (q.distance_m.unwrap_or(0.0).max(0.0) / p.fallback_speed_mps, Basis::Distance)
            });
        let secs = match median(&mut recent) {
            Some(live) => {
                let w = (p.recent_weight_per_sample * recent_samples as f64).min(p.max_recent_weight);
                w * live + (1.0 - w) * base
            }
            None => base,
        };
        Estimate { secs, basis, recent_samples, history_samples: history.map_or(0, |(_, n)| n) }
    }

    /// Returns the typical departure lateness at this terminal and hour, seconds; zero without
    /// history.
    pub fn departure_delay(
        &self,
        pattern: &PatternId,
        stop: &StopId,
        at: UnixSecs,
        now: UnixSecs,
        p: &Params,
    ) -> f64 {
        self.departure_delays
            .get(pattern.as_str())
            .and_then(|stops| stops.get(stop.as_str()))
            .and_then(|samples| samples.historical(at, now - p.history_guard_s, p))
            .map_or(0.0, |(m, _)| m)
    }

    /// Drops samples that ended before `cutoff`, so a long-running process doesn't grow without
    /// bound. Returns how many were dropped.
    pub fn forget_before(&mut self, cutoff: UnixSecs) -> usize {
        let mut dropped = 0;
        for froms in self.segments.values_mut() {
            for tos in froms.values_mut() {
                for samples in tos.values_mut() {
                    dropped += samples.forget_before(cutoff);
                }
                tos.retain(|_, s| !s.is_empty());
            }
            froms.retain(|_, tos| !tos.is_empty());
        }
        self.segments.retain(|_, froms| !froms.is_empty());
        for stops in self.departure_delays.values_mut() {
            for samples in stops.values_mut() {
                dropped += samples.forget_before(cutoff);
            }
            stops.retain(|_, s| !s.is_empty());
        }
        self.departure_delays.retain(|_, stops| !stops.is_empty());
        dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TUESDAY_0837: f64 = 1_797_341_856.0;
    const WEEK: f64 = 7.0 * 86_400.0;

    /// One A -> B segment and the travel times learned for it.
    struct Segment {
        params: Params,
        times: TravelTimes,
        pattern: PatternId,
        from: StopId,
        to: StopId,
    }

    impl Segment {
        fn new() -> Self {
            Self {
                params: Params::default(),
                times: TravelTimes::default(),
                pattern: "P".into(),
                from: "A".into(),
                to: "B".into(),
            }
        }

        fn observed(&mut self, ended_at: f64, secs: f64) {
            let traversal = Traversal {
                pattern: self.pattern.clone(),
                from: self.from.clone(),
                to: self.to.clone(),
                start: ended_at - secs,
                end: ended_at,
                vehicle: "V".into(),
                trip: "d/t".into(),
            };
            self.times.learn_traversal(&traversal, &self.params);
        }

        fn estimate(
            &self,
            scheduled_secs: Option<f64>,
            mta_secs: Option<f64>,
            distance_m: Option<f64>,
        ) -> Estimate {
            let query = SegmentQuery {
                scheduled_secs,
                mta_secs,
                distance_m,
                ..SegmentQuery::new(&self.pattern, &self.from, &self.to, TUESDAY_0837)
            };
            self.times.estimate(&query, TUESDAY_0837, &self.params)
        }
    }

    #[test]
    fn median_handles_odd_even_and_empty() {
        assert_eq!(median(&mut [3.0, 1.0, 2.0]), Some(2.0));
        assert_eq!(median(&mut [4.0, 1.0, 3.0, 2.0]), Some(2.5));
        assert_eq!(median(&mut []), None);
    }

    #[test]
    fn blends_live_traffic_with_history() {
        let mut segment = Segment::new();
        for week in 1..=5 {
            segment.observed(TUESDAY_0837 - f64::from(week) * WEEK, 100.0); // same hour, past Tuesdays
        }
        let history_only = segment.estimate(Some(60.0), None, None);
        assert_eq!((history_only.basis, history_only.history_samples), (Basis::Historical, 5));
        assert!((history_only.secs - 100.0).abs() < 1e-9);

        // One bus five minutes ago took twice as long: live traffic pulls the estimate up.
        segment.observed(TUESDAY_0837 - 300.0, 200.0);
        let blended = segment.estimate(Some(60.0), None, None);
        assert_eq!(blended.recent_samples, 1);
        assert!((blended.secs - (0.35 * 200.0 + 0.65 * 100.0)).abs() < 1e-9);
    }

    #[test]
    fn history_comes_only_from_nearby_hours() {
        let mut segment = Segment::new();
        for week in 1..=5 {
            // 4:37 AM, outside the one-hour history window around 8:37.
            segment.observed(TUESDAY_0837 - f64::from(week) * WEEK - 4.0 * HOUR_S, 100.0);
        }
        assert_eq!(segment.estimate(Some(60.0), None, None).basis, Basis::Schedule);
    }

    #[test]
    fn falls_back_to_mta_then_schedule_then_distance() {
        let mut segment = Segment::new();
        assert_eq!(segment.estimate(Some(90.0), Some(120.0), Some(310.0)).basis, Basis::Mta);
        segment.params.use_mta_prior = false;
        assert_eq!(segment.estimate(Some(90.0), Some(120.0), Some(310.0)).basis, Basis::Schedule);
        let by_distance = segment.estimate(None, None, Some(310.0));
        assert_eq!(by_distance.basis, Basis::Distance);
        assert!((by_distance.secs - 100.0).abs() < 1e-9);
    }

    #[test]
    fn discards_implausible_segment_times() {
        let mut segment = Segment::new();
        segment.observed(TUESDAY_0837 - 60.0, 2.0);
        segment.observed(TUESDAY_0837 - 60.0, 5000.0);
        assert_eq!(segment.estimate(Some(90.0), None, None).recent_samples, 0);
    }

    #[test]
    fn forgets_samples_outside_the_learning_window() {
        let mut segment = Segment::new();
        segment.observed(TUESDAY_0837 - 60.0 * 86_400.0, 100.0);
        segment.observed(TUESDAY_0837 - 300.0, 120.0);
        assert_eq!(segment.times.forget_before(TUESDAY_0837 - 56.0 * 86_400.0), 1);
        assert_eq!(segment.estimate(None, None, None).recent_samples, 1);
    }
}
