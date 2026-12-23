use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::errors::ApiError;
use crate::state::ElnState;
use episcience_db::NotebookRepository;

#[derive(Deserialize)]
pub struct FullTextParams {
    pub q: String,
    #[serde(default = "default_limit")]
    pub limit: i64,
    /// Also return claims that are no longer current (superseded, retracted
    /// or a duplicate); each hit's `retired` says which they are.
    #[serde(default)]
    pub include_retired: bool,
}

fn default_limit() -> i64 {
    20
}

#[derive(Serialize)]
pub struct SearchResult {
    pub claim_id: Uuid,
    pub content: String,
    pub rank: f32,
    pub retired: bool,
}

async fn fulltext_search(
    State(state): State<ElnState>,
    Extension(viewer): Extension<crate::middleware::CallerViewer>,
    Query(params): Query<FullTextParams>,
) -> Result<Json<Vec<SearchResult>>, ApiError> {
    if params.q.trim().is_empty() {
        return Err(ApiError::Validation("query cannot be empty".into()));
    }

    // Read AS the caller: exactly the claims the kernel would show it.
    let mut conn = state.db.read_as(&viewer).await?;
    let results = NotebookRepository::fulltext_search(
        &mut conn,
        &viewer,
        &params.q,
        params.include_retired,
        params.limit.min(100),
    )
    .await?;

    Ok(Json(
        results
            .into_iter()
            .map(|r| SearchResult {
                claim_id: r.claim_id,
                content: r.content,
                rank: r.rank,
                retired: r.retired,
            })
            .collect(),
    ))
}

pub fn router(state: ElnState) -> Router {
    Router::new()
        .route("/api/v1/eln/search/fulltext", get(fulltext_search))
        .with_state(state)
}
