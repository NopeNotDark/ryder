//! Journey planning by RAPTOR (Delling, Pajor and Werneck, "Round-Based Public Transit Routing",
//! 2012). Round `k` finds the earliest arrival at every stop using at most `k` buses, so one search
//! gives the fastest journey for each number of buses. Those are then ranked with a penalty for
//! each change, so a slightly slower journey on fewer buses wins.

use bustime::ids::{RouteId, StopId};
use bustime::service_time::UnixSecs;
use bustime::Position;
use serde::Serialize;

use crate::day::{walk_s, Day};

/// Most buses in one journey.
const MAX_BUSES: usize = 4;
/// Longest walk to the first stop or from the last, meters.
const ACCESS_WALK_M: f64 = 800.0;
/// Time to allow between getting off one bus and boarding the next.
const CHANGE_BUFFER_S: i32 = 60;
/// What a change costs a rider in ranking, seconds: a journey must save this much per extra bus.
const CHANGE_PENALTY_S: i32 = 5 * 60;
/// Walking a whole trip is offered up to this far, meters.
const WALK_ONLY_M: f64 = 1600.0;
const NEVER: i32 = i32::MAX;
/// Each second walked counts this much extra in ranking.
const WALK_WEIGHT: f64 = 0.5;

/// A journey from one place to another.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Journey {
    /// When to set off, Unix seconds.
    pub depart_at: UnixSecs,
    pub arrive_at: UnixSecs,
    /// Bus changes: buses taken minus one, or zero when walking.
    pub changes: u32,
    /// Meters walked in all.
    pub walk_m: f64,
    pub legs: Vec<Leg>,
}

/// A part of a journey: a walk, or a ride on one bus.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Leg {
    Walk {
        from: Position,
        to: Position,
        depart_at: UnixSecs,
        arrive_at: UnixSecs,
        meters: f64,
    },
    Bus {
        route: RouteId,
        /// Rider-facing name, e.g. `Q12`.
        short_name: String,
        /// `RRGGBB`.
        color: String,
        text_color: String,
        headsign: String,
        /// GTFS trip id, which a live bus on this trip also carries.
        trip_id: String,
        /// Every stop from boarding to getting off, with scheduled times.
        stops: Vec<Call>,
        /// The way the bus goes from boarding to getting off, as a Google encoded polyline
        /// (precision 5): along the trip's own shape where MTA gives one, else stop to stop.
        path: String,
        /// The bus running this trip right now, if it's reporting.
        #[serde(skip_serializing_if = "Option::is_none")]
        live: Option<LiveBus>,
    },
}

/// A scheduled stop on a ride.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Call {
    pub stop: StopId,
    pub name: String,
    pub position: Position,
    /// Scheduled departure (arrival at the last), Unix seconds.
    pub at: UnixSecs,
}

/// The live bus on a planned trip.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct LiveBus {
    pub fleet_number: String,
    /// Ryder's prediction for when it reaches the boarding stop, Unix seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boards_at: Option<UnixSecs>,
    /// Seconds behind schedule (negative: ahead).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delay_s: Option<f64>,
}

impl Journey {
    /// The same journey `by` seconds later (only for walks: buses keep their times).
    fn shifted(mut self, by: f64) -> Self {
        self.depart_at += by;
        self.arrive_at += by;
        for leg in &mut self.legs {
            if let Leg::Walk { depart_at, arrive_at, .. } = leg {
                *depart_at += by;
                *arrive_at += by;
            }
        }
        self
    }
    /// Ranking cost: arrival, plus a penalty per change, plus half the walking time again: riders
    /// would rather wait a little than walk a long way.
    fn cost(&self) -> f64 {
        let walking_s = self.walk_m / crate::day::WALK_SPEED;
        self.arrive_at + f64::from(CHANGE_PENALTY_S) * f64::from(self.changes) + WALK_WEIGHT * walking_s
    }

    fn first_trip(&self) -> Option<&str> {
        self.legs.iter().find_map(|l| match l {
            Leg::Bus { trip_id, .. } => Some(trip_id.as_str()),
            Leg::Walk { .. } => None,
        })
    }
}

/// Up to `count` ways from `from` to `to` leaving at `depart` (Unix seconds) or later, best first:
/// the best by arrival and changes, then the same journeys leaving later.
pub fn plan(day: &Day, from: Position, to: Position, depart: UnixSecs, count: usize) -> Vec<Journey> {
    let mut found = by_bus(day, from, to, depart, count, f64::INFINITY);
    found.extend(walking(from, to, depart));
    let mut found = keep_unbeaten(&found);
    found.sort_by(|a, b| a.cost().total_cmp(&b.cost()));
    found.truncate(count.max(1));
    found
}

/// How far before an arrival time to look for a way to arrive by it.
const ARRIVE_BY_LOOKBACK_S: f64 = 3.0 * 3600.0;
/// How much earlier than the latest workable departure to look for other options.
const EARLIER_OPTIONS_S: f64 = 45.0 * 60.0;
/// At most this many journeys are gathered in that time, enough for a bus every two minutes.
const MAX_ARRIVE_BY_SEARCHES: usize = 24;

/// Up to `count` ways from `from` to `to` arriving by `arrive_by` (Unix seconds), leaving as late
/// as possible first.
pub fn plan_arriving_by(
    day: &Day,
    from: Position,
    to: Position,
    arrive_by: UnixSecs,
    count: usize,
) -> Vec<Journey> {
    let in_time =
        |depart: UnixSecs| search(day, from, to, depart).into_iter().any(|j| j.arrive_at <= arrive_by);
    let mut found: Vec<Journey> = Vec::new();
    // Leaving later never arrives earlier, so the latest departure that's still in time is found
    // by halving the window.
    let (mut early, mut late) = (arrive_by - ARRIVE_BY_LOOKBACK_S, arrive_by);
    if in_time(early) {
        while late - early > 60.0 {
            let mid = (early + late) / 2.0;
            if in_time(mid) {
                early = mid;
            } else {
                late = mid;
            }
        }
        // The latest workable bus leaves after the rider does, once they've walked to its stop.
        let last_boarding = early + f64::from(walk_s(ACCESS_WALK_M)) + 60.0;
        found = by_bus(day, from, to, early - EARLIER_OPTIONS_S, MAX_ARRIVE_BY_SEARCHES, last_boarding);
        found.retain(|j| j.arrive_at <= arrive_by);
    }
    found.extend(walking(from, to, arrive_by).map(|j| {
        let early = arrive_by - j.arrive_at;
        j.shifted(early)
    }));
    let mut found = keep_unbeaten(&found);
    found.sort_by(|a, b| b.depart_at.total_cmp(&a.depart_at));
    found.truncate(count.max(1));
    found
}

/// Up to `count` bus journeys leaving at `depart` or later and boarding no later than `until`: the
/// best, then the same leaving later.
fn by_bus(
    day: &Day,
    from: Position,
    to: Position,
    depart: UnixSecs,
    count: usize,
    until: UnixSecs,
) -> Vec<Journey> {
    let mut found: Vec<Journey> = Vec::new();
    let mut leave = depart;
    // Each search starts just after the last one's first bus left. That can find the same bus
    // again, caught a stop further on: then it just moves on. A later search can also beat an
    // earlier find outright (leave later, arrive as early), so search until there are enough
    // journeys that nothing beats.
    for _ in 0..count * 4 {
        if keep_unbeaten(&found).len() >= count {
            break;
        }
        let mut options = search(day, from, to, leave);
        options.sort_by(|a, b| a.cost().total_cmp(&b.cost()));
        let Some(best) = options.into_iter().next() else { break };
        let Some(departs) = first_bus_departure(&best) else { break };
        if departs > until {
            break;
        }
        leave = departs + 60.0;
        if found.iter().all(|f| f.first_trip() != best.first_trip()) {
            found.push(best);
        }
    }
    found
}

/// Walking the whole way, leaving at `depart`, if it's short enough to offer.
fn walking(from: Position, to: Position, depart: UnixSecs) -> Option<Journey> {
    let walk_m = from.distance_m(to);
    if walk_m > WALK_ONLY_M {
        return None;
    }
    let (secs, meters) = (f64::from(walk_s(walk_m)), walk_m * crate::day::DETOUR);
    let legs = vec![Leg::Walk { from, to, depart_at: depart, arrive_at: depart + secs, meters }];
    Some(Journey { depart_at: depart, arrive_at: depart + secs, changes: 0, walk_m: meters, legs })
}

/// Drops journeys another one beats outright: leaving no earlier, arriving no later, with no more
/// changes, and better in at least one.
fn keep_unbeaten(journeys: &[Journey]) -> Vec<Journey> {
    let beats = |o: &Journey, j: &Journey| {
        o.depart_at >= j.depart_at
            && o.arrive_at <= j.arrive_at
            && o.changes <= j.changes
            && (o.depart_at > j.depart_at || o.arrive_at < j.arrive_at || o.changes < j.changes)
    };
    journeys.iter().filter(|j| !journeys.iter().any(|o| beats(o, j))).cloned().collect()
}

fn first_bus_departure(j: &Journey) -> Option<UnixSecs> {
    j.legs.iter().find_map(|l| match l {
        Leg::Bus { stops, .. } => stops.first().map(|c| c.at),
        Leg::Walk { .. } => None,
    })
}

/// How a stop was reached in a round.
#[derive(Debug, Clone, Copy)]
enum Reached {
    Not,
    /// Walked from the origin, taking this many seconds.
    FromOrigin(i32),
    /// Rode `pattern`'s `trip` from position `board` to position `alight`.
    Ride {
        pattern: u32,
        trip: u32,
        board: u32,
        alight: u32,
    },
    /// Walked from `stop`, reached by a ride in the same round.
    Walk {
        stop: u32,
        secs: i32,
    },
}

/// One RAPTOR search: the fastest journey for each number of buses that improves on fewer.
fn search(day: &Day, from: Position, to: Position, depart: UnixSecs) -> Vec<Journey> {
    #[allow(clippy::cast_possible_truncation)] // a time within the service day
    let t0 = (depart - day.start).round() as i32;
    let n = day.stops.len();
    let access = day.stops_near(from, ACCESS_WALK_M);
    let egress: Vec<(u32, i32)> =
        day.stops_near(to, ACCESS_WALK_M).into_iter().map(|(s, m)| (s, walk_s(m))).collect();
    if access.is_empty() || egress.is_empty() {
        return Vec::new();
    }

    // arrival[k][s]: earliest arrival at s using at most k buses; how[k][s]: how, if improved in round k.
    let mut arrival = vec![vec![NEVER; n]; MAX_BUSES + 1];
    let mut how = vec![vec![Reached::Not; n]; MAX_BUSES + 1];
    let mut best = vec![NEVER; n];
    let mut marked = vec![false; n];
    for &(s, m) in &access {
        let secs = walk_s(m);
        let s = s as usize;
        arrival[0][s] = t0 + secs;
        best[s] = t0 + secs;
        how[0][s] = Reached::FromOrigin(secs);
        marked[s] = true;
    }
    let mut best_at_target = NEVER;
    let mut results: Vec<(usize, u32, i32)> = Vec::new(); // (round, last stop, arrival at destination)

    for k in 1..=MAX_BUSES {
        let (done, rest) = arrival.split_at_mut(k);
        let previous = &done[k - 1];
        let current = &mut rest[0];
        current.copy_from_slice(previous);

        // The patterns to scan, each from the earliest marked stop on it.
        let mut queue: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();
        for (s, m) in marked.iter_mut().enumerate() {
            if std::mem::take(m) {
                for &(p, at) in &day.stop_patterns[s] {
                    queue.entry(p).and_modify(|a| *a = (*a).min(at)).or_insert(at);
                }
            }
        }
        let mut rode_to: Vec<usize> = Vec::new();
        for (&p, &start) in &queue {
            let pattern = &day.patterns[p as usize];
            let mut boarded: Option<(usize, u32)> = None; // (trip, boarding position)
            for at in start as usize..pattern.stops.len() {
                let s = pattern.stops[at] as usize;
                if let Some((trip, board)) = boarded {
                    let arr = pattern.arrival(trip, at);
                    if arr < best[s].min(best_at_target) {
                        current[s] = arr;
                        best[s] = arr;
                        how[k][s] =
                            Reached::Ride { pattern: p, trip: index_u32(trip), board, alight: index_u32(at) };
                        if !marked[s] {
                            marked[s] = true;
                            rode_to.push(s);
                        }
                    }
                }
                // Catch this pattern here, or an earlier trip of it.
                if previous[s] == NEVER {
                    continue;
                }
                let ready = previous[s] + if k > 1 { CHANGE_BUFFER_S } else { 0 };
                let can_board = boarded.is_none_or(|(trip, _)| ready <= pattern.departure(trip, at));
                if can_board && at + 1 < pattern.stops.len() {
                    if let Some(trip) = pattern.first_trip_from(at, ready) {
                        if boarded.is_none_or(|(t, _)| pattern.departure(trip, at) < pattern.departure(t, at))
                        {
                            boarded = Some((trip, index_u32(at)));
                        }
                    }
                }
            }
        }
        // Short walks from where buses got to this round. A walk never replaces a stop a bus
        // reached this round, so walks never chain: a rider changes on foot once, not stop to stop.
        for &s in &rode_to {
            for &(q, secs) in &day.walks[s] {
                let q = q as usize;
                let arr = current[s] + secs;
                let rode_here = matches!(how[k][q], Reached::Ride { .. });
                if !rode_here && arr < best[q].min(best_at_target) {
                    current[q] = arr;
                    best[q] = arr;
                    how[k][q] = Reached::Walk { stop: index_u32(s), secs };
                    marked[q] = true;
                }
            }
        }
        let mut improved: Option<(u32, i32)> = None;
        for &(d, secs) in &egress {
            let reached = current[d as usize];
            if reached != NEVER && reached + secs < best_at_target {
                best_at_target = reached + secs;
                improved = Some((d, best_at_target));
            }
        }
        if let Some((d, at)) = improved {
            results.push((k, d, at));
        }
        if !marked.iter().any(|&m| m) {
            break;
        }
    }

    results.into_iter().filter_map(|(k, d, at)| rebuild(day, &arrival, &how, k, d, at, from, to)).collect()
}

/// Rebuilds the journey reaching stop `last` within `round` buses and walking on to `to`,
/// arriving at `arrive` (day seconds). Walks to the first stop leave just in time for the bus;
/// walks between buses start on getting off.
#[allow(clippy::too_many_arguments)]
fn rebuild(
    day: &Day,
    arrival: &[Vec<i32>],
    how: &[Vec<Reached>],
    round: usize,
    last: u32,
    arrive: i32,
    from: Position,
    to: Position,
) -> Option<Journey> {
    let at = |secs: i32| day.start + f64::from(secs);
    let pos = |s: u32| day.stop_at(s).position;
    let meters = |a: Position, b: Position| a.distance_m(b) * crate::day::DETOUR;

    let egress_start = arrival[round][last as usize];
    let mut legs = vec![Leg::Walk {
        from: pos(last),
        to,
        depart_at: at(egress_start),
        arrive_at: at(arrive),
        meters: meters(pos(last), to),
    }];
    // When the leg after the one being rebuilt sets off (legs are found last to first).
    let mut next_start = egress_start;
    let (mut s, mut k) = (last, round);
    loop {
        // The latest round, at or below k, that improved s says how s was reached.
        let (r, reached) =
            (0..=k).rev().map(|r| (r, how[r][s as usize])).find(|(_, h)| !matches!(h, Reached::Not))?;
        match reached {
            Reached::Not => return None,
            Reached::FromOrigin(secs) => {
                legs.push(Leg::Walk {
                    from,
                    to: pos(s),
                    depart_at: at(next_start - secs),
                    arrive_at: at(next_start),
                    meters: meters(from, pos(s)),
                });
                break;
            }
            Reached::Walk { stop, secs } => {
                let start = arrival[r][stop as usize];
                legs.push(Leg::Walk {
                    from: pos(stop),
                    to: pos(s),
                    depart_at: at(start),
                    arrive_at: at(start + secs),
                    meters: meters(pos(stop), pos(s)),
                });
                next_start = start;
                s = stop;
                k = r;
            }
            Reached::Ride { pattern, trip, board, alight } => {
                let p = &day.patterns[pattern as usize];
                let (trip, board, alight) = (trip as usize, board as usize, alight as usize);
                let route = day.route_at(p.route);
                let stops = (board..=alight)
                    .map(|i| {
                        let stop = day.stop_at(p.stops[i]);
                        let secs = if i == alight { p.arrival(trip, i) } else { p.departure(trip, i) };
                        Call {
                            stop: stop.id.clone(),
                            name: stop.name.clone(),
                            position: stop.position,
                            at: at(secs),
                        }
                    })
                    .collect();
                let (board_at, alight_at) =
                    (day.stop_at(p.stops[board]).position, day.stop_at(p.stops[alight]).position);
                let path = p
                    .shape
                    .and_then(|s| path_between(&day.shapes[s as usize], board_at, alight_at))
                    .unwrap_or_else(|| (board..=alight).map(|i| day.stop_at(p.stops[i]).position).collect());
                legs.push(Leg::Bus {
                    path: bustime::encode_polyline(&path),
                    route: route.id.clone(),
                    short_name: route.short_name.clone(),
                    color: route.color.clone(),
                    text_color: route.text_color.clone(),
                    headsign: p.trips[trip].headsign.clone(),
                    trip_id: p.trips[trip].id.clone(),
                    stops,
                    live: None,
                });
                next_start = p.departure(trip, board);
                s = p.stops[board];
                k = r.checked_sub(1)?;
            }
        }
    }
    legs.reverse();
    let legs = merge_walks(legs);
    let buses = legs.iter().filter(|l| matches!(l, Leg::Bus { .. })).count();
    let walk_m = legs.iter().map(|l| if let Leg::Walk { meters, .. } = l { *meters } else { 0.0 }).sum();
    let Leg::Walk { depart_at, .. } = legs[0] else { return None };
    Some(Journey {
        depart_at,
        arrive_at: at(arrive),
        changes: u32::try_from(buses.saturating_sub(1)).unwrap_or(0),
        walk_m,
        legs,
    })
}

/// A shape further than this from a stop isn't the stop's road.
const OFF_SHAPE_M: f64 = 80.0;

/// The stretch of `shape` from where it passes `from` to where it next passes `to`.
fn path_between(shape: &[Position], from: Position, to: Position) -> Option<Vec<Position>> {
    let nearest = |p: Position, start: usize| {
        (start..shape.len().saturating_sub(1))
            .map(|i| (i, p.distance_to_line_m(&shape[i..=i + 1])))
            .min_by(|a, b| a.1.total_cmp(&b.1))
    };
    let (a, a_off) = nearest(from, 0)?;
    let (b, b_off) = nearest(to, a)?;
    if a_off > OFF_SHAPE_M || b_off > OFF_SHAPE_M {
        return None;
    }
    let mut path = vec![from];
    path.extend_from_slice(&shape[a + 1..=b]);
    path.push(to);
    Some(path)
}

/// Joins walks that follow each other (a walk to a stop, then on from it) into one.
fn merge_walks(legs: Vec<Leg>) -> Vec<Leg> {
    let mut merged: Vec<Leg> = Vec::with_capacity(legs.len());
    for leg in legs {
        if let (
            Some(Leg::Walk { to, arrive_at, meters, .. }),
            Leg::Walk { to: next_to, arrive_at: next_arrive, meters: next_m, .. },
        ) = (merged.last_mut(), &leg)
        {
            *to = *next_to;
            *arrive_at = *next_arrive;
            *meters += next_m;
            continue;
        }
        merged.push(leg);
    }
    merged
}

fn index_u32(i: usize) -> u32 {
    u32::try_from(i).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::day::tests::tiny_day;

    const A: Position = Position { lat: 40.7000, lon: -73.8000 };
    const C: Position = Position { lat: 40.7000, lon: -73.7800 };
    const THIRD_AV: Position = Position { lat: 40.7200, lon: -73.7900 };

    fn buses(j: &Journey) -> Vec<(&str, &str)> {
        j.legs
            .iter()
            .filter_map(|l| match l {
                Leg::Bus { short_name, trip_id, .. } => Some((short_name.as_str(), trip_id.as_str())),
                Leg::Walk { .. } => None,
            })
            .collect()
    }

    #[test]
    fn takes_the_next_direct_bus() {
        let day = tiny_day();
        let journeys = plan(&day, A, C, day.start + 7.0 * 3600.0 + 55.0 * 60.0, 1);
        assert_eq!(buses(&journeys[0]), [("X1", "x-early")]);
        assert_eq!(journeys[0].changes, 0);
        // Leaves just in time for the 8:00 bus and gets off at 8:10.
        assert!((journeys[0].depart_at - (day.start + 8.0 * 3600.0)).abs() < 60.0);
        let Leg::Bus { stops, .. } = &journeys[0].legs[1] else { panic!("{:?}", journeys[0].legs) };
        assert_eq!(stops.last().unwrap().at, day.start + 8.0 * 3600.0 + 10.0 * 60.0);
    }

    #[test]
    fn changes_across_the_street_to_the_connecting_bus() {
        let day = tiny_day();
        let journeys = plan(&day, A, THIRD_AV, day.start + 7.0 * 3600.0 + 55.0 * 60.0, 1);
        let j = &journeys[0];
        // X1 reaches B St at 8:05, too late for Y2's 8:00, so the 8:12 one, across the street.
        assert_eq!(buses(j), [("X1", "x-early"), ("Y2", "y-2")]);
        assert_eq!(j.changes, 1);
        assert!(matches!(j.legs[2], Leg::Walk { meters, .. } if meters < 30.0), "{:?}", j.legs[2]);
        assert!((j.arrive_at - (day.start + 8.0 * 3600.0 + 28.0 * 60.0)).abs() < 60.0);
    }

    #[test]
    fn offers_later_departures_too() {
        let day = tiny_day();
        let journeys = plan(&day, A, C, day.start + 7.0 * 3600.0 + 55.0 * 60.0, 2);
        let first_buses: Vec<_> = journeys.iter().map(|j| buses(j)[0].1).collect();
        assert_eq!(first_buses, ["x-early", "x-late"]);
    }

    #[test]
    fn arriving_by_a_time_leaves_as_late_as_possible() {
        let day = tiny_day();
        // To be at C by 8:45, the 8:30 bus (arriving 8:40) is the latest that works; 8:00 is next.
        let journeys = plan_arriving_by(&day, A, C, day.start + 8.0 * 3600.0 + 45.0 * 60.0, 2);
        let first_buses: Vec<_> = journeys.iter().map(|j| buses(j)[0].1).collect();
        assert_eq!(first_buses, ["x-late", "x-early"]);
        assert!(journeys.iter().all(|j| j.arrive_at <= day.start + 8.0 * 3600.0 + 45.0 * 60.0));
        // Nothing gets there by 8:05.
        assert!(plan_arriving_by(&day, A, C, day.start + 8.0 * 3600.0 + 5.0 * 60.0, 2).is_empty());
    }

    #[test]
    fn a_ride_is_drawn_along_its_shape_or_its_stops() {
        let day = tiny_day();
        let journeys = plan(&day, A, C, day.start + 7.0 * 3600.0 + 55.0 * 60.0, 1);
        let Leg::Bus { path, stops, .. } = &journeys[0].legs[1] else { panic!() };
        // The tiny archive has no shapes.txt: stop to stop.
        assert_eq!(bustime::decode_polyline(path, 5).len(), stops.len());
    }

    #[test]
    fn catches_last_nights_late_bus_after_midnight() {
        let day = tiny_day();
        let journeys = plan(&day, A, C, day.start + 40.0 * 60.0, 1);
        assert_eq!(buses(&journeys[0]), [("X1", "x-night")]);
        assert!((journeys[0].arrive_at - (day.start + 3600.0)).abs() < 60.0, "arrives about 1:00");
    }

    /// Plans on MTA's real timetables. Run with
    /// `RYDER_GTFS=<folder of MTA's GTFS zips> cargo test -p timetable --release -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs MTA's GTFS archives"]
    fn plans_on_the_real_timetables() {
        let dir = std::path::PathBuf::from(std::env::var("RYDER_GTFS").expect("RYDER_GTFS"));
        let archives: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "zip"))
            .collect();
        let date = chrono::NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
        let started = std::time::Instant::now();
        let feed = crate::feed::read(&archives, date).unwrap();
        let read = started.elapsed();
        let day = Day::new(feed, date, crate::feed::service_day_start(date));
        println!(
            "read {read:?}, indexed {:?}: {} trips, {} patterns, {} stops",
            started.elapsed().saturating_sub(read),
            day.trip_count(),
            day.patterns.len(),
            day.stops.len()
        );
        let flushing = Position { lat: 40.7593, lon: -73.8303 };
        for (name, to) in [
            ("Little Neck", Position { lat: 40.7637, lon: -73.7270 }),
            ("Bay Ridge", Position { lat: 40.6340, lon: -74.0270 }),
            ("Fort Totten", Position { lat: 40.7900, lon: -73.7760 }),
        ] {
            let t = std::time::Instant::now();
            let journeys = plan(&day, flushing, to, day.start + 8.5 * 3600.0, 3);
            println!("\nFlushing -> {name}: {} options in {:?}", journeys.len(), t.elapsed());
            for j in &journeys {
                let legs: Vec<String> = j
                    .legs
                    .iter()
                    .map(|l| match l {
                        Leg::Walk { meters, .. } => format!("walk {meters:.0} m"),
                        Leg::Bus { short_name, stops, .. } => {
                            format!("{short_name} {} -> {}", stops[0].name, stops[stops.len() - 1].name)
                        }
                    })
                    .collect();
                println!(
                    "  leave {} arrive {} ({} min, {} changes): {}",
                    bustime::service_time::clock(j.depart_at),
                    bustime::service_time::clock(j.arrive_at),
                    ((j.arrive_at - j.depart_at) / 60.0).round(),
                    j.changes,
                    legs.join(" | ")
                );
            }
            assert!(!journeys.is_empty());
        }
    }
}
