//! Stage 6 — Publish.
//!
//! Stage 6 takes a fully-narrated synthesis and, each step on the caller's
//! connection (the worker's stage transaction, stamped as the synthesis'
//! acting principal):
//!
//! 1. **Plans** PROV-O provenance edges (`stage6_plan_edges_conn`) — one
//!    `WAS_DERIVED_FROM` per cited claim, one `REFINES` for the parent
//!    synthesis (if any), one `COMPOSED_OF` per prerequisite synthesis whose
//!    text the narrative was composed with, and one `ATTRIBUTED_TO` for the
//!    owning agent. Rows go into
//!    `synthesis_provo_edges` with `written_at IS NULL`.
//!
//! 2. **Embeds** the narrative head ([`narrative_head`]) — the first 1000
//!    bytes after the leading headings; the handler embeds it with no transaction open and
//!    stores it in `synthesis_embeddings`.
//!
//! 3. **Hashes** the canonical (query, snapshot, narrative) tuple
//!    (`compute_content_hash`) — pure BLAKE3 over deterministic JSON. Used
//!    for cache keying and idempotency.
//!
//! 4. **Writes** the kernel PROV edges IN PROCESS (`stage6_write_edges_conn`)
//!    — public and publishable syntheses only (otherwise the rows are
//!    deferred `private`); one kernel `edges` row and one `edge.added` event
//!    per pending row.
//!
//! 5. **Marks complete** (`stage6_mark_complete_conn`) — only when zero edges
//!    remain pending; otherwise refuses with [`SynthesisError::EdgeWrite`].
//!    The underlying `save_narrative` call sets narrative + content_hash +
//!    status='complete' + completed_at atomically.
//!
//! Pending rows a failed or narrowed-then-widened synthesis leaves behind are
//! written later by the worker's `stage6_pending` worklist, as the
//! synthesis' job principal.
//!
//! All substeps are free functions (not methods on `SynthesisPipeline`) so
//! Stage 6 stays decoupled from the `L: LlmClient` / `P: EdgeProvider`
//! generics that earlier stages need.

use uuid::Uuid;

use episcience_core::synthesis::errors::SynthesisError;
use episcience_core::synthesis::{ProvenanceEdge, SubgraphSnapshot};

use crate::{SynthesisProvoEdgesRepository, SynthesisRepository};

/// Documented per-call cap on how many embeddings a single Stage 6 invocation
/// is willing to generate. Stage 6 only embeds one head string, so this is
/// effectively documentation for downstream batch flows (Phase 4 staleness
/// re-embedding) — kept here next to the embed step for discoverability.
pub const MAX_EMBEDDING_BATCH: usize = 500;

// ──────────────────────────────────────────────────────────────────────────────
// 6a — plan
// ──────────────────────────────────────────────────────────────────────────────

/// Stage 6a — Plan provenance edges, on the caller's connection (inside the
/// caller's transaction).
///
/// Builds the canonical edge set for this synthesis and makes it the
/// synthesis' planned outbox (`written_at IS NULL`): every unwritten row of an
/// earlier attempt (pending or deferred) is discarded first, so a retry that
/// cites a different claim set never leaves a row naming a claim it dropped;
/// rows already written stay (their kernel edges exist). Repeat invocations
/// are safe: the insert uses `ON CONFLICT DO NOTHING` on the PRIMARY KEY
/// `(synthesis_id, predicate, target_kind, target_id)`, which a written row
/// keeps.
///
/// Edge layout:
///
/// - one `WAS_DERIVED_FROM` per element of `cited_claim_ids`
///   (`target_kind = "claim"`)
/// - optional `REFINES` to `parent_synthesis_id`
///   (`target_kind = "synthesis"`)
/// - one `COMPOSED_OF` per element of `used_prereq_ids`, the prerequisites
///   whose text the narrative was composed with (`target_kind = "synthesis"`)
/// - one `ATTRIBUTED_TO` to `owner_agent_id`
///   (`target_kind = "agent"`)
/// - optional `REFINES` to `workflow_run_id`
///   (`target_kind = "workflow"`) — correlation edge linking this synthesis
///   to the EpiGraph workflow run that triggered it. `None` for syntheses
///   triggered directly (REST / MCP).
///
/// # Errors
/// [`SynthesisError::Db`] on any insert failure.
pub async fn stage6_plan_edges_conn(
    conn: &mut sqlx::PgConnection,
    synthesis_id: Uuid,
    cited_claim_ids: &[Uuid],
    parent_synthesis_id: Option<Uuid>,
    used_prereq_ids: &[Uuid],
    owner_agent_id: Uuid,
    workflow_run_id: Option<Uuid>,
) -> Result<(), SynthesisError> {
    let mut edges = Vec::with_capacity(cited_claim_ids.len() + used_prereq_ids.len() + 3);
    for &claim_id in cited_claim_ids {
        edges.push(ProvenanceEdge {
            predicate: "WAS_DERIVED_FROM".into(),
            target_kind: "claim".into(),
            target_id: claim_id,
        });
    }
    if let Some(parent) = parent_synthesis_id {
        edges.push(ProvenanceEdge {
            predicate: "REFINES".into(),
            target_kind: "synthesis".into(),
            target_id: parent,
        });
    }
    for &prereq in used_prereq_ids {
        edges.push(ProvenanceEdge {
            predicate: "COMPOSED_OF".into(),
            target_kind: "synthesis".into(),
            target_id: prereq,
        });
    }
    edges.push(ProvenanceEdge {
        predicate: "ATTRIBUTED_TO".into(),
        target_kind: "agent".into(),
        target_id: owner_agent_id,
    });
    if let Some(wf_id) = workflow_run_id {
        edges.push(ProvenanceEdge {
            predicate: "REFINES".into(),
            target_kind: "workflow".into(),
            target_id: wf_id,
        });
    }

    // Replace, never accumulate: an earlier attempt's unwritten rows may name
    // claims this attempt no longer cites.
    SynthesisProvoEdgesRepository::replace_unwritten(&mut *conn, synthesis_id, &edges)
        .await
        .map_err(|e| stage_error(&e))?;
    Ok(())
}

// ──────────────────────────────────────────────────────────────────────────────
// 6b — the narrative head
// ──────────────────────────────────────────────────────────────────────────────

/// The most text stage 6 embeds, in bytes.
const NARRATIVE_HEAD_MAX_BYTES: usize = 1000;

/// The text stage 6 embeds: `narrative` without its leading headings and
/// blank lines, across paragraphs, cut to at most
/// [`NARRATIVE_HEAD_MAX_BYTES`] on a character boundary. A narrative of
/// nothing but headings is embedded as it is.
///
/// Changing what this returns makes the stored vectors incomparable with new
/// ones: `episcience-migrate recompute-embeddings` (`docs/deploy.md`).
pub fn narrative_head(narrative: &str) -> &str {
    let mut body = narrative;
    while let Some(line) = body.split_inclusive('\n').next() {
        if !line.trim().is_empty() && !is_atx_heading(line) {
            break;
        }
        body = &body[line.len()..];
    }
    if body.is_empty() {
        body = narrative;
    }
    let mut cut = body.len().min(NARRATIVE_HEAD_MAX_BYTES);
    while !body.is_char_boundary(cut) {
        cut -= 1;
    }
    &body[..cut]
}

/// Whether `line` is a Markdown heading: one to six `#`, then a space or the
/// end of the line.
fn is_atx_heading(line: &str) -> bool {
    let line = line.trim();
    let rest = line.trim_start_matches('#');
    (1..=6).contains(&(line.len() - rest.len()))
        && (rest.is_empty() || rest.starts_with([' ', '\t']))
}

// ──────────────────────────────────────────────────────────────────────────────
// 6c — compute_content_hash
// ──────────────────────────────────────────────────────────────────────────────

/// Stage 6c — Compute the canonical content hash.
///
/// BLAKE3 over the concatenation of:
///   - `query` bytes
///   - canonical JSON serialization of `snapshot`
///   - `narrative` bytes
///
/// The same triple always produces the same 32-byte digest; any change to
/// any input changes the digest. Used by the cache layer (Phase 3) to detect
/// whether a previously-computed synthesis is still valid for a re-issued
/// query.
///
/// Pure function — no DB, no async, no panics on well-formed inputs. The
/// `serde_json::to_string` call cannot fail for `SubgraphSnapshot` (all
/// fields serialize cleanly), so we `expect()`; if the type ever grows a
/// non-serializable field, the test suite catches the regression.
pub fn compute_content_hash(query: &str, snapshot: &SubgraphSnapshot, narrative: &str) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(query.as_bytes());
    let canonical = serde_json::to_string(snapshot).expect("SubgraphSnapshot serializes");
    hasher.update(canonical.as_bytes());
    hasher.update(narrative.as_bytes());
    *hasher.finalize().as_bytes()
}

// ──────────────────────────────────────────────────────────────────────────────
// Publishability
// ──────────────────────────────────────────────────────────────────────────────

/// Whether synthesis `id` may be named in public: it is not `deleted`, it is
/// `public`, every member claim is public, its parent (if any) is public, and
/// every prerequisite exists and is public. The database's publish rule
/// (5035) narrows a public synthesis that fails the membership half at
/// completion; this check lets stage 6 withhold
/// its kernel edges and `synthesis.*` events BEFORE that happens (the edges
/// are written before the status flips).
///
/// The membership, parent and prerequisite half asks the database's own rule
/// (`episcience_synthesis_is_publishable`), so that half's answer is the
/// guard's; the status half is this gate's own (a row the user deleted is
/// never named in public: no kernel edge, no `synthesis.*` event, whatever a
/// job still running on it does). On a row-secured session the member half is
/// counted over ALL membership rows (a claim narrowed out of the caller's
/// reach hides its membership row, and a count over the session's rows alone
/// would call the synthesis publishable), and a hidden parent or
/// prerequisite counts as non-public.
pub async fn is_publishable<'e, E>(executor: E, id: Uuid) -> Result<bool, SynthesisError>
where
    E: sqlx::PgExecutor<'e>,
{
    publishable(executor, id).await.map_err(|e| stage_error(&e))
}

/// [`is_publishable`] with the database's own error.
async fn publishable<'e, E>(executor: E, id: Uuid) -> Result<bool, sqlx::Error>
where
    E: sqlx::PgExecutor<'e>,
{
    let ok: Option<bool> = sqlx::query_scalar(
        "SELECT s.visibility = 'public'
            AND s.status <> 'deleted'
            AND public.episcience_synthesis_is_publishable(s.id, s.parent_synthesis_id, s.prereq_synthesis_ids)
           FROM syntheses s WHERE s.id = $1",
    )
    .bind(id)
    .fetch_optional(executor)
    .await?;
    Ok(ok.unwrap_or(false))
}

// ──────────────────────────────────────────────────────────────────────────────
// 6d, 6e — kernel PROV edges and events in process, on the caller's
// (owner-stamped) transaction, no service credential; then completion.
// ──────────────────────────────────────────────────────────────────────────────

/// The four PROV predicates stage 6 plans, each with the one target kind it
/// may name (`REFINES` also names a workflow run). The kernel's HTTP edge
/// route validated the predicate against its allowlist; the in-process
/// writer calls the repository directly, so it validates against this fixed
/// set instead and never writes anything else under a synthesis' name.
pub const PROVO_EDGE_SHAPES: [(&str, &str); 5] = [
    ("WAS_DERIVED_FROM", "claim"),
    ("REFINES", "synthesis"),
    ("REFINES", "workflow"),
    ("COMPOSED_OF", "synthesis"),
    ("ATTRIBUTED_TO", "agent"),
];

/// Whether `(predicate, target_kind)` is one of [`PROVO_EDGE_SHAPES`].
pub fn is_provo_edge_shape(predicate: &str, target_kind: &str) -> bool {
    PROVO_EDGE_SHAPES
        .iter()
        .any(|(p, k)| *p == predicate && *k == target_kind)
}

/// Whether `e` is the database refusing a write to the session's principal: row
/// security or a row guard, SQLSTATE 42501. A missing grant has the same
/// SQLSTATE and is a fault of the deployment, so it is not one.
#[must_use]
pub fn is_write_refusal(e: &(dyn std::error::Error + 'static)) -> bool {
    let mut next = Some(e);
    while let Some(e) = next {
        if let Some(sqlx::Error::Database(d)) = e.downcast_ref::<sqlx::Error>() {
            return d.code().as_deref() == Some("42501")
                && !d.message().starts_with("permission denied for ");
        }
        next = match e.downcast_ref::<crate::errors::DbError>() {
            // Not a `source()` of the EpiScience error.
            Some(crate::errors::DbError::Kernel(k)) => Some(k),
            _ => e.source(),
        };
    }
    false
}

/// A failed write or read of the publish stage: a refusal of the principal
/// ([`is_write_refusal`]) or a database failure.
#[must_use]
pub fn stage_error(e: &(dyn std::error::Error + 'static)) -> SynthesisError {
    if is_write_refusal(e) {
        SynthesisError::WriteRefused(e.to_string())
    } else {
        SynthesisError::Db(e.to_string())
    }
}

/// What an in-process stage-6 write did. The caller COMMITS its transaction
/// in every case (the written edges, their events and a failed row's attempt
/// counter are all meant to persist), then treats `failure` as the stage's
/// error.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct EdgeWriteOutcome {
    /// Kernel edge ids written by this call, in outbox order.
    pub written: Vec<Uuid>,
    /// Rows newly deferred as `private` (the synthesis is not publishable).
    pub deferred: u64,
    /// Unwritten claim-target rows discarded because no cluster of the
    /// synthesis cites their claim
    /// ([`SynthesisProvoEdgesRepository::discard_uncited_unwritten`]).
    pub discarded: u64,
    /// The first failure, if any, in the kernel's own words: for the log. The
    /// row carries [`SynthesisError::recorded_reason`] in `last_error` and one
    /// more `attempt_count`, and the remaining rows were not attempted.
    pub failure: Option<String>,
    /// The failure is the database refusing the write to this principal
    /// ([`is_write_refusal`]).
    pub refused: bool,
}

impl EdgeWriteOutcome {
    /// [`Self::failure`] as the stage's error, if there is one.
    #[must_use]
    pub fn error(&self) -> Option<SynthesisError> {
        let text = self.failure.clone()?;
        Some(if self.refused {
            SynthesisError::WriteRefused(text)
        } else {
            SynthesisError::EdgeWrite(text)
        })
    }

    /// Log the rows this call deferred as `private`, if any (backlog
    /// 28a94e93). Deferral is by design (E1-D10: a synthesis' PROV edges are
    /// written only once it is public and publishable), but it must not be
    /// silent: its `synthesis_provo_edges` rows keep `epigraph_edge_id` NULL
    /// until then. Callers log AFTER committing the transaction that deferred
    /// the rows, so a rolled-back deferral is never reported.
    pub fn log_deferred(&self, synthesis_id: Uuid) {
        if self.deferred > 0 {
            tracing::info!(
                %synthesis_id,
                deferred = self.deferred,
                "stage 6: PROV edges deferred (synthesis not publishable)"
            );
        }
    }
}

/// Stage 6d, in process: write this synthesis' pending outbox rows as kernel
/// `edges` rows on `conn`, which the caller has stamped as the synthesis'
/// acting principal (the worker). Per edge, an `edge.added` event goes into
/// the kernel `events` table on the same connection, with `actor` as its
/// actor.
///
/// Public only (E1d): a synthesis that is not
/// public AND publishable (asked of the database's own rule on this
/// connection) gets its unwritten rows deferred as `private`, and no edge and
/// no event are written. Each edge is inserted under a SAVEPOINT, so a
/// refused insert rolls back only itself and its failure can be recorded
/// on the row before the call returns.
///
/// First, every unwritten claim-target row whose claim no cluster of the
/// synthesis cites is discarded
/// ([`SynthesisProvoEdgesRepository::discard_uncited_unwritten`]), so no
/// kernel edge ever names a claim the synthesis does not cite, whichever
/// attempt planned the row and whether or not the replan could see it.
///
/// # Errors
/// [`SynthesisError::Db`] when the outbox itself cannot be read or updated
/// (the caller rolls back). An edge the kernel refuses is NOT an `Err`: it
/// is reported in [`EdgeWriteOutcome::failure`] so the caller can commit the
/// recorded attempt.
pub async fn stage6_write_edges_conn(
    conn: &mut sqlx::PgConnection,
    synthesis_id: Uuid,
    actor: Option<Uuid>,
) -> Result<EdgeWriteOutcome, SynthesisError> {
    use sqlx::Acquire;

    // Never name an uncited claim: an unwritten row whose claim no cluster
    // cites (left by an earlier attempt, including one the replan could not
    // see) is discarded before anything is written or deferred.
    let discarded =
        SynthesisProvoEdgesRepository::discard_uncited_unwritten(&mut *conn, synthesis_id)
            .await
            .map_err(|e| stage_error(&e))?;
    let mut outcome = EdgeWriteOutcome {
        discarded,
        ..EdgeWriteOutcome::default()
    };
    if !is_publishable(&mut *conn, synthesis_id).await? {
        outcome.deferred =
            SynthesisProvoEdgesRepository::defer_unwritten(&mut *conn, synthesis_id, "private")
                .await
                .map_err(|e| stage_error(&e))?;
        return Ok(outcome);
    }
    let pending = SynthesisProvoEdgesRepository::list_pending(&mut *conn, synthesis_id)
        .await
        .map_err(|e| stage_error(&e))?;
    for edge in pending {
        // An error is what the log gets and what the row gets.
        let written: Result<Uuid, (String, String)> =
            if !is_provo_edge_shape(&edge.predicate, &edge.target_kind) {
                let own = format!(
                    "refused: ({}, {}) is not a synthesis PROV edge shape",
                    edge.predicate, edge.target_kind
                );
                Err((own.clone(), own))
            } else {
                let mut sp = conn.begin().await.map_err(|e| stage_error(&e))?;
                match epigraph_db::EdgeRepository::create(
                    &mut *sp,
                    synthesis_id,
                    "synthesis",
                    edge.target_id,
                    &edge.target_kind,
                    &edge.predicate,
                    None,
                    None,
                    None,
                )
                .await
                {
                    Ok(id) => {
                        sp.commit().await.map_err(|e| stage_error(&e))?;
                        Ok(id)
                    }
                    Err(e) => {
                        outcome.refused = is_write_refusal(&e);
                        sp.rollback().await.map_err(|e| stage_error(&e))?;
                        let detail = e.to_string();
                        let reason = if outcome.refused {
                            SynthesisError::WriteRefused(detail.clone())
                        } else {
                            SynthesisError::EdgeWrite(detail.clone())
                        }
                        .recorded_reason();
                        Err((detail, reason))
                    }
                }
            };
        match written {
            Ok(edge_id) => {
                SynthesisProvoEdgesRepository::mark_written(
                    &mut *conn,
                    synthesis_id,
                    &edge.predicate,
                    &edge.target_kind,
                    edge.target_id,
                    edge_id,
                )
                .await
                .map_err(|e| stage_error(&e))?;
                epigraph_db::EventRepository::publish_or_log_conn(
                    &mut *conn,
                    "edge.added",
                    actor,
                    &serde_json::json!({
                        "edge_id": edge_id,
                        "source_type": "synthesis",
                        "source_id": synthesis_id,
                        "target_type": edge.target_kind,
                        "target_id": edge.target_id,
                        "relationship": edge.predicate,
                    }),
                )
                .await;
                outcome.written.push(edge_id);
            }
            Err((detail, reason)) => {
                SynthesisProvoEdgesRepository::record_failure(
                    &mut *conn,
                    synthesis_id,
                    &edge.predicate,
                    &edge.target_kind,
                    edge.target_id,
                    &reason,
                )
                .await
                .map_err(|e| stage_error(&e))?;
                outcome.failure = Some(detail);
                return Ok(outcome);
            }
        }
    }
    let remaining = SynthesisProvoEdgesRepository::count_pending(&mut *conn, synthesis_id)
        .await
        .map_err(|e| stage_error(&e))?;
    if remaining > 0 {
        outcome.failure = Some(format!("{remaining} edges still pending after write loop"));
    }
    Ok(outcome)
}

/// Publish a `synthesis.*` event in process, on `conn`, only when the
/// synthesis is public AND publishable (asked on the same connection): the
/// kernel `events` table is readable without a group check and the payload
/// carries the query text. Returns whether an event was written; `false`
/// means the synthesis is not public.
///
/// Both statements run under a SAVEPOINT, so after an error the caller's
/// transaction is usable and holds no part of the event: the caller decides
/// whether to go on or to roll back.
///
/// # Errors
/// The database error of either statement, or of the savepoint.
pub async fn try_publish_synthesis_event_conn(
    conn: &mut sqlx::PgConnection,
    synthesis_id: Uuid,
    event_type: &str,
    actor: Option<Uuid>,
    payload: &serde_json::Value,
) -> Result<bool, epigraph_db::DbError> {
    let mut sp = sqlx::Connection::begin(&mut *conn).await?;
    let published = async {
        if !publishable(&mut *sp, synthesis_id).await? {
            return Ok(false);
        }
        epigraph_db::EventRepository::insert_on(&mut *sp, event_type, actor, payload).await?;
        Ok(true)
    }
    .await;
    match published {
        Ok(written) => {
            sp.commit().await?;
            if !written {
                tracing::debug!(event_type, %synthesis_id, "event withheld: synthesis is not public");
            }
            Ok(written)
        }
        Err(e) => {
            // If this fails too, the caller's next statement says so.
            if let Err(rb) = sp.rollback().await {
                tracing::warn!(event_type, %synthesis_id, error = %rb, "the event's savepoint was not rolled back");
            }
            Err(e)
        }
    }
}

/// [`try_publish_synthesis_event_conn`], best effort: a failure is logged and
/// the event is not written, whatever the cause. For an event published with
/// the write it reports, which must not fail because of it.
pub async fn publish_synthesis_event_conn(
    conn: &mut sqlx::PgConnection,
    synthesis_id: Uuid,
    event_type: &str,
    actor: Option<Uuid>,
    payload: &serde_json::Value,
) -> bool {
    match try_publish_synthesis_event_conn(conn, synthesis_id, event_type, actor, payload).await {
        Ok(written) => written,
        Err(e) => {
            tracing::warn!(event_type, %synthesis_id, error = %e, "event not published");
            false
        }
    }
}

/// Stage 6e — Mark the synthesis complete, on the caller's connection:
/// refuses while any outbox row is still pending (rows deferred as `private`
/// are not pending: they wait for the synthesis to become public), then
/// stores the narrative and marks the synthesis complete through
/// `SynthesisRepository::save_narrative` (narrative, `narrative_format`,
/// `content_hash`, `status='complete'`, `completed_at`, in one UPDATE of
/// exactly one row, or an error).
///
/// # Errors
/// [`SynthesisError::EdgeWrite`] while edges are pending;
/// [`SynthesisError::Db`] on a write failure.
pub async fn stage6_mark_complete_conn(
    conn: &mut sqlx::PgConnection,
    synthesis_id: Uuid,
    narrative: &str,
    content_hash: &[u8; 32],
) -> Result<(), SynthesisError> {
    let pending = SynthesisProvoEdgesRepository::count_pending(&mut *conn, synthesis_id)
        .await
        .map_err(|e| stage_error(&e))?;
    if pending > 0 {
        return Err(SynthesisError::EdgeWrite(format!(
            "cannot mark complete: {pending} edges pending"
        )));
    }
    SynthesisRepository::save_narrative(&mut *conn, synthesis_id, narrative, content_hash)
        .await
        .map_err(|e| stage_error(&e))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The head is the text under the title, across paragraphs. Kills: the
    /// first paragraph alone (the title), one heading skipped of two, and a
    /// hashtag taken for a heading.
    #[test]
    fn the_narrative_head_skips_leading_headings_and_spans_paragraphs() {
        assert_eq!(
            narrative_head("# Title\n\n## Section\n\nFirst.\n\n## Next\n\nSecond.\n"),
            "First.\n\n## Next\n\nSecond.\n"
        );
        assert_eq!(narrative_head("# Title\r\nBody"), "Body");
        assert_eq!(narrative_head("#hashtag first"), "#hashtag first");
        assert_eq!(narrative_head("####### seven"), "####### seven");
        assert_eq!(
            narrative_head("No heading.\n\nMore."),
            "No heading.\n\nMore."
        );
        assert_eq!(narrative_head("# Only a title\n"), "# Only a title\n");
        assert_eq!(narrative_head(""), "");
    }

    /// The cap applies to the text after the headings and never splits a
    /// character. Kills: a cap counted from the title, and a cut at byte 1000
    /// whatever is there.
    #[test]
    fn the_narrative_head_is_capped_on_a_character_boundary() {
        let body = format!("a{}", "\u{e9}".repeat(900));
        let narrative = format!("# Title\n\n{body}");
        let head = narrative_head(&narrative);
        assert_eq!(head.len(), 999);
        assert!(body.starts_with(head));
    }

    /// The in-process writer's shape set is exactly the five (predicate,
    /// target kind) pairs stage 6 plans (brief E1f requirement 4: the fixed
    /// predicates pinned by a unit test). Kills: a predicate or target kind
    /// added to, or dropped from, what the worker may write under a
    /// synthesis' name.
    #[test]
    fn the_prov_edge_shapes_are_exactly_the_planned_five() {
        let mut shapes: Vec<(&str, &str)> = PROVO_EDGE_SHAPES.to_vec();
        shapes.sort_unstable();
        assert_eq!(
            shapes,
            vec![
                ("ATTRIBUTED_TO", "agent"),
                ("COMPOSED_OF", "synthesis"),
                ("REFINES", "synthesis"),
                ("REFINES", "workflow"),
                ("WAS_DERIVED_FROM", "claim"),
            ]
        );
        assert!(is_provo_edge_shape("WAS_DERIVED_FROM", "claim"));
        assert!(!is_provo_edge_shape("ATTRIBUTED_TO", "claim"));
        assert!(!is_provo_edge_shape("REFINES", "claim"));
        assert!(!is_provo_edge_shape("supports", "claim"));
    }
}
