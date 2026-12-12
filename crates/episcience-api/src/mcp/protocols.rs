//! `propose_protocol` MCP tool — mirrors `POST /api/v1/eln/protocols`.
//!
//! Phase 8 ELN write parity. Delegates to [`ProtocolRepository::create`] (the
//! same path the REST route uses) and hashes through
//! [`ProtocolContent::content_hash`] (every content field, canonically
//! serialised) as the REST route does, so HTTP and MCP produce byte-identical
//! `content_hash` values for the same input.
//!
//! Auth: `authored_by` is the authenticated caller (`AuthContext.agent_id`);
//! MCP clients cannot author a protocol under another agent's identity.
//!
//! `ProtocolStep` lives in `episcience-core` and does not derive `JsonSchema`,
//! so we mirror it as [`ProtocolStepArg`] here with a `From` impl. Adding
//! `schemars` to `episcience-core` just for this would pull a heavy dep into
//! every downstream crate.

use rmcp::model::{CallToolResult, ContentBlock};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use episcience_core::protocol::normalize_properties;
use episcience_core::{ProtocolContent, ProtocolSections, ProtocolStep, Visibility};
use episcience_db::ProtocolRepository;

use crate::auth::tenancy::RequestedVisibility;
use crate::mcp::errors::{from_api, internal_error, invalid_params, McpError};
use crate::mcp::EpiscienceServer;
use crate::middleware::AuthContext;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProtocolStepArg {
    /// 1-based step ordinal.
    pub order: i32,
    /// Human-readable instruction text for the step.
    pub instruction: String,
    /// Optional planned duration of the step in minutes.
    #[serde(default)]
    pub duration_minutes: Option<f64>,
    /// Optional set-point temperature in degrees Celsius.
    #[serde(default)]
    pub temperature_c: Option<f64>,
    /// Optional free-text notes for the step.
    #[serde(default)]
    pub notes: Option<String>,
}

impl From<ProtocolStepArg> for ProtocolStep {
    fn from(a: ProtocolStepArg) -> Self {
        ProtocolStep {
            order: a.order,
            instruction: a.instruction,
            duration_minutes: a.duration_minutes,
            temperature_c: a.temperature_c,
            notes: a.notes,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProposeProtocolArgs {
    /// Human-readable protocol title (non-empty).
    #[schemars(description = "Protocol title (required, non-empty)")]
    pub title: String,

    /// Ordered list of steps (`order`, `instruction`, optional
    /// `duration_minutes` / `temperature_c` / `notes`).
    #[schemars(description = "Ordered list of protocol steps")]
    pub steps: Vec<ProtocolStepArg>,

    /// Equipment names required by the protocol (free-form strings).
    #[schemars(description = "Equipment names required by the protocol")]
    #[serde(default)]
    pub equipment: Vec<String>,

    /// Optional free-text safety notes.
    #[schemars(description = "Free-text safety notes")]
    #[serde(default)]
    pub safety_notes: Option<String>,

    /// Optional id of a prior protocol this one supersedes. The new
    /// protocol's `version` is `prior.version + 1`.
    #[schemars(description = "Optional id of prior protocol this supersedes")]
    #[serde(default)]
    pub supersedes: Option<Uuid>,

    /// Tag-style labels for the protocol.
    #[schemars(description = "Tag-style labels")]
    #[serde(default)]
    pub labels: Vec<String>,

    /// Free-form JSON properties.
    #[schemars(description = "Free-form JSON properties object")]
    #[serde(default)]
    pub properties: serde_json::Value,

    /// Structured sections, as on `POST /api/v1/eln/protocols`: a JSON
    /// object whose string values under `overview`, `planning`,
    /// `implementation`, `interpretation` and `validation` are stored as
    /// named sections; other string-valued keys are kept under `extras` and
    /// listed in the result's `off_vocab_sections`.
    #[schemars(
        description = "Optional sections object: string values for overview, planning, implementation, interpretation, validation; other string keys are kept under extras and reported in off_vocab_sections"
    )]
    #[serde(default)]
    pub sections: Option<serde_json::Value>,

    /// `public` (default) or `group` (`private` is its alias): a `group`
    /// protocol is readable only by members of its owner group. A new
    /// version of a `group` protocol is `group` regardless. `shared` is
    /// retired.
    #[schemars(
        description = "Visibility: public | group (\"private\" = group). Default: public. A group protocol is readable only by members of its owner group; a new version of a group protocol stays group in its predecessor's group."
    )]
    #[serde(default)]
    pub visibility: Option<String>,

    /// The owning group (a group the caller may write). Default: the
    /// caller's own default group. A new version (`supersedes`) is owned by
    /// its predecessor's group; naming another group is refused.
    #[schemars(
        description = "Optional owner group id (a group the caller may write); default: the caller's own group. A new version (supersedes) is owned by its predecessor's group; naming another group is refused."
    )]
    #[serde(default)]
    pub owner_group_id: Option<Uuid>,
}

#[derive(Debug, Serialize)]
pub struct ProposeProtocolResult {
    pub id: Uuid,
    pub version: i32,
    pub content_hash: String,
    /// Off-vocabulary section keys kept under `sections.extras` (the REST
    /// route reports these in its warning header). Omitted when empty.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub off_vocab_sections: Vec<String>,
}

pub async fn handle(
    server: &EpiscienceServer,
    auth: &AuthContext,
    viewer: &epigraph_db::Viewer,
    args: ProposeProtocolArgs,
) -> Result<CallToolResult, McpError> {
    if args.title.trim().is_empty() {
        return Err(invalid_params("title cannot be empty"));
    }

    let visibility = match args.visibility.as_deref() {
        None => Visibility::Public,
        Some(v) => RequestedVisibility::parse(v)
            .map_err(invalid_params)?
            .resolve()
            .map_err(from_api)?,
    };

    let steps: Vec<ProtocolStep> = args.steps.into_iter().map(Into::into).collect();

    let properties = normalize_properties(args.properties);

    // Parsed exactly as the REST route parses its `sections` body field.
    let raw_sections = args.sections.unwrap_or_else(|| serde_json::json!({}));
    let (sections, off_vocab_sections) = ProtocolSections::from_value(&raw_sections);

    // The same canonical hash of every content field as the HTTP route, over
    // the values as stored: identical input, identical content_hash.
    let hash = ProtocolContent {
        title: &args.title,
        steps: &steps,
        equipment: &args.equipment,
        safety_notes: args.safety_notes.as_deref(),
        supersedes: args.supersedes,
        labels: &args.labels,
        properties: &properties,
        sections: &sections,
    }
    .content_hash();

    let mut tx = server
        .db
        .write_as(viewer)
        .await
        .map_err(crate::mcp::from_refusal)?;
    let owner = crate::auth::tenancy::protocol_ownership(
        &mut tx,
        viewer,
        args.supersedes,
        args.owner_group_id,
        visibility,
    )
    .await
    .map_err(from_api)?;

    let protocol = ProtocolRepository::create(
        &mut tx,
        &args.title,
        auth.agent_id,
        &steps,
        &args.equipment,
        args.safety_notes.as_deref(),
        args.supersedes,
        &args.labels,
        &properties,
        &hash[..],
        &sections,
        owner,
    )
    .await
    .map_err(|e| from_api(e.into()))?;

    tx.commit().await.map_err(internal_error)?;

    let body = ProposeProtocolResult {
        id: protocol.id,
        version: protocol.version,
        content_hash: hex::encode(&protocol.content_hash),
        off_vocab_sections,
    };
    let text = serde_json::to_string_pretty(&body).map_err(internal_error)?;
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}
