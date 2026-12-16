//! One service day, indexed for planning: trips grouped into patterns (trips calling at the same
//! stops in the same order), which patterns call at each stop, and the short walks between stops.

use std::collections::HashMap;

use bustime::ids::{RouteId, StopId};
use bustime::service_time::UnixSecs;
use bustime::Position;
use chrono::NaiveDate;

use crate::feed::{Feed, FeedRoute};

/// Walking speed, m/s.
pub(crate) const WALK_SPEED: f64 = 1.3;
/// Streets aren't straight lines: walking distance is about this much more than the crow flies.
pub(crate) const DETOUR: f64 = 1.25;
/// Longest walk between stops when changing buses, meters.
const TRANSFER_WALK_M: f64 = 400.0;
/// Grid cells are about 440 m by 340 m.
const CELL_DEG: f64 = 0.004;

/// Seconds to walk `meters` as the crow flies.
#[allow(clippy::cast_possible_truncation)] // a walk takes far less than i32::MAX seconds
pub(crate) fn walk_s(meters: f64) -> i32 {
    (meters * DETOUR / WALK_SPEED).round() as i32
}

/// One service day's schedule.
#[derive(Debug)]
pub struct Day {
    /// The service date, New York time.
    pub date: NaiveDate,
    /// When the day's times count from, Unix seconds.
    pub start: UnixSecs,
    pub(crate) stops: Vec<Stop>,
    pub(crate) routes: Vec<FeedRoute>,
    pub(crate) patterns: Vec<Pattern>,
    /// The paths patterns follow.
    pub(crate) shapes: Vec<Vec<Position>>,
    /// For each stop, the patterns calling there and at which position.
    pub(crate) stop_patterns: Vec<Vec<(u32, u32)>>,
    /// For each stop, the stops a short walk away and the seconds it takes.
    pub(crate) walks: Vec<Vec<(u32, i32)>>,
    stop_index: HashMap<StopId, u32>,
    grid: HashMap<(i32, i32), Vec<u32>>,
    /// Each trip id's runs: pattern and trip within it (a trip can run on two days in one).
    trip_runs: HashMap<String, Vec<(u32, u32)>>,
    /// The runs each bus makes back to back on one day (GTFS blocks), as pattern and trip.
    blocks: Vec<Vec<(u32, u32)>>,
}

/// A bus stop.
#[derive(Debug, Clone, serde::Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Stop {
    /// Stop code, e.g. `500863`, as Bus Time uses it.
    pub id: StopId,
    pub name: String,
    pub position: Position,
}

/// Trips that call at the same stops in the same order, earliest first.
#[derive(Debug)]
pub(crate) struct Pattern {
    pub route: u32,
    /// GTFS direction of its trips, `0` or `1`.
    pub direction: String,
    /// Index into [`Day::shapes`]: the path its first trip follows.
    pub shape: Option<u32>,
    pub stops: Vec<u32>,
    pub trips: Vec<PatternTrip>,
    /// Arrival and departure for each trip at each stop, trip by trip.
    times: Vec<(i32, i32)>,
}

#[derive(Debug)]
pub(crate) struct PatternTrip {
    pub id: String,
    pub headsign: String,
    /// Index into [`Day::blocks`]: the bus's other trips that day.
    pub block: Option<u32>,
}

impl Pattern {
    pub fn arrival(&self, trip: usize, at: usize) -> i32 {
        self.times[trip * self.stops.len() + at].0
    }

    pub fn departure(&self, trip: usize, at: usize) -> i32 {
        self.times[trip * self.stops.len() + at].1
    }

    /// The first trip leaving position `at` no earlier than `ready`.
    pub fn first_trip_from(&self, at: usize, ready: i32) -> Option<usize> {
        // Trips are sorted by their first departure, and buses in one pattern rarely pass each
        // other: search as if sorted here too, then step past any that did.
        let (mut lo, mut hi) = (0, self.trips.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.departure(mid, at) < ready {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        (lo..self.trips.len()).find(|&t| self.departure(t, at) >= ready)
    }
}

impl Day {
    /// Indexes `feed` as service day `date`, which starts at `start`.
    pub fn new(feed: Feed, date: NaiveDate, start: UnixSecs) -> Self {
        let Feed { stops, routes, mut trips, shapes } = feed;
        let stops: Vec<Stop> =
            stops.into_iter().map(|s| Stop { id: s.id, name: s.name, position: s.position }).collect();

        trips.sort_by_key(|t| t.calls[0].2);
        let mut by_sequence: HashMap<(u32, Vec<u32>), usize> = HashMap::new();
        let mut patterns: Vec<Pattern> = Vec::new();
        let mut trip_runs: HashMap<String, Vec<(u32, u32)>> = HashMap::new();
        let mut block_index: HashMap<(String, i32), u32> = HashMap::new();
        let mut blocks: Vec<Vec<(u32, u32)>> = Vec::new();
        for trip in trips {
            let sequence: Vec<u32> = trip.calls.iter().map(|c| c.0).collect();
            let index = *by_sequence.entry((trip.route, sequence.clone())).or_insert_with(|| {
                patterns.push(Pattern {
                    route: trip.route,
                    direction: trip.direction.clone(),
                    shape: trip.shape,
                    stops: sequence,
                    trips: Vec::new(),
                    times: Vec::new(),
                });
                patterns.len() - 1
            });
            let pattern = &mut patterns[index];
            let run = (index_u32(index), index_u32(pattern.trips.len()));
            let block = trip.block.map(|b| {
                *block_index.entry((b, trip.day_offset)).or_insert_with(|| {
                    blocks.push(Vec::new());
                    index_u32(blocks.len() - 1)
                })
            });
            if let Some(b) = block {
                blocks[b as usize].push(run);
            }
            trip_runs.entry(trip.id.clone()).or_default().push(run);
            pattern.trips.push(PatternTrip { id: trip.id, headsign: trip.headsign, block });
            pattern.times.extend(trip.calls.iter().map(|c| (c.1, c.2)));
        }

        let mut stop_patterns = vec![Vec::new(); stops.len()];
        for (p, pattern) in patterns.iter().enumerate() {
            for (at, &stop) in pattern.stops.iter().enumerate() {
                stop_patterns[stop as usize].push((index_u32(p), index_u32(at)));
            }
        }

        let mut grid: HashMap<(i32, i32), Vec<u32>> = HashMap::new();
        for (i, stop) in stops.iter().enumerate() {
            grid.entry(cell(stop.position)).or_default().push(index_u32(i));
        }
        let stop_index = stops.iter().enumerate().map(|(i, s)| (s.id.clone(), index_u32(i))).collect();
        let mut day = Day {
            date,
            start,
            stops,
            routes,
            patterns,
            shapes,
            stop_patterns,
            walks: Vec::new(),
            stop_index,
            grid,
            trip_runs,
            blocks,
        };
        day.walks = (0..day.stops.len())
            .map(|i| {
                day.stops_near(day.stops[i].position, TRANSFER_WALK_M)
                    .into_iter()
                    .filter(|&(j, _)| j as usize != i)
                    .map(|(j, meters)| (j, walk_s(meters)))
                    .collect()
            })
            .collect();
        day
    }

    pub fn stop(&self, id: &StopId) -> Option<&Stop> {
        self.stop_index.get(id).map(|&i| &self.stops[i as usize])
    }

    pub(crate) fn stop_at(&self, index: u32) -> &Stop {
        &self.stops[index as usize]
    }

    pub(crate) fn route_at(&self, index: u32) -> &FeedRoute {
        &self.routes[index as usize]
    }

    /// Stops within `within_m` of `p`, nearest first, with their distances.
    pub(crate) fn stops_near(&self, p: Position, within_m: f64) -> Vec<(u32, f64)> {
        let (x, y) = cell(p);
        let reach = 1 + (within_m / 340.0).ceil() as i32;
        let mut near: Vec<(u32, f64)> = (x - reach..=x + reach)
            .flat_map(|cx| (y - reach..=y + reach).map(move |cy| (cx, cy)))
            .filter_map(|c| self.grid.get(&c))
            .flatten()
            .map(|&i| (i, p.distance_m(self.stops[i as usize].position)))
            .filter(|&(_, m)| m <= within_m)
            .collect();
        near.sort_by(|a, b| a.1.total_cmp(&b.1));
        near
    }

    /// The `limit` stops nearest `p` within a kilometer, nearest first.
    pub fn nearest_stops(&self, p: Position, limit: usize) -> Vec<&Stop> {
        self.stops_near(p, 1000.0).into_iter().take(limit).map(|(i, _)| self.stop_at(i)).collect()
    }

    /// Stops whose name has every word of `query`, nearest `near` first (or by name), one per
    /// name: the stops on either side of a street share it.
    pub fn search_stops(&self, query: &str, near: Option<Position>, limit: usize) -> Vec<&Stop> {
        let words: Vec<String> = query
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_uppercase)
            .collect();
        if words.is_empty() {
            return Vec::new();
        }
        let mut found: Vec<&Stop> = self
            .stops
            .iter()
            .filter(|s| {
                let name = s.name.to_uppercase();
                let name_words: Vec<&str> = name.split(|c: char| !c.is_alphanumeric()).collect();
                words.iter().all(|w| name_words.iter().any(|n| n.starts_with(w.as_str())))
            })
            .collect();
        match near {
            Some(p) => found.sort_by(|a, b| p.distance_m(a.position).total_cmp(&p.distance_m(b.position))),
            None => found.sort_by(|a, b| a.name.cmp(&b.name)),
        }
        let mut seen = std::collections::HashSet::new();
        found.retain(|s| seen.insert(s.name.clone()));
        found.truncate(limit);
        found
    }

    /// The next `limit` scheduled departures from `stop` at or after `from` (seconds from the day's
    /// start), soonest first. A trip's last stop has no departures.
    pub fn departures(&self, stop: &StopId, from: i32, limit: usize) -> Vec<Departure<'_>> {
        let Some(&s) = self.stop_index.get(stop) else { return Vec::new() };
        let mut out: Vec<Departure<'_>> = Vec::new();
        for &(p, at) in &self.stop_patterns[s as usize] {
            let pattern = &self.patterns[p as usize];
            let at = at as usize;
            if at + 1 == pattern.stops.len() {
                continue;
            }
            let Some(first) = pattern.first_trip_from(at, from) else { continue };
            for t in (first..pattern.trips.len()).take(limit) {
                out.push(Departure {
                    route: &self.route_at(pattern.route).id,
                    short_name: &self.route_at(pattern.route).short_name,
                    headsign: &pattern.trips[t].headsign,
                    trip_id: &pattern.trips[t].id,
                    departs: pattern.departure(t, at),
                });
            }
        }
        out.sort_by_key(|d| d.departs);
        out.truncate(limit);
        out
    }

    /// The distinct paths `route`'s trips take in `direction` (`0` or `1`) this day, as MTA draws
    /// them: point by point along the streets.
    pub fn route_shapes(&self, route: &RouteId, direction: &str) -> Vec<&[Position]> {
        let Some(index) = self.routes.iter().position(|r| &r.id == route) else { return Vec::new() };
        let mut seen = std::collections::HashSet::new();
        self.patterns
            .iter()
            .filter(|p| p.route as usize == index && p.direction == direction)
            .filter_map(|p| p.shape)
            .filter(|&s| seen.insert(s))
            .map(|s| self.shapes[s as usize].as_slice())
            .collect()
    }

    /// The trips of the bus running `trip_id` around `near` (seconds from the day's start), earliest
    /// first: its whole day when the timetable says which bus runs what, else just that trip. Empty
    /// if the day has no such trip.
    pub fn run(&self, trip_id: &str, near: i32) -> Vec<RunTrip<'_>> {
        let Some(runs) = self.trip_runs.get(trip_id) else { return Vec::new() };
        // A trip running on two days in one (late at night) is the one nearest `near`.
        let away = |&(p, t): &(u32, u32)| {
            let pattern = &self.patterns[p as usize];
            let (t, last) = (t as usize, pattern.stops.len() - 1);
            (pattern.departure(t, 0) - near).max(near - pattern.arrival(t, last)).max(0)
        };
        let Some(&run) = runs.iter().min_by_key(|r| away(r)) else { return Vec::new() };
        let block = self.patterns[run.0 as usize].trips[run.1 as usize].block;
        let mut trips: Vec<RunTrip<'_>> = match block {
            Some(b) => self.blocks[b as usize].iter().map(|&r| self.run_trip(r)).collect(),
            None => vec![self.run_trip(run)],
        };
        trips.sort_by_key(|t| t.departs);
        trips
    }

    fn run_trip(&self, (p, t): (u32, u32)) -> RunTrip<'_> {
        let pattern = &self.patterns[p as usize];
        let (t, last) = (t as usize, pattern.stops.len() - 1);
        let route = self.route_at(pattern.route);
        RunTrip {
            route: &route.id,
            short_name: &route.short_name,
            headsign: &pattern.trips[t].headsign,
            trip_id: &pattern.trips[t].id,
            direction: &pattern.direction,
            from: self.stop_at(pattern.stops[0]),
            to: self.stop_at(pattern.stops[last]),
            departs: pattern.departure(t, 0),
            arrives: pattern.arrival(t, last),
        }
    }

    /// Number of trips this day carries.
    pub fn trip_count(&self) -> usize {
        self.patterns.iter().map(|p| p.trips.len()).sum()
    }
}

/// A scheduled departure from a stop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Departure<'d> {
    pub route: &'d RouteId,
    pub short_name: &'d str,
    pub headsign: &'d str,
    pub trip_id: &'d str,
    /// Seconds from the day's start.
    pub departs: i32,
}

/// One trip in a bus's day.
#[derive(Debug, Clone)]
pub struct RunTrip<'d> {
    pub route: &'d RouteId,
    pub short_name: &'d str,
    pub headsign: &'d str,
    pub trip_id: &'d str,
    /// GTFS direction, `0` or `1`.
    pub direction: &'d str,
    /// Where it starts and ends.
    pub from: &'d Stop,
    pub to: &'d Stop,
    /// Leaving its first stop and reaching its last, seconds from the day's start.
    pub departs: i32,
    pub arrives: i32,
}

fn index_u32(i: usize) -> u32 {
    u32::try_from(i).unwrap_or(u32::MAX)
}

#[allow(clippy::cast_possible_truncation)] // NYC coordinates over a few thousandths of a degree
fn cell(p: Position) -> (i32, i32) {
    ((p.lat / CELL_DEG).floor() as i32, (p.lon / CELL_DEG).floor() as i32)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::feed::tests::{temp_dir, tiny_archive};
    use crate::feed::{read, service_day_start};

    pub(crate) fn tiny_day() -> Day {
        let date = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
        let feed = read(&[tiny_archive(&temp_dir("day"))], date).unwrap();
        Day::new(feed, date, service_day_start(date))
    }

    #[test]
    fn groups_trips_into_patterns_and_lists_departures() {
        let day = tiny_day();
        assert_eq!(day.trip_count(), 6, "x-early, x-late, two x-night runs, y-1, y-2");
        let at_a = day.departures(&StopId::new("1"), 8 * 3600, 2);
        assert_eq!(at_a.iter().map(|d| d.trip_id).collect::<Vec<_>>(), ["x-early", "x-late"]);
        assert_eq!(at_a[0].short_name, "X1");
        // The end of the line has no departures.
        assert_eq!(day.departures(&StopId::new("3"), 0, 5), []);
    }

    #[test]
    fn finds_stops_by_name_and_place() {
        let day = tiny_day();
        let found = day.search_stops("b st", Some(Position { lat: 40.72, lon: -73.79 }), 10);
        assert_eq!(
            found.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["B ST/3 AV", "B ST/2 AV", "B ST/1 AV"]
        );
        // Stops 2 and 6 face each other across the street: a short walk apart.
        let two = day.stop_index[&StopId::new("2")];
        assert!(day.walks[two as usize]
            .iter()
            .any(|&(s, secs)| day.stop_at(s).id.as_str() == "6" && secs < 60));
    }

    #[test]
    fn a_bus_day_is_every_trip_of_its_block() {
        let day = tiny_day();
        let ids = |trips: Vec<RunTrip<'_>>| trips.iter().map(|t| t.trip_id.to_owned()).collect::<Vec<_>>();
        // Bus b1 runs the X1 to C St, then the Y2 to 3 Av.
        let b1 = day.run("y-2", 8 * 3600);
        assert_eq!(ids(b1.clone()), ["x-early", "y-2"]);
        assert_eq!((b1[0].from.name.as_str(), b1[0].to.name.as_str()), ("A ST/1 AV", "C ST/1 AV"));
        assert_eq!(
            (b1[1].short_name, b1[1].departs, b1[1].arrives),
            ("Y2", 8 * 3600 + 12 * 60, 8 * 3600 + 28 * 60)
        );
        // No block: just the trip.
        assert_eq!(ids(day.run("y-1", 8 * 3600)), ["y-1"]);
        // A late trip runs twice in one day; the run nearest the time asked about is the one.
        assert_eq!(day.run("x-night", 3000)[0].departs, 50 * 60);
        assert_eq!(day.run("x-night", 24 * 3600)[0].departs, 24 * 3600 + 50 * 60);
        assert_eq!(day.run("x-night", 24 * 3600).len(), 1, "last night's run is another day's block");
        assert!(day.run("nope", 0).is_empty());
    }
}
