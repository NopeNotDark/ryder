//! Keeps the database bounded. Raw reports, their upcoming-stop lists and individual forecasts
//! older than the cutoff are summarized per day into `daily_accuracy`, then deleted. What `eta`
//! learns from (stop positions, stop events, stop-to-stop times) is small and kept.

use bustime::service_time::{self, UnixSecs, HOUR_S};
use rusqlite::{params, Connection};

use crate::accuracy::Score;
use crate::{Accuracy, History, Result};

/// What [`History::prune`] removed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Pruned {
    pub days_summarised: usize,
    pub reports: usize,
    pub report_calls: usize,
    pub forecasts: usize,
}

/// Stores one day's accuracy for one route; all routes together are stored under route `''`.
fn store_summary(conn: &Connection, day: &str, accuracy: &Accuracy) -> Result<()> {
    let route = accuracy.route.as_ref().map_or("", |r| r.as_str());
    let cols = |s: &Option<Score>| {
        s.as_ref().map_or((None, None, None), |s| {
            (Some(s.mean_abs_error_s), Some(s.median_error_s), Some(s.within_one_minute_pct))
        })
    };
    let mut insert =
        conn.prepare_cached("INSERT OR REPLACE INTO daily_accuracy VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)")?;
    for h in accuracy.horizons.iter().filter(|h| h.samples > 0) {
        let (ry, mt, sc) = (cols(&h.ryder), cols(&h.mta), cols(&h.schedule));
        insert.execute(params![
            day, route, h.horizon, h.samples, ry.0, ry.1, ry.2, mt.0, mt.1, mt.2, sc.0, sc.1, sc.2
        ])?;
    }
    Ok(())
}

impl History {
    /// Summarizes and deletes the oldest day of raw data from before `cutoff`.
    ///
    /// `cutoff` should be a local midnight, so each summarized day is complete. One day per call
    /// keeps every run short; calling regularly works through any backlog. Cheap when there is
    /// nothing to prune. The oldest day is found from forecasts.
    ///
    /// # Errors
    ///
    /// Returns an error if a query fails; nothing is summarized or deleted then.
    pub fn prune(&mut self, cutoff: UnixSecs) -> Result<Pruned> {
        // Raw reports and forecasts are pruned together; either may hold the oldest day.
        let oldest: Option<f64> = self.conn.query_row(
            "SELECT MIN(t) FROM (SELECT MIN(made_at) AS t FROM forecasts WHERE made_at < ?1
                                 UNION ALL SELECT MIN(recorded_at) FROM vehicle_reports WHERE recorded_at < ?1)",
            [cutoff],
            |r| r.get(0),
        )?;
        let Some(oldest) = oldest else { return Ok(Pruned::default()) };

        let day_start = service_time::local_midnight(oldest);
        // +26 h then back to midnight copes with 23 and 25 hour DST days.
        let day_end = service_time::local_midnight(day_start + 26.0 * HOUR_S).min(cutoff);
        let day = service_time::local_date(day_start);
        let summaries = self.accuracy_by_route(day_start, day_end)?;

        let tx = self.conn.transaction()?;
        for accuracy in &summaries {
            store_summary(&tx, &day, accuracy)?;
        }
        let pruned = Pruned {
            days_summarised: 1,
            forecasts: tx.execute("DELETE FROM forecasts WHERE made_at < ?", [day_end])?,
            report_calls: tx.execute("DELETE FROM report_calls WHERE recorded_at < ?", [day_end])?,
            reports: tx.execute("DELETE FROM vehicle_reports WHERE recorded_at < ?", [day_end])?,
        };
        tx.commit()?;
        Ok(pruned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::record_arrival;
    use bustime::service_time::DAY_S;

    const DAY_ONE_NOON: f64 = 1_797_354_000.0; // 2026-12-15 12:00 New York

    #[test]
    fn summarises_whole_days_then_deletes_raw_data() {
        let mut history = History::open_in_memory().unwrap();
        record_arrival(&mut history, DAY_ONE_NOON, 60.0, 10.0, 20.0);
        record_arrival(&mut history, DAY_ONE_NOON + DAY_S, 60.0, 10.0, 20.0); // next day, kept

        let cutoff = service_time::local_midnight(DAY_ONE_NOON + DAY_S);
        let pruned = history.prune(cutoff).unwrap();
        assert_eq!(pruned, Pruned { days_summarised: 1, reports: 0, report_calls: 0, forecasts: 2 });

        let (day, route, samples, ryder_mae): (String, String, i64, f64) = history
            .conn
            .query_row(
                "SELECT day, route, samples, ryder_mae FROM daily_accuracy WHERE route = ''",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!((day.as_str(), route.as_str(), samples), ("2026-12-15", "", 1));
        assert!((ryder_mae - 10.0).abs() < 1e-9);

        // The kept day still scores; pruning again finds nothing.
        assert_eq!(history.accuracy(cutoff, None).unwrap().horizons[1].samples, 1);
        assert_eq!(history.prune(cutoff).unwrap(), Pruned::default());
    }
}
