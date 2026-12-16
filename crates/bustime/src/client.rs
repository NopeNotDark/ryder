//! Async HTTP client for MTA Bus Time: SIRI `VehicleMonitoring`, and `OneBusAway`'s
//! `vehicles-for-agency`, `routes-for-agency` and `stops-for-route`; plus MTA's keyless bus
//! service alerts feed.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;

use crate::fleet_status::parse_fleet_status;
use crate::ids::RouteId;
use crate::report::VehicleReport;
use crate::routes::{parse_route_map, parse_routes, RouteInfo, RouteMap};
use crate::service_alerts::{parse_service_alerts, ServiceAlert};
use crate::siri::parse_vehicle_monitoring;

const DEFAULT_BASE_URL: &str = "https://bustime.mta.info/api";
/// MTA's bus service alerts, GTFS-realtime as JSON. Public: no key, and not Bus Time's quota.
const SERVICE_ALERTS_URL: &str =
    "https://api-endpoint.mta.info/Dataservice/mtagtfsfeeds/camsys%2Fbus-alerts.json";
const USER_AGENT: &str = concat!("project-ryder/", env!("CARGO_PKG_VERSION"));

/// A Bus Time API key. Never printed: `Debug` is redacted and request errors drop the URL.
#[derive(Clone)]
pub struct ApiKey(String);

impl ApiKey {
    pub fn new(key: impl Into<String>) -> Self {
        Self(key.into())
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiKey(<redacted>)")
    }
}

/// An error from fetching or decoding a Bus Time response.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Network or HTTP-layer failure. The URL (which carries the key) is stripped.
    #[error("Bus Time request failed: {0}")]
    Request(#[source] reqwest::Error),
    /// A non-success HTTP status without a Bus Time explanation; `body` is cut to 300 characters.
    #[error("Bus Time returned HTTP {status}: {body}")]
    Status { status: reqwest::StatusCode, body: String },
    /// Bus Time's own error message, e.g. for a missing or invalid key.
    #[error("Bus Time rejected the request: {0}")]
    Api(String),
    #[error("unexpected Bus Time response: {0}")]
    Decode(#[from] serde_json::Error),
}

impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        Error::Request(e.without_url())
    }
}

/// A Bus Time API client.
///
/// Clones share one connection pool and one request lane: MTA asks for requests one after
/// another, never in parallel, so a call on one clone waits for a call on another to finish.
#[derive(Debug, Clone)]
pub struct Client {
    http: reqwest::Client,
    key: ApiKey,
    base_url: String,
    lane: Arc<Mutex<()>>,
}

impl Client {
    /// Creates a client with a 60 s request timeout.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Request`] if the HTTP client cannot be built (e.g. TLS fails to initialize).
    pub fn new(key: ApiKey) -> Result<Self, Error> {
        let http =
            reqwest::Client::builder().user_agent(USER_AGENT).timeout(Duration::from_secs(60)).build()?;
        Ok(Self { http, key, base_url: DEFAULT_BASE_URL.to_owned(), lane: Arc::default() })
    }

    /// Fetches all vehicles currently on `route`, with their upcoming stops.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Request`] if the request fails, [`Error::Api`] or [`Error::Status`] if Bus
    /// Time rejects it, and [`Error::Decode`] if the body is not SIRI `VehicleMonitoring` JSON.
    pub async fn vehicles(&self, route: &RouteId) -> Result<Vec<VehicleReport>, Error> {
        let query = [("LineRef", route.as_str()), ("VehicleMonitoringDetailLevel", "calls")];
        self.get("siri/vehicle-monitoring.json", &query, parse_vehicle_monitoring).await
    }

    /// Fetches every bus `agency` (e.g. `MTA NYCT`) has out, including ones SIRI omits.
    ///
    /// Returns the raw `vehicles-for-agency` body. It is several MB: poll it sparingly and decode it
    /// off the async runtime with [`parse_fleet_status`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::Request`] if the request fails, and [`Error::Api`] or [`Error::Status`] if
    /// Bus Time rejects it. The body itself is not checked.
    pub async fn fleet_status_json(&self, agency: &str) -> Result<String, Error> {
        self.get_text(&format!("where/vehicles-for-agency/{agency}.json"), &[]).await
    }

    /// Fetches every route `agency` runs, with its rider-facing name and colors.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Request`] if the request fails, [`Error::Api`] or [`Error::Status`] if Bus
    /// Time rejects it, and [`Error::Decode`] if the body is not `routes-for-agency` JSON.
    pub async fn routes(&self, agency: &str) -> Result<Vec<RouteInfo>, Error> {
        self.get(&format!("where/routes-for-agency/{agency}.json"), &[], parse_routes).await
    }

    /// Fetches `route`'s stops and shape in each direction.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Request`] if the request fails, [`Error::Api`] or [`Error::Status`] if Bus
    /// Time rejects it, and [`Error::Decode`] if the body is not `stops-for-route` JSON.
    pub async fn route_map(&self, route: &RouteId) -> Result<RouteMap, Error> {
        let path = format!("where/stops-for-route/{}.json", route.as_str());
        self.get(&path, &[("includePolylines", "true"), ("version", "2")], parse_route_map).await
    }

    /// Fetches every current and upcoming bus service alert.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Request`] or [`Error::Status`] if the request fails, and [`Error::Decode`] if
    /// the body is not the alerts feed.
    pub async fn service_alerts(&self) -> Result<Vec<ServiceAlert>, Error> {
        let resp = self.http.get(SERVICE_ALERTS_URL).send().await?;
        let status = resp.status();
        let body = resp.text().await?;
        if !status.is_success() {
            return Err(Error::Status { status, body: body.chars().take(300).collect() });
        }
        parse_service_alerts(&body)
    }

    async fn get<T>(
        &self,
        path: &str,
        query: &[(&str, &str)],
        parse: fn(&str) -> Result<T, Error>,
    ) -> Result<T, Error> {
        parse(&self.get_text(path, query).await?)
    }

    /// Returns the body of a successful request.
    ///
    /// A rejection is reported with Bus Time's own message when it sends one: it explains bad keys
    /// inside its usual JSON envelopes.
    async fn get_text(&self, path: &str, query: &[(&str, &str)]) -> Result<String, Error> {
        let _turn = self.lane.lock().await;
        let resp = self
            .http
            .get(format!("{}/{path}", self.base_url))
            .query(&[("key", self.key.0.as_str())])
            .query(query)
            .send()
            .await?;
        let status = resp.status();
        let body = resp.text().await?;
        if status.is_success() {
            return Ok(body);
        }
        let explained = parse_vehicle_monitoring(&body).err().or_else(|| parse_fleet_status(&body).err());
        Err(match explained {
            Some(Error::Api(message)) => Error::Api(message),
            _ => Error::Status { status, body: body.chars().take(300).collect() },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::ApiKey;

    #[test]
    fn api_key_never_prints() {
        assert_eq!(format!("{:?}", ApiKey::new("secret-value")), "ApiKey(<redacted>)");
    }
}
