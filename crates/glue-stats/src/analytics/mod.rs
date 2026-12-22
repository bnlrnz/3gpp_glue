//! Stats attendance/country analytics, series and graph builders (P4-12).
//!
//! Ports `gpp_stats/analytics/{aggregates,series,graph}.py` with typed option
//! enums and deterministic tie ordering. Callers can parse the legacy string
//! spellings into [`Basis`], [`Presence`] and [`Grain`] with
//! [`std::str::FromStr`] (`"owner".parse::<Basis>()`), receiving an
//! [`AnalyticsError`] for unknown values.
//!
//! - [`aggregates`]: [`country_shares`] and [`CountryShares`] coverage/top-N
//!   folding.
//! - [`series`]: [`country_series`], [`hhi_by_group`], [`newcomers`],
//!   [`f2f_ratio`] and [`org_churn`].
//! - [`graph`]: [`org_graph`], [`betweenness`], [`group_bridges`] and
//!   [`org_lift`].
//! - [`contributions`]: TDoc contribution loading, attendance matching and
//!   tables, outcome/concentration/portfolio/cooperation/rework/lifecycle
//!   analyses, host effect and negative host effect (SA3 and all groups).

mod aggregates;
pub mod contributions;
mod graph;
mod series;
mod shared;

pub use aggregates::{country_shares, CountryShares};
pub use contributions::*;
pub use graph::{
    betweenness, group_bridges, org_graph, org_lift, GroupBridgeRow, OrgAdjacency, OrgLift,
    OrgLiftRow, ORG_GRAPH_DEFAULT_MIN_DELEGATES, ORG_LIFT_DEFAULT_MIN_CO, ORG_LIFT_DEFAULT_TOP_N,
    ORG_LIFT_TOP_ORGS_LIMIT,
};
pub use series::{
    country_series, f2f_ratio, hhi_by_group, newcomers, org_churn, ChurnRow, F2fRow, HhiRow,
    NewcomerRow, SeriesRow,
};
pub use shared::{AnalyticsError, Basis, Grain, Presence, UNRESOLVED};
