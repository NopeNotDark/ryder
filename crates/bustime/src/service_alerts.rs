//! MTA's bus service alerts: detours, delays, skipped stops and schedule changes, as riders are told
//! them. The feed is GTFS-realtime in JSON, public and keyless, with MTA's `mercury` extensions
//! carrying each alert's kind and how early to show it.

use serde::{Deserialize, Serialize};

use crate::client::Error;
use crate::ids::{RouteId, StopId};
use crate::service_time::UnixSecs;

/// One announcement.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ServiceAlert {
    /// MTA's alert id, e.g. `lmm:alert:280626:26`.
    pub id: String,
    /// MTA's kind of alert, e.g. `Detour`, `Delays`, `Planned - Stops Skipped`.
    pub kind: String,
    /// The headline.
    pub header: String,
    /// The details; may be empty.
    pub description: String,
    /// When it applies; none means until withdrawn.
    pub active: Vec<ActivePeriod>,
    /// Shown this many seconds before each period starts.
    #[serde(skip)]
    pub shown_before_s: f64,
    /// Routes it concerns.
    pub routes: Vec<RouteId>,
    /// Stops it names, if any.
    pub stops: Vec<StopId>,
}

/// A stretch of time an alert applies to.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ActivePeriod {
    /// Start; none means already started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start: Option<UnixSecs>,
    /// End; none means until withdrawn.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<UnixSecs>,
}

impl ServiceAlert {
    /// Whether riders should see it at `now`: during a period, or within its lead time before one.
    pub fn shown_at(&self, now: UnixSecs) -> bool {
        self.active.is_empty()
            || self.active.iter().any(|p| {
                p.start.is_none_or(|s| s - self.shown_before_s <= now) && p.end.is_none_or(|e| now < e)
            })
    }

    /// Whether it concerns `route`.
    pub fn concerns(&self, route: &RouteId) -> bool {
        self.routes.contains(route)
    }
}

/// Decodes the alerts feed.
///
/// # Errors
///
/// Returns [`Error::Decode`] if the body isn't the feed's JSON.
pub fn parse_service_alerts(json: &str) -> Result<Vec<ServiceAlert>, Error> {
    let feed: Feed = serde_json::from_str(json)?;
    Ok(feed.entity.into_iter().filter_map(Entity::into_alert).collect())
}

#[derive(Deserialize)]
struct Feed {
    #[serde(default)]
    entity: Vec<Entity>,
}

#[derive(Deserialize)]
struct Entity {
    id: String,
    alert: Option<Alert>,
}

#[derive(Deserialize)]
struct Alert {
    #[serde(default)]
    active_period: Vec<Period>,
    #[serde(default)]
    informed_entity: Vec<Informed>,
    header_text: Option<Translated>,
    description_text: Option<Translated>,
    #[serde(rename = "transit_realtime.mercury_alert")]
    mercury: Option<Mercury>,
}

#[derive(Deserialize)]
struct Period {
    start: Option<UnixSecs>,
    end: Option<UnixSecs>,
}

#[derive(Deserialize)]
struct Informed {
    #[serde(rename = "agency_id")]
    agency: Option<String>,
    #[serde(rename = "route_id")]
    route: Option<String>,
    #[serde(rename = "stop_id")]
    stop: Option<String>,
}

#[derive(Deserialize)]
struct Translated {
    #[serde(default)]
    translation: Vec<Translation>,
}

#[derive(Deserialize)]
struct Translation {
    text: String,
    #[serde(default)]
    language: String,
}

impl Translated {
    /// The plain English text (the feed also carries `en-html`).
    fn english(&self) -> String {
        self.translation
            .iter()
            .find(|t| t.language == "en" || t.language.is_empty())
            .map(|t| t.text.trim().to_owned())
            .unwrap_or_default()
    }
}

#[derive(Deserialize)]
struct Mercury {
    #[serde(default)]
    alert_type: String,
    #[serde(default)]
    display_before_active: f64,
}

impl Entity {
    fn into_alert(self) -> Option<ServiceAlert> {
        let alert = self.alert?;
        let header = alert.header_text.as_ref().map(Translated::english).filter(|h| !h.is_empty())?;
        // Route ids join agency and route as Bus Time does: `MTABC` + `Q06` is `MTABC_Q06`.
        let mut routes: Vec<RouteId> = Vec::new();
        for i in &alert.informed_entity {
            if let (Some(agency), Some(route)) = (&i.agency, &i.route) {
                let id = RouteId::new(format!("{agency}_{route}"));
                if !routes.contains(&id) {
                    routes.push(id);
                }
            }
        }
        let stops =
            alert.informed_entity.iter().filter_map(|i| i.stop.as_deref()).map(StopId::from_siri).collect();
        let (kind, shown_before_s) =
            alert.mercury.map_or((String::new(), 0.0), |m| (m.alert_type, m.display_before_active));
        Some(ServiceAlert {
            id: self.id,
            kind,
            header,
            description: alert.description_text.as_ref().map(Translated::english).unwrap_or_default(),
            active: alert
                .active_period
                .into_iter()
                .map(|p| ActivePeriod { start: p.start, end: p.end })
                .collect(),
            shown_before_s,
            routes,
            stops,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FEED: &str = r#"{"header":{"gtfs_realtime_version":"2.0"},"entity":[
        {"id":"lmm:alert:1","alert":{
          "active_period":[{"start":1000,"end":2000}],
          "informed_entity":[{"agency_id":"MTA NYCT","route_id":"Q12"},{"agency_id":"MTABC","route_id":"Q06"},
                             {"agency_id":"MTA NYCT","route_id":"Q12","stop_id":"MTA_501234"}],
          "header_text":{"translation":[{"text":"Q12 buses are detoured","language":"en"},
                                        {"text":"<p>Q12 buses are detoured</p>","language":"en-html"}]},
          "description_text":{"translation":[{"text":"Buses use 39 Av.","language":"en"}]},
          "transit_realtime.mercury_alert":{"alert_type":"Detour","display_before_active":300}}},
        {"id":"no-header","alert":{"informed_entity":[{"agency_id":"MTABC","route_id":"Q28"}]}}]}"#;

    #[test]
    fn reads_an_alert_and_when_to_show_it() {
        let alerts = parse_service_alerts(FEED).unwrap();
        assert_eq!(alerts.len(), 1, "alerts without a headline are dropped");
        let a = &alerts[0];
        assert_eq!(
            (a.kind.as_str(), a.header.as_str(), a.description.as_str()),
            ("Detour", "Q12 buses are detoured", "Buses use 39 Av.")
        );
        assert_eq!(a.routes, [RouteId::new("MTA NYCT_Q12"), RouteId::new("MTABC_Q06")], "each route once");
        assert_eq!(a.stops, [StopId::new("501234")]);
        assert!(a.concerns(&RouteId::new("MTABC_Q06")));
        assert!(!a.shown_at(600.0) && a.shown_at(750.0), "shown 300 s before it starts");
        assert!(a.shown_at(1999.0) && !a.shown_at(2000.0));
    }
}
