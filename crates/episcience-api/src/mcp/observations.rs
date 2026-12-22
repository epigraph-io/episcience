//! `add_observation` MCP tool — mirrors
//! `POST /api/v1/eln/samples/:id/observations`.
//!
//! Phase 8 ELN write parity. Delegates to
//! [`SampleRepository::add_observation`], the same helper the HTTP route
//! refactor calls. Records a signed `claims` row at `truth_value=0.5`, a
//! signed `evidence` row and a `sample_claims` link row in one transaction.
//! Refused while the server has no signing key (`EPISCIENCE_SIGNING_KEY`).
//!
//! Auth: the claim's `agent_id` is the authenticated caller
//! (`AuthContext.agent_id`); MCP clients cannot post an observation under
//! another agent's identity.

use rmcp::model::{CallToolResult, ContentBlock};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use episcience_db::SampleRepository;

use crate::mcp::errors::{internal_error, invalid_params, invalid_request, McpError};
use crate::mcp::EpiscienceServer;
use crate::middleware::AuthContext;

const DEFAULT_RELATIONSHIP: &str = "observation";

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AddObservationArgs {
    /// Target sample id. Must already exist.
    #[schemars(description = "Target sample id (must already exist)")]
    pub sample_id: Uuid,

    /// Free-text observation content. Becomes the `claims.content` value.
    #[schemars(description = "Free-text observation content (non-empty)")]
    pub content: String,

    /// Edge label written into `sample_claims.relationship`: one of
    /// `observation` (the default), `measurement`, `characterization` or
    /// `preparation_note`. The `sample_claims_relationship_check` constraint
    /// refuses any other value.
    // No `#[schemars(description)]`: this doc comment is the description MCP
    // clients see, so the help and the rustdoc cannot drift apart.
    #[serde(default)]
    pub relationship: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct AddObservationResult {
    pub claim_id: Uuid,
    /// The signed evidence row naming the observer and the sample.
    pub evidence_id: Uuid,
    pub sample_id: Uuid,
    pub relationship: String,
}

pub async fn handle(
    server: &EpiscienceServer,
    auth: &AuthContext,
    viewer: &epigraph_db::Viewer,
    args: AddObservationArgs,
) -> Result<CallToolResult, McpError> {
    if args.content.trim().is_empty() {
        return Err(invalid_params("content cannot be empty"));
    }

    // The caller must be able to write the sample's owner group. A sample it
    // cannot write gets the same answer as a missing one (mirrors the HTTP
    // route's 404).
    let mut tx = server
        .db
        .write_as(viewer)
        .await
        .map_err(crate::mcp::from_refusal)?;
    let sample = SampleRepository::get_writable(&mut *tx, args.sample_id, viewer)
        .await
        .map_err(|e| match e {
            episcience_db::errors::DbError::NotFound { .. } => {
                invalid_request(format!("sample {} not found", args.sample_id))
            }
            other => internal_error(format!("sample lookup: {other}")),
        })?;
    let decl = crate::auth::tenancy::observation_decl(&mut tx, viewer, &sample)
        .await
        .map_err(crate::mcp::errors::from_api)?;

    let relationship = args
        .relationship
        .unwrap_or_else(|| DEFAULT_RELATIONSHIP.to_string());

    let signer = server.record_signer.as_ref().ok_or_else(|| {
        crate::mcp::errors::from_api(crate::errors::ApiError::ServiceUnavailable(
            crate::config::SIGNING_KEY_MISSING.into(),
        ))
    })?;

    let recorded = SampleRepository::add_observation(
        &mut tx,
        args.sample_id,
        auth.agent_id,
        &args.content,
        &relationship,
        decl,
        signer,
    )
    .await
    .map_err(|e| crate::mcp::errors::from_api(e.into()))?;

    tx.commit().await.map_err(internal_error)?;

    let body = AddObservationResult {
        claim_id: recorded.claim_id,
        evidence_id: recorded.evidence_id,
        sample_id: args.sample_id,
        relationship,
    };
    let text = serde_json::to_string_pretty(&body).map_err(internal_error)?;
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::AddObservationArgs;

    /// The values `sample_claims_relationship_check` accepts, read from the
    /// schema baseline so the test cannot agree with the help by copying it.
    fn relationship_check_values() -> BTreeSet<String> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../migrations/5032_legacy_baseline.sql");
        let baseline = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        let line = baseline
            .lines()
            .find(|l| l.contains("CONSTRAINT sample_claims_relationship_check CHECK"))
            .expect("the baseline defines sample_claims_relationship_check");
        let values: BTreeSet<String> = line
            .split('\'')
            .skip(1)
            .step_by(2)
            .map(str::to_string)
            .collect();
        assert!(values.len() >= 2, "parsed too few values from `{line}`");
        values
    }

    /// The `relationship` argument's description as an MCP client sees it.
    fn relationship_help() -> String {
        let schema = serde_json::to_value(schemars::schema_for!(AddObservationArgs))
            .expect("the schema serializes");
        schema["properties"]["relationship"]["description"]
            .as_str()
            .expect("relationship has a description")
            .to_string()
    }

    /// Whole `[a-z_]+` words, so `preparation_note` does not count as `note`.
    fn tokens(text: &str) -> BTreeSet<&str> {
        text.split(|c: char| !(c.is_ascii_lowercase() || c == '_'))
            .filter(|t| !t.is_empty())
            .collect()
    }

    #[test]
    fn relationship_help_offers_every_value_the_check_accepts_and_not_note() {
        let help = relationship_help();
        let words = tokens(&help);
        for value in relationship_check_values() {
            assert!(
                words.contains(value.as_str()),
                "the relationship help omits `{value}`, which the CHECK accepts: {help}"
            );
        }
        assert!(
            !words.contains("note"),
            "the relationship help offers `note`, which the CHECK refuses: {help}"
        );
    }
}
