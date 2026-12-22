//! SA3 contribution configuration constants and source-preset resolution,
//! ported verbatim from `gppstats/config.py` and `stats.py::_source`.
//!
//! All regex matching is case-sensitive by default, exactly like the legacy
//! `re.compile`/`str.contains` calls. The Rust `regex` crate rejects Python
//! constructs it does not support (look-around, backreferences); those errors
//! are returned as [`Sa3Error::InvalidRegex`] with the regex crate's message.

use regex::Regex;

use crate::sa3::Sa3Error;

/// Selected-source regex used by the legacy `bsi` preset.
pub const BSI_SOURCE_REGEX: &str =
    r"BSI \(DE\)|BSI\(DE\)|Federal Office for Information Security \(BSI\)|BSI \(Germany\)|BSI";

/// Selected-source regex used by the legacy `huawei` preset.
pub const HUAWEI_SOURCE_REGEX: &str = r"Huawei|Hisilicon|HiSilicon";

/// Ordered source presets (`--source` names). Preset lookup is lowercased.
pub const SOURCE_PRESETS: &[(&str, &str)] =
    &[("bsi", BSI_SOURCE_REGEX), ("huawei", HUAWEI_SOURCE_REGEX)];

/// Regex identifying SCAS-related Work Items in `Related WIs`.
pub const SCAS_WI_REGEX: &str = r"SCAS";

/// Named BSI delegates in fixed chart order.
pub const DELEGATES: &[&str] = &[
    "Joerg Andreas",
    "Ben Lorenz",
    "Michael Doubrava",
    "Andreas Pashalidis",
    "Lisanne Gebhardt",
];

/// SCAS contributors in fixed legacy insertion order (keys are always emitted,
/// including zero counts).
pub const SCAS_CONTRIBUTORS: &[(&str, &str)] = &[
    ("TELUS", r"TELUS|Telus"),
    ("Nokia", r"Nokia"),
    ("Hisilicon", r"Hisilicon|HiSilicon"),
    (
        "Qualcomm",
        r"Qualcomm|Qualcomm Incoporated|Qualcomm Incorporated",
    ),
    ("Huawei", r"Huawei"),
    (
        "T-Mobile USA",
        r"T-Mobile USA Inc.T-Mobile US|T-Mobile USA Inc.|T-Mobile US|T-mobile|T-Mobile USA",
    ),
    ("CAICT", r"CAICT"),
    ("IIT Bombay", r"IIT Bombay"),
    ("ZTE", r"ZTE|ZTE Corporation"),
    (
        "Deutsche Telekom",
        r"Deutsche Telekom AG|Deutsche Telekom|Deutsche Telecom",
    ),
    (
        "Keysight Technologies",
        r"Keysight Technologies UK Ltd|Keysight Technologies|Keysight Technologies UK",
    ),
    (
        "China Mobile",
        r"China Mobile|China Mobile \(Suzhou\) Software|China Mobile Com. Corporation",
    ),
    (
        "BSI (DE)",
        r"BSI \(DE\)|BSI\(DE\)|BSI \(Germany\)|Federal Office for Information Security \(BSI\)|BSI",
    ),
    ("Samsung", r"Samsung"),
    ("Telecom Italia Mobile", r"Telecom Italia Mobile"),
    ("MITRE", r"MITRE|MITRE Corporation"),
    ("China Telecom", r"China Telecom"),
    ("Ericsson", r"Ericsson|Ericson"),
    ("China Unicom", r"China Unicom"),
    ("ISSDU", r"ISSDU"),
    ("Nokia Shanghai Bell", r"Nokia Shanghai Bell"),
];

/// Cooperation-partner grouping: category -> exact partner spellings summed
/// into it. Ungrouped partners keep their own key.
pub const COOP_GROUPING: &[(&str, &[&str])] = &[
    ("Nokia", &["Nokia", "Nokia Shanghai Bell"]),
    (
        "Deutsche Telekom",
        &[
            "Deutsche Telekom",
            "Deutsche Telekom AG",
            "DTAG",
            "Deutsche Telecom",
        ],
    ),
    ("MITRE", &["MITRE", "MITRE Corporation", "MITRE-FFRDC"]),
    ("Ericsson", &["Ericsson", "Ericson"]),
    ("Keysight", &["Keysight", "Keysight Technologies UK Ltd."]),
    (
        "T-Mobile",
        &[
            "T-Mobile",
            "T-Mobile USA",
            "T-mobile",
            "T-Mobile USA Inc.T-Mobile US",
            "T-Mobile USA Inc.",
            "T-Mobile US",
            "TMO US",
        ],
    ),
    (
        "Montsecure",
        &["Montsecure", "Radix Security", "Montsecure GmbH"],
    ),
    ("Qualcomm", &["Qualcomm", "Qualcomm Incorporated"]),
    (
        "Rakuten Mobile",
        &[
            "Rakuten Mobile",
            "Rakuten Mobile Inc.",
            "Rakuten Mobile, Inc",
            "Rakuten Mobile, Inc, Inc",
        ],
    ),
    ("Philips", &["Philips", "Philips International B.V."]),
    (
        "Home Office",
        &["Home Offi", "Home Office", "UK Home Office"],
    ),
    ("ZTE", &["ZTE", "ZTE Corporation"]),
    (
        "Telecom Italia",
        &["Telecom Italia", "Telecom Italia Mobile"],
    ),
    ("NTT Docomo", &["NTT Docomo", "NTT DOCOMO"]),
    (
        "UK Gov (NCSC,NPL,NTAC,..)",
        &["NCSC", "NPL", "NTAC", "DSIT"],
    ),
    (
        "US Gov (NIST,NSA,FBI,...)",
        &["NSA", "US NSA", "FBI", "NIST"],
    ),
    ("Comcast", &["Comcast Communications", "Comcast"]),
];

/// Compile a case-sensitive regex, returning a typed error with the legacy
/// pattern text on failure.
pub fn compile_regex(pattern: &str) -> Result<Regex, Sa3Error> {
    Regex::new(pattern).map_err(|error| Sa3Error::InvalidRegex {
        pattern: pattern.to_owned(),
        message: error.to_string(),
    })
}

/// Validate a regex without keeping the compiled value.
pub fn validate_regex(pattern: &str) -> Result<(), Sa3Error> {
    compile_regex(pattern).map(|_| ())
}

/// Resolved `--source` value: regex pattern, compiled regex and chart label.
#[derive(Debug, Clone)]
pub struct ResolvedSource {
    /// Pattern string after preset lookup (or the raw user regex).
    pub pattern: String,
    /// Chart label (`BSI`, `Huawei`, or the raw user value).
    pub label: String,
    /// Compiled case-sensitive regex.
    pub regex: Regex,
}

/// Resolve a source value exactly like `stats.py::_source`:
///
/// - preset lookup uses the lowercased value (`bsi`, `huawei`);
/// - otherwise the raw value is used as the regex and label;
/// - labels for presets are `BSI` and `Huawei`;
/// - invalid regexes fail with [`Sa3Error::InvalidRegex`].
pub fn resolve_source(value: &str) -> Result<ResolvedSource, Sa3Error> {
    let lowered = value.to_lowercase();
    let pattern = SOURCE_PRESETS
        .iter()
        .find(|(name, _)| *name == lowered)
        .map(|(_, pattern)| *pattern)
        .unwrap_or(value);
    let label = match lowered.as_str() {
        "bsi" => "BSI",
        "huawei" => "Huawei",
        _ => value,
    };
    let regex = compile_regex(pattern)?;
    Ok(ResolvedSource {
        pattern: pattern.to_owned(),
        label: label.to_owned(),
        regex,
    })
}
