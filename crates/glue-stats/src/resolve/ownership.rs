//! Versioned organisation -> owner-country resolution (P4-03).
//!
//! Version 0 reproduces the legacy frozen mapping
//! (`legacy_companies_mapped.csv`, falling back to the portal's registration
//! country). Version 1 is the curated pipeline:
//!
//! ```text
//! review override -> curated seed -> subsidiary match -> policy keyword -> unresolved
//! ```
//!
//! The documented "exact alias" step against `org_alias` is not implemented
//! in the legacy resolver; current behavior is preserved and unresolved is a
//! first-class outcome, never a guessed country.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use csv::ReaderBuilder;
use serde::{Deserialize, Serialize};

pub use super::entities::{candidates, normalize_name};
use super::labels::{Labels, Policy, BUNDLED_LABELS_YAML};
use super::ResolveError;

/// Embedded curated organisation seed CSV.
pub const BUNDLED_SEED_CSV: &str = include_str!("../../assets/seed.csv");
/// Embedded legacy company mapping CSV (`Organization Name,Country,...`).
pub const BUNDLED_LEGACY_CSV: &str = include_str!("../../assets/legacy_companies_mapped.csv");

/// Legacy resolution method strings.
pub const METHOD_LEGACY_CSV: &str = "legacy_csv";
/// Legacy v0 portal-country fallback method.
pub const METHOD_PORTAL_COUNTRY: &str = "portal_country";
/// Version 1 human-review override method.
pub const METHOD_REVIEW: &str = "review";
/// Version 1 curated seed exact method.
pub const METHOD_SEED: &str = "seed";
/// Version 1 subsidiary/prefix seed method.
pub const METHOD_SUBSIDIARY: &str = "subsidiary";
/// Version 1 geographic policy bucket method.
pub const METHOD_GEOGRAPHIC: &str = "geographic";
/// Version 1 unresolved outcome (no guessing).
pub const METHOD_UNRESOLVED: &str = "unresolved";

/// Resolution outcome for one organisation name and portal registration
/// country.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Resolution {
    /// Resolved owner country (display form), or `None` when unresolved.
    pub owner_country: Option<String>,
    /// Method that produced the owner country (see `METHOD_*` constants).
    pub method: String,
    /// Confidence in `[0.0, 1.0]`.
    pub confidence: f64,
    /// Portal registration country, canonicalized separately.
    pub registration_country: Option<String>,
}

impl Resolution {
    fn new(
        owner_country: Option<String>,
        method: &str,
        confidence: f64,
        registration_country: Option<String>,
    ) -> Self {
        Self {
            owner_country,
            method: method.to_owned(),
            confidence,
            registration_country,
        }
    }

    /// True when no owner country was resolved.
    pub fn is_unresolved(&self) -> bool {
        self.owner_country.is_none()
    }
}

/// Loaded policy assets and optional external overrides for versioned
/// resolution.
///
/// Values are immutable for `&self` lookups and the type is `Clone + Send +
/// Sync`. Call [`Resolver::reload_overrides`] after modifying the overrides
/// file.
#[derive(Debug, Clone)]
pub struct Resolver {
    labels: Labels,
    seed: BTreeMap<String, String>,
    seed_order: Vec<String>,
    legacy: BTreeMap<String, String>,
    overrides_path: Option<PathBuf>,
    overrides: BTreeMap<String, String>,
}

impl Resolver {
    /// Build a resolver from the embedded seed/legacy/labels assets plus an
    /// optional external overrides CSV (`name,country,source`).
    ///
    /// A missing overrides file is treated as empty, matching the legacy
    /// `_read_csv` helper. The overrides file is read immediately if present.
    pub fn new(overrides_path: Option<&Path>) -> Result<Self, ResolveError> {
        let labels = Labels::from_yaml_str(BUNDLED_LABELS_YAML)?;
        let (seed, seed_order) =
            parse_seed_csv(BUNDLED_SEED_CSV, &PathBuf::from("embedded:seed.csv"))?;
        let legacy = parse_legacy_csv(
            BUNDLED_LEGACY_CSV,
            &PathBuf::from("embedded:legacy_companies_mapped.csv"),
        )?;
        let overrides_path = overrides_path.map(Path::to_path_buf);
        let overrides = match &overrides_path {
            Some(path) => read_overrides_normalized(path)?,
            None => BTreeMap::new(),
        };
        Ok(Self {
            labels,
            seed,
            seed_order,
            legacy,
            overrides_path,
            overrides,
        })
    }

    /// Resolver using the embedded assets and no external overrides file.
    ///
    /// Infallible wrapper; a malformed bundled asset would yield an empty
    /// policy rather than panic (the bundled assets are covered by tests).
    pub fn embedded() -> Self {
        embedded_resolver().clone()
    }

    /// Fallible embedded resolver constructor.
    pub fn try_embedded() -> Result<Self, ResolveError> {
        Self::new(None)
    }

    /// Resolver with completely empty policy maps (used only as an internal
    /// fallback for the infallible embedded accessors).
    fn empty() -> Self {
        Self {
            labels: Labels::default(),
            seed: BTreeMap::new(),
            seed_order: Vec::new(),
            legacy: BTreeMap::new(),
            overrides_path: None,
            overrides: BTreeMap::new(),
        }
    }

    /// Path of the external overrides CSV, if configured.
    pub fn overrides_path(&self) -> Option<&Path> {
        self.overrides_path.as_deref()
    }

    /// Loaded labels/policy.
    pub fn labels(&self) -> &Labels {
        &self.labels
    }

    /// Alias for [`Resolver::labels`].
    pub fn policy(&self) -> &Policy {
        &self.labels
    }

    /// Normalized curated seed map (`normalize_name(name) -> country`).
    pub fn seed_normalized(&self) -> &BTreeMap<String, String> {
        &self.seed
    }

    /// Legacy map (`raw canonical name -> country`), keys not normalized.
    pub fn legacy_map(&self) -> &BTreeMap<String, String> {
        &self.legacy
    }

    /// Normalized review overrides map (`normalize_name(name) -> country`).
    pub fn overrides_normalized(&self) -> &BTreeMap<String, String> {
        &self.overrides
    }

    /// Reload the external overrides CSV from disk.
    ///
    /// Clears overrides when no path is configured or the file is missing.
    /// On error the previously loaded overrides are kept.
    pub fn reload_overrides(&mut self) -> Result<(), ResolveError> {
        let next = match &self.overrides_path {
            Some(path) => read_overrides_normalized(path)?,
            None => BTreeMap::new(),
        };
        self.overrides = next;
        Ok(())
    }

    /// Apply the country policy to a raw country value.
    pub fn canonical_country(&self, raw: Option<&str>) -> Option<String> {
        self.labels.canonical_country(raw)
    }

    /// Resolve a stored country value to its display label.
    pub fn display_name(&self, country: Option<&str>) -> String {
        self.labels.display_name(country)
    }

    /// Version 0 resolution: frozen legacy map lookup on the raw canonical
    /// name (not normalized), then portal-country fallback.
    pub fn resolve_v0(&self, canonical_name: &str, portal_country: Option<&str>) -> Resolution {
        let registration = self.labels.canonical_country(portal_country);
        match self.legacy.get(canonical_name) {
            Some(country) => Resolution::new(
                self.labels.canonical_country(Some(country)),
                METHOD_LEGACY_CSV,
                1.0,
                registration,
            ),
            None => Resolution::new(
                self.labels.canonical_country(portal_country),
                METHOD_PORTAL_COUNTRY,
                0.5,
                registration,
            ),
        }
    }

    /// Version 1 resolution pipeline:
    /// review override -> curated seed exact -> subsidiary -> geographic
    /// policy keyword -> unresolved.
    pub fn resolve_v1(&self, canonical_name: &str, portal_country: Option<&str>) -> Resolution {
        let normalized = normalize_name(canonical_name);
        let registration = self.labels.canonical_country(portal_country);

        // 0. human review wins
        if let Some(country) = self.overrides.get(&normalized) {
            return Resolution::new(
                self.labels.canonical_country(Some(country)),
                METHOD_REVIEW,
                1.0,
                registration,
            );
        }

        // 1. curated, exact
        if let Some(country) = self.seed.get(&normalized) {
            return Resolution::new(
                self.labels.canonical_country(Some(country)),
                METHOD_SEED,
                1.0,
                registration,
            );
        }

        // 2. subsidiary: drop legal/geographic suffixes, then token-prefix
        // match against the seed in insertion order.
        for candidate in candidates(&normalized) {
            if let Some(country) = self.seed.get(&candidate) {
                return Resolution::new(
                    self.labels.canonical_country(Some(country)),
                    METHOD_SUBSIDIARY,
                    0.9,
                    registration,
                );
            }
        }
        for key in &self.seed_order {
            if starts_with_token(&normalized, key) {
                if let Some(country) = self.seed.get(key) {
                    return Resolution::new(
                        self.labels.canonical_country(Some(country)),
                        METHOD_SUBSIDIARY,
                        0.9,
                        registration,
                    );
                }
            }
        }

        // 3. explicit policy keywords (Taiwan/Hong Kong listed before China)
        if let Some(bucket) = self.labels.policy_match(&normalized) {
            return Resolution::new(
                Some(bucket.to_owned()),
                METHOD_GEOGRAPHIC,
                0.6,
                registration,
            );
        }

        // 4. unresolved: do not guess
        Resolution::new(None, METHOD_UNRESOLVED, 0.0, registration)
    }

    /// Dispatch to a versioned resolver (`0` or `1`).
    pub fn resolve(
        &self,
        version: i64,
        canonical_name: &str,
        portal_country: Option<&str>,
    ) -> Result<Resolution, ResolveError> {
        match version {
            0 => Ok(self.resolve_v0(canonical_name, portal_country)),
            1 => Ok(self.resolve_v1(canonical_name, portal_country)),
            version => Err(ResolveError::UnsupportedVersion { version }),
        }
    }

    /// Canonical company key for grouping name variants, or `None`.
    ///
    /// Used to collapse `NEC Corporation`, `NEC Corporation (ARIB)` and
    /// similar variants to one entity. Precedence: normalized override,
    /// normalized exact seed key, candidate prefix, then longest seed key
    /// (length >= 3) contained as a padded whole-token substring.
    pub fn seed_key(&self, name: &str) -> Option<String> {
        let normalized = normalize_name(name);
        if normalized.is_empty() {
            return None;
        }
        if self.overrides.contains_key(&normalized) {
            return Some(normalized);
        }
        if self.seed.contains_key(&normalized) {
            return Some(normalized);
        }
        for candidate in candidates(&normalized) {
            if self.seed.contains_key(&candidate) {
                return Some(candidate);
            }
        }
        let padded = format!(" {normalized} ");
        // Preserve insertion order for equal-length keys, matching Python's
        // stable sorted(dict, key=len, reverse=True).
        let mut keys: Vec<(usize, &str)> = self
            .seed_order
            .iter()
            .enumerate()
            .map(|(index, key)| (index, key.as_str()))
            .collect();
        keys.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then(a.0.cmp(&b.0)));
        for (_, key) in keys {
            if key.len() >= 3 && padded.contains(&format!(" {key} ")) {
                return Some(key.to_owned());
            }
        }
        None
    }
}

impl Default for Resolver {
    fn default() -> Self {
        Self::embedded()
    }
}

fn starts_with_token(normalized: &str, key: &str) -> bool {
    normalized
        .strip_prefix(key)
        .is_some_and(|rest| rest.starts_with(' '))
}

/// Process-wide immutable embedded resolver (no mutable global state).
pub fn embedded_resolver() -> &'static Resolver {
    static EMBEDDED: OnceLock<Resolver> = OnceLock::new();
    EMBEDDED.get_or_init(|| Resolver::new(None).unwrap_or_else(|_| Resolver::empty()))
}

/// Apply the embedded country policy.
pub fn canonical_country(raw: Option<&str>) -> Option<String> {
    embedded_resolver().canonical_country(raw)
}

/// Resolve a country value to its embedded display label.
pub fn display_name(country: Option<&str>) -> String {
    embedded_resolver().display_name(country)
}

/// Version 0 resolution using embedded assets.
pub fn resolve_v0(canonical_name: &str, portal_country: Option<&str>) -> Resolution {
    embedded_resolver().resolve_v0(canonical_name, portal_country)
}

/// Version 1 resolution using embedded assets and no overrides.
pub fn resolve_v1(canonical_name: &str, portal_country: Option<&str>) -> Resolution {
    embedded_resolver().resolve_v1(canonical_name, portal_country)
}

/// Dispatch to a versioned resolver using embedded assets.
pub fn resolve(
    version: i64,
    canonical_name: &str,
    portal_country: Option<&str>,
) -> Result<Resolution, ResolveError> {
    embedded_resolver().resolve(version, canonical_name, portal_country)
}

/// Canonical company key using embedded assets and no overrides.
pub fn seed_key(name: &str) -> Option<String> {
    embedded_resolver().seed_key(name)
}

/// Embedded curated seed map (`normalize_name(name) -> country`).
pub fn seed_normalized() -> &'static BTreeMap<String, String> {
    embedded_resolver().seed_normalized()
}

/// Embedded legacy company map (`raw canonical name -> country`).
pub fn legacy_map() -> &'static BTreeMap<String, String> {
    embedded_resolver().legacy_map()
}

fn parse_seed_csv(
    text: &str,
    source: &Path,
) -> Result<(BTreeMap<String, String>, Vec<String>), ResolveError> {
    let mut reader = ReaderBuilder::new()
        .has_headers(true)
        .flexible(true)
        .from_reader(text.as_bytes());
    let headers = reader
        .headers()
        .map_err(|error| csv_error(source, error))?
        .clone();
    let name_idx = column_index(&headers, source, "name")?;
    let country_idx = column_index(&headers, source, "country")?;

    let mut map = BTreeMap::new();
    let mut order = Vec::new();
    for record in reader.records() {
        let record = record.map_err(|error| csv_error(source, error))?;
        let Some(name) = record.get(name_idx) else {
            continue;
        };
        let Some(country) = record.get(country_idx) else {
            continue;
        };
        if name.is_empty() || country.is_empty() {
            continue;
        }
        let key = normalize_name(name);
        if !map.contains_key(&key) {
            order.push(key.clone());
        }
        map.insert(key, country.to_owned());
    }
    Ok((map, order))
}

fn parse_legacy_csv(text: &str, source: &Path) -> Result<BTreeMap<String, String>, ResolveError> {
    let mut reader = ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(text.as_bytes());
    let mut map = BTreeMap::new();
    for record in reader.records() {
        let record = record.map_err(|error| csv_error(source, error))?;
        if record.len() <= 1 {
            continue;
        }
        let name = record.get(0).unwrap_or("");
        if name == "Organization Name" {
            continue;
        }
        let country = record.get(1).unwrap_or("");
        map.insert(name.to_owned(), country.to_owned());
    }
    Ok(map)
}

fn read_overrides_normalized(path: &Path) -> Result<BTreeMap<String, String>, ResolveError> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(source) => {
            return Err(ResolveError::Io {
                path: path.to_path_buf(),
                source,
            })
        }
    };
    let mut text = String::new();
    if let Err(source) = file.read_to_string(&mut text) {
        return Err(ResolveError::Io {
            path: path.to_path_buf(),
            source,
        });
    }

    let mut reader = ReaderBuilder::new()
        .has_headers(true)
        .flexible(true)
        .from_reader(text.as_bytes());
    let headers = reader
        .headers()
        .map_err(|error| csv_error(path, error))?
        .clone();
    if headers.is_empty() {
        return Ok(BTreeMap::new());
    }
    let name_idx = column_index(&headers, path, "name")?;
    let country_idx = column_index(&headers, path, "country")?;

    let mut map = BTreeMap::new();
    for record in reader.records() {
        let record = record.map_err(|error| csv_error(path, error))?;
        let Some(name) = record.get(name_idx) else {
            continue;
        };
        let Some(country) = record.get(country_idx) else {
            continue;
        };
        if name.is_empty() || country.is_empty() {
            continue;
        }
        map.insert(normalize_name(name), country.to_owned());
    }
    Ok(map)
}

fn column_index(
    headers: &csv::StringRecord,
    source: &Path,
    column: &str,
) -> Result<usize, ResolveError> {
    headers
        .iter()
        .position(|header| header == column)
        .ok_or_else(|| ResolveError::CsvColumn {
            path: source.to_path_buf(),
            column: column.to_owned(),
        })
}

fn csv_error(source: &Path, error: csv::Error) -> ResolveError {
    ResolveError::Csv {
        path: source.to_path_buf(),
        source: error,
    }
}
