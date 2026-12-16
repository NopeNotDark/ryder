//! SQLite record of everything Ryder sees and predicts.
//!
//! * [`Recorder`] writes reports, learned stop positions, observed stop events, stop-to-stop
//!   times and every forecast (Ryder's and MTA's), inside one transaction per poll.
//! * [`History::stop_sequences`] / [`History::travel_times`] rebuild `eta`'s learned state at startup.
//! * [`History::accuracy`] scores forecasts against what buses actually did.
//! * [`History::reports_between`] returns recorded reports exactly as received, for backtests.
//! * [`History::prune`] keeps the database bounded: old raw data becomes daily accuracy summaries.

mod accuracy;
mod record;
mod replay;
mod retention;
mod training;

use std::path::Path;

use rusqlite::{Connection, OpenFlags};

pub use accuracy::{Accuracy, HorizonScore, Score};
pub use record::{ForecastRow, Forecaster, Recorder};
pub use retention::Pruned;
pub use rusqlite::Error;

/// A result whose error is an SQLite [`Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Days of raw reports and forecasts kept before they are summarized and deleted, by default.
pub const DEFAULT_KEEP_DAYS: f64 = 14.0;

/// Schema migrations, applied in order. The database's `PRAGMA user_version` records how many
/// have run, so an existing database upgrades in place. Never edit a migration that has shipped;
/// append a new one.
const MIGRATIONS: &[&str] = &[
    // 1: reports with their upcoming stops, learned stop positions, observed stop events and
    //    stop-to-stop times, forecasts, and daily accuracy summaries. `IF NOT EXISTS` lets this
    //    adopt databases created before migrations existed.
    "
CREATE TABLE IF NOT EXISTS vehicle_reports (
  recorded_at REAL NOT NULL, vehicle TEXT NOT NULL, route TEXT NOT NULL, line TEXT NOT NULL,
  trip TEXT NOT NULL, pattern TEXT NOT NULL, direction TEXT NOT NULL, destination TEXT NOT NULL,
  block TEXT, lat REAL, lon REAL, bearing REAL, along_m REAL, phase TEXT NOT NULL,
  passengers INTEGER, capacity INTEGER, origin_departure_scheduled REAL,
  PRIMARY KEY (vehicle, recorded_at)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS vehicle_reports_at ON vehicle_reports (recorded_at);
CREATE TABLE IF NOT EXISTS report_calls (
  vehicle TEXT NOT NULL, recorded_at REAL NOT NULL, seq INTEGER NOT NULL, stop TEXT NOT NULL,
  name TEXT NOT NULL, along_m REAL, scheduled REAL, mta_expected REAL, distance_from_call_m REAL,
  distance_text TEXT,
  PRIMARY KEY (vehicle, recorded_at, seq)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS stop_positions (
  pattern TEXT NOT NULL, stop TEXT NOT NULL, along_m REAL NOT NULL, name TEXT NOT NULL,
  PRIMARY KEY (pattern, stop));
CREATE TABLE IF NOT EXISTS stop_events (
  trip TEXT NOT NULL, stop TEXT NOT NULL, kind TEXT NOT NULL, at REAL NOT NULL,
  vehicle TEXT NOT NULL, route TEXT NOT NULL, pattern TEXT NOT NULL, scheduled REAL,
  PRIMARY KEY (trip, stop));
CREATE INDEX IF NOT EXISTS stop_events_at ON stop_events (at);
CREATE TABLE IF NOT EXISTS traversals (
  pattern TEXT NOT NULL, from_stop TEXT NOT NULL, to_stop TEXT NOT NULL,
  start_at REAL NOT NULL, end_at REAL NOT NULL, vehicle TEXT NOT NULL, trip TEXT NOT NULL,
  PRIMARY KEY (trip, from_stop));
CREATE INDEX IF NOT EXISTS traversals_end ON traversals (end_at);
CREATE TABLE IF NOT EXISTS forecasts (
  made_at REAL NOT NULL, forecaster TEXT NOT NULL, trip TEXT NOT NULL, stop TEXT NOT NULL,
  vehicle TEXT NOT NULL, predicted REAL NOT NULL, status TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS forecasts_trip_stop ON forecasts (trip, stop, made_at);
CREATE INDEX IF NOT EXISTS forecasts_made_at ON forecasts (made_at);
CREATE INDEX IF NOT EXISTS report_calls_at ON report_calls (recorded_at);
CREATE TABLE IF NOT EXISTS daily_accuracy (
  day TEXT NOT NULL, route TEXT NOT NULL, horizon TEXT NOT NULL, samples INTEGER NOT NULL,
  ryder_mae REAL, ryder_median REAL, ryder_within_1min REAL,
  mta_mae REAL, mta_median REAL, mta_within_1min REAL,
  schedule_mae REAL, schedule_median REAL, schedule_within_1min REAL,
  PRIMARY KEY (day, route, horizon));
",
];

/// Returns how many migrations `conn` has applied.
fn user_version(conn: &Connection) -> Result<usize> {
    conn.pragma_query_value(None, "user_version", |r| r.get(0))
}

/// Applies the migrations `conn` hasn't run yet, each in its own transaction.
fn migrate(conn: &mut Connection) -> Result<()> {
    let applied = user_version(conn)?;
    for (version, sql) in MIGRATIONS.iter().enumerate().skip(applied) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", version + 1)?;
        tx.commit()?;
    }
    Ok(())
}

/// A connection to the history database.
#[derive(Debug)]
pub struct History {
    conn: Connection,
}

impl History {
    /// Opens a database file for reading and writing, creating and migrating it as needed.
    ///
    /// # Errors
    ///
    /// Returns an error if the file can't be opened or created, or a migration fails.
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        // WAL lets read-only connections query alongside the writer. Under WAL, `synchronous =
        // NORMAL` can lose the latest commits on power loss but never corrupts the database.
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
        Self::init(conn)
    }

    /// Opens an existing database for queries only; safe alongside a running writer (WAL).
    ///
    /// The schema is not migrated.
    ///
    /// # Errors
    ///
    /// Returns an error if the file doesn't exist or can't be opened.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        Ok(Self { conn: Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)? })
    }

    /// Opens an empty in-memory database, for backtests and tests.
    ///
    /// # Errors
    ///
    /// Returns an error if SQLite can't allocate the database or a migration fails.
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(mut conn: Connection) -> Result<Self> {
        migrate(&mut conn)?;
        Ok(Self { conn })
    }

    /// Returns how many schema migrations this database has applied.
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails.
    pub fn schema_version(&self) -> Result<usize> {
        user_version(&self.conn)
    }

    /// Runs `f` in one transaction: committed if it returns `Ok`, rolled back otherwise.
    ///
    /// # Errors
    ///
    /// Returns `f`'s error, or an error if the transaction can't begin or commit.
    pub fn record<T>(&mut self, f: impl FnOnce(&Recorder<'_>) -> Result<T>) -> Result<T> {
        let tx = self.conn.transaction()?;
        let out = f(&Recorder::new(&tx))?;
        tx.commit()?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_new_and_pre_migration_databases_to_the_latest_schema() {
        assert_eq!(History::open_in_memory().unwrap().schema_version().unwrap(), MIGRATIONS.len());

        // A database created before migrations existed already has the tables, at version 0.
        let mut legacy = Connection::open_in_memory().unwrap();
        legacy.execute_batch(MIGRATIONS[0]).unwrap();
        legacy.pragma_update(None, "user_version", 0).unwrap();
        migrate(&mut legacy).unwrap();
        assert_eq!(user_version(&legacy).unwrap(), MIGRATIONS.len());
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use bustime::ids::{PatternId, StopId, TripKey, VehicleId};
    use bustime::service_time::UnixSecs;
    use eta::{EventKind, Status, StopEvent};

    use crate::{ForecastRow, Forecaster, History};

    /// Records one observed arrival at `at` (scheduled `late_by_s` earlier), forecast 200 s ahead
    /// by Ryder as `at + ryder_error_s` and by MTA as `at + mta_error_s`.
    pub fn record_arrival(
        history: &mut History,
        at: UnixSecs,
        late_by_s: f64,
        ryder_error_s: f64,
        mta_error_s: f64,
    ) {
        let (trip, stop, vehicle) = (TripKey::new(format!("t{at}")), StopId::from("S"), VehicleId::from("V"));
        history
            .record(|rec| {
                rec.stop_event(&StopEvent {
                    trip: trip.clone(),
                    stop: stop.clone(),
                    kind: EventKind::Arrive,
                    at,
                    vehicle: vehicle.clone(),
                    route: "R".into(),
                    pattern: PatternId::from("P"),
                    scheduled: Some(at - late_by_s),
                })?;
                for (forecaster, error) in
                    [(Forecaster::Ryder, ryder_error_s), (Forecaster::Mta, mta_error_s)]
                {
                    rec.forecast(&ForecastRow {
                        made_at: at - 200.0,
                        forecaster,
                        trip: &trip,
                        stop: &stop,
                        vehicle: &vehicle,
                        predicted: at + error,
                        status: Status::Live,
                    })?;
                }
                Ok(())
            })
            .unwrap();
    }
}
