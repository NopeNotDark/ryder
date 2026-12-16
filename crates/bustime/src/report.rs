//! Normalized vehicle reports, independent of the SIRI wire format.

use serde::Serialize;

use crate::ids::{PatternId, RouteId, StopId, TripKey, VehicleId};
use crate::service_time::UnixSecs;

/// Where the bus is in its trip, from SIRI `ProgressStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    InProgress,
    /// Parked at the origin terminal waiting for its departure time.
    Layover,
    /// Still finishing the previous trip; this trip hasn't started.
    PreviousTrip,
}

impl Phase {
    /// Maps SIRI `ProgressStatus`, which can combine flags (`layover,prevTrip`); `prevTrip` wins.
    pub fn from_siri(progress_status: Option<&str>) -> Self {
        match progress_status {
            Some(s) if s.contains("prevTrip") => Phase::PreviousTrip,
            Some(s) if s.contains("layover") => Phase::Layover,
            _ => Phase::InProgress,
        }
    }

    /// Returns whether the bus is waiting rather than running this trip.
    pub fn is_waiting(self) -> bool {
        self != Phase::InProgress
    }

    /// Returns the `snake_case` name used in JSON and in the history database.
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::InProgress => "in_progress",
            Phase::Layover => "layover",
            Phase::PreviousTrip => "previous_trip",
        }
    }
}

impl std::str::FromStr for Phase {
    type Err = UnknownPhase;

    /// Parses [`Phase::as_str`] output.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "in_progress" => Ok(Phase::InProgress),
            "layover" => Ok(Phase::Layover),
            "previous_trip" => Ok(Phase::PreviousTrip),
            other => Err(UnknownPhase(other.to_owned())),
        }
    }
}

/// A string that is not a [`Phase::as_str`] name.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown phase {0:?}")]
pub struct UnknownPhase(String);

#[cfg(feature = "sqlite")]
impl rusqlite::types::ToSql for Phase {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        Ok(rusqlite::types::ToSqlOutput::from(self.as_str()))
    }
}

#[cfg(feature = "sqlite")]
impl rusqlite::types::FromSql for Phase {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        value.as_str()?.parse().map_err(|e| rusqlite::types::FromSqlError::Other(Box::new(e)))
    }
}

/// A WGS 84 position in decimal degrees.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Position {
    pub lat: f64,
    pub lon: f64,
}

/// Mean Earth radius, meters.
const EARTH_RADIUS_M: f64 = 6_371_000.0;

impl Position {
    /// Ground distance to `to` in meters, on a flat local plane: under 1% off across NYC.
    pub fn distance_m(self, to: Position) -> f64 {
        let (east, north) = self.offset_m(to);
        east.hypot(north)
    }

    /// Shortest ground distance in meters to the polyline `line`; infinite if it has under two points.
    pub fn distance_to_line_m(self, line: &[Position]) -> f64 {
        line.windows(2)
            .map(|w| {
                let (ax, ay) = self.offset_m(w[0]);
                let (bx, by) = self.offset_m(w[1]);
                let (dx, dy) = (bx - ax, by - ay);
                let len2 = dx * dx + dy * dy;
                let t = if len2 > 0.0 { (-(ax * dx + ay * dy) / len2).clamp(0.0, 1.0) } else { 0.0 };
                (ax + t * dx).hypot(ay + t * dy)
            })
            .fold(f64::INFINITY, f64::min)
    }

    /// Meters east and north from here to `to`.
    fn offset_m(self, to: Position) -> (f64, f64) {
        let east = (to.lon - self.lon).to_radians() * self.lat.to_radians().cos();
        let north = (to.lat - self.lat).to_radians();
        (east * EARTH_RADIUS_M, north * EARTH_RADIUS_M)
    }
}

/// Length of the polyline `line` in meters.
pub fn length_m(line: &[Position]) -> f64 {
    line.windows(2).map(|w| w[0].distance_m(w[1])).sum()
}

/// One upcoming stop as reported for a vehicle.
#[derive(Debug, Clone, PartialEq)]
pub struct StopCall {
    pub stop: StopId,
    pub name: String,
    /// Stop position along the trip's route, meters.
    pub along_m: Option<f64>,
    /// Scheduled arrival (SIRI `AimedArrivalTime`).
    pub scheduled: Option<UnixSecs>,
    /// MTA's own arrival prediction (SIRI `ExpectedArrivalTime`).
    pub mta_expected: Option<UnixSecs>,
    /// Distance from the vehicle to this stop along the route, meters.
    pub distance_from_call_m: Option<f64>,
    /// Rider-facing distance such as `< 1 stop away`.
    pub distance_text: Option<String>,
}

/// One vehicle report.
#[derive(Debug, Clone, PartialEq)]
pub struct VehicleReport {
    /// When the vehicle recorded this position. When a bus goes quiet, MTA keeps re-serving this time
    /// with a projected position, so only a later time means new data.
    pub recorded_at: UnixSecs,
    pub vehicle: VehicleId,
    pub route: RouteId,
    /// Rider-facing line name, e.g. `Q12`.
    pub line: String,
    pub trip: TripKey,
    pub pattern: PatternId,
    /// SIRI `DirectionRef`, `0` or `1`; empty if not reported.
    pub direction: String,
    pub destination: String,
    pub block: Option<String>,
    pub position: Option<Position>,
    /// Heading in degrees, as SIRI reports it.
    pub bearing: Option<f64>,
    /// Vehicle position along the trip's route, meters.
    pub along_m: Option<f64>,
    pub phase: Phase,
    /// Estimated passengers on board, where the bus has counters.
    pub passengers: Option<u32>,
    pub capacity: Option<u32>,
    /// Scheduled departure from the trip's first stop. Cleared for buses finishing a trip, which
    /// carry the next trip's departure.
    pub origin_departure_scheduled: Option<UnixSecs>,
    /// Upcoming stops, nearest first.
    pub calls: Vec<StopCall>,
}

#[cfg(test)]
mod tests {
    use super::{length_m, Phase, Position};

    const fn at(lat: f64, lon: f64) -> Position {
        Position { lat, lon }
    }

    #[test]
    fn measures_ground_distance() {
        // 0.001 degrees of latitude is about 111 m anywhere.
        assert!((at(40.76, -73.8).distance_m(at(40.761, -73.8)) - 111.2).abs() < 0.5);
        let line = [at(40.76, -73.80), at(40.76, -73.79)];
        assert!((length_m(&line) - 843.0).abs() < 2.0);
        // 0.0002 degrees north of the middle: about 22 m off the line.
        assert!((at(40.7602, -73.795).distance_to_line_m(&line) - 22.2).abs() < 0.5);
        // Past the end, the distance is to the end point.
        assert!(at(40.76, -73.789).distance_to_line_m(&line) > 80.0);
        assert!(at(40.76, -73.8).distance_to_line_m(&line[..1]).is_infinite());
    }

    #[test]
    fn maps_progress_status() {
        assert_eq!(Phase::from_siri(None), Phase::InProgress);
        assert_eq!(Phase::from_siri(Some("layover")), Phase::Layover);
        assert_eq!(Phase::from_siri(Some("layover,prevTrip")), Phase::PreviousTrip);
        assert!(!Phase::InProgress.is_waiting());
        for phase in [Phase::InProgress, Phase::Layover, Phase::PreviousTrip] {
            assert_eq!(phase.as_str().parse::<Phase>(), Ok(phase));
        }
    }
}
