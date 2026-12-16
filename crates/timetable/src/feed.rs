//! Reading MTA's GTFS archives (one per borough, plus MTA Bus Co) into the trips one service day
//! needs: that day's, the previous day's still running after midnight, and the next day's first
//! hours. Times are seconds from the day's start ([`service_day_start`]), so a trip that ran at
//! 25:10 yesterday reads as 1:10 today.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::Path;

use anyhow::{bail, Context as _};
use bustime::ids::{RouteId, StopId};
use bustime::service_time::UnixSecs;
use bustime::Position;
use chrono::{Datelike, NaiveDate, TimeZone};
use chrono_tz::America::New_York;

/// Seconds in a day.
pub(crate) const DAY_S: i32 = 86_400;
/// How far into the next day its trips are kept: late planning can run past midnight.
const NEXT_DAY_KEPT_S: i32 = 4 * 3600;

/// When `date`'s service day starts, Unix seconds. GTFS measures times from noon minus 12 hours,
/// which is midnight except on the two days the clocks change.
pub fn service_day_start(date: NaiveDate) -> UnixSecs {
    let noon = date.and_hms_opt(12, 0, 0).unwrap_or_default();
    let noon = New_York.from_local_datetime(&noon).earliest().map_or(0, |t| t.timestamp());
    #[allow(clippy::cast_precision_loss)] // Unix seconds are far below 2^52
    let start = (noon - 12 * 3600) as f64;
    start
}

/// The trips around one service day, as read.
#[derive(Debug, Default)]
pub struct Feed {
    pub stops: Vec<FeedStop>,
    pub routes: Vec<FeedRoute>,
    pub trips: Vec<FeedTrip>,
    /// The paths trips follow, point by point.
    pub shapes: Vec<Vec<Position>>,
}

#[derive(Debug, Clone)]
pub struct FeedStop {
    pub id: StopId,
    pub name: String,
    pub position: Position,
}

#[derive(Debug, Clone)]
pub struct FeedRoute {
    /// As Bus Time names it, e.g. `MTA NYCT_Q12`.
    pub id: RouteId,
    pub short_name: String,
    /// `RRGGBB`.
    pub color: String,
    pub text_color: String,
}

/// One run of a trip on one day.
#[derive(Debug, Clone)]
pub struct FeedTrip {
    /// GTFS trip id, e.g. `CS_D6-Weekday-SDon-136600_Q12_24`.
    pub id: String,
    /// Index into [`Feed::routes`].
    pub route: u32,
    pub headsign: String,
    /// GTFS direction, `0` or `1`; matches a route map's direction `id`.
    pub direction: String,
    /// Index into [`Feed::stops`], arrival and departure in seconds from the day's start; in order.
    pub calls: Vec<(u32, i32, i32)>,
    /// Index into [`Feed::shapes`]: the path it follows, if the archive gives one.
    pub shape: Option<u32>,
    /// GTFS block id: the trips one bus runs back to back in a day.
    pub block: Option<String>,
    /// Days from the service day this run belongs to: -1 for last night's runs still going after
    /// midnight, 1 for tomorrow's first, otherwise 0.
    pub day_offset: i32,
}

/// Reads every archive in `archives` for service day `date`.
///
/// # Errors
///
/// Returns an error if an archive can't be opened or a required file is missing or malformed.
pub fn read(archives: &[impl AsRef<Path>], date: NaiveDate) -> anyhow::Result<Feed> {
    let mut feed = Feed::default();
    let mut stop_index: HashMap<StopId, u32> = HashMap::new();
    let mut route_index: HashMap<RouteId, u32> = HashMap::new();
    for path in archives {
        let path = path.as_ref();
        read_archive(path, date, &mut feed, &mut stop_index, &mut route_index)
            .with_context(|| format!("reading {}", path.display()))?;
    }
    Ok(feed)
}

fn read_archive(
    path: &Path,
    date: NaiveDate,
    feed: &mut Feed,
    stop_index: &mut HashMap<StopId, u32>,
    route_index: &mut HashMap<RouteId, u32>,
) -> anyhow::Result<()> {
    let mut zip = zip::ZipArchive::new(File::open(path)?)?;
    let mut text = |name: &str| -> anyhow::Result<Vec<u8>> {
        let mut file = zip.by_name(name).with_context(|| format!("no {name}"))?;
        let mut bytes = Vec::with_capacity(usize::try_from(file.size()).unwrap_or(0));
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    // Which services run on the day before, the day, and the day after.
    let days = [(-DAY_S, date.pred_opt()), (0, Some(date)), (DAY_S, date.succ_opt())];
    let services =
        active_services(&text("calendar.txt")?, &text("calendar_dates.txt").unwrap_or_default(), &days)?;
    read_stops(&text("stops.txt")?, feed, stop_index)?;
    let routes = read_routes(&text("routes.txt")?, feed, route_index)?;
    let mut trips = read_trips(&text("trips.txt")?, &services, &routes)?;
    read_stop_times(&text("stop_times.txt")?, &mut trips, stop_index)?;
    let wanted: HashSet<&str> = trips.values().filter_map(|t| t.shape.as_deref()).collect();
    let shapes = read_shapes(&text("shapes.txt").unwrap_or_default(), &wanted, feed)?;
    add_runs(trips, &shapes, feed)
}

/// A trip that runs on one of the days, as read before its runs are laid out.
struct Planned {
    route: u32,
    headsign: String,
    direction: String,
    /// The day offsets it runs on.
    offsets: Vec<i32>,
    /// Sequence, stop, arrival, departure.
    calls: Vec<(u32, u32, i32, i32)>,
    /// The archive's id for its shape.
    shape: Option<String>,
    block: Option<String>,
}

fn read_stops(bytes: &[u8], feed: &mut Feed, stop_index: &mut HashMap<StopId, u32>) -> anyhow::Result<()> {
    for row in Table::new(bytes)?.rows(&["stop_id", "stop_name", "stop_lat", "stop_lon"])? {
        let [id, name, lat, lon] = row?;
        let id = StopId::new(id.trim());
        if stop_index.contains_key(&id) {
            continue; // stops shared between archives
        }
        let position = Position { lat: lat.trim().parse()?, lon: lon.trim().parse()? };
        stop_index.insert(id.clone(), u32::try_from(feed.stops.len())?);
        feed.stops.push(FeedStop { id, name: name.trim().to_owned(), position });
    }
    Ok(())
}

/// Adds the archive's routes; returns its route ids' indexes into [`Feed::routes`].
fn read_routes(
    bytes: &[u8],
    feed: &mut Feed,
    route_index: &mut HashMap<RouteId, u32>,
) -> anyhow::Result<HashMap<String, u32>> {
    let mut here = HashMap::new();
    for row in Table::new(bytes)?.rows(&[
        "route_id",
        "agency_id",
        "route_short_name",
        "route_color",
        "route_text_color",
    ])? {
        let [gtfs_id, agency, short_name, color, text_color] = row?;
        let id = RouteId::new(format!("{agency}_{gtfs_id}"));
        let index = *route_index.entry(id.clone()).or_insert_with(|| {
            feed.routes.push(FeedRoute { id, short_name, color, text_color });
            u32::try_from(feed.routes.len() - 1).unwrap_or(u32::MAX)
        });
        here.insert(gtfs_id, index);
    }
    Ok(here)
}

fn read_trips(
    bytes: &[u8],
    services: &HashMap<String, Vec<i32>>,
    routes: &HashMap<String, u32>,
) -> anyhow::Result<HashMap<Box<[u8]>, Planned>> {
    let mut trips = HashMap::new();
    for row in Table::new(bytes)?.rows(&[
        "trip_id",
        "route_id",
        "service_id",
        "trip_headsign",
        "shape_id",
        "direction_id",
        "block_id",
    ])? {
        let [trip, route, service, headsign, shape, direction, block] = row?;
        let (Some(offsets), Some(&route)) = (services.get(&service), routes.get(&route)) else { continue };
        trips.insert(
            trip.into_bytes().into_boxed_slice(),
            Planned {
                route,
                headsign,
                direction,
                offsets: offsets.clone(),
                calls: Vec::new(),
                shape: (!shape.is_empty()).then_some(shape),
                block: (!block.is_empty()).then_some(block),
            },
        );
    }
    Ok(trips)
}

/// Reads `stop_times.txt`, most of an archive, as bytes: no string per row.
fn read_stop_times(
    bytes: &[u8],
    trips: &mut HashMap<Box<[u8]>, Planned>,
    stop_index: &HashMap<StopId, u32>,
) -> anyhow::Result<()> {
    let mut reader = csv::ReaderBuilder::new().from_reader(bytes);
    let header = reader.byte_headers()?.clone();
    let col = |name: &str| {
        header
            .iter()
            .position(|h| h == name.as_bytes())
            .with_context(|| format!("stop_times.txt has no {name}"))
    };
    let (c_trip, c_arr, c_dep, c_stop, c_seq) = (
        col("trip_id")?,
        col("arrival_time")?,
        col("departure_time")?,
        col("stop_id")?,
        col("stop_sequence")?,
    );
    let mut record = csv::ByteRecord::new();
    while reader.read_byte_record(&mut record)? {
        let Some(trip) = trips.get_mut(&record[c_trip]) else { continue };
        let stop = std::str::from_utf8(&record[c_stop])?.trim();
        let Some(&stop) = stop_index.get(stop) else { continue };
        let (Some(arr), Some(dep)) = (gtfs_time(&record[c_arr]), gtfs_time(&record[c_dep])) else { continue };
        let seq = std::str::from_utf8(&record[c_seq])?.trim().parse()?;
        trip.calls.push((seq, stop, arr, dep));
    }
    Ok(())
}

/// Lays each trip out on the days it runs, keeping the runs that overlap the day: yesterday's
/// still going after midnight, and tomorrow's first hours.
fn add_runs(
    trips: HashMap<Box<[u8]>, Planned>,
    shapes: &HashMap<String, u32>,
    feed: &mut Feed,
) -> anyhow::Result<()> {
    for (id, mut trip) in trips {
        if trip.calls.len() < 2 {
            continue;
        }
        trip.calls.sort_unstable_by_key(|c| c.0);
        let id = String::from_utf8(id.into_vec())?;
        for &offset in &trip.offsets {
            let first = trip.calls[0].3 + offset;
            let last = trip.calls[trip.calls.len() - 1].2 + offset;
            if last < 0 || first >= DAY_S + NEXT_DAY_KEPT_S {
                continue;
            }
            feed.trips.push(FeedTrip {
                id: id.clone(),
                route: trip.route,
                headsign: trip.headsign.clone(),
                direction: trip.direction.clone(),
                calls: trip
                    .calls
                    .iter()
                    .map(|&(_, stop, arr, dep)| (stop, arr + offset, dep + offset))
                    .collect(),
                shape: trip.shape.as_ref().and_then(|s| shapes.get(s)).copied(),
                block: trip.block.clone(),
                day_offset: offset / DAY_S,
            });
        }
    }
    Ok(())
}

/// Reads the shapes in `wanted` into [`Feed::shapes`]; returns their indexes by the archive's ids.
/// Shape ids are only unique within an archive, so each archive's are looked up on their own.
fn read_shapes(
    bytes: &[u8],
    wanted: &HashSet<&str>,
    feed: &mut Feed,
) -> anyhow::Result<HashMap<String, u32>> {
    if bytes.is_empty() {
        return Ok(HashMap::new());
    }
    let mut points: HashMap<String, Vec<(u32, Position)>> = HashMap::new();
    let mut reader = csv::ReaderBuilder::new().from_reader(bytes);
    let header = reader.byte_headers()?.clone();
    let col = |name: &str| {
        header.iter().position(|h| h == name.as_bytes()).with_context(|| format!("shapes.txt has no {name}"))
    };
    let (c_id, c_lat, c_lon, c_seq) =
        (col("shape_id")?, col("shape_pt_lat")?, col("shape_pt_lon")?, col("shape_pt_sequence")?);
    let mut record = csv::ByteRecord::new();
    while reader.read_byte_record(&mut record)? {
        let id = std::str::from_utf8(&record[c_id])?.trim();
        if !wanted.contains(id) {
            continue;
        }
        let field = |c: usize| -> anyhow::Result<&str> { Ok(std::str::from_utf8(&record[c])?.trim()) };
        let p = Position { lat: field(c_lat)?.parse()?, lon: field(c_lon)?.parse()? };
        points.entry(id.to_owned()).or_default().push((field(c_seq)?.parse()?, p));
    }
    let mut indexes = HashMap::new();
    for (id, mut shape) in points {
        shape.sort_unstable_by_key(|(seq, _)| *seq);
        indexes.insert(id, u32::try_from(feed.shapes.len())?);
        feed.shapes.push(shape.into_iter().map(|(_, p)| p).collect());
    }
    Ok(indexes)
}

/// Service ids running on each of `days` (offset, date), with the offsets they run on.
fn active_services(
    calendar: &[u8],
    exceptions: &[u8],
    days: &[(i32, Option<NaiveDate>)],
) -> anyhow::Result<HashMap<String, Vec<i32>>> {
    let mut running: HashMap<(i32, String), bool> = HashMap::new();
    let columns = [
        "service_id",
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
        "sunday",
        "start_date",
        "end_date",
    ];
    for row in Table::new(calendar)?.rows(&columns)? {
        let [service, mon, tue, wed, thu, fri, sat, sun, start, end] = row?;
        let (start, end) = (gtfs_date(&start)?, gtfs_date(&end)?);
        for &(offset, date) in days {
            let Some(date) = date else { continue };
            let weekday =
                [&mon, &tue, &wed, &thu, &fri, &sat, &sun][date.weekday().num_days_from_monday() as usize];
            if weekday == "1" && (start..=end).contains(&date) {
                running.insert((offset, service.clone()), true);
            }
        }
    }
    if !exceptions.is_empty() {
        for row in Table::new(exceptions)?.rows(&["service_id", "date", "exception_type"])? {
            let [service, date, kind] = row?;
            let date = gtfs_date(&date)?;
            for &(offset, day) in days {
                if day == Some(date) {
                    // 1 adds service on that date, 2 removes it.
                    running.insert((offset, service.clone()), kind == "1");
                }
            }
        }
    }
    let mut services: HashMap<String, Vec<i32>> = HashMap::new();
    for ((offset, service), on) in running {
        if on {
            services.entry(service).or_default().push(offset);
        }
    }
    Ok(services)
}

/// `HH:MM:SS` (hours may pass 24) as seconds.
fn gtfs_time(field: &[u8]) -> Option<i32> {
    let mut parts = std::str::from_utf8(field).ok()?.trim().split(':').map(str::parse::<i32>);
    let (Some(Ok(h)), Some(Ok(m)), Some(Ok(s)), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    Some(h * 3600 + m * 60 + s)
}

fn gtfs_date(field: &str) -> anyhow::Result<NaiveDate> {
    NaiveDate::parse_from_str(field.trim(), "%Y%m%d").with_context(|| format!("bad GTFS date {field:?}"))
}

/// A small CSV file read whole, for picking columns by name.
struct Table<'a> {
    reader: csv::Reader<&'a [u8]>,
}

impl<'a> Table<'a> {
    fn new(bytes: &'a [u8]) -> anyhow::Result<Self> {
        if bytes.is_empty() {
            bail!("empty file");
        }
        Ok(Self { reader: csv::ReaderBuilder::new().flexible(true).from_reader(bytes) })
    }

    /// The rows' values in the `N` columns named, as text; a missing optional column reads as "".
    fn rows<const N: usize>(
        mut self,
        names: &[&str; N],
    ) -> anyhow::Result<impl Iterator<Item = anyhow::Result<[String; N]>> + 'a> {
        let header = self.reader.headers()?.clone();
        let columns = names.map(|n| header.iter().position(|h| h.trim_start_matches('\u{feff}') == n));
        let missing: HashSet<_> =
            names.iter().zip(&columns).filter(|(_, c)| c.is_none()).map(|(n, _)| *n).collect();
        if missing.contains("trip_id")
            || missing.contains("stop_id")
            || missing.contains("service_id")
            || missing.contains("route_id")
        {
            bail!("missing columns {missing:?}");
        }
        Ok(self.reader.into_records().map(move |record| {
            let record = record?;
            Ok(columns.map(|c| c.and_then(|c| record.get(c)).unwrap_or_default().to_owned()))
        }))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::Write as _;

    use super::*;

    /// Writes a tiny GTFS archive and returns its path: two routes crossing at stop B, a weekday
    /// service, one trip that runs past midnight, and one bus that runs both routes.
    pub(crate) fn tiny_archive(dir: &Path) -> std::path::PathBuf {
        let path = dir.join("tiny.zip");
        let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
        let files = [
            ("calendar.txt", "service_id,monday,tuesday,wednesday,thursday,friday,saturday,sunday,start_date,end_date\nWK,1,1,1,1,1,0,0,20260101,20271231\n"),
            ("calendar_dates.txt", "service_id,date,exception_type\nWK,20261225,2\n"),
            ("routes.txt", "route_id,agency_id,route_short_name,route_long_name,route_type,route_color,route_text_color\nX1,MTA NYCT,X1,,3,EE352E,FFFFFF\nY2,MTA NYCT,Y2,,3,006CB7,FFFFFF\n"),
            ("stops.txt", "stop_id,stop_name,stop_lat,stop_lon\n1,A ST/1 AV,40.7000,-73.8000\n2,B ST/1 AV,40.7000,-73.7900\n3,C ST/1 AV,40.7000,-73.7800\n4,B ST/2 AV,40.7100,-73.7900\n5,B ST/3 AV,40.7200,-73.7900\n6,B ST/1 AV,40.7001,-73.7901\n"),
            // Bus b1 runs x-early, then crosses to Y2 for y-2; y-1 has no block.
            ("trips.txt", "route_id,service_id,trip_id,trip_headsign,direction_id,block_id\nX1,WK,x-early,C ST,0,b1\nX1,WK,x-late,C ST,0,b2\nX1,WK,x-night,C ST,0,b3\nY2,WK,y-1,3 AV,0,\nY2,WK,y-2,3 AV,0,b1\n"),
            ("stop_times.txt", "trip_id,arrival_time,departure_time,stop_id,stop_sequence\n\
                x-early,08:00:00,08:00:00,1,1\nx-early,08:05:00,08:05:00,2,2\nx-early,08:10:00,08:10:00,3,3\n\
                x-late,08:30:00,08:30:00,1,1\nx-late,08:35:00,08:35:00,2,2\nx-late,08:40:00,08:40:00,3,3\n\
                x-night,24:50:00,24:50:00,1,1\nx-night,24:55:00,24:55:00,2,2\nx-night,25:00:00,25:00:00,3,3\n\
                y-1,08:00:00,08:00:00,6,1\ny-1,08:08:00,08:08:00,4,2\ny-1,08:16:00,08:16:00,5,3\n\
                y-2,08:12:00,08:12:00,6,1\ny-2,08:20:00,08:20:00,4,2\ny-2,08:28:00,08:28:00,5,3\n"),
        ];
        for (name, body) in files {
            zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(body.replace("                ", "").as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        path
    }

    /// A new folder for each call: tests run in parallel, and sharing one would let a test read an
    /// archive another is still writing.
    pub(crate) fn temp_dir(name: &str) -> std::path::PathBuf {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("ryder-timetable-{name}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn reads_a_days_trips_with_last_nights_late_runs() {
        let archive = tiny_archive(&temp_dir("feed"));
        // A Tuesday: Monday night's x-night (24:50) reads as 00:50 today, today's as 24:50.
        let feed = read(&[&archive], NaiveDate::from_ymd_opt(2026, 12, 15).unwrap()).unwrap();
        assert_eq!(feed.stops.len(), 6);
        assert_eq!(feed.routes[0].id, RouteId::new("MTA NYCT_X1"));
        let night: Vec<i32> = feed.trips.iter().filter(|t| t.id == "x-night").map(|t| t.calls[0].2).collect();
        assert_eq!(night.len(), 2, "{night:?}");
        assert!(night.contains(&(50 * 60)) && night.contains(&(24 * 3600 + 50 * 60)));
        // Christmas is removed by calendar_dates: only the 24th's late run remains.
        let christmas = read(&[&archive], NaiveDate::from_ymd_opt(2026, 12, 25).unwrap()).unwrap();
        assert!(christmas.trips.iter().all(|t| t.id == "x-night" && t.calls[0].2 == 50 * 60));
    }

    #[test]
    fn parses_times_past_midnight() {
        assert_eq!(gtfs_time(b"25:10:05"), Some(25 * 3600 + 10 * 60 + 5));
        assert_eq!(gtfs_time(b" 08:00:00"), Some(8 * 3600));
        assert_eq!(gtfs_time(b""), None);
    }
}
