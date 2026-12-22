//! Graph analytics: organisation co-presence, betweenness, group bridges and
//! organisation lift, ported from `gpp_stats/analytics/graph.py` (P4-12).
//!
//! All graph builders use confirmed participation (`presence_confirmed = 1`)
//! in non-cancelled meetings, covering both physical and remote presence.
//! Legacy insertion-order ties are made deterministic as documented on each
//! function.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use rusqlite::Connection;

use super::shared::{round_to, AnalyticsError};

/// Default minimum confirmed attendance rows for [`org_graph`] nodes.
pub const ORG_GRAPH_DEFAULT_MIN_DELEGATES: i64 = 10;
/// Default number of top organisations kept by [`org_lift`].
pub const ORG_LIFT_DEFAULT_TOP_N: usize = 30;
/// Default minimum shared meetings for [`org_lift`] pairs.
pub const ORG_LIFT_DEFAULT_MIN_CO: i64 = 10;
/// Maximum length of the reported `top_orgs`/`labels` lists in [`org_lift`].
pub const ORG_LIFT_TOP_ORGS_LIMIT: usize = 20;

/// Symmetric organisation co-presence adjacency with meeting counts.
pub type OrgAdjacency = BTreeMap<i64, BTreeMap<i64, i64>>;

/// One working-group pair bridge count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupBridgeRow {
    /// First group code (`group_a <= group_b`).
    pub group_a: String,
    /// Second group code (`group_a <= group_b`).
    pub group_b: String,
    /// Distinct people who attended both groups.
    pub people: i64,
    /// Distinct people who attended `group_a`.
    pub people_a: i64,
    /// Distinct people who attended `group_b`.
    pub people_b: i64,
}

/// One organisation pair in the lift report.
#[derive(Debug, Clone, PartialEq)]
pub struct OrgLiftRow {
    /// First organisation display name (or its id as a string if absent).
    pub org_a: String,
    /// Second organisation display name (or its id as a string if absent).
    pub org_b: String,
    /// Relevant meetings attended by the first organisation.
    pub meetings_a: i64,
    /// Relevant meetings attended by the second organisation.
    pub meetings_b: i64,
    /// Relevant meetings attended by both.
    pub shared: i64,
    /// Co-presence lift rounded to 2 decimals.
    pub lift: f64,
    /// Jaccard similarity rounded to 3 decimals.
    pub jaccard: f64,
}

/// Organisation co-presence lift report.
#[derive(Debug, Clone, PartialEq)]
pub struct OrgLift {
    /// Up to [`ORG_LIFT_TOP_ORGS_LIMIT`] kept organisations sorted by
    /// relevant-meeting count descending.
    pub top_orgs: Vec<i64>,
    /// Labels parallel to `top_orgs`.
    pub labels: Vec<String>,
    /// Symmetric unrounded lift keyed by both `(a, b)` and `(b, a)` for
    /// pairs passing `min_co`.
    pub matrix: BTreeMap<(i64, i64), f64>,
    /// Pairs passing `min_co`, sorted by rounded lift descending.
    pub rows: Vec<OrgLiftRow>,
}

/// Organisation co-presence graph.
///
/// Counts confirmed attendance rows per `(meeting, hiring_org)` and keeps
/// organisations whose total confirmed attendance rows are at least
/// `min_delegates`. For each meeting, every pair of kept organisations gets a
/// symmetric edge weight of `+1` (meeting count; multiple attendance rows from
/// one organisation in a meeting still count once per meeting). Organisations
/// without any kept co-attendee are omitted, matching the legacy sparse dict.
pub fn org_graph(conn: &Connection, min_delegates: i64) -> Result<OrgAdjacency, AnalyticsError> {
    let mut statement = conn.prepare(
        "SELECT m.meeting_id, a.hiring_org_id, COUNT(*)\n\
         FROM attendance a\n\
         JOIN meeting m ON m.meeting_id = a.meeting_id\n\
         WHERE m.cancelled = 0 AND a.presence_confirmed = 1\n\
         GROUP BY m.meeting_id, a.hiring_org_id",
    )?;
    let mapped = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    let mut counts: Vec<(i64, i64, i64)> = Vec::new();
    for row in mapped {
        counts.push(row?);
    }

    let mut totals: BTreeMap<i64, i64> = BTreeMap::new();
    for (_, org, count) in &counts {
        *totals.entry(*org).or_insert(0) += *count;
    }
    let keep: BTreeSet<i64> = totals
        .iter()
        .filter(|(_, total)| **total >= min_delegates)
        .map(|(org, _)| *org)
        .collect();

    let mut by_meeting: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
    for (meeting, org, _) in &counts {
        if keep.contains(org) {
            by_meeting.entry(*meeting).or_default().insert(*org);
        }
    }

    let mut adjacency: OrgAdjacency = BTreeMap::new();
    for orgs in by_meeting.values() {
        let list: Vec<i64> = orgs.iter().copied().collect();
        for left_index in 0..list.len() {
            for right_index in (left_index + 1)..list.len() {
                let left = list[left_index];
                let right = list[right_index];
                *adjacency.entry(left).or_default().entry(right).or_insert(0) += 1;
                *adjacency.entry(right).or_default().entry(left).or_insert(0) += 1;
            }
        }
    }
    Ok(adjacency)
}

/// Brandes betweenness centrality for an unweighted undirected graph.
///
/// Edge weights are ignored, as in legacy. Scores are divided by two for the
/// undirected convention. Adjacency is assumed symmetric with nodes keyed in
/// `adjacency`; neighbour ids without a matching node key are ignored rather
/// than panicking.
pub fn betweenness(adjacency: &OrgAdjacency) -> BTreeMap<i64, f64> {
    let nodes: Vec<i64> = adjacency.keys().copied().collect();
    let index: BTreeMap<i64, usize> = nodes
        .iter()
        .enumerate()
        .map(|(position, node)| (*node, position))
        .collect();
    let neighbors: Vec<Vec<usize>> = nodes
        .iter()
        .map(|node| {
            adjacency
                .get(node)
                .map(|neighbors| {
                    neighbors
                        .keys()
                        .filter_map(|neighbor| index.get(neighbor).copied())
                        .collect()
                })
                .unwrap_or_default()
        })
        .collect();

    let node_count = nodes.len();
    let mut centrality = vec![0.0_f64; node_count];
    for source in 0..node_count {
        let mut stack: Vec<usize> = Vec::with_capacity(node_count);
        let mut predecessors: Vec<Vec<usize>> = vec![Vec::new(); node_count];
        let mut path_counts = vec![0.0_f64; node_count];
        let mut distances = vec![-1_i64; node_count];
        path_counts[source] = 1.0;
        distances[source] = 0;
        let mut queue = VecDeque::new();
        queue.push_back(source);

        while let Some(vertex) = queue.pop_front() {
            stack.push(vertex);
            for &neighbor in &neighbors[vertex] {
                if distances[neighbor] < 0 {
                    distances[neighbor] = distances[vertex] + 1;
                    queue.push_back(neighbor);
                }
                if distances[neighbor] == distances[vertex] + 1 {
                    path_counts[neighbor] += path_counts[vertex];
                    predecessors[neighbor].push(vertex);
                }
            }
        }

        let mut dependencies = vec![0.0_f64; node_count];
        while let Some(vertex) = stack.pop() {
            for &predecessor in &predecessors[vertex] {
                if path_counts[vertex] != 0.0 {
                    dependencies[predecessor] += path_counts[predecessor] / path_counts[vertex]
                        * (1.0 + dependencies[vertex]);
                }
            }
            if vertex != source {
                centrality[vertex] += dependencies[vertex];
            }
        }
    }

    nodes
        .into_iter()
        .zip(centrality)
        .map(|(node, value)| (node, value / 2.0))
        .collect()
}

/// Distinct people bridging each pair of working groups.
///
/// Groups are sorted within each person's set, so `group_a <= group_b` and
/// pair counts are unique. Rows are sorted by `people` descending; ties keep
/// the first-seen insertion order (people ordered by `person_id` ascending,
/// combinations lexicographic), matching deterministic legacy `most_common`.
/// `people_a`/`people_b` count distinct people attending each group.
pub fn group_bridges(conn: &Connection) -> Result<Vec<GroupBridgeRow>, AnalyticsError> {
    let mut statement = conn.prepare(
        "SELECT a.person_id, m.group_code, COUNT(*) AS n\n\
         FROM attendance a\n\
         JOIN meeting m ON m.meeting_id = a.meeting_id\n\
         WHERE m.cancelled = 0 AND a.presence_confirmed = 1\n\
         GROUP BY a.person_id, m.group_code\n\
         ORDER BY a.person_id, m.group_code",
    )?;
    let mapped = statement.query_map([], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
    })?;
    let mut by_person: BTreeMap<i64, BTreeSet<String>> = BTreeMap::new();
    let mut group_people: BTreeMap<String, i64> = BTreeMap::new();
    for row in mapped {
        let (person_id, group_code) = row?;
        let group = group_code.unwrap_or_default();
        by_person
            .entry(person_id)
            .or_default()
            .insert(group.clone());
        *group_people.entry(group).or_insert(0) += 1;
    }

    let mut pair_counts: BTreeMap<(String, String), i64> = BTreeMap::new();
    let mut pair_order: Vec<(String, String)> = Vec::new();
    for groups in by_person.values() {
        let list: Vec<String> = groups.iter().cloned().collect();
        for left_index in 0..list.len() {
            for right_index in (left_index + 1)..list.len() {
                let pair = (list[left_index].clone(), list[right_index].clone());
                let count = pair_counts.entry(pair.clone()).or_insert(0);
                if *count == 0 {
                    pair_order.push(pair);
                }
                *count += 1;
            }
        }
    }

    let mut rows: Vec<GroupBridgeRow> = pair_order
        .iter()
        .map(|(group_a, group_b)| GroupBridgeRow {
            group_a: group_a.clone(),
            group_b: group_b.clone(),
            people: pair_counts
                .get(&(group_a.clone(), group_b.clone()))
                .copied()
                .unwrap_or(0),
            people_a: group_people.get(group_a).copied().unwrap_or(0),
            people_b: group_people.get(group_b).copied().unwrap_or(0),
        })
        .collect();
    rows.sort_by_key(|row| std::cmp::Reverse(row.people));
    Ok(rows)
}

/// Co-presence lift and Jaccard similarity for the largest organisations.
///
/// - `keep` takes the `top_n` organisations ranked by number of confirmed
///   meetings, ties broken by `org_id` ascending (legacy `most_common` order).
/// - Relevant meetings are those attended by any kept organisation.
/// - Pairs with fewer than `min_co` shared relevant meetings are omitted from
///   both `rows` and `matrix`; matrix values are unrounded, symmetric lift.
/// - `rows` are sorted by rounded lift descending, ties by `(org_id_a,
///   org_id_b)` ascending (the legacy combination order).
/// - `top_orgs` sorts the kept organisations by relevant-meeting count
///   descending, ties keeping the meeting-count ranking above, truncated to
///   [`ORG_LIFT_TOP_ORGS_LIMIT`]; `labels` are parallel names from `org` with
///   the numeric id as fallback.
pub fn org_lift(conn: &Connection, top_n: usize, min_co: i64) -> Result<OrgLift, AnalyticsError> {
    let mut meeting_orgs: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
    {
        let mut statement = conn.prepare(
            "SELECT DISTINCT a.meeting_id, a.hiring_org_id\n\
             FROM attendance a\n\
             JOIN meeting m ON m.meeting_id = a.meeting_id\n\
             WHERE m.cancelled = 0 AND a.presence_confirmed = 1\n\
             ORDER BY a.meeting_id, a.hiring_org_id",
        )?;
        let mapped =
            statement.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?;
        for row in mapped {
            let (meeting_id, org_id) = row?;
            meeting_orgs.entry(meeting_id).or_default().insert(org_id);
        }
    }

    let mut org_meetings: BTreeMap<i64, i64> = BTreeMap::new();
    for orgs in meeting_orgs.values() {
        for org in orgs {
            *org_meetings.entry(*org).or_insert(0) += 1;
        }
    }
    let mut ranked: Vec<(i64, i64)> = org_meetings
        .iter()
        .map(|(org, count)| (*org, *count))
        .collect();
    ranked.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    let keep: Vec<i64> = ranked.into_iter().take(top_n).map(|(org, _)| org).collect();
    let keep_set: BTreeSet<i64> = keep.iter().copied().collect();

    let mut names: BTreeMap<i64, String> = BTreeMap::new();
    {
        let mut statement = conn.prepare("SELECT org_id, canonical_name FROM org")?;
        let mapped = statement.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in mapped {
            let (org_id, name) = row?;
            names.insert(org_id, name);
        }
    }

    let relevant: Vec<&BTreeSet<i64>> = meeting_orgs
        .values()
        .filter(|orgs| orgs.iter().any(|org| keep_set.contains(org)))
        .collect();
    let total = relevant.len() as f64;

    let mut na: BTreeMap<i64, i64> = keep.iter().map(|org| (*org, 0)).collect();
    for orgs in &relevant {
        for org in *orgs {
            if let Some(count) = na.get_mut(org) {
                *count += 1;
            }
        }
    }

    let mut co: BTreeMap<(i64, i64), i64> = BTreeMap::new();
    for orgs in &relevant {
        let present: Vec<i64> = orgs
            .iter()
            .copied()
            .filter(|org| keep_set.contains(org))
            .collect();
        for left_index in 0..present.len() {
            for right_index in (left_index + 1)..present.len() {
                *co.entry((present[left_index], present[right_index]))
                    .or_insert(0) += 1;
            }
        }
    }

    let mut sorted_keep = keep.clone();
    sorted_keep.sort_unstable();
    let mut matrix: BTreeMap<(i64, i64), f64> = BTreeMap::new();
    let mut intermediate: Vec<(i64, i64, OrgLiftRow)> = Vec::new();
    for left_index in 0..sorted_keep.len() {
        for right_index in (left_index + 1)..sorted_keep.len() {
            let left = sorted_keep[left_index];
            let right = sorted_keep[right_index];
            let shared = co.get(&(left, right)).copied().unwrap_or(0);
            if shared < min_co {
                continue;
            }
            let meetings_a = na.get(&left).copied().unwrap_or(0);
            let meetings_b = na.get(&right).copied().unwrap_or(0);
            let shared_measure = shared as f64;
            let left_measure = meetings_a as f64;
            let right_measure = meetings_b as f64;
            let lift = if left_measure != 0.0 && right_measure != 0.0 {
                shared_measure * total / (left_measure * right_measure)
            } else {
                0.0
            };
            let union = left_measure + right_measure - shared_measure;
            let jaccard = if union != 0.0 {
                shared_measure / union
            } else {
                0.0
            };
            matrix.insert((left, right), lift);
            matrix.insert((right, left), lift);
            let name_left = names
                .get(&left)
                .cloned()
                .unwrap_or_else(|| left.to_string());
            let name_right = names
                .get(&right)
                .cloned()
                .unwrap_or_else(|| right.to_string());
            intermediate.push((
                left,
                right,
                OrgLiftRow {
                    org_a: name_left,
                    org_b: name_right,
                    meetings_a,
                    meetings_b,
                    shared,
                    lift: round_to(lift, 2),
                    jaccard: round_to(jaccard, 3),
                },
            ));
        }
    }
    intermediate.sort_by(|left, right| {
        right
            .2
            .lift
            .partial_cmp(&left.2.lift)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| left.0.cmp(&right.0))
            .then_with(|| left.1.cmp(&right.1))
    });
    let rows: Vec<OrgLiftRow> = intermediate.into_iter().map(|(_, _, row)| row).collect();

    let mut top_orgs = keep;
    top_orgs.sort_by(|left, right| {
        let left_meetings = na.get(left).copied().unwrap_or(0);
        let right_meetings = na.get(right).copied().unwrap_or(0);
        right_meetings.cmp(&left_meetings)
    });
    top_orgs.truncate(ORG_LIFT_TOP_ORGS_LIMIT);
    let labels: Vec<String> = top_orgs
        .iter()
        .map(|org| names.get(org).cloned().unwrap_or_else(|| org.to_string()))
        .collect();

    Ok(OrgLift {
        top_orgs,
        labels,
        matrix,
        rows,
    })
}
