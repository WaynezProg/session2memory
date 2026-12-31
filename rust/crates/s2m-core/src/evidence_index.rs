//! Shared rules for `evidence/index.jsonl` across imported dates.

use serde_json::{Map, Value};

/// Evidence rows from every imported date share `evidence/index.jsonl`; ids are only
/// unique within one date when import runs without state (`e000001`, ...), so readers
/// must match rows on this field as well as on the id.
pub const EVIDENCE_DATE_FIELD: &str = "import_date";

fn is_truthy_field(row: &Map<String, Value>, field: &str) -> bool {
    match row.get(field) {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// Evidence rows that may belong to `date`, ordered so the best match is last.
///
/// Rows tagged with another `import_date` are excluded. Untagged rows (written before
/// the field existed) come first and rows tagged with `date` after them, so a
/// last-match-wins lookup by id prefers the exact date.
pub fn evidence_rows_for_date(rows: &[Map<String, Value>], date: &str) -> Vec<Map<String, Value>> {
    let mut untagged = Vec::new();
    let mut tagged = Vec::new();
    for row in rows {
        if !is_truthy_field(row, EVIDENCE_DATE_FIELD) {
            untagged.push(row.clone());
        } else if row.get(EVIDENCE_DATE_FIELD).and_then(Value::as_str) == Some(date) {
            tagged.push(row.clone());
        }
    }
    untagged.extend(tagged);
    untagged
}
