//! SIRI `VehicleMonitoring` JSON as MTA serves it, decoded into [`VehicleReport`]s.

use serde::{Deserialize, Deserializer};
use serde_json::Value;

use crate::ids::{PatternId, RouteId, StopId, TripKey, VehicleId};
use crate::report::{Phase, Position, StopCall, VehicleReport};
use crate::service_time::{self, UnixSecs};
use crate::Error;

/// Deserializes a SIRI text field, which MTA sends as either a string or a list of strings.
fn text<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(match Option::<Value>::deserialize(d)? {
        Some(Value::String(s)) => Some(s),
        Some(Value::Array(a)) => a.into_iter().find_map(|v| v.as_str().map(str::to_owned)),
        _ => None,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Root {
    siri: Siri,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Siri {
    service_delivery: ServiceDelivery,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ServiceDelivery {
    #[serde(default)]
    vehicle_monitoring_delivery: Vec<VmDelivery>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct VmDelivery {
    #[serde(default)]
    vehicle_activity: Vec<VehicleActivity>,
    error_condition: Option<ErrorCondition>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ErrorCondition {
    #[serde(default, deserialize_with = "text")]
    description: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct VehicleActivity {
    monitored_vehicle_journey: MonitoredVehicleJourney,
    recorded_at_time: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct MonitoredVehicleJourney {
    line_ref: String,
    #[serde(default, deserialize_with = "text")]
    direction_ref: Option<String>,
    framed_vehicle_journey_ref: Option<FramedJourneyRef>,
    #[serde(default, deserialize_with = "text")]
    journey_pattern_ref: Option<String>,
    #[serde(default, deserialize_with = "text")]
    published_line_name: Option<String>,
    #[serde(default, deserialize_with = "text")]
    destination_name: Option<String>,
    vehicle_location: Option<Location>,
    bearing: Option<f64>,
    #[serde(default, deserialize_with = "text")]
    progress_status: Option<String>,
    #[serde(default, deserialize_with = "text")]
    block_ref: Option<String>,
    vehicle_ref: String,
    origin_aimed_departure_time: Option<String>,
    monitored_call: Option<Call>,
    onward_calls: Option<OnwardCalls>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct FramedJourneyRef {
    data_frame_ref: String,
    dated_vehicle_journey_ref: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Location {
    longitude: f64,
    latitude: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct OnwardCalls {
    #[serde(default)]
    onward_call: Vec<Call>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Call {
    stop_point_ref: String,
    #[serde(default, deserialize_with = "text")]
    stop_point_name: Option<String>,
    aimed_arrival_time: Option<String>,
    expected_arrival_time: Option<String>,
    extensions: Option<CallExtensions>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct CallExtensions {
    distances: Option<Distances>,
    capacities: Option<Capacities>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Distances {
    presentable_distance: Option<String>,
    distance_from_call: Option<f64>,
    call_distance_along_route: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Capacities {
    estimated_passenger_count: Option<u32>,
    estimated_passenger_capacity: Option<u32>,
}

impl Call {
    fn distances(&self) -> Option<&Distances> {
        self.extensions.as_ref()?.distances.as_ref()
    }

    fn capacities(&self) -> Option<&Capacities> {
        self.extensions.as_ref()?.capacities.as_ref()
    }

    fn to_stop_call(&self) -> StopCall {
        let d = self.distances();
        StopCall {
            stop: StopId::from_siri(&self.stop_point_ref),
            name: self.stop_point_name.clone().unwrap_or_default(),
            along_m: d.and_then(|d| d.call_distance_along_route),
            scheduled: self.aimed_arrival_time.as_deref().and_then(service_time::parse_siri),
            mta_expected: self.expected_arrival_time.as_deref().and_then(service_time::parse_siri),
            distance_from_call_m: d.and_then(|d| d.distance_from_call),
            distance_text: d.and_then(|d| d.presentable_distance.clone()),
        }
    }
}

impl VehicleActivity {
    /// Converts to a [`VehicleReport`]; `None` for reports that can't be tied to a trip and time.
    fn into_report(self) -> Option<VehicleReport> {
        let j = self.monitored_vehicle_journey;
        let recorded_at = service_time::parse_siri(self.recorded_at_time.as_deref()?)?;
        let journey = j.framed_vehicle_journey_ref?;

        // The monitored call can repeat among the onward calls.
        let mut calls: Vec<StopCall> = Vec::new();
        for call in j.monitored_call.iter().chain(j.onward_calls.iter().flat_map(|o| &o.onward_call)) {
            let c = call.to_stop_call();
            if !calls.iter().any(|seen| seen.stop == c.stop) {
                calls.push(c);
            }
        }
        let monitored = j.monitored_call.as_ref();
        // SIRI gives no distance along the route for the bus itself; derive it from the next stop's.
        let along_m = monitored
            .and_then(Call::distances)
            .and_then(|d| Some((d.call_distance_along_route? - d.distance_from_call?).max(0.0)));
        let capacities = monitored.and_then(Call::capacities);
        let route = RouteId::new(j.line_ref);
        let line = j.published_line_name.unwrap_or_else(|| route.short().to_owned());
        let trip_end_m = calls.last().and_then(|c| c.along_m);
        let (phase, origin_departure_scheduled) = normalize_phase(
            Phase::from_siri(j.progress_status.as_deref()),
            j.origin_aimed_departure_time.as_deref().and_then(service_time::parse_siri),
            along_m,
            trip_end_m,
        );

        Some(VehicleReport {
            recorded_at,
            vehicle: VehicleId::new(j.vehicle_ref),
            line,
            route,
            trip: TripKey::new(format!("{}/{}", journey.data_frame_ref, journey.dated_vehicle_journey_ref)),
            pattern: PatternId::new(j.journey_pattern_ref?),
            direction: j.direction_ref.unwrap_or_default(),
            destination: j.destination_name.unwrap_or_default(),
            block: j.block_ref,
            position: j.vehicle_location.map(|l| Position { lat: l.latitude, lon: l.longitude }),
            bearing: j.bearing,
            along_m,
            phase,
            passengers: capacities.and_then(|c| c.estimated_passenger_count),
            capacity: capacities.and_then(|c| c.estimated_passenger_capacity),
            origin_departure_scheduled,
            calls,
        })
    }
}

/// Separates buses waiting to start a trip from buses finishing one; MTA flags both as on layover.
///
/// At the start of a route they are waiting to depart (sometimes parked a little past the first
/// stop). At the end they are finishing the trip they report, but carry the *next* trip's departure
/// time. Which half of the trip the bus is in tells the two apart; finishing buses are returned as
/// in progress, without the borrowed departure.
fn normalize_phase(
    phase: Phase,
    origin_departure: Option<UnixSecs>,
    bus_m: Option<f64>,
    trip_end_m: Option<f64>,
) -> (Phase, Option<UnixSecs>) {
    match (phase, bus_m, trip_end_m) {
        (Phase::Layover | Phase::PreviousTrip, Some(bus_m), Some(end_m))
            if end_m > 0.0 && bus_m >= end_m / 2.0 =>
        {
            (Phase::InProgress, None)
        }
        _ => (phase, origin_departure),
    }
}

/// Parses a SIRI `VehicleMonitoring` JSON response body.
///
/// Vehicles that can't be tied to a trip, pattern and report time are skipped.
///
/// # Errors
///
/// Returns [`Error::Decode`] if `body` is not `VehicleMonitoring` JSON, and [`Error::Api`] if MTA
/// reports an `ErrorCondition` (e.g. a missing key).
pub fn parse_vehicle_monitoring(body: &str) -> Result<Vec<VehicleReport>, Error> {
    let root: Root = serde_json::from_str(body)?;
    let mut reports = Vec::new();
    for delivery in root.siri.service_delivery.vehicle_monitoring_delivery {
        if let Some(err) = delivery.error_condition {
            return Err(Error::Api(err.description.unwrap_or_else(|| "unspecified error".into())));
        }
        reports.extend(delivery.vehicle_activity.into_iter().filter_map(VehicleActivity::into_report));
    }
    Ok(reports)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../../../testdata/siri_q12.json");

    #[test]
    fn parses_real_q12_response() {
        let reports = parse_vehicle_monitoring(FIXTURE).unwrap();
        assert_eq!(reports.len(), 10);

        let bus = reports.iter().find(|r| r.vehicle.as_str() == "MTA NYCT_8908").unwrap();
        assert_eq!(bus.route.as_str(), "MTA NYCT_Q12");
        assert_eq!(bus.line, "Q12");
        assert_eq!(bus.trip.as_str(), "2026-12-15/MTA NYCT_CS_D6-Weekday-SDon-075200_Q12_3");
        assert_eq!((bus.passengers, bus.capacity), (Some(4), Some(80)));
        assert!((bus.along_m.unwrap() - (3729.62 - 152.43)).abs() < 0.01);
        assert_eq!(bus.calls[0].stop.as_str(), "500909");
        assert_eq!(bus.calls[0].distance_text.as_deref(), Some("< 1 stop away"));
        assert_eq!(bus.calls.last().unwrap().name, "MAIN ST/38 AV");
        assert_eq!(bus.phase, Phase::InProgress);

        let waiting = reports.iter().find(|r| r.vehicle.as_str() == "MTA NYCT_6024").unwrap();
        assert_eq!(waiting.phase, Phase::Layover);
        assert_eq!(waiting.calls[0].stop.as_str(), "552967");
        assert_eq!(service_time::clock(waiting.origin_departure_scheduled.unwrap()), "12:50 PM");
    }

    #[test]
    fn layover_at_the_end_of_a_trip_is_finishing_not_waiting() {
        let (phase, departure) = normalize_phase(Phase::Layover, Some(2_220.0), Some(650.0), Some(700.0));
        assert_eq!((phase, departure), (Phase::InProgress, None));
        // Parked a few meters past the first stop: still waiting to depart.
        let (phase, departure) = normalize_phase(Phase::Layover, Some(420.0), Some(9.0), Some(700.0));
        assert_eq!((phase, departure), (Phase::Layover, Some(420.0)));
    }

    #[test]
    fn surfaces_api_errors() {
        let body = r#"{"Siri":{"ServiceDelivery":{"VehicleMonitoringDelivery":[{"ErrorCondition":{"Description":"API key required."}}]}}}"#;
        let err = parse_vehicle_monitoring(body).unwrap_err();
        assert!(matches!(err, Error::Api(ref m) if m == "API key required."));
    }
}
