//! Whole-fleet status from `OneBusAway` `vehicles-for-agency`: every bus an agency has out, including
//! the ones SIRI leaves out (pulling out of the depot, detoured), plus stalled flags.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::ids::{RouteId, VehicleId};
use crate::report::{Phase, Position};
use crate::service_time::{self, UnixSecs};
use crate::Error;

/// What a bus is doing. The whole-fleet feed reports this for every bus; SIRI's [`Phase`] maps
/// onto it for buses on a trip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    InService,
    /// Waiting at a terminal before or between trips.
    Layover,
    /// Driving out of service toward the start of its first trip.
    PullingOut,
    /// Driving out of service between trips.
    Deadheading,
    AtDepot,
    /// Not reported, or a phase Ryder doesn't recognize.
    Unknown,
}

impl Activity {
    fn from_oba(phase: &str) -> Self {
        match phase {
            "in_progress" => Activity::InService,
            "layover_before" | "layover_during" => Activity::Layover,
            "deadhead_before" => Activity::PullingOut,
            "deadhead_during" => Activity::Deadheading,
            "at_base" => Activity::AtDepot,
            _ => Activity::Unknown,
        }
    }
}

impl From<Phase> for Activity {
    fn from(phase: Phase) -> Self {
        match phase {
            Phase::InProgress => Activity::InService,
            Phase::Layover | Phase::PreviousTrip => Activity::Layover,
        }
    }
}

/// One bus in an agency's fleet.
#[derive(Debug, Clone, PartialEq)]
pub struct FleetVehicle {
    pub vehicle: VehicleId,
    pub activity: Activity,
    /// Not moving although it should be.
    pub stalled: bool,
    /// Off its route (usually a detour). SIRI omits these buses entirely.
    pub detoured: bool,
    /// Bus Time id of the trip the bus is on or heading to, e.g.
    /// `MTA NYCT_CS_D6-Weekday-SDon-078200_Q12_6`: the GTFS trip id after the agency.
    pub trip: Option<String>,
    /// Route of that trip.
    pub route: Option<RouteId>,
    /// Depot code from that trip's id, e.g. `CS`.
    pub depot: Option<String>,
    pub headsign: Option<String>,
    /// GTFS direction of that trip, `0` or `1`.
    pub direction: Option<String>,
    pub position: Option<Position>,
    /// When the feed last heard from the bus; 0 if it doesn't say.
    pub updated_at: UnixSecs,
    pub passengers: Option<u32>,
    pub capacity: Option<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Response {
    code: u16,
    #[serde(default)]
    text: String,
    data: Option<Data>,
}

#[derive(Deserialize)]
struct Data {
    #[serde(default)]
    list: Vec<Vehicle>,
    #[serde(default)]
    references: References,
}

#[derive(Deserialize, Default)]
struct References {
    #[serde(default)]
    trips: Vec<Trip>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Trip {
    id: String,
    route_id: String,
    #[serde(rename = "tripHeadsign")]
    headsign: Option<String>,
    direction_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Vehicle {
    #[serde(rename = "vehicleId")]
    id: String,
    phase: Option<String>,
    status: Option<String>,
    trip_id: Option<String>,
    location: Option<Location>,
    last_update_time: Option<i64>,
    occupancy_count: Option<u32>,
    occupancy_capacity: Option<u32>,
}

#[derive(Deserialize)]
struct Location {
    lat: f64,
    lon: f64,
}

/// Parses a `vehicles-for-agency` JSON response body.
///
/// # Errors
///
/// Returns [`Error::Decode`] if `body` is not `vehicles-for-agency` JSON, and [`Error::Api`] if the
/// response's `code` is not 200 (e.g. a rejected key).
pub fn parse_fleet_status(body: &str) -> Result<Vec<FleetVehicle>, Error> {
    let response: Response = serde_json::from_str(body)?;
    if response.code != 200 {
        return Err(Error::Api(format!("{} {}", response.code, response.text)));
    }
    let Some(data) = response.data else { return Ok(Vec::new()) };
    let trips: HashMap<&str, &Trip> = data.references.trips.iter().map(|t| (t.id.as_str(), t)).collect();
    let vehicles = data.list;
    let trip = |id: &Option<String>| id.as_deref().and_then(|id| trips.get(id).copied());
    Ok(vehicles
        .into_iter()
        .map(|v| {
            let status = v.status.as_deref().unwrap_or_default();
            let trip = trip(&v.trip_id);
            FleetVehicle {
                vehicle: VehicleId::new(v.id),
                activity: Activity::from_oba(v.phase.as_deref().unwrap_or_default()),
                stalled: status.contains("stalled"),
                detoured: status.contains("deviated"),
                trip: v.trip_id.clone().filter(|t| !t.is_empty()),
                route: trip.map(|t| RouteId::new(&t.route_id)),
                depot: v.trip_id.as_deref().and_then(crate::ids::depot_code).map(str::to_owned),
                headsign: trip.and_then(|t| t.headsign.clone()),
                direction: trip.and_then(|t| t.direction_id.clone()),
                position: v.location.as_ref().map(|l| Position { lat: l.lat, lon: l.lon }),
                updated_at: v.last_update_time.map_or(0.0, service_time::from_millis),
                passengers: v.occupancy_count,
                capacity: v.occupancy_capacity,
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../../../testdata/oba_vehicles_for_agency.json");

    #[test]
    fn parses_phases_flags_and_routes() {
        let fleet = parse_fleet_status(FIXTURE).unwrap();
        assert_eq!(fleet.len(), 6);
        let bus = |id: &str| fleet.iter().find(|v| v.vehicle.as_str() == id).unwrap();

        let in_service = bus("MTA NYCT_4747");
        assert_eq!(in_service.activity, Activity::InService);
        assert_eq!(in_service.route, Some(RouteId::from("MTA NYCT_Q12")));
        assert!(!in_service.stalled && !in_service.detoured);

        assert_eq!(bus("MTA NYCT_6020").activity, Activity::Layover);
        assert!(bus("MTA NYCT_2550").detoured);
        assert!(bus("MTA NYCT_7129").stalled);
        assert_eq!(bus("MTA NYCT_9770").activity, Activity::AtDepot);
        assert_eq!(bus("MTA NYCT_9770").route, None);

        let pulling_out = bus("MTA NYCT_7112");
        assert_eq!(pulling_out.activity, Activity::PullingOut);
        assert_eq!(pulling_out.route, Some(RouteId::from("MTA NYCT_B82")));
        assert_eq!(pulling_out.trip.as_deref(), Some("MTA NYCT_EN_D6-Weekday-SDon-081100_B82_621"));
        assert_eq!(bus("MTA NYCT_9770").trip, None);
        assert!(pulling_out.updated_at > 1.7e9);
    }

    #[test]
    fn surfaces_api_errors() {
        let err = parse_fleet_status(r#"{"code":401,"text":"permission denied","version":2}"#).unwrap_err();
        assert!(matches!(err, Error::Api(ref m) if m.contains("401")));
    }
}
