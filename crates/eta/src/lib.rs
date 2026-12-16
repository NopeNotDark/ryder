//! Bus arrival prediction.
//!
//! 1. [`StopSequences`] learns each route pattern's stops in order from the reports themselves.
//! 2. [`Tracker`] turns 30-second reports into observed stop crossings and stop-to-stop times.
//! 3. [`TravelTimes`] keeps those times: history by day type and hour, plus live traffic.
//! 4. [`predict`] forecasts every upcoming stop of a vehicle.
//!
//! This crate does no I/O and never reads the clock: callers pass `now`. That keeps it
//! deterministic and lets backtests replay history through exactly the production code.

pub mod forecast;
pub mod params;
pub mod stop_crossings;
pub mod stop_sequence;
pub mod travel_times;

pub use forecast::{predict, Confidence, Forecast, Status};
pub use params::{Params, UnknownParam};
pub use stop_crossings::{Crossings, EventKind, StopEvent, Tracker, Traversal};
pub use stop_sequence::{SequencedStop, StopSequences};
pub use travel_times::{median, TravelTimes};
