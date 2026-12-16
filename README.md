# Ryder

Rust crates for NYC buses: live positions from MTA Bus Time, arrival prediction, and trip planning
over MTA's timetables

| Crate       | Does                                                                                   |
|-------------|----------------------------------------------------------------------------------------|
| `bustime`   | Bus Time client: a route's live buses, every bus an agency has out, service alerts     |
| `eta`       | arrival prediction: learns each route's stops and travel times from reports, forecasts every upcoming stop; no I/O, no clock |
| `timetable` | MTA's GTFS timetables for a service day, stops' departures, journey planning (fewest changes, leave at or arrive by) |
| `history`   | SQLite record of reports, observed arrivals and forecasts, accuracy scoring, replay for backtests |

## Use

Add the crates you need from git:

```toml
[dependencies]
bustime = { git = "https://github.com/NopeNotDark/ryder" }
timetable = { git = "https://github.com/NopeNotDark/ryder" }
```

Live buses need a [Bus Time key](https://register.developer.obanyc.com):

```rust
let client = bustime::Client::new(bustime::ApiKey::new(std::env::var("MTA_BUSTIME_KEY")?))?;
for bus in client.vehicles(&"MTA NYCT_Q12".into()).await? {
    println!("{} to {} at {:?}", bus.vehicle, bus.destination, bus.position);
}
```

Trip planning reads MTA's GTFS archives (`gtfs_b`, `gtfs_bx`, `gtfs_m`, `gtfs_q`, `gtfs_si`,
`gtfs_busco` zips from `https://rrgtfsfeeds.s3.amazonaws.com/`):

```rust
let date = chrono::NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
let feed = timetable::feed::read(&archives, date)?;
let day = timetable::Day::new(feed, date, timetable::feed::service_day_start(date));
let journeys = timetable::plan(&day, from, to, depart_at, 3);
```

MTA asks for Bus Time requests one at a time, no more than about one every 30 seconds per route;
clones of a `Client` share one lane, so they never overlap

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.
Ryder is not affiliated with or endorsed by the MTA. Bus data comes from MTA Bus Time under the MTA's terms of use.
