//! Strongly typed identifiers, so a stop can never be passed where a vehicle is expected.

use std::fmt;

use serde::{Deserialize, Serialize};

macro_rules! id_type {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub fn new(id: impl Into<String>) -> Self {
                Self(id.into())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl std::borrow::Borrow<str> for $name {
            fn borrow(&self) -> &str {
                &self.0
            }
        }

        impl From<&str> for $name {
            fn from(id: &str) -> Self {
                Self::new(id)
            }
        }

        impl From<String> for $name {
            fn from(id: String) -> Self {
                Self(id)
            }
        }

        #[cfg(feature = "sqlite")]
        impl rusqlite::types::ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
                Ok(rusqlite::types::ToSqlOutput::from(self.0.as_str()))
            }
        }

        #[cfg(feature = "sqlite")]
        impl rusqlite::types::FromSql for $name {
            fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
                String::column_result(value).map(Self)
            }
        }
    };
}

id_type!(
    /// Bus Time vehicle reference, e.g. `MTA NYCT_8908` (agency prefix kept: fleet numbers repeat
    /// across agencies).
    VehicleId
);
id_type!(
    /// Bus Time line reference, e.g. `MTA NYCT_Q12` or `MTABC_Q50`.
    RouteId
);
id_type!(
    /// Stop code without the shared `MTA_` namespace, e.g. `552967`.
    StopId
);
id_type!(
    /// One run of one trip: `<service date>/<journey ref>`.
    TripKey
);
id_type!(
    /// A route variant's ordered stop sequence, e.g. `MTA_Q121933`.
    PatternId
);

impl StopId {
    /// Parses a SIRI stop ref with or without the shared namespace: `MTA_552967` or `552967`.
    pub fn from_siri(stop_ref: &str) -> Self {
        Self::new(stop_ref.strip_prefix("MTA_").unwrap_or(stop_ref))
    }
}

impl VehicleId {
    /// Returns the operating agency: `MTA NYCT` for `MTA NYCT_8908`, empty if there is no prefix.
    pub fn agency(&self) -> &str {
        self.0.split_once('_').map_or("", |(agency, _)| agency)
    }

    /// Returns the number painted on the bus: `8908` for `MTA NYCT_8908`.
    pub fn fleet_number(&self) -> &str {
        self.0.rsplit('_').next().unwrap_or(&self.0)
    }
}

/// Extracts the depot code embedded in an MTA trip or block id.
///
/// Examples: `CS` from NYCT `MTA NYCT_CS_D6-Weekday-…`, `JK` from MTA Bus
/// `MTABC_47280577-JKPD6-JK_D6-…`. Accepts the `<date>/` prefix of a [`TripKey`]. Returns `None`
/// unless the code is 1 to 4 uppercase ASCII letters.
pub fn depot_code(trip_ref: &str) -> Option<&str> {
    let unprefixed = trip_ref.rsplit('/').next()?;
    let (_agency, rest) = unprefixed.split_once('_')?;
    let code = if rest.starts_with(|c: char| c.is_ascii_digit()) {
        rest.splitn(3, '-').nth(2)?.split('_').next()?
    } else {
        rest.split('_').next()?
    };
    (1..=4).contains(&code.len()).then_some(code).filter(|c| c.chars().all(|ch| ch.is_ascii_uppercase()))
}

impl RouteId {
    /// Returns the operating agency: `MTA NYCT` for `MTA NYCT_Q12`, `MTABC` for `MTABC_Q50`.
    pub fn agency(&self) -> &str {
        self.0.split_once('_').map_or(&self.0, |(agency, _)| agency)
    }

    /// Returns the route without its agency: `Q12` for `MTA NYCT_Q12`.
    pub fn short(&self) -> &str {
        self.0.rsplit('_').next().unwrap_or(&self.0)
    }

    /// Returns whether `wanted` is this line ref or its short form, ignoring ASCII case.
    ///
    /// `MTA NYCT_Q12` matches `Q12` and `mta nyct_q12`.
    pub fn matches(&self, wanted: &str) -> bool {
        self.0.eq_ignore_ascii_case(wanted) || self.short().eq_ignore_ascii_case(wanted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_ids_drop_the_shared_namespace() {
        assert_eq!(StopId::from_siri("MTA_552967").as_str(), "552967");
        assert_eq!(StopId::from_siri("552967").as_str(), "552967");
    }

    #[test]
    fn reads_depot_codes_from_trip_ids() {
        assert_eq!(depot_code("MTA NYCT_CS_D6-Weekday-SDon-077000_Q12_9"), Some("CS"));
        assert_eq!(depot_code("2026-12-15/MTA NYCT_CS_D6-Weekday-SDon-075200_Q12_3"), Some("CS"));
        assert_eq!(depot_code("MTABC_47280577-JKPD6-JK_D6-Weekday-04-SDon"), Some("JK"));
        assert_eq!(depot_code("no-depot-here"), None);
    }

    #[test]
    fn routes_match_short_and_full_forms() {
        let q12 = RouteId::from("MTA NYCT_Q12");
        assert!(q12.matches("Q12") && q12.matches("mta nyct_q12"));
        assert!(!q12.matches("Q1"));
        assert!(RouteId::from("MTABC_Q28").matches("Q28"));
        assert_eq!(q12.agency(), "MTA NYCT");
        assert_eq!(q12.short(), "Q12");
        assert_eq!(RouteId::from("MTABC_Q50").agency(), "MTABC");
    }
}
