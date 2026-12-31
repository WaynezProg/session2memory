use sha2::{Digest, Sha256};

fn prefixed_digest(prefix: &str, raw: &str, hex_len: usize) -> String {
    let mut hasher = Sha256::new();
    hasher.update(raw.as_bytes());
    let digest = hex::encode(hasher.finalize());
    format!("{prefix}{}", &digest[..hex_len])
}

pub fn evidence_id_for(tool: &str, session_id: &str, start: i64, end: i64, digest: &str) -> String {
    let start_s = start.to_string();
    let end_s = end.to_string();
    let raw = [tool, session_id, &start_s, &end_s, digest].join("\0");
    prefixed_digest("e_", &raw, 12)
}

pub fn candidate_id_for(
    workspace_id: &str,
    kind: &str,
    text_normalized: &str,
    message_digest: &str,
) -> String {
    let raw = [workspace_id, kind, text_normalized, message_digest].join("\0");
    prefixed_digest("c_", &raw, 12)
}

pub fn review_id_for(candidate_id: &str) -> String {
    prefixed_digest("r_", candidate_id, 16)
}

pub fn memory_entry_id_for(workspace_id: &str, evidence_id: &str, review_ref: &str) -> String {
    let raw = [workspace_id, evidence_id, review_ref].join("\0");
    prefixed_digest("m_", &raw, 12)
}
