//! Every tunable of the algorithm in one place, so backtests can sweep them.
//!
//! Each parameter is declared once in the `params!` table below; the struct, its production
//! defaults, the list of names and the by-name setter used by `ryder backtest --set` are all
//! generated from it, so they cannot drift apart.

use std::fmt;

use bustime::service_time::{UnixSecs, DAY_S, HOUR_S, MINUTE_S};

use crate::stop_sequence::SequencedStop;

/// Converts a `--set name=value` override (always a number on the command line) to a field type.
trait FromOverride {
    fn from_override(value: f64) -> Self;
}

impl FromOverride for f64 {
    fn from_override(value: f64) -> Self {
        value
    }
}

impl FromOverride for usize {
    fn from_override(value: f64) -> Self {
        value.max(0.0).round() as usize
    }
}

impl FromOverride for u32 {
    fn from_override(value: f64) -> Self {
        value.max(0.0).round() as u32
    }
}

impl FromOverride for bool {
    fn from_override(value: f64) -> Self {
        value > 0.5
    }
}

macro_rules! params {
    ($( $(#[doc = $doc:literal])+ $name:ident: $ty:ty = $default:expr, )+) => {
        /// Algorithm parameters. `Default` holds the values in production.
        #[derive(Debug, Clone, PartialEq)]
        pub struct Params {
            $( $(#[doc = $doc])+ pub $name: $ty, )+
        }

        impl Default for Params {
            fn default() -> Self {
                Self { $( $name: $default, )+ }
            }
        }

        impl Params {
            /// Names accepted by [`Params::set`].
            pub const NAMES: &'static [&'static str] = &[ $( stringify!($name), )+ ];

            /// Overrides one parameter by name, for backtest sweeps.
            ///
            /// Flags take `0` or `1`; counts are rounded and clamped at 0.
            ///
            /// # Errors
            ///
            /// Returns [`UnknownParam`] if `name` is not in [`Params::NAMES`].
            pub fn set(&mut self, name: &str, value: f64) -> Result<(), UnknownParam> {
                match name {
                    $( stringify!($name) => self.$name = FromOverride::from_override(value), )+
                    other => return Err(UnknownParam(other.to_owned())),
                }
                Ok(())
            }
        }
    };
}

params! {
    /// A bus counts as arrived when it is this close to the stop, meters.
    arrive_radius_m: f64 = 15.0,
    /// Arrival radius at a route's final stop, meters: buses finishing a trip park short of the
    /// terminal stop (median 22 m, 10% more than 59 m short, measured on six routes).
    terminal_arrive_radius_m: f64 = 75.0,
    /// A bus has left its origin terminal once it is this far past the first stop, meters.
    depart_offset_m: f64 = 30.0,
    /// Positions closer than this along a route are the same place, meters. The first learned
    /// stop is the trip's origin only within this distance of the route start; until a bus is
    /// seen there, the first stop Ryder knows may be mid-route.
    position_tolerance_m: f64 = 1.0,
    /// Reports further apart than this are too coarse to interpolate across, seconds.
    max_report_gap_s: f64 = 180.0,
    /// A bus jumping back farther than this along its route has been re-matched, not moved, meters.
    max_backward_jump_m: f64 = 50.0,
    /// Segment times from buses within this window count as live traffic, seconds.
    recent_window_s: f64 = 20.0 * MINUTE_S,
    /// History ignores the most recent hour so it never double counts the live signal, seconds.
    history_guard_s: f64 = HOUR_S,
    /// History counts samples within this many hours of the forecast hour (same day type).
    history_hour_window: u32 = 1,
    /// Days of learned travel times kept in memory and loaded at startup.
    learn_window_days: f64 = 56.0,
    /// Samples needed before a historical median is trusted.
    min_history_samples: usize = 3,
    /// Weight of each live sample, capped at `max_recent_weight`.
    recent_weight_per_sample: f64 = 0.35,
    /// Cap on the weight live traffic gets against history.
    max_recent_weight: f64 = 0.75,
    /// Last-resort speed when there's no history or schedule, m/s (~7 mph, a typical NYC local
    /// bus in rush hour).
    fallback_speed_mps: f64 = 3.1,
    /// Shortest plausible stop-to-stop time; shorter samples are noise, seconds.
    min_segment_s: f64 = 5.0,
    /// Longest plausible stop-to-stop time; longer samples are noise, seconds.
    max_segment_s: f64 = 1800.0,
    /// Terminal departures later or earlier than this are mis-matched trips, not lateness, seconds.
    max_departure_delay_s: f64 = HOUR_S,
    /// A report older than this means the bus has gone quiet, seconds. MTA's terms require
    /// telling riders when data lags more than a minute.
    stale_after_s: f64 = MINUTE_S,
    /// A quiet bus stays in route listings but leaves stop boards after this, seconds.
    stop_board_cutoff_s: f64 = 5.0 * MINUTE_S,
    /// A quiet bus is dropped altogether after this, seconds.
    forget_silent_bus_s: f64 = 10.0 * MINUTE_S,
    /// Samples needed per segment (minimum across the trip) for high confidence.
    high_confidence_samples: usize = 5,
    /// Without history, prefer MTA's own predictions (for a segment, or for the leg a bus is on)
    /// over the printed schedule.
    use_mta_prior: bool = true,
    /// For a moving bus, take MTA's prediction for this many upcoming stops (including the next
    /// one, where MTA knows exactly where the bus is) before chaining Ryder's own segment times.
    mta_lead_stops: usize = 5,
}

/// A parameter name [`Params::set`] doesn't know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownParam(pub String);

impl fmt::Display for UnknownParam {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown parameter {:?}; known: {}", self.0, Params::NAMES.join(", "))
    }
}

impl std::error::Error for UnknownParam {}

impl Params {
    /// Returns how close a bus must be to count as arrived at a stop; wider at the final stop.
    pub fn arrive_radius_m(&self, final_stop: bool) -> f64 {
        if final_stop {
            self.terminal_arrive_radius_m
        } else {
            self.arrive_radius_m
        }
    }

    /// Returns whether `stop` sits at the very start of its route.
    pub fn is_origin(&self, stop: &SequencedStop) -> bool {
        stop.along_m < self.position_tolerance_m
    }

    /// Returns the time of the oldest learned sample still worth keeping at `now`.
    pub fn learn_cutoff(&self, now: UnixSecs) -> UnixSecs {
        now - self.learn_window_days * DAY_S
    }

    /// Returns whether a stop-to-stop time is plausible enough to learn from.
    pub fn plausible_segment(&self, secs: f64) -> bool {
        (self.min_segment_s..=self.max_segment_s).contains(&secs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_listed_name_can_be_set() {
        let mut params = Params::default();
        for name in Params::NAMES {
            params.set(name, 7.0).unwrap();
        }
        assert!((params.max_recent_weight - 7.0).abs() < f64::EPSILON);
        assert_eq!(params.min_history_samples, 7);
        assert_eq!(params.history_hour_window, 7);
        assert!(params.use_mta_prior);
        assert_eq!(params.set("nope", 1.0), Err(UnknownParam("nope".into())));
    }
}
