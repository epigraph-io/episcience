//! Notebook entries, and plan-vs-actual notebook pages ([`page`]).

pub mod page;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A notebook entry — thin wrapper around an EpiGraph claim with ELN context.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotebookEntry {
    /// The underlying EpiGraph claim ID.
    pub claim_id: Uuid,
    /// Human-readable title for the entry.
    pub title: Option<String>,
    /// The agent who authored this entry.
    pub author_id: Uuid,
    /// Optional linked sample.
    pub sample_id: Option<Uuid>,
    /// Entry content (mirrors claim content).
    pub content: String,
    /// Signature meaning (authored, witnessed, approved, etc.)
    pub signature_meaning: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
    use super::NotebookEntry;

    fn entry_json() -> serde_json::Value {
        serde_json::json!({
            "claim_id": "0193a2c1-0000-7000-8000-000000000001",
            "title": "AFM scan",
            "author_id": "0193a2c1-0000-7000-8000-000000000002",
            "sample_id": null,
            "content": "87% well-formed tiles",
            "signature_meaning": "authored",
            "created_at": "2026-01-01T00:00:00Z"
        })
    }

    // Every field a notebook entry carries is one something fills or stores.
    // `protocol_id` was neither (backlog e43d4e41): no column holds it and no
    // code set it, so it is not part of the type.
    #[test]
    fn a_notebook_entry_serializes_only_fields_that_are_filled() {
        let entry: NotebookEntry = serde_json::from_value(entry_json()).expect("an entry");
        let value = serde_json::to_value(&entry).expect("serializes");
        let mut keys: Vec<&str> = value
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "author_id",
                "claim_id",
                "content",
                "created_at",
                "sample_id",
                "signature_meaning",
                "title"
            ]
        );
    }

    // JSON written while the field existed still reads: serde ignores the
    // unknown `protocol_id` key.
    #[test]
    fn an_entry_written_with_protocol_id_still_deserializes() {
        let mut old = entry_json();
        old["protocol_id"] = serde_json::json!("0193a2c1-0000-7000-8000-000000000003");
        let entry: NotebookEntry = serde_json::from_value(old).expect("an older entry reads");
        assert_eq!(entry.content, "87% well-formed tiles");
    }
}
