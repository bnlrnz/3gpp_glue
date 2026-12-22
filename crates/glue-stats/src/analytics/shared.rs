//! Shared analytics enums, errors and SQL/rounding helpers (P4-12).
//!
//! The typed enums [`Basis`], [`Presence`] and [`Grain`] mirror the legacy
//! string options accepted by `gpp_stats.analytics` (`owner`/`registration`,
//! `registered`/`online`/`confirmed`/`confirmed_f2f`,
//! `quarter`/`year`/`month`). They implement [`std::str::FromStr`] and expose
//! [`as_str`](Basis::as_str), returning [`AnalyticsError`] for unknown values
//! where the legacy Python code raised `ValueError`.

use std::fmt;
use std::str::FromStr;

use rusqlite::types::Value;
use thiserror::Error;

/// Sentinel country value for unclassified attendance (`"(unresolved)"`).
pub const UNRESOLVED: &str = "(unresolved)";

/// Typed errors from Stats analytics queries and option parsing.
#[derive(Debug, Error)]
pub enum AnalyticsError {
    /// SQLite query failure.
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// Unknown country basis string (legacy `unknown basis: ...`).
    #[error("unknown basis: {0}")]
    UnknownBasis(String),

    /// Unknown presence string (legacy `unknown presence: ...`).
    #[error("unknown presence: {0}")]
    UnknownPresence(String),

    /// Unknown time-series grain string (legacy `unknown grain: ...`).
    #[error("unknown grain: {0}")]
    UnknownGrain(String),
}

/// Country basis used by the attendance/country aggregations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Basis {
    /// Ownership country (`owner_country`).
    Owner,
    /// Portal registration country (`registration_country`).
    Registration,
}

impl Basis {
    /// Legacy string spelling (`"owner"` or `"registration"`).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Registration => "registration",
        }
    }
}

impl FromStr for Basis {
    type Err = AnalyticsError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "owner" => Ok(Self::Owner),
            "registration" => Ok(Self::Registration),
            other => Err(AnalyticsError::UnknownBasis(other.to_owned())),
        }
    }
}

impl fmt::Display for Basis {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Attendance presence definition used by country queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Presence {
    /// All attendance rows (no presence predicate).
    Registered,
    /// Online participants (`presence_type = 1`).
    Online,
    /// Confirmed participants (`presence_confirmed = 1`), physical or remote.
    Confirmed,
    /// Confirmed physical participants
    /// (`presence_type = 2 AND presence_confirmed = 1`).
    ConfirmedF2f,
}

impl Presence {
    /// Legacy string spelling (`"registered"`, `"online"`, `"confirmed"`,
    /// `"confirmed_f2f"`).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Registered => "registered",
            Self::Online => "online",
            Self::Confirmed => "confirmed",
            Self::ConfirmedF2f => "confirmed_f2f",
        }
    }

    /// SQL predicate for this series, or `None` for `registered`.
    pub(crate) fn sql_predicate(&self) -> Option<&'static str> {
        match self {
            Self::Registered => None,
            Self::Online => Some("a.presence_type = 1"),
            Self::Confirmed => Some("a.presence_confirmed = 1"),
            Self::ConfirmedF2f => Some("a.presence_type = 2 AND a.presence_confirmed = 1"),
        }
    }
}

impl FromStr for Presence {
    type Err = AnalyticsError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "registered" => Ok(Self::Registered),
            "online" => Ok(Self::Online),
            "confirmed" => Ok(Self::Confirmed),
            "confirmed_f2f" => Ok(Self::ConfirmedF2f),
            other => Err(AnalyticsError::UnknownPresence(other.to_owned())),
        }
    }
}

impl fmt::Display for Presence {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Time-series grain for [`super::country_series`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Grain {
    /// Calendar quarter (`YYYY-Qn`).
    Quarter,
    /// Calendar year (`YYYY`).
    Year,
    /// Calendar month (`YYYY-MM`).
    Month,
}

impl Grain {
    /// Legacy string spelling (`"quarter"`, `"year"`, `"month"`).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Quarter => "quarter",
            Self::Year => "year",
            Self::Month => "month",
        }
    }

    /// SQL expression computing the period label from `m.start_date`.
    pub(crate) fn sql_expression(&self) -> &'static str {
        match self {
            Self::Quarter => {
                "substr(m.start_date,1,4) || '-Q' || \
                 ((CAST(substr(m.start_date,6,2) AS INTEGER) + 2) / 3)"
            }
            Self::Year => "substr(m.start_date,1,4)",
            Self::Month => "substr(m.start_date,1,7)",
        }
    }
}

impl FromStr for Grain {
    type Err = AnalyticsError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "quarter" => Ok(Self::Quarter),
            "year" => Ok(Self::Year),
            "month" => Ok(Self::Month),
            other => Err(AnalyticsError::UnknownGrain(other.to_owned())),
        }
    }
}

impl fmt::Display for Grain {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Country column, optional ownership join and join bind parameters.
pub(crate) struct CountrySource {
    pub(crate) country_col: &'static str,
    pub(crate) join_sql: &'static str,
    pub(crate) join_params: Vec<Value>,
}

/// Resolve the legacy country source selection:
///
/// - registration basis -> `a.registration_country`, no join;
/// - owner basis with version 0 -> `a.legacy_owner_country`, no join;
/// - owner basis with version >= 1 -> `o.owner_country` joined on
///   `org_ownership.version = version`.
pub(crate) fn country_source(basis: Basis, version: i64) -> CountrySource {
    if basis == Basis::Registration {
        CountrySource {
            country_col: "a.registration_country",
            join_sql: "",
            join_params: Vec::new(),
        }
    } else if version == 0 {
        CountrySource {
            country_col: "a.legacy_owner_country",
            join_sql: "",
            join_params: Vec::new(),
        }
    } else {
        CountrySource {
            country_col: "o.owner_country",
            join_sql: "JOIN org_ownership o ON o.org_id = a.hiring_org_id AND o.version = ?",
            join_params: vec![Value::Integer(version)],
        }
    }
}

/// Round to a fixed number of decimal places using decimal formatting.
///
/// Rust's fixed-precision float formatting uses round-half-to-even, matching
/// Python's `round(value, ndigits)` for normal finite values; non-finite input
/// is returned unchanged. This avoids binary scaling drift such as
/// `1.005 * 100`.
pub(crate) fn round_to(value: f64, decimals: usize) -> f64 {
    if !value.is_finite() {
        return value;
    }
    format!("{value:.decimals$}")
        .parse::<f64>()
        .unwrap_or(value)
}

/// Sum floats starting from `+0.0` so empty or zero-valued inputs never yield
/// the signed `-0.0` produced by the standard `Sum for f64` identity.
pub(crate) fn sum_f64<I: IntoIterator<Item = f64>>(values: I) -> f64 {
    values.into_iter().fold(0.0, |total, value| total + value)
}

/// First `count` Unicode scalar values of `text` (Python `text[:count]`).
pub(crate) fn prefix_chars(text: &str, count: usize) -> String {
    text.chars().take(count).collect()
}
