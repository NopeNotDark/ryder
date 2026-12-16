//! Writes to the history database. Inserts are idempotent wherever the feed can repeat itself.

use bustime::ids::{PatternId, StopId, TripKey, VehicleId};
use bustime::service_time::UnixSecs;
use bustime::VehicleReport;
use eta::{SequencedStop, Status, StopEvent, Traversal};
use rusqlite::{params, Connection};

use crate::Result;

/// Who made a forecast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Forecaster {
    Ryder,
    /// MTA's own `ExpectedArrivalTime`.
    Mta,
}

impl Forecaster {
    /// Returns the name stored in the `forecasts` table.
    pub fn as_str(self) -> &'static str {
        match self {
            Forecaster::Ryder => "ryder",
            Forecaster::Mta => "mta",
        }
    }
}

/// One forecast of one stop, as made at `made_at`.
#[derive(Debug, Clone, Copy)]
pub struct ForecastRow<'a> {
    pub made_at: UnixSecs,
    pub forecaster: Forecaster,
    pub trip: &'a TripKey,
    pub stop: &'a StopId,
    pub vehicle: &'a VehicleId,
    pub predicted: UnixSecs,
    pub status: Status,
}

/// Inserts into the transaction opened by [`crate::History::record`].
#[derive(Debug)]
pub struct Recorder<'c> {
    conn: &'c Connection,
}

impl<'c> Recorder<'c> {
    pub(crate) fn new(conn: &'c Connection) -> Self {
        Self { conn }
    }

    /// Stores a report with its upcoming stops.
    ///
    /// Returns `false` if this exact report was already stored: the feed re-serves a vehicle's last
    /// report until it sends a new one.
    ///
    /// # Errors
    ///
    /// Returns an error if an insert fails.
    pub fn report(&self, r: &VehicleReport) -> Result<bool> {
        let inserted = self
            .conn
            .prepare_cached(
                "INSERT OR IGNORE INTO vehicle_reports VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            )?
            .execute(params![
                r.recorded_at,
                r.vehicle,
                r.route,
                r.line,
                r.trip,
                r.pattern,
                r.direction,
                r.destination,
                r.block,
                r.position.map(|p| p.lat),
                r.position.map(|p| p.lon),
                r.bearing,
                r.along_m,
                r.phase,
                r.passengers,
                r.capacity,
                r.origin_departure_scheduled,
            ])?;
        if inserted == 0 {
            return Ok(false);
        }
        let mut call = self.conn.prepare_cached("INSERT INTO report_calls VALUES (?,?,?,?,?,?,?,?,?,?)")?;
        for (seq, c) in r.calls.iter().enumerate() {
            call.execute(params![
                r.vehicle,
                r.recorded_at,
                seq,
                c.stop,
                c.name,
                c.along_m,
                c.scheduled,
                c.mta_expected,
                c.distance_from_call_m,
                c.distance_text,
            ])?;
        }
        Ok(true)
    }

    /// Stores a stop's learned position on `pattern`, replacing the previous one.
    ///
    /// # Errors
    ///
    /// Returns an error if the insert fails.
    pub fn stop_position(&self, pattern: &PatternId, stop: &SequencedStop) -> Result<()> {
        self.conn
            .prepare_cached("INSERT OR REPLACE INTO stop_positions VALUES (?,?,?,?)")?
            .execute(params![pattern, stop.stop, stop.along_m, stop.name])?;
        Ok(())
    }

    /// Stores an observed stop event; a trip's first event at each stop wins.
    ///
    /// # Errors
    ///
    /// Returns an error if the insert fails.
    pub fn stop_event(&self, e: &StopEvent) -> Result<()> {
        self.conn.prepare_cached("INSERT OR IGNORE INTO stop_events VALUES (?,?,?,?,?,?,?,?)")?.execute(
            params![e.trip, e.stop, e.kind.as_str(), e.at, e.vehicle, e.route, e.pattern, e.scheduled],
        )?;
        Ok(())
    }

    /// Stores a stop-to-stop time; a trip's first time from each stop wins.
    ///
    /// # Errors
    ///
    /// Returns an error if the insert fails.
    pub fn traversal(&self, t: &Traversal) -> Result<()> {
        self.conn
            .prepare_cached("INSERT OR IGNORE INTO traversals VALUES (?,?,?,?,?,?,?)")?
            .execute(params![t.pattern, t.from, t.to, t.start, t.end, t.vehicle, t.trip])?;
        Ok(())
    }

    /// Stores a forecast. Every call adds a row: each poll's forecast is scored separately.
    ///
    /// # Errors
    ///
    /// Returns an error if the insert fails.
    pub fn forecast(&self, f: &ForecastRow<'_>) -> Result<()> {
        self.conn.prepare_cached("INSERT INTO forecasts VALUES (?,?,?,?,?,?,?)")?.execute(params![
            f.made_at,
            f.forecaster.as_str(),
            f.trip,
            f.stop,
            f.vehicle,
            f.predicted,
            f.status.as_str(),
        ])?;
        Ok(())
    }
}
