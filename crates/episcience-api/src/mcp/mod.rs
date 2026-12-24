//! Episcience MCP server — exposes the synthesis pipeline as MCP tools.
//!
//! Phase 3 Tasks 3.6 / 3.7 / 3.8: a thin MCP wrapper around the same
//! repositories the REST routes call (`syntheses`, `synthesis_jobs`,
//! `synthesis_embeddings`). Tools mirror the REST surface:
//!
//!  - `synthesize` — `POST /syntheses` (with optional poll-to-completion).
//!  - `recall_synthesis` — `POST /syntheses/search`.
//!  - `get_synthesis` — `GET /syntheses/{id}`.
//!  - `list_syntheses` — `GET /syntheses`.
//!  - `wiki_generate_article` — a `wiki_article` synthesis for one theme
//!    (wiki Phase B; no REST twin).
//!
//! The reference implementation is `epigraph-mcp` in the upstream EpiGraph
//! workspace — single `#[tool_router] impl` block, free-function delegate
//! handlers, `CallToolResult::success(vec![ContentBlock::text(json)])` returns,
//! `McpError = ErrorData` alias.
//!
//! Identity: every tool acts as the AUTHENTICATED CALLER. On the HTTP
//! transport `http::bearer_auth_middleware` validates the bearer and attaches
//! an [`http::McpCaller`]; [`ServerHandler::call_tool`] (below) refuses a call
//! with no caller, no `agent_id` or no scope for the tool, then hands the
//! tool an [`AuthContext`] through rmcp's `Extensions`. There is no server-wide
//! service identity: a stdio session or an unauthenticated development HTTP
//! session can list tools but cannot call one.

use std::path::PathBuf;
use std::sync::Arc;

use axum::http::request::Parts;
use episcience_db::tenancy::{EpiscienceDb, RequestRefusal};
use rmcp::handler::server::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::*;
use rmcp::{tool, tool_router, ServerHandler};

use epigraph_embeddings::EmbeddingService;

pub mod blobs;
pub mod countersigns;
pub mod errors;
pub mod figures;
pub mod http;
pub mod list_countersignatures;
pub mod observations;
pub mod protocols;
pub mod queries;
pub mod synthesize;
pub mod wiki;

use crate::auth::scopes::mcp_required_scope;
use crate::mcp::blobs::{AttachBlobArgs, RegisterExternalBlobArgs};
use crate::mcp::countersigns::CountersignArgs;
use crate::mcp::errors::{invalid_request, McpError};
use crate::mcp::figures::{AttachFigureArgs, ListFiguresArgs};
use crate::mcp::http::{
    KernelAudienceOnCall, McpCaller, TokenAudience, EXTENSION_AUDIENCE, EXTENSION_AUDIENCE_REQUIRED,
};
use crate::mcp::list_countersignatures::ListCountersignaturesArgs;
use crate::mcp::observations::AddObservationArgs;
use crate::mcp::protocols::ProposeProtocolArgs;
use crate::mcp::queries::{GetSynthesisArgs, ListSynthesesArgs, RecallSynthesisArgs};
use crate::mcp::synthesize::SynthesizeArgs;
use crate::mcp::wiki::WikiGenerateArticleArgs;
use crate::middleware::{AuthContext, CallerViewer, INSUFFICIENT_SCOPE, PRINCIPAL_REQUIRED};

/// Conservative default cap for `attach_blob` payloads when the caller
/// doesn't pass an explicit `EPISCIENCE_MAX_UPLOAD_BYTES`. Mirrors the
/// `bin/server.rs` default so HTTP and MCP enforce the same ceiling.
pub const DEFAULT_MAX_UPLOAD_BYTES: usize = 25 * 1024 * 1024;

/// MCP server for the EpiScience synthesis pipeline.
///
/// All shared mutable state is in the database, reached ONLY through
/// [`EpiscienceDb`] (stamped reads and writes on the `episcience_app`
/// application login; no raw pool); the handles are cheap to clone so the
/// `#[derive(Clone)]` impl is compatible with rmcp's per-request handler
/// cloning. The server holds no kernel service client (retired in E1f): it
/// writes no kernel edge.
#[derive(Clone)]
pub struct EpiscienceServer {
    pub(crate) tool_router: ToolRouter<Self>,
    pub(crate) db: EpiscienceDb,
    pub(crate) embedder: Arc<dyn EmbeddingService>,
    pub(crate) llm_default_provider: String,
    pub(crate) llm_default_model: String,
    /// Content-addressed blob storage root (e.g. `/var/lib/episcience/blobs`).
    /// Mirrors `ElnState::blob_dir`. Used by `attach_blob`.
    pub(crate) blob_dir: PathBuf,
    /// Maximum decoded blob size accepted by `attach_blob`. Mirrors
    /// `ElnState::max_upload_bytes`.
    pub(crate) max_upload_bytes: usize,
    /// The upload-token key `attach_blob` signs upload-mode tokens with
    /// (`EPISCIENCE_UPLOAD_TOKEN_KEY`, the REST server's too). `None`: upload
    /// mode is refused.
    pub(crate) upload_tokens: Option<crate::auth::upload_token::UploadTokenKey>,
    /// The key `attach_figure` signs figure tokens with
    /// (`EPISCIENCE_FIGURE_UPLOAD_TOKEN_KEY`). `None`: it takes no upload
    /// figures.
    pub(crate) figure_tokens: Option<crate::auth::upload_token::FigureTokenKey>,
    /// The REST server's origin for the upload URL
    /// (`EPISCIENCE_UPLOAD_BASE_URL`); `None` returns the path alone.
    pub(crate) upload_base_url: Option<String>,
    /// Signs the observations `add_observation` records (mirrors
    /// `ElnState::record_signer`). `None`: the tool refuses.
    pub(crate) record_signer: Option<episcience_db::RecordSigner>,
}

#[tool_router]
impl EpiscienceServer {
    #[must_use]
    pub fn new(
        db: EpiscienceDb,
        embedder: Arc<dyn EmbeddingService>,
        blob_dir: PathBuf,
        max_upload_bytes: usize,
    ) -> Self {
        Self {
            tool_router: Self::tool_router(),
            db,
            embedder,
            // This process runs no model: the worker records the provider
            // and model that run each synthesis.
            llm_default_provider: episcience_db::SynthesisRepository::LLM_UNRECORDED.to_string(),
            llm_default_model: episcience_db::SynthesisRepository::LLM_UNRECORDED.to_string(),
            blob_dir,
            max_upload_bytes,
            upload_tokens: None,
            figure_tokens: None,
            upload_base_url: None,
            record_signer: None,
        }
    }

    /// Turn on `add_observation`: records are signed with `signer`.
    #[must_use]
    pub fn with_record_signer(mut self, signer: Option<episcience_db::RecordSigner>) -> Self {
        self.record_signer = signer;
        self
    }

    /// Turn on `attach_blob`'s upload mode: tokens signed with `key` for
    /// `PUT {base_url}/api/v1/eln/blobs/upload` (the path alone without a
    /// base). The REST server must hold the same key.
    #[must_use]
    pub fn with_upload_tokens(
        mut self,
        key: Option<crate::auth::upload_token::UploadTokenKey>,
        base_url: Option<String>,
    ) -> Self {
        self.upload_tokens = key;
        self.upload_base_url = base_url.filter(|b| !b.trim().is_empty());
        self
    }

    /// Turn on `attach_figure`'s upload figures: tokens signed with `key` for
    /// `PUT /api/v1/eln/figures/upload` on [`Self::with_upload_tokens`]'s
    /// base. The REST server must hold the same key.
    #[must_use]
    pub fn with_figure_tokens(
        mut self,
        key: Option<crate::auth::upload_token::FigureTokenKey>,
    ) -> Self {
        self.figure_tokens = key;
        self
    }

    /// The call's one authority decision (kernel parity), then the caller
    /// attached for the tool: resolve `auth`'s principal
    /// (`EpiscienceDb::resolve_principal`: an operated or unresolvable
    /// principal is refused here, before any tool runs) and put the
    /// [`AuthContext`] and the [`CallerViewer`] into `extensions`. Exactly
    /// what `call_tool` does after the bearer and scope checks; public so a
    /// test can drive a tool method the same way.
    ///
    /// # Errors
    /// The refusal ([`from_refusal`]).
    pub async fn attach_caller(
        &self,
        extensions: &mut Extensions,
        auth: AuthContext,
    ) -> Result<(), McpError> {
        let viewer = self
            .db
            .resolve_principal(Some(auth.agent_id))
            .await
            .map_err(from_refusal)?;
        extensions.insert(auth);
        extensions.insert(CallerViewer(Arc::new(viewer)));
        Ok(())
    }

    /// Number of tools this server exposes.
    ///
    /// Public because `bin/episcience-mcp-server.rs` is a separate crate from
    /// this lib and so cannot reach the `pub(crate)` `tool_router` field. It
    /// logs this at startup; deriving the count from the router is what keeps
    /// that line from going stale when a tool is added.
    #[must_use]
    pub fn tool_count(&self) -> usize {
        self.tool_router.list_all().len()
    }

    // ── Synthesize (Task 3.7) ────────────────────────────────────────────────

    #[tool(
        description = "Synthesize a Markdown narrative from EpiGraph claims matching the query. Enqueues a synthesis job owned by the authenticated caller and returns the new id; if wait_for_completion is true, polls until the job reaches a terminal state or the timeout (at most 240 s) expires, then returns the id with the current status; follow up with get_synthesis."
    )]
    pub async fn synthesize(
        &self,
        Parameters(args): Parameters<SynthesizeArgs>,
        extensions: Extensions,
    ) -> Result<CallToolResult, McpError> {
        let (auth, viewer) = caller(&extensions)?;
        synthesize::handle(self, &auth, &viewer, args).await
    }

    // ── Wiki articles (wiki Phase B) ─────────────────────────────────────────

    #[tool(
        description = "Generate (or regenerate) the wiki article for a theme as a group synthesis owned by owner_group_id (default: the caller's group). Until KE-1 the article is seeded from the theme's current PUBLIC members only (group-private members are neither seeded nor counted). Refuses themes with fewer than 20 current public members, or without cluster provenance."
    )]
    pub async fn wiki_generate_article(
        &self,
        Parameters(args): Parameters<WikiGenerateArticleArgs>,
        extensions: Extensions,
    ) -> Result<CallToolResult, McpError> {
        let (auth, viewer) = caller(&extensions)?;
        wiki::handle(self, &auth, &viewer, args).await
    }

    // ── Queries (Task 3.8) ───────────────────────────────────────────────────

    #[tool(
        description = "Semantic search over syntheses the authenticated caller can read (public, or owned by a group the caller belongs to). Returns synthesis_id + cosine similarity pairs."
    )]
    pub async fn recall_synthesis(
        &self,
        Parameters(args): Parameters<RecallSynthesisArgs>,
        extensions: Extensions,
    ) -> Result<CallToolResult, McpError> {
        let (auth, viewer) = caller(&extensions)?;
        queries::recall(self, &auth, &viewer, args).await
    }

    #[tool(
        description = "Get a single synthesis by id. Readable when public or owned by a group the authenticated caller belongs to; otherwise the error is indistinguishable from 'not found' (no existence leak)."
    )]
    pub async fn get_synthesis(
        &self,
        Parameters(args): Parameters<GetSynthesisArgs>,
        extensions: Extensions,
    ) -> Result<CallToolResult, McpError> {
        let (auth, viewer) = caller(&extensions)?;
        queries::get(self, &auth, &viewer, args).await
    }

    #[tool(
        description = "List syntheses the authenticated caller can read (public, or owned by a group the caller belongs to), most-recent first, as summaries: get_synthesis returns the narrative and the subgraph snapshot. Soft-deleted rows are excluded."
    )]
    pub async fn list_syntheses(
        &self,
        Parameters(args): Parameters<ListSynthesesArgs>,
        extensions: Extensions,
    ) -> Result<CallToolResult, McpError> {
        let (auth, viewer) = caller(&extensions)?;
        queries::list(self, &auth, &viewer, args).await
    }

    // ── ELN writes (Phase 8) ─────────────────────────────────────────────────

    #[tool(
        description = "Insert a new Protocol (versioned lab SOP). Title is required; steps is an ordered list of {order, instruction, optional duration_minutes/temperature_c/notes}. Optional sections object (overview, planning, implementation, interpretation, validation; other keys kept under extras and listed in off_vocab_sections). visibility is public (default) or group (readable only by members of owner_group_id, default the caller's group); a new version of a group protocol stays group in its predecessor's group. The authored_by agent is the authenticated caller; MCP clients cannot author as another agent. Returns id + content_hash (hex)."
    )]
    pub async fn propose_protocol(
        &self,
        Parameters(args): Parameters<ProposeProtocolArgs>,
        extensions: Extensions,
    ) -> Result<CallToolResult, McpError> {
        let (auth, viewer) = caller(&extensions)?;
        protocols::handle(self, &auth, &viewer, args).await
    }

    #[tool(
        description = "Attach a free-text observation claim to an existing sample. In one transaction, records a claim (truth_value=0.5) authored by the authenticated caller, a signed evidence row naming the observer and the sample, and the sample link; the server signs the claim and the evidence. Repeating the same observation returns the same ids. relationship defaults to 'observation'. Returns {claim_id, evidence_id, sample_id, relationship}."
    )]
    pub async fn add_observation(
        &self,
        Parameters(args): Parameters<AddObservationArgs>,
        extensions: Extensions,
    ) -> Result<CallToolResult, McpError> {
        let (auth, viewer) = caller(&extensions)?;
        observations::handle(self, &auth, &viewer, args).await
    }

    #[tool(
        description = "Countersign a claim the authenticated caller can read with an Ed25519 signature. signature_meaning ∈ {witnessed, approved, reviewed, certified, countersigned}. signature_hex is 128 hex chars (64-byte Ed25519 sig over claim_id|signer_id|signature_meaning|content, where signer_id is the agent whose key signed; default: the authenticated caller). public_key_hex (optional, 64 hex chars) must equal that agent's registered key. The row records the authenticated caller as the countersigner. Returns the countersignature row id."
    )]
    pub async fn countersign(
        &self,
        Parameters(args): Parameters<CountersignArgs>,
        extensions: Extensions,
    ) -> Result<CallToolResult, McpError> {
        let (auth, viewer) = caller(&extensions)?;
        countersigns::handle(self, &auth, &viewer, args).await
    }

    #[tool(
        description = "List every countersignature for a claim, oldest first. Used by the Phase 8 review-bot to check whether an approved/reviewed countersignature already exists for a candidate claim_id. Returns rows with hex-encoded content_hash, signature, and signer public_key."
    )]
    pub async fn list_countersignatures(
        &self,
        Parameters(args): Parameters<ListCountersignaturesArgs>,
        extensions: Extensions,
    ) -> Result<CallToolResult, McpError> {
        let (auth, viewer) = caller(&extensions)?;
        list_countersignatures::handle(self, &auth, &viewer, args).await
    }

    #[tool(
        description = "Store a content-addressed blob, in one of two modes. INLINE (small files): pass file_bytes_base64; the blob is stored at once and the result is its id + content_hash (BLAKE3 hex). UPLOAD (large files, keeps the bytes out of the conversation): pass content_hash = the file's SHA-256 as 64 hex digits (e.g. from sha256sum) and size_bytes instead of file_bytes_base64; nothing is stored yet, and the result is {upload_url, method: PUT, token_header, token, expires_at, blob_id}. Then send the raw file bytes as the body of an HTTP PUT to upload_url within 9 minutes, with the token in the token_header header and an 'Authorization: Bearer' header carrying an EpiGraph API access token (aud 'epigraph-api', scope claims:write) for the same agent: the REST API does not accept an 'episcience'-audience MCP token (e.g. curl -X PUT -H 'Authorization: Bearer <EpiGraph API access token>' -H 'X-Upload-Token: <token>' --data-binary @file <upload_url>); the PUT stores the blob under blob_id only if the bytes match the declared SHA-256 and size, and returns it (its content_hash is BLAKE3). Repeating the PUT with the same token and bytes returns the same blob. filename, mime_type, sample_id, visibility (public, the default, or group), owner_group_id, labels and properties apply in both modes. The blob's uploader_id is the authenticated caller; attaching to a sample needs write access to it (checked again at the PUT). Server enforces EPISCIENCE_MAX_UPLOAD_BYTES on the file size."
    )]
    pub async fn attach_blob(
        &self,
        Parameters(args): Parameters<AttachBlobArgs>,
        extensions: Extensions,
    ) -> Result<CallToolResult, McpError> {
        let (auth, viewer) = caller(&extensions)?;
        blobs::handle(self, &auth, &viewer, args).await
    }

    #[tool(
        description = "Register data that stays where it is (an external blob): its location_uri (<scheme>://<location>), its content_hash (64 hex) and hash_algorithm (blake3 or sha256), size_bytes and filename. No bytes are sent. The blob's uploader_id is the authenticated caller. Optionally attach to a sample. visibility is public (default) or group; location_uri is readable by everyone who can read the blob, so pass group when it names infrastructure. A worker with access to the store verifies it later (REST POST /api/v1/eln/blobs/{id}/verification). Returns id + storage + location."
    )]
    pub async fn register_external_blob(
        &self,
        Parameters(args): Parameters<RegisterExternalBlobArgs>,
        extensions: Extensions,
    ) -> Result<CallToolResult, McpError> {
        let (auth, viewer) = caller(&extensions)?;
        blobs::handle_register_external(self, &auth, &viewer, args).await
    }

    // ── Figures of existing claims (backlog d2ab4f4e) ────────────────────────

    #[tool(
        description = "Attach figure images or data files to EXISTING claims (a caption, a paragraph, a finding; paper paragraphs are claims, so pass their claim id). No claim is created. Up to 25 figures per call, all or nothing; each has links [{claim_id, relation: illustrates | is_figure_for | data_for}], optional figure_label, source_page, bounding_box [x0,y0,x1,y1], source_url, and ONE source: blob_id (a stored blob you may write), file_bytes_base64 (small files), or content_hash (the file's SHA-256, 64 hex digits) + size_bytes for upload, which keeps the bytes out of the conversation. For upload figures the result has upload {upload_url, method: PUT, token, expires_at}: before expires_at (at most 9 minutes away, and never later than your session's token) send each file's raw bytes, complete by then, as the body of its own HTTP PUT with the header Authorization: Bearer <token>, the SAME token for all. The token is a secret: keep it off command lines. Write that header line to a file only you can read (umask 077) and run curl -X PUT -H @header.txt --data-binary @figure.png <upload_url>, then delete the header file. The server matches each body to its figure by SHA-256; the file and its links are stored only then. If the token would be too large, split the batch. Ownership: a file linked to a group claim belongs to that claim's group and stays readable only there; for a file linked only to public claims you MUST choose visibility: public (everyone can read it, and no tool makes it private again) or group (its owner group only); it is owned by owner_group_id or, without it, by the claims' own group. You must be able to write the group that owns each claim. Repeating a call or a PUT changes nothing: the first name, type, label and page stay, and the result (for an upload, the answer to its PUT) shows what is stored, not what was sent. Returns per figure blob_id, content_hash (BLAKE3), sha256, filename, mime_type, size_bytes, owner_group_id, visibility and links (created: false for one that was already there)."
    )]
    pub async fn attach_figure(
        &self,
        Parameters(args): Parameters<AttachFigureArgs>,
        extensions: Extensions,
    ) -> Result<CallToolResult, McpError> {
        let (auth, viewer) = caller(&extensions)?;
        figures::handle(self, &auth, &viewer, args).await
    }

    #[tool(
        description = "List the figures and data files attached to claims (claim_ids, up to 50) or the claims a blob is attached to (blob_id). Only links whose file and claim the authenticated caller can both read are returned. Each has blob_id, claim_id, relation, figure_label, source_page, bounding_box, source_url, sha256, filename, mime_type, size_bytes, content_hash, owner_group_id (the group that owns the file) and by_claim_owner: false means the file belongs to another group than the claim, so do not take its label or content as the claim owner's. The claim owners' files come first. When more match than limit, next_cursor is given: pass it as cursor for the next page."
    )]
    pub async fn list_figures(
        &self,
        Parameters(args): Parameters<ListFiguresArgs>,
        extensions: Extensions,
    ) -> Result<CallToolResult, McpError> {
        let (auth, viewer) = caller(&extensions)?;
        figures::handle_list(self, &auth, &viewer, args).await
    }
}

/// The tool's [`AuthContext`] and resolved [`CallerViewer`], put in
/// `Extensions` by `call_tool`. A tool method reached any other way (no
/// caller attached) is refused.
pub(crate) fn caller(extensions: &Extensions) -> Result<(AuthContext, CallerViewer), McpError> {
    let auth = extensions.get::<AuthContext>().cloned().ok_or_else(|| {
        invalid_request("Unauthorized: no authenticated caller for this tool call")
    })?;
    let viewer = extensions
        .get::<CallerViewer>()
        .cloned()
        .ok_or_else(|| invalid_request("Unauthorized: no resolved caller for this tool call"))?;
    Ok((auth, viewer))
}

/// A request-path refusal as an MCP error: the caller's problem (no
/// principal, operated, may write no group) is `invalid_request` with the
/// refusal's words; an authority that could not be read or a session that could
/// not be opened is internal, as REST's 503.
pub fn from_refusal(r: RequestRefusal) -> McpError {
    match r {
        RequestRefusal::PrincipalRequired => invalid_request(format!("Unauthorized: {r}")),
        RequestRefusal::Operated(_) | RequestRefusal::NoWritableGroup => {
            invalid_request(format!("Forbidden: {r}"))
        }
        RequestRefusal::Unresolvable(_) | RequestRefusal::Session(_) => {
            crate::mcp::errors::from_api(r.into())
        }
    }
}

/// Decide whether `caller` may call `tool`: a validated bearer minted for this
/// server (`aud = episcience`; a kernel-audience bearer only under the
/// transition switch [`KernelAudienceOnCall::Admit`]), a principal
/// (`agent_id`), and the tool's scope from `auth::scopes`. Returns the
/// [`AuthContext`] the tool runs as.
pub fn authorize_tool_call(
    caller: Option<&McpCaller>,
    tool: &str,
) -> Result<AuthContext, McpError> {
    let Some(caller) = caller else {
        return Err(invalid_request(
            "Unauthorized: tools/call requires a validated Bearer token that carries an \
             agent_id (stdio and unauthenticated sessions can only list tools)",
        ));
    };
    // The audience comes first: a kernel token forwarded (or replayed) here
    // can initialize and list tools, never run one, whatever else it carries.
    if caller.audience == TokenAudience::Kernel
        && caller.kernel_audience_on_call != KernelAudienceOnCall::Admit
    {
        return Err(invalid_request(format!(
            "Unauthorized: {EXTENSION_AUDIENCE_REQUIRED}: tools/call requires a token whose \
             aud is `{EXTENSION_AUDIENCE}` (the kernel gateway exchanges the caller's token \
             for one); a kernel-audience token can only initialize and list tools"
        )));
    }
    let Some(agent_id) = caller.agent_id else {
        return Err(invalid_request(format!(
            "Unauthorized: {PRINCIPAL_REQUIRED}: the token carries no agent_id"
        )));
    };
    let Some(required) = mcp_required_scope(tool) else {
        return Err(invalid_request(format!(
            "Forbidden: tool '{tool}' is not authorized (no scope mapping)"
        )));
    };
    let auth = AuthContext {
        agent_id,
        client_id: caller.client_id,
        owner_id: caller.owner_id,
        client_type: caller.client_type.clone(),
        scopes: caller.scopes.clone(),
        token_jti: Some(caller.jti),
        token_exp: Some(caller.exp),
    };
    if !auth.has_scope(required) {
        return Err(invalid_request(format!(
            "Forbidden: {INSUFFICIENT_SCOPE}: tool '{tool}' requires scope '{required}'"
        )));
    }
    Ok(auth)
}

// Manual `ServerHandler` impl (in lieu of `#[tool_handler]`) so `call_tool`
// can gate every invocation on the caller. `list_tools` and `get_tool` mirror
// the macro's expansion (rmcp-macros 3.9 `tool_handler.rs`), the same shape
// the kernel's `epigraph-mcp` server uses.
impl ServerHandler for EpiscienceServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new("episcience-mcp", env!("CARGO_PKG_VERSION"))
                    .with_description("EpiScience synthesis + ELN write MCP server"),
            )
            .with_instructions(
                "EpiScience MCP server — synthesize narratives from EpiGraph claims, recall \
                 stored syntheses, and drive ELN writes (protocols, observations, blobs, \
                 countersignatures). Tools: synthesize, wiki_generate_article, \
                 recall_synthesis, get_synthesis, list_syntheses, propose_protocol, \
                 add_observation, countersign, list_countersignatures, attach_blob, \
                 register_external_blob, attach_figure, list_figures. Every \
                 tool acts as the authenticated caller.",
            )
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        // The HTTP bearer layer puts the validated caller into the request's
        // extensions; rmcp's `StreamableHttpService` forwards the request's
        // `http::request::Parts` into `context.extensions`. stdio has no
        // `Parts`, hence no caller, hence no tool call.
        let caller = context
            .extensions
            .get::<Parts>()
            .and_then(|parts| parts.extensions.get::<McpCaller>())
            .cloned();
        let auth = authorize_tool_call(caller.as_ref(), &request.name)?;
        // Only `tools/call` resolves: discovery (`initialize`, `tools/list`)
        // stays principal-less.
        let mut context = context;
        self.attach_caller(&mut context.extensions, auth).await?;
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        self.tool_router.call(tcc).await
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        // No cache hints of its own: rmcp fills the absent ones with
        // `ttlMs: 0` and `cacheScope: "private"` for peers on protocol
        // 2026-07-28 or later and omits them for older peers, as the kernel's
        // per-caller manifest does. The list is the same for every caller
        // today, but a `Public` scope would let a shared cache keep serving it
        // after a per-caller filter is added.
        Ok(ListToolsResult::with_all_items(self.tool_router.list_all()))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tool_router.get(name).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::scopes::{CLAIMS_READ, CLAIMS_WRITE, MCP_TOOL_SCOPES};
    use uuid::Uuid;

    /// Every tool the router serves has exactly one scope entry, and the
    /// table names no tool the router lacks. Kills: adding a tool without a
    /// scope (it would be refused at runtime, but silently).
    #[test]
    fn scope_table_covers_exactly_the_tool_router() {
        let mut routed: Vec<String> = EpiscienceServer::tool_router()
            .list_all()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        routed.sort();
        let mut table: Vec<String> = MCP_TOOL_SCOPES.iter().map(|(n, _)| n.to_string()).collect();
        table.sort();
        assert_eq!(routed, table);
    }

    fn caller(agent: Option<Uuid>, scopes: &[&str]) -> McpCaller {
        McpCaller {
            agent_id: agent,
            client_id: Uuid::new_v4(),
            owner_id: None,
            client_type: "human".to_string(),
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
            jti: Uuid::new_v4(),
            exp: 1_800_000_000,
            audience: TokenAudience::Extension,
            kernel_audience_on_call: KernelAudienceOnCall::Refuse,
        }
    }

    // Kills: no audience gate on tools/call, a gate that ignores the switch,
    // or a switch that is on by default.
    #[test]
    fn authorize_requires_the_extension_audience_unless_the_switch_admits_kernel() {
        let agent = Uuid::now_v7();
        let kernel = McpCaller {
            audience: TokenAudience::Kernel,
            ..caller(Some(agent), &[CLAIMS_READ])
        };
        let err = authorize_tool_call(Some(&kernel), "list_syntheses").unwrap_err();
        assert!(
            err.message.contains(EXTENSION_AUDIENCE_REQUIRED),
            "{}",
            err.message
        );
        assert_eq!(
            KernelAudienceOnCall::default(),
            KernelAudienceOnCall::Refuse,
            "strict is the default"
        );
        let admitted = McpCaller {
            kernel_audience_on_call: KernelAudienceOnCall::Admit,
            ..kernel.clone()
        };
        assert_eq!(
            authorize_tool_call(Some(&admitted), "list_syntheses")
                .expect("the transition switch admits a kernel token")
                .agent_id,
            agent
        );
        // The switch widens the audience only: scope still applies.
        let err = authorize_tool_call(Some(&admitted), "synthesize").unwrap_err();
        assert!(err.message.contains(INSUFFICIENT_SCOPE), "{}", err.message);
        // The extension audience needs no switch.
        assert!(
            authorize_tool_call(Some(&caller(Some(agent), &[CLAIMS_READ])), "list_syntheses")
                .is_ok()
        );
    }

    #[test]
    fn authorize_requires_caller_principal_and_scope() {
        let agent = Uuid::now_v7();
        assert!(authorize_tool_call(None, "list_syntheses").is_err());
        let err =
            authorize_tool_call(Some(&caller(None, &[CLAIMS_READ])), "list_syntheses").unwrap_err();
        assert!(err.message.contains(PRINCIPAL_REQUIRED), "{}", err.message);
        let err = authorize_tool_call(Some(&caller(Some(agent), &[CLAIMS_READ])), "synthesize")
            .unwrap_err();
        assert!(err.message.contains(INSUFFICIENT_SCOPE), "{}", err.message);
        let err = authorize_tool_call(
            Some(&caller(Some(agent), &[CLAIMS_READ, CLAIMS_WRITE])),
            "no_such_tool",
        )
        .unwrap_err();
        assert!(err.message.contains("no scope mapping"), "{}", err.message);
        let ok = authorize_tool_call(Some(&caller(Some(agent), &[CLAIMS_WRITE])), "synthesize")
            .expect("write scope admits a write tool");
        assert_eq!(ok.agent_id, agent);
    }
}
