//! Reads recorded reports back exactly as they were received, so backtests can replay them
//! through the production algorithm.

use bustime::service_time::UnixSecs;
use bustime::{Position, StopCall, VehicleReport};
use rusqlite::{params, Row};

use crate::{History, Result};

fn report_from_row(row: &Row<'_>) -> Result<VehicleReport> {
    let lat: Option<f64> = row.get("lat")?;
    let lon: Option<f64> = row.get("lon")?;
    Ok(VehicleReport {
        recorded_at: row.get("recorded_at")?,
        vehicle: row.get("vehicle")?,
        route: row.get("route")?,
        line: row.get("line")?,
        trip: row.get("trip")?,
        pattern: row.get("pattern")?,
        direction: row.get("direction")?,
        destination: row.get("destination")?,
        block: row.get("block")?,
        position: lat.zip(lon).map(|(lat, lon)| Position { lat, lon }),
        bearing: row.get("bearing")?,
        along_m: row.get("along_m")?,
        phase: row.get("phase")?,
        passengers: row.get("passengers")?,
        capacity: row.get("capacity")?,
        origin_departure_scheduled: row.get("origin_departure_scheduled")?,
        calls: Vec::new(),
    })
}

impl History {
    /// Returns the reports recorded in `[from, to)`, oldest first, each with its upcoming stops.
    ///
    /// # Errors
    ///
    /// Returns an error if a query fails or a stored row doesn't decode.
    pub fn reports_between(&self, from: UnixSecs, to: UnixSecs) -> Result<Vec<VehicleReport>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM vehicle_reports WHERE recorded_at >= ?1 AND recorded_at < ?2
              ORDER BY recorded_at, vehicle",
        )?;
        let mut reports: Vec<VehicleReport> =
            stmt.query_and_then(params![from, to], report_from_row)?.collect::<Result<_>>()?;

        // Same (recorded_at, vehicle) order as the reports, which the index provides without a
        // sort: walk both in step.
        let mut stmt = self.conn.prepare(
            "SELECT recorded_at, vehicle, stop, name, along_m, scheduled, mta_expected, distance_from_call_m,
                    distance_text
               FROM report_calls WHERE recorded_at >= ?1 AND recorded_at < ?2
              ORDER BY recorded_at, vehicle, seq",
        )?;
        let mut rows = stmt.query(params![from, to])?;
        let mut current = 0;
        while let Some(row) = rows.next()? {
            let at: f64 = row.get(0)?;
            let vehicle = row.get_ref(1)?.as_str()?;
            let behind = |r: &VehicleReport| (r.recorded_at, r.vehicle.as_str()) < (at, vehicle);
            while reports.get(current).is_some_and(behind) {
                current += 1;
            }
            let Some(report) = reports.get_mut(current) else { break };
            if report.recorded_at.to_bits() != at.to_bits() || report.vehicle.as_str() != vehicle {
                continue; // calls of a report outside the window
            }
            report.calls.push(StopCall {
                stop: row.get(2)?,
                name: row.get(3)?,
                along_m: row.get(4)?,
                scheduled: row.get(5)?,
                mta_expected: row.get(6)?,
                distance_from_call_m: row.get(7)?,
                distance_text: row.get(8)?,
            });
        }
        Ok(reports)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../../../testdata/siri_q12.json");

    #[test]
    fn replays_reports_exactly_as_recorded() {
        let original = bustime::parse_vehicle_monitoring(FIXTURE).unwrap();
        let mut history = History::open_in_memory().unwrap();
        history
            .record(|rec| {
                for r in &original {
                    rec.report(r)?;
                }
                Ok(())
            })
            .unwrap();

        let mut replayed = history.reports_between(0.0, f64::MAX).unwrap();
        let mut expected = original;
        let order = |a: &VehicleReport, b: &VehicleReport| {
            a.recorded_at.total_cmp(&b.recorded_at).then_with(|| a.vehicle.cmp(&b.vehicle))
        };
        replayed.sort_by(order);
        expected.sort_by(order);
        assert_eq!(replayed, expected);
    }
}
