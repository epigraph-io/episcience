//! `attach_figure` and `list_figures` MCP tools (backlog d2ab4f4e): files tied
//! to EXISTING claims by typed links (`blob_claims`, migration 5045).
//!
//! `attach_figure` takes a batch, all or nothing. A figure's file is a stored
//! blob, inline base64, or declared for upload (SHA-256 and size): the upload
//! figures of a call share one token for `PUT /api/v1/eln/figures/upload`
//! (`routes::figures`), which stores and links each file when its bytes
//! arrive. The ownership rules are `crate::figures`, for both paths.

use base64::engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use rmcp::model::{CallToolResult, ContentBlock};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use episcience_core::{
    BlobClaimRelation, BlobRef, BlobStorage, HashAlgorithm, Ownership, Visibility,
};
use episcience_db::{BlobClaimLink, BlobClaimRepository, BlobRepository, LinkCursor};

use crate::auth::upload_token::{
    figure_upload_url, normalize_sha256_hex, FigureGrant, FigureGrantItem, FigureSource,
    UploadTokenKey,
};
use crate::figures::{
    check_already_stored, check_source, check_stored_file, figure_blob_id, link_all,
    new_file_ownership, FileLinks, FileView, LinkView,
};
use crate::mcp::errors::{from_api, internal_error, invalid_params, invalid_request, McpError};
use crate::mcp::{from_refusal, EpiscienceServer};
use crate::middleware::AuthContext;

/// Most figures one call may attach.
pub const MAX_FIGURES: usize = 25;
/// Most links one figure may get.
pub const MAX_LINKS: usize = 8;
/// Most claims one `list_figures` call may name.
pub const MAX_LIST_CLAIMS: usize = 50;
const DEFAULT_LIST_LIMIT: i64 = 100;
const MAX_LIST_LIMIT: i64 = 500;
const MAX_NAME_CHARS: usize = 255;

/// How a file relates to the claim it is attached to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FigureRelation {
    /// The file shows what the claim says.
    Illustrates,
    /// The file is the figure the claim (a caption, a figure reading) is about.
    IsFigureFor,
    /// The file holds the data behind the claim.
    DataFor,
}

impl From<FigureRelation> for BlobClaimRelation {
    fn from(r: FigureRelation) -> Self {
        match r {
            FigureRelation::Illustrates => Self::Illustrates,
            FigureRelation::IsFigureFor => Self::IsFigureFor,
            FigureRelation::DataFor => Self::DataFor,
        }
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct FigureLinkArg {
    #[schemars(description = "An existing claim whose owner group you may write")]
    pub claim_id: Uuid,
    #[schemars(description = "illustrates | is_figure_for | data_for")]
    pub relation: FigureRelation,
}

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub struct FigureArg {
    #[schemars(description = "The claims to attach the file to (1 to 8)")]
    pub links: Vec<FigureLinkArg>,
    #[schemars(description = "Source: an already stored blob you may write")]
    #[serde(default)]
    pub blob_id: Option<Uuid>,
    #[schemars(description = "Source: base64-encoded file content, for small files")]
    #[serde(default)]
    pub file_bytes_base64: Option<String>,
    #[schemars(
        description = "Source (upload, with size_bytes): SHA-256 of the file, 64 hex digits"
    )]
    #[serde(default)]
    pub content_hash: Option<String>,
    #[schemars(description = "Upload: exact size of the file in bytes")]
    #[serde(default)]
    pub size_bytes: Option<u64>,
    #[schemars(description = "Display filename (default: 'unnamed'); not used with blob_id")]
    #[serde(default)]
    pub filename: Option<String>,
    #[schemars(
        description = "MIME type (default: 'application/octet-stream'); not used with blob_id"
    )]
    #[serde(default)]
    pub mime_type: Option<String>,
    #[schemars(description = "Label in the source, e.g. 'Figure 3'")]
    #[serde(default)]
    pub figure_label: Option<String>,
    #[schemars(description = "Page of the source, from 1")]
    #[serde(default)]
    pub source_page: Option<i32>,
    #[schemars(description = "[x0, y0, x1, y1] on the source page")]
    #[serde(default)]
    pub bounding_box: Option<[f64; 4]>,
    #[schemars(description = "http(s) URL the file was taken from; recorded, not fetched")]
    #[serde(default)]
    pub source_url: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub struct AttachFigureArgs {
    #[schemars(description = "The figures to attach (1 to 25)")]
    pub figures: Vec<FigureArg>,
    #[schemars(
        description = "Owner group of the new files, when their claims are all public (default: the claims' own group, if they share one). Not used with blob_id"
    )]
    #[serde(default)]
    pub owner_group_id: Option<Uuid>,
    #[schemars(
        description = "Who may read the new files whose claims are all public; required for them, no default. public: everyone, and no tool makes the file private again. group: the owner group only. A file on a group claim is always group. Not used with blob_id"
    )]
    #[serde(default)]
    pub visibility: Option<FigureVisibility>,
}

/// Who may read a new file on public claims.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FigureVisibility {
    Public,
    Group,
}

impl From<FigureVisibility> for Visibility {
    fn from(v: FigureVisibility) -> Self {
        match v {
            FigureVisibility::Public => Self::Public,
            FigureVisibility::Group => Self::Group,
        }
    }
}

#[derive(Debug, Serialize)]
struct FigureResult {
    /// Position in the request.
    index: usize,
    /// `attached`, or `awaiting_upload` until the PUT.
    status: &'static str,
    /// For an upload figure, the id the PUT will store it under.
    blob_id: Uuid,
    /// BLAKE3; known only once the bytes are here.
    #[serde(skip_serializing_if = "Option::is_none")]
    content_hash: Option<String>,
    sha256: Option<String>,
    /// As stored. For a figure awaiting its upload, as declared: the PUT's
    /// answer shows what is stored.
    #[serde(flatten)]
    file: FileView,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    links: Vec<LinkView>,
}

#[derive(Debug, Serialize)]
struct FigureUpload {
    upload_url: String,
    method: &'static str,
    /// Sent as `Authorization: Bearer <token>`.
    token: String,
    expires_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Serialize)]
struct AttachFigureResult {
    figures: Vec<FigureResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    upload: Option<FigureUpload>,
}

enum Source {
    Stored(Uuid),
    Inline(Vec<u8>),
    Upload { sha256: String, size_bytes: u64 },
}

/// A figure whose arguments passed every check that needs no database.
struct Checked {
    source: Source,
    origin: FigureSource,
    filename: String,
    mime_type: String,
    links: Vec<(Uuid, BlobClaimRelation)>,
}

/// The file of a figure that passed every check.
enum ReadyFile {
    /// Already stored, with its SHA-256 when known.
    Stored(Box<BlobRef>, Option<[u8; 32]>),
    /// To be stored now, under `blob_id`.
    Inline {
        bytes: Vec<u8>,
        sha256: [u8; 32],
        blob_id: Uuid,
        owner: Ownership,
    },
    /// In the token: stored and linked at its PUT.
    Awaited {
        blob_id: Uuid,
        sha256: String,
        file: FileView,
    },
}

impl ReadyFile {
    fn blob_id(&self) -> Uuid {
        match self {
            Self::Stored(blob, _) => blob.id,
            Self::Inline { blob_id, .. } | Self::Awaited { blob_id, .. } => *blob_id,
        }
    }
}

struct Ready {
    file: ReadyFile,
    origin: FigureSource,
    filename: String,
    mime_type: String,
    links: Vec<(Uuid, BlobClaimRelation)>,
}

fn at_figure(index: usize, mut e: McpError) -> McpError {
    e.message = format!("figures[{index}]: {}", e.message).into();
    e
}

fn name_or(value: Option<&str>, default: &str, field: &str) -> Result<String, String> {
    let v = value.map(str::trim).filter(|s| !s.is_empty());
    let v = v.unwrap_or(default);
    if v.chars().count() > MAX_NAME_CHARS || v.chars().any(char::is_control) {
        return Err(format!(
            "{field} must be at most {MAX_NAME_CHARS} characters on one line"
        ));
    }
    Ok(v.to_string())
}

fn check_size(bytes: u64, max: usize) -> Result<(), String> {
    if bytes == 0 {
        return Err("the file is empty".into());
    }
    if usize::try_from(bytes).map_or(true, |n| n > max) {
        return Err(format!("file too large: {bytes} bytes (max {max})"));
    }
    Ok(())
}

fn check_figure(f: FigureArg, max_upload_bytes: usize) -> Result<Checked, String> {
    if f.links.is_empty() || f.links.len() > MAX_LINKS {
        return Err(format!("links needs 1 to {MAX_LINKS} entries"));
    }
    let mut links: Vec<(Uuid, BlobClaimRelation)> = Vec::with_capacity(f.links.len());
    for l in &f.links {
        let link = (l.claim_id, l.relation.into());
        if !links.contains(&link) {
            links.push(link);
        }
    }
    let source = match (
        f.blob_id,
        f.file_bytes_base64.as_deref(),
        f.content_hash.as_deref(),
        f.size_bytes,
    ) {
        (Some(id), None, None, None) => Source::Stored(id),
        (None, Some(b64), None, None) => {
            let bytes = BASE64_STANDARD
                .decode(b64.trim().as_bytes())
                .map_err(|e| format!("invalid base64: {e}"))?;
            check_size(bytes.len() as u64, max_upload_bytes)?;
            Source::Inline(bytes)
        }
        (None, None, Some(hash), Some(size_bytes)) => {
            check_size(size_bytes, max_upload_bytes)?;
            Source::Upload {
                sha256: normalize_sha256_hex(hash)?,
                size_bytes,
            }
        }
        _ => {
            return Err(
                "give exactly one source: blob_id, file_bytes_base64, or content_hash (the \
                 file's SHA-256) with size_bytes"
                    .into(),
            )
        }
    };
    Ok(Checked {
        source,
        origin: check_source(FigureSource {
            figure_label: f.figure_label,
            source_page: f.source_page,
            bounding_box: f.bounding_box,
            source_url: f.source_url,
        })?,
        filename: name_or(f.filename.as_deref(), "unnamed", "filename")?,
        mime_type: name_or(
            f.mime_type.as_deref(),
            "application/octet-stream",
            "mime_type",
        )?,
        links,
    })
}

fn sha256_bytes(hex_text: &str) -> Result<[u8; 32], McpError> {
    let mut out = [0u8; 32];
    hex::decode_to_slice(hex_text, &mut out).map_err(internal_error)?;
    Ok(out)
}

pub async fn handle(
    server: &EpiscienceServer,
    auth: &AuthContext,
    viewer: &epigraph_db::Viewer,
    args: AttachFigureArgs,
) -> Result<CallToolResult, McpError> {
    if args.figures.is_empty() || args.figures.len() > MAX_FIGURES {
        return Err(invalid_params(format!(
            "figures needs 1 to {MAX_FIGURES} entries, got {}",
            args.figures.len()
        )));
    }
    let mut figures = Vec::with_capacity(args.figures.len());
    let mut declared: Vec<String> = Vec::new();
    for (index, f) in args.figures.into_iter().enumerate() {
        let figure = check_figure(f, server.max_upload_bytes)
            .map_err(|e| invalid_params(format!("figures[{index}]: {e}")))?;
        if let Source::Upload { sha256, .. } = &figure.source {
            // The PUT finds its figure by hash, so a hash names one figure.
            if declared.contains(sha256) {
                return Err(invalid_params(format!(
                    "figures[{index}]: the same content_hash twice in one call; give one figure \
                     all the links"
                )));
            }
            declared.push(sha256.clone());
        }
        figures.push(figure);
    }
    let signer = if declared.is_empty() {
        None
    } else {
        let key = server.figure_tokens.as_ref().ok_or_else(|| {
            invalid_request(
                "figure upload is not configured on this server; send the bytes inline as \
                 file_bytes_base64",
            )
        })?;
        let session = auth.token_jti.zip(auth.token_exp).ok_or_else(|| {
            invalid_request("upload needs a session whose access token can be identified")
        })?;
        Some((key, session))
    };

    // Check everything first, then write: every claim, stored blob and the
    // token's size are decided before the first file is placed, so a refused
    // batch leaves nothing.
    let visibility = args.visibility.map(Visibility::from);
    let mut tx = server.db.write_as(viewer).await.map_err(from_refusal)?;
    let mut ready = Vec::with_capacity(figures.len());
    let mut items = Vec::new();
    for (index, figure) in figures.into_iter().enumerate() {
        let at = |e: McpError| at_figure(index, e);
        let claims: Vec<Uuid> = figure.links.iter().map(|(c, _)| *c).collect();
        let file = match figure.source {
            Source::Stored(id) => {
                let blob = BlobRepository::get_writable(&mut *tx, id, viewer)
                    .await
                    .map_err(|e| at(from_api(e.into())))?;
                check_stored_file(
                    &mut tx,
                    viewer,
                    &claims,
                    blob.owner_group_id,
                    blob.visibility,
                )
                .await
                .map_err(|e| at(from_api(e)))?;
                // An external blob's bytes are not here; its declared hash is
                // used when it is a SHA-256.
                let sha256 = if blob.storage == BlobStorage::Local {
                    let bytes = BlobRepository::read_content(&server.blob_dir, &blob.content_hash)
                        .await
                        .map_err(|e| at(from_api(e.into())))?;
                    Some(Sha256::digest(&bytes).into())
                } else if blob.hash_algorithm == HashAlgorithm::Sha256 {
                    blob.content_hash.as_slice().try_into().ok()
                } else {
                    None
                };
                ReadyFile::Stored(Box::new(blob), sha256)
            }
            new_file => {
                let owner =
                    new_file_ownership(&mut tx, viewer, &claims, args.owner_group_id, visibility)
                        .await
                        .map_err(|e| at(from_api(e)))?;
                let file = match new_file {
                    Source::Upload { sha256, size_bytes } => {
                        let blob_id =
                            figure_blob_id(auth.agent_id, &owner, &sha256_bytes(&sha256)?);
                        items.push(FigureGrantItem {
                            sha256: sha256.clone(),
                            size_bytes,
                            blob_id,
                            filename: figure.filename.clone(),
                            mime_type: figure.mime_type.clone(),
                            source: figure.origin.clone(),
                            links: figure.links.clone(),
                        });
                        ReadyFile::Awaited {
                            blob_id,
                            sha256,
                            file: FileView {
                                filename: figure.filename.clone(),
                                mime_type: figure.mime_type.clone(),
                                size_bytes: i64::try_from(size_bytes).map_err(internal_error)?,
                                owner_group_id: Some(owner.owner_group_id),
                                visibility: Some(owner.visibility),
                            },
                        }
                    }
                    Source::Inline(bytes) => {
                        let sha256: [u8; 32] = Sha256::digest(&bytes).into();
                        ReadyFile::Inline {
                            blob_id: figure_blob_id(auth.agent_id, &owner, &sha256),
                            bytes,
                            sha256,
                            owner,
                        }
                    }
                    Source::Stored(_) => {
                        return Err(internal_error("a stored blob is matched above"))
                    }
                };
                check_already_stored(&mut tx, viewer, file.blob_id(), &owner)
                    .await
                    .map_err(|e| at(from_api(e)))?;
                file
            }
        };
        ready.push(Ready {
            file,
            origin: figure.origin,
            filename: figure.filename,
            mime_type: figure.mime_type,
            links: figure.links,
        });
    }
    let upload = match signer {
        None => None,
        Some((key, (session_jti, session_exp))) => {
            let now = chrono::Utc::now();
            let exp = UploadTokenKey::issued_exp_within(now.timestamp(), session_exp)
                .ok_or_else(|| invalid_request("the session's access token has expired"))?;
            let token = key
                .sign_figures(&FigureGrant {
                    agent_id: auth.agent_id,
                    session_jti,
                    exp,
                    owner_group_id: args.owner_group_id,
                    visibility,
                    items,
                })
                .map_err(invalid_params)?;
            Some(FigureUpload {
                upload_url: figure_upload_url(server.upload_base_url.as_deref()),
                method: "PUT",
                token,
                expires_at: chrono::DateTime::from_timestamp(exp, 0).unwrap_or(now),
            })
        }
    };

    // Files are stored in blob_id order, and only then linked, also in a fixed
    // order (`link_all`): two calls with the same files in another order wait
    // for one another instead of deadlocking.
    let mut order: Vec<usize> = (0..ready.len()).collect();
    order.sort_by_key(|&i| ready[i].file.blob_id());
    let mut results: Vec<Option<FigureResult>> = (0..ready.len()).map(|_| None).collect();
    let mut attached = Vec::new();
    for index in order {
        let at = |e: McpError| at_figure(index, e);
        let figure = &mut ready[index];
        let (blob, sha256) = match &mut figure.file {
            ReadyFile::Awaited {
                blob_id,
                sha256,
                file,
            } => {
                results[index] = Some(FigureResult {
                    index,
                    status: "awaiting_upload",
                    blob_id: *blob_id,
                    content_hash: None,
                    sha256: Some(std::mem::take(sha256)),
                    file: file.clone(),
                    links: Vec::new(),
                });
                continue;
            }
            ReadyFile::Stored(blob, sha256) => ((**blob).clone(), *sha256),
            ReadyFile::Inline {
                bytes,
                sha256,
                blob_id,
                owner,
            } => {
                // Taken, so its memory is freed once the file is staged.
                let bytes = std::mem::take(bytes);
                let stage = |e| at(from_api(crate::routes::blobs::stage_error(e)));
                let mut stager = BlobRepository::stager(&server.blob_dir, bytes.len())
                    .await
                    .map_err(stage)?;
                stager.push(&bytes).await.map_err(stage)?;
                let staged = stager.finish().await.map_err(stage)?;
                let blob = BlobRepository::store_staged_with_id(
                    &mut tx,
                    &server.blob_dir,
                    staged,
                    *blob_id,
                    viewer,
                    &figure.filename,
                    &figure.mime_type,
                    auth.agent_id,
                    None,
                    &[],
                    &serde_json::json!({}),
                    *owner,
                )
                .await
                .map_err(|e| at(from_api(e.into())))?;
                (blob, Some(*sha256))
            }
        };
        attached.push((index, blob, sha256));
    }
    let files: Vec<FileLinks<'_>> = attached
        .iter()
        .map(|(index, blob, sha256)| FileLinks {
            blob_id: blob.id,
            sha256: sha256.as_ref(),
            source: &ready[*index].origin,
            links: &ready[*index].links,
        })
        .collect();
    let links = link_all(&mut tx, viewer, auth.agent_id, &files)
        .await
        .map_err(|(file, e)| at_figure(attached[file].0, from_api(e)))?;
    tx.commit().await.map_err(internal_error)?;
    for ((index, blob, sha256), links) in attached.iter().zip(links) {
        results[*index] = Some(FigureResult {
            index: *index,
            status: "attached",
            blob_id: blob.id,
            file: FileView::from(blob),
            content_hash: Some(hex::encode(&blob.content_hash)),
            sha256: sha256.map(hex::encode),
            links,
        });
    }

    json_result(&AttachFigureResult {
        figures: results.into_iter().flatten().collect(),
        upload,
    })
}

fn json_result<T: Serialize>(body: &T) -> Result<CallToolResult, McpError> {
    let text = serde_json::to_string_pretty(body).map_err(internal_error)?;
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

// ── list_figures ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub struct ListFiguresArgs {
    #[schemars(description = "Claims whose figures to list (up to 50)")]
    #[serde(default)]
    pub claim_ids: Vec<Uuid>,
    #[schemars(description = "Only this blob's links; without claim_ids, every claim it is on")]
    #[serde(default)]
    pub blob_id: Option<Uuid>,
    #[schemars(description = "Most links to return (default 100, at most 500)")]
    #[serde(default)]
    pub limit: Option<i64>,
    #[schemars(description = "next_cursor of the previous page, with the same filters")]
    #[serde(default)]
    pub cursor: Option<String>,
}

fn encode_cursor(c: &LinkCursor) -> Result<String, McpError> {
    let json = serde_json::to_vec(c).map_err(internal_error)?;
    Ok(URL_SAFE_NO_PAD.encode(json))
}

fn decode_cursor(text: &str) -> Result<LinkCursor, McpError> {
    URL_SAFE_NO_PAD
        .decode(text.trim())
        .ok()
        .and_then(|json| serde_json::from_slice(&json).ok())
        .filter(LinkCursor::is_possible)
        .ok_or_else(|| invalid_params("cursor is not a next_cursor of list_figures"))
}

#[derive(Debug, Serialize)]
struct ListedFigure {
    blob_id: Uuid,
    claim_id: Uuid,
    relation: String,
    figure_label: Option<String>,
    source_page: Option<i32>,
    bounding_box: Option<Vec<f64>>,
    source_url: Option<String>,
    sha256: Option<String>,
    filename: String,
    mime_type: String,
    size_bytes: i64,
    content_hash: String,
    hash_algorithm: String,
    storage: String,
    /// The group that owns the file.
    owner_group_id: Uuid,
    /// The file belongs to the group that owns the claim.
    by_claim_owner: bool,
    attached_by: Uuid,
    created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Serialize)]
struct ListFiguresResult {
    figures: Vec<ListedFigure>,
    /// Given when more links match: the `cursor` of the next page.
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<String>,
}

pub async fn handle_list(
    server: &EpiscienceServer,
    _auth: &AuthContext,
    viewer: &epigraph_db::Viewer,
    args: ListFiguresArgs,
) -> Result<CallToolResult, McpError> {
    if args.claim_ids.is_empty() && args.blob_id.is_none() {
        return Err(invalid_params("give claim_ids or blob_id"));
    }
    if args.claim_ids.len() > MAX_LIST_CLAIMS {
        return Err(invalid_params(format!(
            "at most {MAX_LIST_CLAIMS} claim_ids, got {}",
            args.claim_ids.len()
        )));
    }
    let after = args.cursor.as_deref().map(decode_cursor).transpose()?;
    let limit = args
        .limit
        .unwrap_or(DEFAULT_LIST_LIMIT)
        .clamp(1, MAX_LIST_LIMIT);
    let mut conn = server.db.read_as(viewer).await.map_err(from_refusal)?;
    let mut rows = BlobClaimRepository::list_readable(
        &mut *conn,
        viewer,
        &args.claim_ids,
        args.blob_id,
        after.as_ref(),
        limit + 1,
    )
    .await
    .map_err(|e| from_api(e.into()))?;
    drop(conn);
    let limit = usize::try_from(limit).map_err(internal_error)?;
    let more = rows.len() > limit;
    rows.truncate(limit);
    let next_cursor = match rows.last() {
        Some(last) if more => Some(encode_cursor(&BlobClaimLink::cursor(last))?),
        _ => None,
    };
    json_result(&ListFiguresResult {
        figures: rows
            .into_iter()
            .map(|l| ListedFigure {
                blob_id: l.blob_id,
                claim_id: l.claim_id,
                relation: l.relation,
                figure_label: l.figure_label,
                source_page: l.source_page,
                bounding_box: l.bounding_box,
                source_url: l.source_url,
                sha256: l.source_sha256.map(hex::encode),
                filename: l.filename,
                mime_type: l.mime_type,
                size_bytes: l.size_bytes,
                content_hash: hex::encode(l.content_hash),
                hash_algorithm: l.hash_algorithm,
                storage: l.storage,
                owner_group_id: l.owner_group_id,
                by_claim_owner: l.by_claim_owner,
                attached_by: l.attached_by,
                created_at: l.created_at,
            })
            .collect(),
        next_cursor,
    })
}
