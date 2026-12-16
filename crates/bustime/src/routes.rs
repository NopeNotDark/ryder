//! Bus Time's route catalog (`routes-for-agency`) and route maps (`stops-for-route`): what a rider
//! searches for and what a map draws, as opposed to where buses are.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::client::Error;
use crate::ids::{RouteId, StopId};
use crate::report::Position;

/// One route as riders know it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct RouteInfo {
    /// Bus Time line reference, e.g. `MTA NYCT_Q12`.
    pub id: RouteId,
    /// Rider-facing name, e.g. `Q12` or `M15-SBS`.
    pub short_name: String,
    /// The two ends of the route, e.g. `Sanford Av - Little Neck`.
    pub long_name: String,
    /// Where it runs, e.g. `via Northern Bl`.
    pub description: String,
    /// The route's signage color as `RRGGBB`.
    pub color: String,
    /// Text color that reads on `color`, as `RRGGBB`.
    pub text_color: String,
}

/// A route's stops and shape in each direction.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct RouteMap {
    pub route: RouteInfo,
    /// Usually two, one per direction of travel.
    pub directions: Vec<RouteDirection>,
}

/// One direction of a route.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct RouteDirection {
    /// GTFS direction, `0` or `1`; matches a bus's `direction`.
    pub id: String,
    /// Where buses this way are headed, e.g. `LITTLE NECK GLENWOOD ST VIA NORTHERN`.
    pub destination: String,
    /// The path buses take, as Google encoded polylines (precision 5); branches are separate lines.
    pub shapes: Vec<String>,
    /// Stops in the order buses serve them.
    pub stops: Vec<RouteStop>,
}

/// A stop on a route map.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct RouteStop {
    /// Stop code without the shared `MTA_` namespace, e.g. `500863`.
    pub id: StopId,
    pub name: String,
    pub position: Position,
}

impl RouteDirection {
    /// Each of [`shapes`](Self::shapes) as points.
    pub fn shape_points(&self) -> impl Iterator<Item = Vec<Position>> + '_ {
        self.shapes.iter().map(|s| decode_polyline(s, SHAPE_PRECISION))
    }
}

/// Decimal places in [`RouteDirection::shapes`]' encoding, as Bus Time sends them.
pub const SHAPE_PRECISION: i32 = 5;

/// Decodes a Google encoded polyline with `precision` decimal places (5 is Google's; some
/// services use 6). Stops at the first malformed point.
pub fn decode_polyline(encoded: &str, precision: i32) -> Vec<Position> {
    let mut bytes = encoded.bytes();
    // One signed, zigzag-encoded delta: 5-bit chunks offset by 63, high bit set on all but the last.
    let mut next_delta = || {
        let (mut value, mut shift) = (0_i64, 0);
        loop {
            let chunk = i64::from(bytes.next()?.checked_sub(63)?);
            value |= (chunk & 0x1f) << shift;
            shift += 5;
            if chunk < 0x20 {
                return Some(if value & 1 == 1 { !(value >> 1) } else { value >> 1 });
            }
        }
    };
    let scale = 10_f64.powi(precision);
    let (mut lat, mut lon) = (0_i64, 0_i64);
    let mut points = Vec::new();
    while let (Some(d_lat), Some(d_lon)) = (next_delta(), next_delta()) {
        lat += d_lat;
        lon += d_lon;
        #[allow(clippy::cast_precision_loss)] // coordinates are far below 2^52
        points.push(Position { lat: lat as f64 / scale, lon: lon as f64 / scale });
    }
    points
}

/// Encodes points as a Google encoded polyline with [`SHAPE_PRECISION`], the form of
/// [`RouteDirection::shapes`].
pub fn encode_polyline(points: &[Position]) -> String {
    let scale = 10_f64.powi(SHAPE_PRECISION);
    #[allow(clippy::cast_possible_truncation)] // coordinates times 1e5 fit easily
    let fixed = |v: f64| (v * scale).round() as i64;
    let mut out = String::new();
    let mut push = |delta: i64| {
        let mut v = if delta < 0 { !(delta << 1) } else { delta << 1 };
        loop {
            let chunk = v & 0x1f;
            v >>= 5;
            let byte = if v > 0 { chunk | 0x20 } else { chunk };
            out.push(char::from(u8::try_from(byte + 63).unwrap_or(b'?')));
            if v == 0 {
                break;
            }
        }
    };
    let (mut lat, mut lon) = (0, 0);
    for p in points {
        let (la, lo) = (fixed(p.lat), fixed(p.lon));
        push(la - lat);
        push(lo - lon);
        (lat, lon) = (la, lo);
    }
    out
}

#[derive(Deserialize)]
struct Response<T> {
    code: u16,
    #[serde(default)]
    text: String,
    data: Option<T>,
}

impl<T> Response<T> {
    fn into_data(self) -> Result<T, Error> {
        match self.data {
            Some(data) if self.code == 200 => Ok(data),
            _ => Err(Error::Api(format!("{} {}", self.code, self.text))),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Route {
    id: String,
    #[serde(default)]
    short_name: String,
    #[serde(default)]
    long_name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    color: String,
    #[serde(default)]
    text_color: String,
}

impl From<Route> for RouteInfo {
    fn from(r: Route) -> Self {
        let id = RouteId::new(r.id);
        let short_name = if r.short_name.is_empty() { id.short().to_owned() } else { r.short_name };
        RouteInfo {
            id,
            short_name,
            long_name: r.long_name,
            description: r.description,
            color: r.color,
            text_color: r.text_color,
        }
    }
}

#[derive(Deserialize)]
struct RouteList {
    list: Vec<Route>,
}

#[derive(Deserialize)]
struct StopsForRoute {
    entry: Entry,
    references: References,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    route_id: String,
    stop_groupings: Vec<StopGrouping>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StopGrouping {
    stop_groups: Vec<StopGroup>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StopGroup {
    id: String,
    name: GroupName,
    #[serde(default)]
    polylines: Vec<Polyline>,
    #[serde(default)]
    stop_ids: Vec<String>,
}

#[derive(Deserialize)]
struct GroupName {
    name: String,
}

#[derive(Deserialize)]
struct Polyline {
    points: String,
}

#[derive(Deserialize)]
struct References {
    #[serde(default)]
    routes: Vec<Route>,
    #[serde(default)]
    stops: Vec<Stop>,
}

#[derive(Deserialize)]
struct Stop {
    id: String,
    name: String,
    lat: f64,
    lon: f64,
}

/// Parses a `routes-for-agency` JSON response body.
///
/// # Errors
///
/// Returns [`Error::Decode`] if `body` is not `routes-for-agency` JSON, and [`Error::Api`] if Bus
/// Time rejected the request.
pub fn parse_routes(body: &str) -> Result<Vec<RouteInfo>, Error> {
    let routes: Response<RouteList> = serde_json::from_str(body)?;
    Ok(routes.into_data()?.list.into_iter().map(RouteInfo::from).collect())
}

/// Parses a `stops-for-route` JSON response body, requested with `includePolylines=true`.
///
/// # Errors
///
/// Returns [`Error::Decode`] if `body` is not `stops-for-route` JSON, and [`Error::Api`] if Bus
/// Time rejected the request or didn't describe the route itself.
pub fn parse_route_map(body: &str) -> Result<RouteMap, Error> {
    let response: Response<StopsForRoute> = serde_json::from_str(body)?;
    let StopsForRoute { entry, references } = response.into_data()?;
    let route = references
        .routes
        .into_iter()
        .find(|r| r.id == entry.route_id)
        .ok_or_else(|| Error::Api(format!("no details for route {}", entry.route_id)))?;
    let stops: HashMap<String, Stop> = references.stops.into_iter().map(|s| (s.id.clone(), s)).collect();
    let directions = entry
        .stop_groupings
        .into_iter()
        .flat_map(|grouping| grouping.stop_groups)
        .map(|group| RouteDirection {
            id: group.id,
            destination: group.name.name,
            shapes: group.polylines.into_iter().map(|p| p.points).collect(),
            stops: (group.stop_ids.iter())
                .filter_map(|id| stops.get(id))
                .map(|s| RouteStop {
                    id: StopId::from_siri(&s.id),
                    name: s.name.clone(),
                    position: Position { lat: s.lat, lon: s.lon },
                })
                .collect(),
        })
        .collect();
    Ok(RouteMap { route: route.into(), directions })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROUTES: &str = r#"{"code":200,"text":"OK","data":{"list":[
        {"agencyId":"MTA NYCT","color":"EE352E","description":"via Northern Bl","id":"MTA NYCT_Q12",
         "longName":"Sanford Av - Little Neck","shortName":"Q12","textColor":"FFFFFF","type":3}]}}"#;

    const STOPS: &str = r#"{"code":200,"text":"OK","data":{
        "entry":{"routeId":"MTA NYCT_Q12","stopIds":["MTA_1","MTA_2"],"polylines":[],
          "stopGroupings":[{"ordered":true,"type":"direction","stopGroups":[
            {"id":"0","name":{"name":"LITTLE NECK","names":[],"type":"destination"},
             "polylines":[{"length":2,"levels":"","points":"_p~iF~ps|U"}],"stopIds":["MTA_1","MTA_2"]},
            {"id":"1","name":{"name":"FLUSHING","names":[],"type":"destination"},
             "polylines":[],"stopIds":["MTA_2","MTA_1"]}]}]},
        "references":{"agencies":[],"situations":[],"trips":[],
          "routes":[{"id":"MTA NYCT_Q12","shortName":"Q12","longName":"","description":"","color":"EE352E","textColor":"FFFFFF"}],
          "stops":[{"id":"MTA_1","code":"1","name":"MAIN ST","lat":40.76,"lon":-73.83},
                   {"id":"MTA_2","code":"2","name":"NORTHERN BL","lat":40.77,"lon":-73.74}]}}}"#;

    #[test]
    fn decodes_and_encodes_googles_example_polyline() {
        const EXAMPLE: &str = "_p~iF~ps|U_ulLnnqC_mqNvxq`@";
        let points = decode_polyline(EXAMPLE, SHAPE_PRECISION);
        let expected = [(38.5, -120.2), (40.7, -120.95), (43.252, -126.453)];
        assert_eq!(points.len(), expected.len());
        for (p, (lat, lon)) in points.iter().zip(expected) {
            assert!((p.lat - lat).abs() < 1e-9 && (p.lon - lon).abs() < 1e-9, "{p:?}");
        }
        assert_eq!(decode_polyline("", SHAPE_PRECISION), Vec::new());
        assert_eq!(encode_polyline(&points), EXAMPLE);
        // Precision 6, as Valhalla sends: the same first point.
        let six = decode_polyline("_izlhA~rlgdF", 6);
        assert!((six[0].lat - 38.5).abs() < 1e-9 && (six[0].lon + 120.2).abs() < 1e-9, "{six:?}");
    }

    #[test]
    fn parses_the_route_catalog() {
        let routes = parse_routes(ROUTES).unwrap();
        assert_eq!(routes.len(), 1);
        assert_eq!((routes[0].id.as_str(), routes[0].short_name.as_str()), ("MTA NYCT_Q12", "Q12"));
        assert_eq!(routes[0].color, "EE352E");
    }

    #[test]
    fn parses_both_directions_with_stops_in_order() {
        let map = parse_route_map(STOPS).unwrap();
        assert_eq!(map.route.short_name, "Q12");
        let ends: Vec<_> = map.directions.iter().map(|d| (d.id.as_str(), d.destination.as_str())).collect();
        assert_eq!(ends, [("0", "LITTLE NECK"), ("1", "FLUSHING")]);
        let first_stops: Vec<_> = map.directions[1].stops.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(first_stops, ["2", "1"]);
        assert_eq!(map.directions[0].shapes.len(), 1);
    }

    #[test]
    fn surfaces_api_errors() {
        let rejected = r#"{"code":401,"text":"permission denied","data":null}"#;
        assert!(matches!(parse_routes(rejected), Err(Error::Api(m)) if m.contains("permission denied")));
    }
}
