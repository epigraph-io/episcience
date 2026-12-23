use epigraph_db::Viewer;
use sqlx::{Connection, PgConnection, Row};
use uuid::Uuid;

use crate::errors::DbError;

/// One full-text search hit.
#[derive(Debug)]
pub struct FullTextResult {
    pub claim_id: Uuid,
    pub content: String,
    pub rank: f32,
    /// Whether the claim is no longer current: superseded, retracted or a
    /// duplicate (the kernel's `claims.is_current = false`).
    pub retired: bool,
}

pub struct NotebookRepository;

impl NotebookRepository {
    /// The longest one full-text search may run, in milliseconds.
    pub const SEARCH_TIMEOUT_MS: u32 = 10_000;

    /// Full-text search over claims, AS `viewer`. Current claims only, unless
    /// `include_retired`.
    ///
    /// On an application login every search reads the whole `claims` table:
    /// Postgres applies the row-security policy before any condition whose
    /// function is not marked LEAKPROOF, and `@@` is not, so the tsvector
    /// index cannot serve it. The statement is therefore cancelled after
    /// [`Self::SEARCH_TIMEOUT_MS`] (SQLSTATE 57014, a `DbError::Sqlx`). The
    /// limit is local to this read's own transaction, so it never stays on the
    /// pooled connection.
    ///
    /// The statement carries the kernel's `/* {VISIBILITY:c} */` splice, so it
    /// returns exactly the claims the kernel would show the caller (public, or
    /// owned by one of its groups), never another owner's group-owned claim.
    pub async fn fulltext_search(
        conn: &mut PgConnection,
        viewer: &Viewer,
        query: &str,
        include_retired: bool,
        limit: i64,
    ) -> Result<Vec<FullTextResult>, DbError> {
        let sql = viewer.splice(
            r#"
            SELECT
                c.id,
                c.content,
                ts_rank(c.content_tsv, plainto_tsquery('english', $1)) AS rank,
                NOT c.is_current AS retired
            FROM claims c
            WHERE c.content_tsv @@ plainto_tsquery('english', $1)
              AND ($3 OR c.is_current)
              /* {VISIBILITY:c} */
            ORDER BY rank DESC
            LIMIT $2
            "#,
            4,
        );
        let mut tx = conn.begin().await?;
        sqlx::query("SELECT set_config('statement_timeout', $1, true)")
            .bind(Self::SEARCH_TIMEOUT_MS.to_string())
            .execute(&mut *tx)
            .await?;
        let mut q = sqlx::query(&sql)
            .bind(query)
            .bind(limit)
            .bind(include_retired);
        if let Some(groups) = viewer.group_bind() {
            q = q.bind(groups);
        }
        let rows = q.fetch_all(&mut *tx).await?;
        // A read has nothing to keep; the rollback also ends the time limit
        // when `conn` is itself inside a transaction (a savepoint here).
        tx.rollback().await?;

        Ok(rows
            .iter()
            .map(|r| FullTextResult {
                claim_id: r.get("id"),
                content: r.get("content"),
                rank: r.get("rank"),
                retired: r.get("retired"),
            })
            .collect())
    }
}
