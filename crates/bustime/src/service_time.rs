//! Time handling. Ryder works in Unix seconds ([`UnixSecs`]); New York local time is used only to
//! bucket history (day type, hour) and for display.

use chrono::{DateTime, Datelike, TimeZone, Timelike, Utc, Weekday};
use chrono_tz::{America::New_York, Tz};

/// Seconds since the Unix epoch. `f64` keeps the sub-second precision of interpolated events.
pub type UnixSecs = f64;

pub const MINUTE_S: f64 = 60.0;
pub const HOUR_S: f64 = 3600.0;
pub const DAY_S: f64 = 86_400.0;

/// Returns the time `hours` ago.
pub fn hours_ago(hours: f64) -> UnixSecs {
    now() - hours * HOUR_S
}

/// Returns the current time from the system clock, or 0 if the clock is before 1970.
pub fn now() -> UnixSecs {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// Converts epoch milliseconds, as `OneBusAway` reports them.
pub fn from_millis(ms: i64) -> UnixSecs {
    ms as f64 / 1000.0
}

/// Parses a SIRI timestamp such as `2026-12-15T08:37:36.236-05:00`; `None` if malformed.
pub fn parse_siri(s: &str) -> Option<UnixSecs> {
    DateTime::parse_from_rfc3339(s).ok().map(|d| from_millis(d.timestamp_millis()))
}

fn local(ts: UnixSecs) -> DateTime<Tz> {
    DateTime::<Utc>::from_timestamp(ts.floor() as i64, 0).unwrap_or_default().with_timezone(&New_York)
}

/// The New York day type, one dimension of the travel-time history buckets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DayType {
    Weekday,
    Saturday,
    Sunday,
}

/// Returns the New York day type and local hour of `ts`, with one time-zone conversion.
pub fn day_and_hour(ts: UnixSecs) -> (DayType, u32) {
    let local = local(ts);
    let day = match local.weekday() {
        Weekday::Sat => DayType::Saturday,
        Weekday::Sun => DayType::Sunday,
        _ => DayType::Weekday,
    };
    (day, local.hour())
}

/// Returns the start (local midnight) of the New York day containing `ts`.
pub fn local_midnight(ts: UnixSecs) -> UnixSecs {
    let midnight = local(ts).date_naive().and_time(chrono::NaiveTime::MIN);
    New_York.from_local_datetime(&midnight).earliest().map_or(ts, |d| d.timestamp() as f64)
}

/// Formats the New York date containing `ts`, e.g. `2026-12-15`.
pub fn local_date(ts: UnixSecs) -> String {
    local(ts).format("%Y-%m-%d").to_string()
}

/// Formats `ts` as a rider-facing New York clock time, e.g. `8:40 AM`.
pub fn clock(ts: UnixSecs) -> String {
    local(ts).format("%-I:%M %p").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_siri_time_and_buckets_in_new_york() {
        let t = parse_siri("2026-12-15T08:37:36.236-05:00").unwrap();
        assert!((t - 1_797_341_856.236).abs() < 1e-6);
        assert_eq!(day_and_hour(t), (DayType::Weekday, 8)); // Tuesday
        assert_eq!(clock(t), "8:37 AM");
        assert_eq!(local_date(t), "2026-12-15");
        assert_eq!(clock(local_midnight(t)), "12:00 AM");
        assert_eq!(local_date(local_midnight(t)), "2026-12-15");
    }
}
