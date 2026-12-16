//! Scores forecasts against observed arrivals.
//!
//! Three forecasters are compared on exactly the same (moment, trip, stop) pairs, so the numbers
//! are directly comparable: Ryder, MTA's own prediction, and the printed schedule.

use std::collections::HashMap;
use std::fmt;

use bustime::ids::RouteId;
use bustime::service_time::{UnixSecs, MINUTE_S};
use rusqlite::params;
use serde::Serialize;

use crate::{Forecaster, History, Result};

/// Forecast horizons scored separately: how far ahead the forecast was made.
const HORIZONS: [(&str, f64, f64); 4] = [
    ("0-2 min", 0.0, 2.0 * MINUTE_S),
    ("2-5 min", 2.0 * MINUTE_S, 5.0 * MINUTE_S),
    ("5-10 min", 5.0 * MINUTE_S, 10.0 * MINUTE_S),
    ("10-30 min", 10.0 * MINUTE_S, 30.0 * MINUTE_S),
];
/// Forecasts made farther ahead than the last horizon aren't scored.
const MAX_HORIZON_S: f64 = HORIZONS[HORIZONS.len() - 1].2;

/// How one forecaster's predictions compared with observed arrivals.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Score {
    /// Mean absolute error, seconds.
    pub mean_abs_error_s: f64,
    /// Median of predicted - actual, seconds; positive means the bus came earlier than forecast.
    pub median_error_s: f64,
    /// Share of predictions within one minute of the arrival, percent.
    pub within_one_minute_pct: f64,
}

impl Score {
    fn of(errors: &[f64]) -> Option<Self> {
        let n = errors.len() as f64;
        let median_error_s = eta::median(&mut errors.to_vec())?;
        Some(Self {
            mean_abs_error_s: errors.iter().map(|e| e.abs()).sum::<f64>() / n,
            median_error_s,
            within_one_minute_pct: 100.0 * errors.iter().filter(|e| e.abs() <= MINUTE_S).count() as f64 / n,
        })
    }
}

/// Scores for forecasts made within one range of time ahead of the arrival.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct HorizonScore {
    /// How far ahead the forecasts were made, e.g. `2-5 min`.
    pub horizon: &'static str,
    /// Forecast pairs scored: Ryder's and MTA's, made at the same moment, for an observed arrival.
    pub samples: usize,
    /// Null without samples.
    pub ryder: Option<Score>,
    /// MTA's own prediction; null without samples.
    pub mta: Option<Score>,
    /// The printed schedule; null if no sample had a scheduled time.
    pub schedule: Option<Score>,
}

/// Forecast accuracy over a time window, for one route or all of them.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Accuracy {
    /// Null when the scores cover all routes.
    pub route: Option<RouteId>,
    /// Stop events observed in the window, whether or not any forecast scored them.
    pub stop_events_observed: i64,
    pub horizons: Vec<HorizonScore>,
}

/// One arrival as forecast at one moment; the errors are predicted minus actual, seconds.
struct Pair {
    /// Seconds from the forecast to the arrival.
    horizon: f64,
    ryder: f64,
    mta: f64,
    schedule: Option<f64>,
}

fn score(route: Option<RouteId>, stop_events_observed: i64, pairs: &[&Pair]) -> Accuracy {
    let horizons = HORIZONS
        .iter()
        .map(|&(horizon, lo, hi)| {
            let in_range: Vec<&&Pair> = pairs.iter().filter(|p| p.horizon >= lo && p.horizon < hi).collect();
            let ryder: Vec<f64> = in_range.iter().map(|p| p.ryder).collect();
            let mta: Vec<f64> = in_range.iter().map(|p| p.mta).collect();
            let schedule: Vec<f64> = in_range.iter().filter_map(|p| p.schedule).collect();
            HorizonScore {
                horizon,
                samples: in_range.len(),
                ryder: Score::of(&ryder),
                mta: Score::of(&mta),
                schedule: Score::of(&schedule),
            }
        })
        .collect();
    Accuracy { route, stop_events_observed, horizons }
}

impl History {
    /// Returns the forecast/arrival pairs, with their routes, for forecasts made in `[from, to)`,
    /// optionally for one route.
    fn pairs(&self, from: UnixSecs, to: UnixSecs, route: Option<&RouteId>) -> Result<Vec<(RouteId, Pair)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT e.route, e.at - r.made_at, r.predicted - e.at, m.predicted - e.at, e.scheduled - e.at
               FROM forecasts r
               JOIN forecasts m ON m.trip = r.trip AND m.stop = r.stop AND m.made_at = r.made_at
                               AND m.forecaster = ?4
               JOIN stop_events e ON e.trip = r.trip AND e.stop = r.stop
              WHERE r.forecaster = ?5 AND r.made_at >= ?1 AND r.made_at < ?2 AND r.made_at < e.at
                AND e.at - r.made_at < ?3 AND (?6 IS NULL OR e.route = ?6)",
        )?;
        let rows = stmt.query_map(
            params![from, to, MAX_HORIZON_S, Forecaster::Mta.as_str(), Forecaster::Ryder.as_str(), route],
            |r| {
                Ok((
                    r.get(0)?,
                    Pair { horizon: r.get(1)?, ryder: r.get(2)?, mta: r.get(3)?, schedule: r.get(4)? },
                ))
            },
        )?;
        rows.collect()
    }

    /// Counts stop events observed in `[from, to)` per route, busiest first.
    fn events_by_route(&self, from: UnixSecs, to: UnixSecs) -> Result<Vec<(RouteId, i64)>> {
        let mut events: Vec<(RouteId, i64)> = self
            .conn
            .prepare_cached(
                "SELECT route, COUNT(*) FROM stop_events WHERE at >= ?1 AND at < ?2 GROUP BY route",
            )?
            .query_map(params![from, to], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_>>()?;
        events.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Ok(events)
    }

    /// Scores forecasts made since `since`, for all routes or one.
    ///
    /// # Errors
    ///
    /// Returns an error if a query fails.
    pub fn accuracy(&self, since: UnixSecs, route: Option<&RouteId>) -> Result<Accuracy> {
        let events = self.events_by_route(since, UnixSecs::MAX)?;
        let observed =
            events.iter().filter(|(r, _)| route.is_none_or(|wanted| r == wanted)).map(|(_, n)| n).sum();
        let pairs = self.pairs(since, UnixSecs::MAX, route)?;
        let pairs: Vec<&Pair> = pairs.iter().map(|(_, p)| p).collect();
        Ok(score(route.cloned(), observed, &pairs))
    }

    /// Scores forecasts made in `[from, to)` across all routes, followed by each route, busiest
    /// first.
    ///
    /// One query, split by route.
    ///
    /// # Errors
    ///
    /// Returns an error if a query fails.
    pub fn accuracy_by_route(&self, from: UnixSecs, to: UnixSecs) -> Result<Vec<Accuracy>> {
        let events = self.events_by_route(from, to)?;
        let pairs = self.pairs(from, to, None)?;
        let mut by_route: HashMap<&RouteId, Vec<&Pair>> = HashMap::new();
        for (route, pair) in &pairs {
            by_route.entry(route).or_default().push(pair);
        }
        let all: Vec<&Pair> = pairs.iter().map(|(_, p)| p).collect();
        let mut reports = vec![score(None, events.iter().map(|(_, n)| n).sum(), &all)];
        for (route, n) in &events {
            reports.push(score(Some(route.clone()), *n, by_route.get(route).map_or(&[][..], Vec::as_slice)));
        }
        Ok(reports)
    }

    /// Returns the route a user means by `wanted` (a full line ref like `MTA NYCT_Q12`, or its
    /// short form `Q12`), among routes observed since `since`; `wanted` itself if none matches.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub fn resolve_route(&self, wanted: &str, since: UnixSecs) -> Result<RouteId> {
        let mut stmt = self.conn.prepare("SELECT DISTINCT route FROM stop_events WHERE at >= ?")?;
        let routes: Vec<RouteId> = stmt.query_map([since], |r| r.get(0))?.collect::<Result<_>>()?;
        Ok(routes.into_iter().find(|r| r.matches(wanted)).unwrap_or_else(|| RouteId::from(wanted)))
    }
}

impl fmt::Display for Accuracy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let route = self.route.as_ref().map_or_else(|| "all routes".to_owned(), ToString::to_string);
        writeln!(f, "{route}: {} stop events observed", self.stop_events_observed)?;
        writeln!(
            f,
            "{:<10} {:>7} | {:^26} | {:^26} | {:^26}",
            "horizon", "samples", "Ryder", "MTA", "schedule"
        )?;
        writeln!(f, "{:<10} {:>7} |{}", "", "", " mean abs  median  <=1min |".repeat(3))?;
        for h in &self.horizons {
            let cell = |s: &Option<Score>| match s {
                Some(s) => format!(
                    "{:>7.0}s {:>+6.0}s {:>6.0}%",
                    s.mean_abs_error_s, s.median_error_s, s.within_one_minute_pct
                ),
                None => format!("{:>8} {:>7} {:>7}", "-", "-", "-"),
            };
            writeln!(
                f,
                "{:<10} {:>7} | {} | {} | {} |",
                h.horizon,
                h.samples,
                cell(&h.ryder),
                cell(&h.mta),
                cell(&h.schedule)
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::record_arrival;

    #[test]
    fn scores_errors() {
        let s = Score::of(&[-30.0, 10.0, 90.0]).unwrap();
        assert!((s.mean_abs_error_s - 130.0 / 3.0).abs() < 1e-9);
        assert!((s.median_error_s - 10.0).abs() < 1e-9);
        assert!((s.within_one_minute_pct - 200.0 / 3.0).abs() < 1e-9);
        assert!(Score::of(&[]).is_none());
    }

    #[test]
    fn compares_forecasters_on_the_same_arrivals() {
        let mut h = History::open_in_memory().unwrap();
        record_arrival(&mut h, 1000.0, 60.0, 10.0, 90.0);

        let acc = h.accuracy(0.0, None).unwrap();
        let three_min = &acc.horizons[1]; // forecast made 200 s ahead
        assert_eq!(three_min.samples, 1);
        assert!((three_min.ryder.as_ref().unwrap().median_error_s - 10.0).abs() < 1e-9);
        assert!((three_min.mta.as_ref().unwrap().median_error_s - 90.0).abs() < 1e-9);
        assert!((three_min.schedule.as_ref().unwrap().median_error_s + 60.0).abs() < 1e-9);
        assert_eq!(h.accuracy(0.0, Some(&RouteId::from("OTHER"))).unwrap().horizons[1].samples, 0);
        assert_eq!(h.resolve_route("r", 0.0).unwrap(), RouteId::from("R"));
    }
}
