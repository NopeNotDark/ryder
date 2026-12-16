//! Rebuilds `eta`'s learned state from the record, through the same `learn_*` calls live
//! ingestion uses, so restart and live learning can't diverge.

use bustime::service_time::UnixSecs;
use eta::{EventKind, Params, StopEvent, StopSequences, TravelTimes, Traversal};
use rusqlite::params;

use crate::{History, Result};

impl History {
    /// Rebuilds the learned stop order of every pattern.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails or a stored row doesn't decode.
    pub fn stop_sequences(&self) -> Result<StopSequences> {
        let mut seqs = StopSequences::default();
        let mut stmt = self.conn.prepare("SELECT pattern, stop, along_m, name FROM stop_positions")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            seqs.observe(&r.get(0)?, &r.get(1)?, r.get(2)?, r.get_ref(3)?.as_str()?);
        }
        Ok(seqs)
    }

    /// Rebuilds the stop-to-stop times and terminal departure lateness observed since `since`.
    ///
    /// # Errors
    ///
    /// Returns an error if a query fails or a stored row doesn't decode.
    pub fn travel_times(&self, since: UnixSecs, params: &Params) -> Result<TravelTimes> {
        let mut times = TravelTimes::default();
        let mut stmt = self.conn.prepare(
            "SELECT pattern, from_stop, to_stop, start_at, end_at, vehicle, trip
               FROM traversals WHERE end_at >= ? ORDER BY end_at",
        )?;
        let mut rows = stmt.query([since])?;
        while let Some(r) = rows.next()? {
            let traversal = Traversal {
                pattern: r.get(0)?,
                from: r.get(1)?,
                to: r.get(2)?,
                start: r.get(3)?,
                end: r.get(4)?,
                vehicle: r.get(5)?,
                trip: r.get(6)?,
            };
            times.learn_traversal(&traversal, params);
        }

        let mut stmt = self.conn.prepare(
            "SELECT trip, stop, at, vehicle, route, pattern, scheduled FROM stop_events
              WHERE kind = ? AND scheduled IS NOT NULL AND at >= ? ORDER BY at",
        )?;
        let mut rows = stmt.query(params![EventKind::Depart.as_str(), since])?;
        while let Some(r) = rows.next()? {
            let departure = StopEvent {
                trip: r.get(0)?,
                stop: r.get(1)?,
                kind: EventKind::Depart,
                at: r.get(2)?,
                vehicle: r.get(3)?,
                route: r.get(4)?,
                pattern: r.get(5)?,
                scheduled: r.get(6)?,
            };
            times.learn_event(&departure, params);
        }
        Ok(times)
    }
}
