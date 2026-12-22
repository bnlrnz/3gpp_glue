//! Chart-class descriptions and key lists ported verbatim from
//! `gppstats/descriptions.py` and `gppstats/charts.py`.
//!
//! The legacy `DESCRIPTIONS` dict contains 17 entries: the seven static
//! charts, the two single-meeting chart classes (`single-wi`,
//! `single-agenda`), the umbrella `timeline` class and the seven
//! `<key>_timeline` animation classes. Descriptions are plain deterministic
//! text without timestamps or machine-specific data.

/// Static chart keys in legacy order (`gppstats.charts.STATIC_CHART_KEYS`).
pub const STATIC_CHART_KEYS: &[&str] = &[
    "meetings",
    "meetings-positive",
    "spec",
    "wi",
    "scas",
    "delegate",
    "coop",
];

/// Animation chart keys in legacy order (`ANIMATION_CHART_KEYS`). They are
/// the same seven graph keys as the static charts.
pub const ANIMATION_CHART_KEYS: &[&str] = &[
    "meetings",
    "meetings-positive",
    "spec",
    "wi",
    "scas",
    "delegate",
    "coop",
];

/// Backward-compatible alias (`CHART_KEYS` in legacy `charts.py`).
pub const CHART_KEYS: &[&str] = ANIMATION_CHART_KEYS;

/// Exact legacy `DESCRIPTIONS` map in source insertion order.
///
/// `description_for` performs an exact key lookup; sidecar writing uses the
/// first matching entry and falls back to an empty description for unknown
/// classes (matching `DESCRIPTIONS.get(chart_class, "")` in the legacy
/// `write_text_table`).
pub const DESCRIPTIONS: &[(&str, &str)] = &[
    (
        "meetings",
        r#"Bar chart of contributions from the selected source per SA3 meeting, in meeting order. Read: bar height = that meeting's output; sustained high bars = durable capacity, single spikes = meeting-specific pushes (hosting, deadlines, agenda peaks). Compare neighbouring meetings before calling a trend — one tall bar is an event, a rising run is a trend."#,
    ),
    (
        "meetings-positive",
        r#"Bar chart of contributions per SA3 meeting with positively decided ones (approved, agreed, merged, endorsed) as yellow foreground bar; labels read positive/total. Read: total height = volume, yellow share = success rate that meeting. Tall + mostly yellow = productive and effective; tall + little yellow = volume that stalls in process. Outcomes are as recorded in the TDoc list at export time, so recent meetings may still be pending."#,
    ),
    (
        "spec",
        r#"Bar chart of contributions by 3GPP specification (Spec column, also matched in the title). Read: tallest bars = the specs this source invests in; a profile dominated by one spec is a specialist, a flat spread a generalist. Caveat: title matching can count one document under several specs, so bars need not sum to the document total."#,
    ),
    (
        "wi",
        r#"Bar chart of contributions grouped by related work item. Read: tall bars = current work-item commitments. Work items are short-lived, so read this as a snapshot of where effort sits now, not as a ranking over time — for one meeting's focus use single-wi."#,
    ),
    (
        "scas",
        r#"Bar chart of contributions to SCAS-related work items by contributor (all sources). Read: bar length = who carries SCAS work and how much; locate the selected source's bar to see its SCAS weight relative to the field. Only documents whose Related WIs match SCAS count."#,
    ),
    (
        "delegate",
        r#"Bar chart of contributions per named BSI delegate (Contact column match, fixed order). Read: distribution of drafting/coordination load across the named people — tall bars are the usual contacts/authors. Documents whose Contact is nobody on the list are not shown, so bars need not sum to the BSI total."#,
    ),
    (
        "coop",
        r#"Bar chart of co-authored contributions by cooperation partner (co-authors in the Source cell other than the selected source, aliases grouped per config; Huawei and HiSilicon separate). Read: bar length = number of shared documents — the tallest bars are habitual allies, a long tail of 1-2s is incidental co-authorship. This counts shared docs, not influence within them."#,
    ),
    (
        "single-wi",
        r#"Bar chart of the selected source's contributions in one meeting, grouped by work item (clean only). Read: this meeting's work-item focus — tall bars are what this source pushed that week. Compare across meetings (each file is separate) rather than over time in one chart."#,
    ),
    (
        "single-agenda",
        r#"Bar chart of all documents (every source) in one meeting, grouped by agenda item (clean only). Read: the meeting's topic distribution — tall bars are the agenda items that consumed the meeting. Only meaningful per meeting; agenda labels are not comparable as a time series."#,
    ),
    (
        "timeline",
        r#"Animated timeline (GIF), one frame per meeting. Read: in cumulative mode bars only grow and the last frame is the all-time total — watch growth rates and overtakes, not just final heights; in single mode each frame is that meeting alone. Categories, colours and the y-scale are fixed from the final frame (unless settings say otherwise), and categories beyond --top fold into 'Other' (coop: partners below 6 final docs). The sidecar lists the exact settings and per-frame values."#,
    ),
    (
        "meetings_timeline",
        r#"Animated per-meeting volume chart: bars appear meeting by meeting (cumulative-reveal) or one meeting at a time (single mode). Read: in reveal mode, watch the rhythm of new bars — regular heights = steady output, late tall bars = recent surge. The final frame equals the static meetings chart."#,
    ),
    (
        "meetings-positive_timeline",
        r#"Animated per-meeting chart with the positive-outcome share overlaid (yellow), revealed meeting by meeting (cumulative) or per meeting (single). Read: meetings whose yellow share holds up as volume grows are effective; a shrinking yellow fraction over time signals stalling proposals even if counts rise."#,
    ),
    (
        "spec_timeline",
        r#"Animated contributions per specification, accumulating (or per meeting in single mode), stable order/colours. Read: bars that keep growing are durable investments; bars that plateau early were abandoned topics. Overtakes mark shifting priorities between specs."#,
    ),
    (
        "wi_timeline",
        r#"Animated contributions per work item, accumulating (or per meeting). Read: WIs appear, grow and plateau as they live and die — a bar stopping is normal end-of-life, not lost interest. Use single mode to see one meeting's WI load without accumulation hiding it."#,
    ),
    (
        "scas_timeline",
        r#"Animated SCAS contributions per contributor, accumulating (or per meeting). Read: who builds sustained SCAS presence vs one-meeting appearances; overtakes show the SCAS centre of gravity shifting between organisations."#,
    ),
    (
        "delegate_timeline",
        r#"Animated contributions per delegate, accumulating (or per meeting). Read: steadily growing bars = continuous contributors; flat-then-jumping bars = occasional authors. Only listed delegates appear — the chart tracks people, not total volume."#,
    ),
    (
        "coop_timeline",
        r#"Animated co-authored contributions per cooperation partner, accumulating (or per meeting); partners below 6 final docs fold into 'Other'. Read: partners whose bars keep growing are durable alliances; a sudden new bar is a new partnership forming. The final frame matches the static coop chart (plus the <6 tail in 'Other')."#,
    ),
];

/// Look up the exact generic description for a chart/animation class.
///
/// Returns `None` for unknown classes (the legacy Python helper raised
/// `KeyError` when indexing `DESCRIPTIONS` directly).
pub fn description_for(chart_class: &str) -> Option<&'static str> {
    DESCRIPTIONS
        .iter()
        .find(|(key, _)| *key == chart_class)
        .map(|(_, description)| *description)
}
