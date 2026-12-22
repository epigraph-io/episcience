//! `PUT /api/v1/eln/figures/upload`: the second step of MCP `attach_figure`'s
//! upload mode (backlog d2ab4f4e). The body is one file's bytes; the token
//! MCP issued for the batch is sent as `Authorization: Bearer`, the header
//! that proxies, clients and logs already treat as a secret.
//!
//! The route is OUTSIDE the access-token gate: an MCP session has no token
//! this API accepts, so the figure token is the whole authority. It is signed, allows
//! only the files (by SHA-256 and size) and links it lists, and lives at most
//! ten minutes and never longer than the access token it was issued under,
//! which is what ends it: it has no revocation of its own. (The `jti` it names
//! is still looked up in the denylist, as for any bearer.) The agent must
//! still resolve. Whether
//! the agent may write the claims' groups is decided again, in the transaction
//! that stores the file. So are the file's owner group and visibility; when
//! they are no longer what the token was issued for, nothing is stored (409).

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap};
use axum::routing::put;
use axum::{Extension, Json, Router};
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::auth::upload_token::{FigureTokenKey, FIGURE_UPLOAD_PATH};
use crate::errors::ApiError;
use crate::figures::{
    check_already_stored, figure_blob_id, link_all, new_file_ownership, FigureView, FileLinks,
    FileView,
};
use crate::middleware::refuse_revoked;
use crate::routes::blobs::stage_error;
use crate::state::ElnState;
use episcience_db::BlobRepository;

/// 409 text when the claims no longer give the file the owner or visibility it
/// was announced with (a claim published, narrowed or moved since).
const CLAIMS_CHANGED: &str = "the claims of this file changed since its token was issued, and \
     with them who would own or read it; nothing was stored: call attach_figure again";

/// 401 text for every token refusal: which check failed is not disclosed.
const TOKEN_REFUSED: &str = "figure token invalid or expired";

async fn upload_figure(
    State(state): State<ElnState>,
    Extension(key): Extension<Option<FigureTokenKey>>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<FigureView>, ApiError> {
    let Some(key) = key else {
        return Err(ApiError::ServiceUnavailable(
            "figure upload is not configured on this server".into(),
        ));
    };
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or_else(|| {
            ApiError::Unauthorized("send the figure token as Authorization: Bearer".into())
        })?;
    let now = chrono::Utc::now().timestamp();
    let grant = key
        .verify_figures(token, now)
        .map_err(|_| ApiError::Unauthorized(TOKEN_REFUSED.into()))?;
    refuse_revoked(&state.db, grant.session_jti).await?;
    let viewer = state.db.resolve_principal(Some(grant.agent_id)).await?;

    // Read no more than the largest file the token still allows.
    let largest = grant
        .items
        .iter()
        .filter_map(|i| usize::try_from(i.size_bytes).ok())
        .filter(|n| *n <= state.max_upload_bytes)
        .max()
        .ok_or_else(|| {
            ApiError::Validation(format!(
                "every file of this token is larger than the server's limit ({} bytes)",
                state.max_upload_bytes
            ))
        })?;
    if let Some(len) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        if !grant.items.iter().any(|i| i.size_bytes == len) {
            return Err(ApiError::Conflict(format!(
                "the body is {len} bytes; no file of this token has that size"
            )));
        }
    }

    // On any error from here on, the stager (or `staged`) drops and removes
    // its staging file. The body must be here before the token expires, so a
    // slow or stalled upload neither outlives its token nor holds the
    // connection for longer.
    let receive = async {
        let mut stager = BlobRepository::stager(&state.blob_dir, largest)
            .await
            .map_err(stage_error)?;
        let mut sha256 = Sha256::new();
        let mut stream = body.into_data_stream();
        while let Some(chunk) = stream.next().await {
            let chunk =
                chunk.map_err(|e| ApiError::Validation(format!("failed to read body: {e}")))?;
            stager.push(&chunk).await.map_err(stage_error)?;
            sha256.update(&chunk);
        }
        let staged = stager.finish().await.map_err(stage_error)?;
        Ok::<_, ApiError>((staged, <[u8; 32]>::from(sha256.finalize())))
    };
    let left = std::time::Duration::from_secs(u64::try_from(grant.exp - now).unwrap_or(0));
    let (staged, sha256) = tokio::time::timeout(left, receive).await.map_err(|_| {
        ApiError::RequestTimeout("the file did not arrive before the token expired".into())
    })??;
    let received = hex::encode(sha256);
    let item = grant
        .items
        .iter()
        .find(|i| {
            i.sha256 == received && u64::try_from(staged.size_bytes()).ok() == Some(i.size_bytes)
        })
        .ok_or_else(|| {
            ApiError::Conflict(format!(
                "no file of this token has sha256 {received} ({} bytes received)",
                staged.size_bytes()
            ))
        })?;

    let claims: Vec<Uuid> = item.links.iter().map(|(c, _)| *c).collect();
    let mut tx = state.db.write_as(&viewer).await?;
    let owner = new_file_ownership(
        &mut tx,
        &viewer,
        &claims,
        grant.owner_group_id,
        grant.visibility,
    )
    .await
    .map_err(|e| match e {
        // The same arguments were accepted when the token was issued.
        ApiError::Validation(_) => ApiError::Conflict(CLAIMS_CHANGED.into()),
        other => other,
    })?;
    let blob_id = figure_blob_id(grant.agent_id, &owner, &sha256);
    if blob_id != item.blob_id {
        return Err(ApiError::Conflict(CLAIMS_CHANGED.into()));
    }
    check_already_stored(&mut tx, &viewer, blob_id, &owner).await?;
    let blob = BlobRepository::store_staged_with_id(
        &mut tx,
        &state.blob_dir,
        staged,
        blob_id,
        &viewer,
        &item.filename,
        &item.mime_type,
        grant.agent_id,
        None,
        &[],
        &serde_json::json!({}),
        owner,
    )
    .await
    .map_err(|e| match e {
        episcience_db::errors::DbError::Constraint(m) => ApiError::Conflict(m),
        other => other.into(),
    })?;
    let links = link_all(
        &mut tx,
        &viewer,
        grant.agent_id,
        &[FileLinks {
            blob_id: blob.id,
            sha256: Some(&sha256),
            source: &item.source,
            links: &item.links,
        }],
    )
    .await
    .map_err(|(_, e)| e)?
    .remove(0);
    tx.commit().await?;
    Ok(Json(FigureView {
        blob_id: blob.id,
        file: FileView::from(&blob),
        content_hash: hex::encode(&blob.content_hash),
        sha256: Some(received),
        links,
    }))
}

/// The figure upload route, outside the access-token gate; without `key` it answers 503.
pub fn router(state: ElnState, key: Option<FigureTokenKey>) -> Router {
    Router::new()
        .route(FIGURE_UPLOAD_PATH, put(upload_figure))
        .layer(Extension(key))
        .with_state(state)
}
