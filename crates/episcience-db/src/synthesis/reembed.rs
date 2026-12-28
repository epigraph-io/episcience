//! Recomputing the stored search vectors, as the migration owner:
//! `episcience-migrate recompute-embeddings`. An operator step, run by nothing
//! else, for when what stage 6 embeds ([`narrative_head`]) or the embedder
//! changed: vectors of two kinds cannot be compared with each other.

use epigraph_embeddings::EmbeddingService;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::publish::narrative_head;
use crate::errors::embedding_failure;
use crate::ledger::LedgerError;
use crate::SynthesisEmbeddingsRepository;

/// What a run found and did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Recomputed {
    /// Complete syntheses, stale ones included.
    pub found: usize,
    /// How many vectors are stored per recorded model, before the run.
    pub by_model: Vec<(String, i64)>,
    /// Vectors written (0 without `apply`).
    pub written: usize,
}

/// Embed the narrative head of every complete synthesis again with `embedder`
/// and store the vector under `model`. Without `apply`, only count. Each
/// vector is written on its own, with no transaction held across the call to
/// the embedder, so a run that fails part way keeps what it wrote and can be
/// run again. Leaves `conn` with `search_path = public`.
///
/// # Errors
/// [`LedgerError::Refused`] when row security hides rows from this session
/// (some vectors would silently stay old), or when the embedder fails, without
/// the provider's words ([`embedding_failure`]); a database error.
pub async fn recompute(
    conn: &mut PgConnection,
    embedder: &dyn EmbeddingService,
    model: &str,
    apply: bool,
) -> Result<Recomputed, LedgerError> {
    let sees_every_row: bool = sqlx::query_scalar(
        "SELECT public.epigraph_bypass() OR r.rolsuper OR r.rolbypassrls
           FROM pg_catalog.pg_roles r WHERE r.rolname = current_user",
    )
    .fetch_one(&mut *conn)
    .await?;
    if !sees_every_row {
        return Err(LedgerError::Refused(
            "recompute-embeddings: this session cannot see every synthesis (row security); \
             run it as the migration owner"
                .into(),
        ));
    }
    // The migrator's session resolves names in `episcience_meta` only; the
    // repository's upsert expects the application's `public`.
    sqlx::query("SET search_path = public")
        .execute(&mut *conn)
        .await?;
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM public.syntheses WHERE status = 'complete' ORDER BY completed_at, id",
    )
    .fetch_all(&mut *conn)
    .await?;
    let by_model = sqlx::query(
        "SELECT se.embedding_model, count(*) AS n FROM public.synthesis_embeddings se
           JOIN public.syntheses s ON s.id = se.synthesis_id
          WHERE s.status = 'complete' GROUP BY 1 ORDER BY 1",
    )
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(|r| (r.get("embedding_model"), r.get("n")))
    .collect();
    let mut out = Recomputed {
        found: ids.len(),
        by_model,
        written: 0,
    };
    if !apply {
        return Ok(out);
    }
    for id in ids {
        // Deleted since the list was read: nothing to do.
        let narrative: Option<String> = sqlx::query_scalar(
            "SELECT narrative FROM public.syntheses WHERE id = $1 AND status = 'complete'",
        )
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(narrative) = narrative else { continue };
        let refused = |e: String| {
            LedgerError::Refused(format!(
                "recompute-embeddings: synthesis {id}: {e} ({} written before it; run it again)",
                out.written
            ))
        };
        let vector = embedder
            .generate(narrative_head(&narrative))
            .await
            .map_err(|e| refused(embedding_failure(&e)))?;
        SynthesisEmbeddingsRepository::upsert(&mut *conn, id, &vector, model, "narrative_head")
            .await
            .map_err(|e| refused(e.to_string()))?;
        out.written += 1;
    }
    Ok(out)
}
