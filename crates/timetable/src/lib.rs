//! MTA's bus schedules and journey planning over them.
//!
//! [`feed::read`] takes MTA's GTFS archives (one per borough, plus MTA Bus Co) and keeps the trips
//! one service day needs; [`Day`] indexes them; [`journeys::plan`] finds the best ways between two
//! places, fewest changes winning unless more buses get there clearly sooner; [`Day::departures`]
//! lists a stop's scheduled service. No I/O beyond reading the archives, and no clock: callers say
//! which day and time.

pub mod day;
pub mod feed;
pub mod journeys;

pub use day::{Day, Departure, RunTrip, Stop};
pub use journeys::{plan, plan_arriving_by, Call, Journey, Leg, LiveBus};
