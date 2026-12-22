//! Embedded country/meeting policy labels and policy lookups (P4-03).
//!
//! Parsed from the packaged `labels.yaml` asset with `serde_yaml`. The order
//! of `country_buckets` is significant (Taiwan and Hong Kong are listed
//! before the generic China keywords) and is preserved. Duplicate keys in
//! `labels.yaml` are valid Python/YAML input and behave as "last value wins",
//! matching the legacy `yaml.safe_load` behavior.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::OnceLock;

use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer};

use super::ResolveError;

/// Embedded `labels.yaml` asset.
pub const BUNDLED_LABELS_YAML: &str = include_str!("../../assets/labels.yaml");

/// Presence classification policy from `labels.yaml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Presence {
    /// Attendance series included in the confirmed-presence total.
    #[serde(default)]
    pub attendance: String,
    /// Presence series order.
    #[serde(default)]
    pub series: Vec<String>,
}

/// Ordered `country_buckets` mapping (bucket name -> keywords).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct CountryBuckets(Vec<(String, Vec<String>)>);

impl<'de> Deserialize<'de> for CountryBuckets {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct BucketsVisitor;

        impl<'de> Visitor<'de> for BucketsVisitor {
            type Value = CountryBuckets;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a mapping of country buckets to keyword lists")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut buckets: Vec<(String, Vec<String>)> = Vec::new();
                while let Some((bucket, keywords)) = map.next_entry::<String, Vec<String>>()? {
                    // Python dict ordering keeps the first position for an
                    // overwritten duplicate key and uses the last value.
                    if let Some(existing) = buckets.iter_mut().find(|(name, _)| *name == bucket) {
                        existing.1 = keywords;
                    } else {
                        buckets.push((bucket, keywords));
                    }
                }
                Ok(CountryBuckets(buckets))
            }
        }

        deserializer.deserialize_map(BucketsVisitor)
    }
}

#[derive(Debug, Default, Deserialize)]
struct RawLabels {
    #[serde(default)]
    country_buckets: CountryBuckets,
    #[serde(default)]
    display_names: BTreeMap<String, String>,
    #[serde(default)]
    presence: Presence,
    #[serde(default)]
    meeting_weights: BTreeMap<String, f64>,
    #[serde(default)]
    colors: BTreeMap<String, String>,
}

/// Typed country/meeting policy created from `labels.yaml`.
///
/// `Policy` is an alias for this type, matching the legacy `labels.yaml`
/// policy terminology.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Labels {
    country_buckets: Vec<(String, Vec<String>)>,
    display_names: BTreeMap<String, String>,
    presence: Presence,
    meeting_weights: BTreeMap<String, f64>,
    colors: BTreeMap<String, String>,
}

/// Alias for [`Labels`].
pub type Policy = Labels;

impl Labels {
    /// Parse labels from a YAML document.
    pub fn from_yaml_str(yaml: &str) -> Result<Self, ResolveError> {
        let raw: RawLabels = serde_yaml::from_str(yaml)?;
        Ok(Self {
            country_buckets: raw.country_buckets.0,
            display_names: raw.display_names,
            presence: raw.presence,
            meeting_weights: raw.meeting_weights,
            colors: raw.colors,
        })
    }

    /// Load the embedded `labels.yaml` policy.
    ///
    /// Infallible wrapper around the packaged asset; a malformed bundled
    /// asset would yield an empty policy rather than panic (the asset itself
    /// is covered by tests).
    pub fn embedded() -> Self {
        Self::from_yaml_str(BUNDLED_LABELS_YAML).unwrap_or_default()
    }

    /// Fallible embedded loader for callers that want parse errors.
    pub fn try_embedded() -> Result<Self, ResolveError> {
        Self::from_yaml_str(BUNDLED_LABELS_YAML)
    }

    /// Ordered country policy buckets `(bucket, keywords)`.
    pub fn country_buckets(&self) -> &[(String, Vec<String>)] {
        &self.country_buckets
    }

    /// Policy keywords for one bucket.
    pub fn country_bucket(&self, bucket: &str) -> Option<&[String]> {
        self.country_buckets
            .iter()
            .find(|(name, _)| name == bucket)
            .map(|(_, keywords)| keywords.as_slice())
    }

    /// Display-name policy map (`UPPERCASE` portal value -> display label).
    pub fn display_names(&self) -> &BTreeMap<String, String> {
        &self.display_names
    }

    /// Presence policy.
    pub fn presence(&self) -> &Presence {
        &self.presence
    }

    /// Meeting weight policy by meeting type.
    pub fn meeting_weights(&self) -> &BTreeMap<String, f64> {
        &self.meeting_weights
    }

    /// Weight for one meeting type, if configured.
    pub fn meeting_weight(&self, type_name: &str) -> Option<f64> {
        self.meeting_weights.get(type_name).copied()
    }

    /// Country colour policy.
    pub fn colors(&self) -> &BTreeMap<String, String> {
        &self.colors
    }

    /// Colour for one country/display label, if configured.
    pub fn color(&self, country: &str) -> Option<&str> {
        self.colors.get(country).map(String::as_str)
    }

    /// Apply the legacy country policy:
    ///
    /// - `TAIWAN` and `TAIWAN, PROVINCE OF CHINA` -> `Taiwan`
    /// - `HONG KONG` substring or `HK` -> `China`
    /// - configured display names (uppercase key) -> its label
    /// - otherwise the trimmed raw string
    ///
    /// `None` or an empty string maps to `None`.
    pub fn canonical_country(&self, raw: Option<&str>) -> Option<String> {
        let raw = raw?;
        if raw.is_empty() {
            return None;
        }
        let trimmed = raw.trim();
        let upper = trimmed.to_uppercase();
        if upper == "TAIWAN" || upper == "TAIWAN, PROVINCE OF CHINA" {
            return Some("Taiwan".to_owned());
        }
        if upper.contains("HONG KONG") || upper == "HK" {
            return Some("China".to_owned());
        }
        if let Some(display) = self.display_names.get(&upper) {
            return Some(display.clone());
        }
        Some(trimmed.to_owned())
    }

    /// Display label for a stored country value; `None` or empty resolves to
    /// `unresolved` (the legacy report convention).
    pub fn display_name(&self, country: Option<&str>) -> String {
        match country {
            None | Some("") => "unresolved".to_owned(),
            Some(country) => self
                .display_names
                .get(country)
                .cloned()
                .unwrap_or_else(|| country.to_owned()),
        }
    }

    /// Match a normalized organisation name against the ordered geographic
    /// policy buckets. Returns the first matching bucket.
    pub fn policy_match(&self, normalized: &str) -> Option<&str> {
        for (bucket, keywords) in &self.country_buckets {
            for keyword in keywords {
                if normalized.contains(keyword.as_str()) {
                    return Some(bucket.as_str());
                }
            }
        }
        None
    }
}

/// Process-wide immutable embedded labels (no mutable global state).
pub fn embedded_labels() -> &'static Labels {
    static LABELS: OnceLock<Labels> = OnceLock::new();
    LABELS.get_or_init(Labels::embedded)
}

/// Apply the embedded country policy to a raw portal/manual country value.
pub fn canonical_country(raw: Option<&str>) -> Option<String> {
    embedded_labels().canonical_country(raw)
}

/// Resolve a stored country value to its embedded display label.
pub fn display_name(country: Option<&str>) -> String {
    embedded_labels().display_name(country)
}
