//! MTA Bus Time client.
//!
//! [`Client::vehicles`] fetches a route's live vehicles and normalizes MTA's SIRI JSON into
//! [`VehicleReport`]s; everything downstream consumes reports, never the wire format.
//! [`Client::fleet_status_json`] fetches every bus an agency has out, including pull-outs and
//! detoured buses that SIRI omits; [`parse_fleet_status`] decodes it. [`Client::service_alerts`]
//! fetches MTA's announcements: detours, delays, skipped stops.

mod client;
mod fleet_status;
pub mod ids;
mod report;
mod routes;
mod service_alerts;
pub mod service_time;
mod siri;

pub use client::{ApiKey, Client, Error};
pub use fleet_status::{parse_fleet_status, Activity, FleetVehicle};
pub use report::{length_m, Phase, Position, StopCall, UnknownPhase, VehicleReport};
pub use routes::{
    decode_polyline, encode_polyline, parse_route_map, parse_routes, RouteDirection, RouteInfo, RouteMap,
    RouteStop, SHAPE_PRECISION,
};
pub use service_alerts::{parse_service_alerts, ActivePeriod, ServiceAlert};
pub use siri::parse_vehicle_monitoring;
