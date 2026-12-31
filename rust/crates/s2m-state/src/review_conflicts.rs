//! Review conflict detection and resolution policies.
//!
//! Mirrors Python's `src/session2memory/review_conflicts.py`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::str::FromStr;

use s2m_core::review_normalize::normalize_review_text;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConflictResolve {
    #[serde(rename = "keep-new")]
    KeepNew,
    #[serde(rename = "keep-old")]
    KeepOld,
    #[serde(rename = "skip")]
    Skip,
}

impl ConflictResolve {
    pub fn as_str(self) -> &'static str {
        match self {
            ConflictResolve::KeepNew => "keep-new",
            ConflictResolve::KeepOld => "keep-old",
            ConflictResolve::Skip => "skip",
        }
    }
}

impl FromStr for ConflictResolve {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "keep-new" => Ok(ConflictResolve::KeepNew),
            "keep-old" => Ok(ConflictResolve::KeepOld),
            "skip" => Ok(ConflictResolve::Skip),
            other => Err(format!("invalid conflict resolve mode: {other}")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictGroup {
    pub conflict_id: String,
    pub workspace_id: String,
    pub kind: String,
    pub normalized_text: String,
    pub review_ids: Vec<String>,
    pub evidence_ids: Vec<String>,
}

type ConflictBucketKey = (String, String, String);

pub fn find_conflicts(rows: &[Map<String, Value>]) -> Vec<ConflictGroup> {
    let mut buckets: BTreeMap<ConflictBucketKey, Vec<&Map<String, Value>>> = BTreeMap::new();
    for row in rows {
        if row.get("durable_suggestion") != Some(&Value::Bool(true)) {
            continue;
        }
        let ws = val_str(row.get("workspace_id"));
        let kind = val_str(row.get("kind"));
        let norm = normalize_review_text(&val_str(row.get("text")));
        buckets.entry((ws, kind, norm)).or_default().push(row);
    }

    let mut groups = Vec::new();
    let mut index = 1usize;
    for ((workspace_id, kind, normalized_text), members) in buckets {
        let evidence_set: BTreeSet<String> = members
            .iter()
            .map(|r| val_str(r.get("evidence_id")))
            .collect();
        if evidence_set.len() < 2 {
            continue;
        }
        let review_ids: Vec<String> = members.iter().map(|r| val_str(r.get("id"))).collect();
        groups.push(ConflictGroup {
            conflict_id: format!("c{index:04}"),
            workspace_id,
            kind,
            normalized_text,
            review_ids,
            evidence_ids: evidence_set.into_iter().collect(),
        });
        index += 1;
    }
    groups
}

pub fn winners_for_resolve(
    groups: &[ConflictGroup],
    rows: &[Map<String, Value>],
    resolve: ConflictResolve,
    existing_memory_text: &str,
) -> BTreeSet<String> {
    let row_by_id: HashMap<String, &Map<String, Value>> =
        rows.iter().map(|r| (val_str(r.get("id")), r)).collect();
    let mut winners = BTreeSet::new();
    for group in groups {
        let members: Vec<&Map<String, Value>> = group
            .review_ids
            .iter()
            .filter_map(|id| row_by_id.get(id).copied())
            .collect();
        if members.is_empty() {
            continue;
        }
        match resolve {
            ConflictResolve::Skip => continue,
            ConflictResolve::KeepNew => {
                if let Some(winner) = members.iter().max_by_key(|r| review_sort_key(r)) {
                    winners.insert(val_str(winner.get("id")));
                }
            }
            ConflictResolve::KeepOld => {
                let in_memory: Vec<&&Map<String, Value>> = members
                    .iter()
                    .filter(|m| {
                        let norm = normalize_review_text(&val_str(m.get("text")));
                        existing_memory_text.contains(&norm)
                    })
                    .collect();
                let winner = if !in_memory.is_empty() {
                    in_memory
                        .into_iter()
                        .min_by_key(|r| review_sort_key(r))
                        .copied()
                } else {
                    members
                        .iter()
                        .min_by_key(|r| review_sort_key(r))
                        .copied()
                };
                if let Some(w) = winner {
                    winners.insert(val_str(w.get("id")));
                }
            }
        }
    }
    winners
}

pub fn blocked_without_resolve(
    groups: &[ConflictGroup],
    resolve: Option<ConflictResolve>,
) -> bool {
    !groups.is_empty() && resolve.is_none()
}

fn review_sort_key(row: &Map<String, Value>) -> (String, String) {
    (val_str(row.get("id")), val_str(row.get("evidence_id")))
}

fn val_str(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}
