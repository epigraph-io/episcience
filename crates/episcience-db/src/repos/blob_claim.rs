//! `blob_claims` (migration 5045): typed links from a stored file to an
//! existing kernel claim. A link's pair is its blob's and is never declared
//! here; the database's guards decide which claim a blob may be linked to.

use chrono::{DateTime, Datelike, Utc};
use epigraph_db::Viewer;
use episcience_core::BlobClaimRelation;
use serde::{Deserialize, Serialize};
use sqlx::Row;
use uuid::Uuid;

use crate::errors::DbError;

pub struct BlobClaimRepository;

/// A link to write. `source_sha256` is the SHA-256 of the file as it was
/// taken from its source (the blob's own `content_hash` is BLAKE3).
#[derive(Debug, Clone)]
pub struct NewBlobClaim<'a> {
    pub blob_id: Uuid,
    pub claim_id: Uuid,
    pub relation: BlobClaimRelation,
    pub figure_label: Option<&'a str>,
    pub source_page: Option<i32>,
    /// `[x0, y0, x1, y1]` on the source page.
    pub bounding_box: Option<[f64; 4]>,
    pub source_url: Option<&'a str>,
    pub source_sha256: Option<&'a [u8; 32]>,
    pub attached_by: Uuid,
}

/// Where a link says its file was taken from.
#[derive(Debug, Clone, PartialEq)]
pub struct BlobClaimSource {
    pub figure_label: Option<String>,
    pub source_page: Option<i32>,
    pub bounding_box: Option<Vec<f64>>,
    pub source_url: Option<String>,
}

/// A link with the metadata of its blob, as a reader sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct BlobClaimLink {
    pub id: Uuid,
    pub blob_id: Uuid,
    pub claim_id: Uuid,
    pub relation: String,
    pub figure_label: Option<String>,
    pub source_page: Option<i32>,
    pub bounding_box: Option<Vec<f64>>,
    pub source_url: Option<String>,
    pub source_sha256: Option<Vec<u8>>,
    pub attached_by: Uuid,
    pub created_at: DateTime<Utc>,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: i64,
    pub content_hash: Vec<u8>,
    pub hash_algorithm: String,
    pub storage: String,
    /// The owner group of the link and its blob (they always agree).
    pub owner_group_id: Uuid,
    /// The file belongs to the group that owns the claim. `false`: another
    /// group attached a file of its own.
    pub by_claim_owner: bool,
}

impl BlobClaimLink {
    /// Where [`BlobClaimRepository::list_readable`] continues after this link.
    #[must_use]
    pub fn cursor(&self) -> LinkCursor {
        LinkCursor {
            foreign: !self.by_claim_owner,
            claim_id: self.claim_id,
            page: self.source_page.unwrap_or(NO_PAGE),
            created_at: self.created_at,
            id: self.id,
        }
    }
}

/// The sort key of a link in [`BlobClaimRepository::list_readable`]. It grants
/// nothing: a page is read under the reader's own visibility.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LinkCursor {
    foreign: bool,
    claim_id: Uuid,
    page: i32,
    created_at: DateTime<Utc>,
    id: Uuid,
}

impl LinkCursor {
    /// Whether a link can have this key. A cursor comes back from the caller,
    /// and its date type reaches beyond what the database can compare.
    #[must_use]
    pub fn is_possible(&self) -> bool {
        (1970..=9999).contains(&self.created_at.year())
    }
}

/// Where a link without a page sorts: last (the SQL's `COALESCE`).
const NO_PAGE: i32 = i32::MAX;

impl BlobClaimRepository {
    /// Write a link; `false` when the same blob already has a link of this
    /// relation to this claim (that link is left as it is).
    pub async fn link<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        new: &NewBlobClaim<'_>,
    ) -> Result<bool, DbError> {
        let done = sqlx::query(
            "INSERT INTO blob_claims (blob_id, claim_id, relation, figure_label, source_page, \
                 bounding_box, source_url, source_sha256, attached_by) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
             ON CONFLICT (blob_id, claim_id, relation) DO NOTHING",
        )
        .bind(new.blob_id)
        .bind(new.claim_id)
        .bind(new.relation.as_str())
        .bind(new.figure_label)
        .bind(new.source_page)
        .bind(new.bounding_box.map(|b| b.to_vec()))
        .bind(new.source_url)
        .bind(new.source_sha256.map(|h| &h[..]))
        .bind(new.attached_by)
        .execute(executor)
        .await?;
        Ok(done.rows_affected() == 1)
    }

    /// The source fields of one link that `viewer` can read.
    pub async fn get_readable<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        viewer: &Viewer,
        blob_id: Uuid,
        claim_id: Uuid,
        relation: BlobClaimRelation,
    ) -> Result<BlobClaimSource, DbError> {
        let sql = viewer.splice(
            "SELECT l.figure_label, l.source_page, l.bounding_box, l.source_url \
               FROM blob_claims l \
              WHERE l.blob_id = $1 AND l.claim_id = $2 AND l.relation = $3 \
                /* {VISIBILITY:l} */",
            4,
        );
        let mut q = sqlx::query(&sql)
            .bind(blob_id)
            .bind(claim_id)
            .bind(relation.as_str());
        if let Some(groups) = viewer.group_bind() {
            q = q.bind(groups);
        }
        let r = q
            .fetch_optional(executor)
            .await?
            .ok_or_else(|| DbError::NotFound {
                entity: "link of blob".into(),
                id: blob_id.to_string(),
            })?;
        Ok(BlobClaimSource {
            figure_label: r.get("figure_label"),
            source_page: r.get("source_page"),
            bounding_box: r.get("bounding_box"),
            source_url: r.get("source_url"),
        })
    }

    /// The links of any of `claim_ids` and, when given, of `blob_id`, that
    /// `viewer` can read: the link, its blob and its claim must each be
    /// readable. An empty `claim_ids` matches every claim, so at least one
    /// filter is required (`Constraint` otherwise). Files of a claim's own
    /// group come first over the whole list, so no number of files another
    /// group attaches puts them out of reach; then by claim, page and age.
    /// At most `limit` rows, starting after `after`.
    pub async fn list_readable<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        viewer: &Viewer,
        claim_ids: &[Uuid],
        blob_id: Option<Uuid>,
        after: Option<&LinkCursor>,
        limit: i64,
    ) -> Result<Vec<BlobClaimLink>, DbError> {
        if claim_ids.is_empty() && blob_id.is_none() {
            return Err(DbError::Constraint(
                "listing links needs a claim or a blob".into(),
            ));
        }
        let sql = viewer.splice(
            "SELECT l.id, l.blob_id, l.claim_id, l.relation, l.figure_label, l.source_page, \
                    l.bounding_box, l.source_url, l.source_sha256, l.attached_by, l.created_at, \
                    b.filename, b.mime_type, b.size_bytes, b.content_hash, b.hash_algorithm, \
                    b.storage, l.owner_group_id, \
                    l.owner_group_id IS NOT DISTINCT FROM c.owner_group_id AS by_claim_owner \
               FROM blob_claims l \
               JOIN blobs b ON b.id = l.blob_id \
               JOIN claims c ON c.id = l.claim_id \
              WHERE (cardinality($1::uuid[]) = 0 OR l.claim_id = ANY($1)) \
                AND ($2::uuid IS NULL OR l.blob_id = $2) \
                AND ($8::uuid IS NULL \
                     OR ((l.owner_group_id IS DISTINCT FROM c.owner_group_id), l.claim_id, \
                         COALESCE(l.source_page, 2147483647), l.created_at, l.id) \
                        > ($4::boolean, $5::uuid, $6::integer, $7::timestamptz, $8)) \
                /* {VISIBILITY:l} */ /* {VISIBILITY:b} */ /* {VISIBILITY:c} */ \
              ORDER BY (l.owner_group_id IS DISTINCT FROM c.owner_group_id), l.claim_id, \
                       COALESCE(l.source_page, 2147483647), l.created_at, l.id \
              LIMIT $3",
            9,
        );
        let mut q = sqlx::query(&sql)
            .bind(claim_ids)
            .bind(blob_id)
            .bind(limit)
            .bind(after.map(|a| a.foreign))
            .bind(after.map(|a| a.claim_id))
            .bind(after.map(|a| a.page))
            .bind(after.map(|a| a.created_at))
            .bind(after.map(|a| a.id));
        if let Some(groups) = viewer.group_bind() {
            q = q.bind(groups);
        }
        let rows = q.fetch_all(executor).await?;
        Ok(rows
            .iter()
            .map(|r| BlobClaimLink {
                id: r.get("id"),
                blob_id: r.get("blob_id"),
                claim_id: r.get("claim_id"),
                relation: r.get("relation"),
                figure_label: r.get("figure_label"),
                source_page: r.get("source_page"),
                bounding_box: r.get("bounding_box"),
                source_url: r.get("source_url"),
                source_sha256: r.get("source_sha256"),
                attached_by: r.get("attached_by"),
                created_at: r.get("created_at"),
                filename: r.get("filename"),
                mime_type: r.get("mime_type"),
                size_bytes: r.get("size_bytes"),
                content_hash: r.get("content_hash"),
                hash_algorithm: r.get("hash_algorithm"),
                storage: r.get("storage"),
                owner_group_id: r.get("owner_group_id"),
                by_claim_owner: r.get("by_claim_owner"),
            })
            .collect())
    }
}
