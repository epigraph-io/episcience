use epigraph_db::Viewer;
use episcience_core::synthesis::{
    SubgraphSnapshot, Synthesis, SynthesisStatus, SynthesisSummary, Visibility,
};
use episcience_core::Ownership;
use sqlx::postgres::PgQueryResult;
use sqlx::Row;
use uuid::Uuid;

use crate::errors::DbError;

pub struct SynthesisRepository;

/// Whether the worker may still write a synthesis row: `Live` unless the
/// row is in a terminal status, `complete` or `rejected` (a job already
/// finished it, with either verifier outcome) or `deleted` (the user
/// removed it). `failed` stays live: the queue retries a failed job, and the
/// retry restarts the row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowLiveness {
    Live,
    Complete,
    Deleted,
    Rejected,
}

/// What [`SynthesisRepository::charge_llm_call`] answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallCharge {
    /// The call is on the row: make it.
    Charged,
    /// The synthesis has made every call it may.
    AtCeiling,
    /// The row is not live, so nothing was charged.
    NotLive(RowLiveness),
}

impl RowLiveness {
    fn of_status(status: &str) -> Self {
        match status {
            "complete" => Self::Complete,
            "deleted" => Self::Deleted,
            "rejected" => Self::Rejected,
            _ => Self::Live,
        }
    }

    /// The status a non-live row has (`"live"` for a live one).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Complete => "complete",
            Self::Deleted => "deleted",
            Self::Rejected => "rejected",
        }
    }
}

/// `Ok` when exactly `want` rows were affected, `NotFound` when none were,
/// an error otherwise. Every UPDATE/DELETE in this repository goes through
/// it (or is in the idempotent register of `zero_row_writes.rs`), so a write
/// that silently matched nothing is never reported as done.
pub(crate) fn expect_rows(
    res: PgQueryResult,
    want: u64,
    entity: &str,
    id: Uuid,
) -> Result<(), DbError> {
    match res.rows_affected() {
        n if n == want => Ok(()),
        0 => Err(DbError::NotFound {
            entity: entity.into(),
            id: id.to_string(),
        }),
        n => Err(DbError::Constraint(format!(
            "{entity} {id}: expected {want} row(s) affected, got {n}"
        ))),
    }
}

impl SynthesisRepository {
    /// `llm_provider` / `llm_model` of a synthesis no model has run for yet.
    /// A request path never knows which provider the worker will run (the
    /// API and MCP processes hold none), so a new row claims none; the worker
    /// records the real one with [`Self::record_llm_usage`].
    pub const LLM_UNRECORDED: &'static str = "unrecorded";

    /// The most prerequisites one synthesis may name.
    pub const MAX_PREREQUISITES: usize = 10;

    /// Insert a pending synthesis. ROOT row: the caller declares its pair
    /// (`owner`); the author is `agent_id` (the calling principal). The
    /// default skill; see [`Self::create_pending_tx`].
    #[allow(clippy::too_many_arguments)]
    pub async fn create_pending<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        id: Uuid,
        query: &str,
        agent_id: Uuid,
        parent_synthesis_id: Option<Uuid>,
        prereq_synthesis_ids: &[Uuid],
        llm_provider: &str,
        llm_model: &str,
        owner: Ownership,
    ) -> Result<(), DbError> {
        Self::create_pending_tx(
            executor,
            id,
            query,
            agent_id,
            parent_synthesis_id,
            prereq_synthesis_ids,
            llm_provider,
            llm_model,
            owner,
            "baseline",
            None,
        )
        .await
    }

    /// [`Self::create_pending`] with an explicit skill and autonomy level.
    /// One statement, so it takes any executor; the request path passes its
    /// `write_as` transaction.
    ///
    /// Used by `POST /syntheses` and the MCP `synthesize` tool to insert the
    /// synthesis row and its `synthesis_jobs` row in one transaction.
    ///
    /// `skill_name` selects which `SynthesisSkill` the worker resolves at
    /// job-handler time.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_pending_tx<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        id: Uuid,
        query: &str,
        agent_id: Uuid,
        parent_synthesis_id: Option<Uuid>,
        prereq_synthesis_ids: &[Uuid],
        llm_provider: &str,
        llm_model: &str,
        owner: Ownership,
        skill_name: &str,
        autonomy_level: Option<&str>,
    ) -> Result<(), DbError> {
        let zero_hash = [0u8; 32];
        let prereq: Option<Vec<Uuid>> = if prereq_synthesis_ids.is_empty() {
            None
        } else {
            Some(prereq_synthesis_ids.to_vec())
        };
        sqlx::query(
            "INSERT INTO syntheses
             (id, query, agent_id, status, parent_synthesis_id, subgraph_snapshot,
              clustering_method, llm_provider, llm_model, prereq_synthesis_ids,
              content_hash, visibility, owner_group_id, skill_name, autonomy_level)
             VALUES ($1, $2, $3, 'pending', $4, '{}'::jsonb, 'signed_louvain',
              $5, $6, $7, $8, $9, $10, $11, $12)",
        )
        .bind(id)
        .bind(query)
        .bind(agent_id)
        .bind(parent_synthesis_id)
        .bind(llm_provider)
        .bind(llm_model)
        .bind(prereq)
        .bind(&zero_hash[..])
        .bind(owner.visibility.as_str())
        .bind(owner.owner_group_id)
        .bind(skill_name)
        .bind(autonomy_level)
        .execute(executor)
        .await?;
        Ok(())
    }

    /// Mark synthesis `id` as the wiki article for page `wiki_key`
    /// (`episcience_core::wiki::WikiKey::as_slug`), seeded from theme
    /// `seed_theme_id` (migration 5042). Called on the enqueuing transaction
    /// right after [`Self::create_pending_tx`], so the row never exists
    /// without its page key. The `syntheses_wiki_key_shape` CHECK refuses a
    /// malformed key; an unknown `id` is `NotFound`.
    pub async fn set_wiki_seed_tx<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        id: Uuid,
        seed_theme_id: Uuid,
        wiki_key: &str,
    ) -> Result<(), DbError> {
        let res = sqlx::query(
            "UPDATE public.syntheses SET seed_theme_id = $2, wiki_key = $3 WHERE id = $1",
        )
        .bind(id)
        .bind(seed_theme_id)
        .bind(wiki_key)
        .execute(executor)
        .await?;
        expect_rows(res, 1, "synthesis", id)
    }

    /// The synthesis row, UNFILTERED. For the worker and for a caller that
    /// has already established readability; request handlers use
    /// [`Self::get_readable`].
    pub async fn get_by_id<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        id: Uuid,
    ) -> Result<Synthesis, DbError> {
        let row = sqlx::query("SELECT * FROM syntheses WHERE id = $1")
            .bind(id)
            .fetch_optional(executor)
            .await?
            .ok_or_else(|| DbError::NotFound {
                entity: "synthesis".into(),
                id: id.to_string(),
            })?;
        row_to_synthesis(&row)
    }

    /// The synthesis if `viewer` can read it (public, or owned by one of the
    /// viewer's groups; the kernel's `Viewer::splice`). An invisible or
    /// soft-deleted synthesis is reported exactly like a missing one: a
    /// deleted row keeps its text (5048), which no read may return.
    pub async fn get_readable<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        id: Uuid,
        viewer: &Viewer,
    ) -> Result<Synthesis, DbError> {
        let sql = viewer.splice(
            "SELECT s.* FROM syntheses s
              WHERE s.id = $1 AND s.status <> 'deleted' /* {VISIBILITY:s} */",
            2,
        );
        let mut q = sqlx::query(&sql).bind(id);
        if let Some(groups) = viewer.group_bind() {
            q = q.bind(groups);
        }
        let row = q
            .fetch_optional(executor)
            .await?
            .ok_or_else(|| DbError::NotFound {
                entity: "synthesis".into(),
                id: id.to_string(),
            })?;
        row_to_synthesis(&row)
    }

    /// Whether `viewer` can read synthesis `id` (see [`Self::get_readable`]).
    pub async fn readable_by<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        id: Uuid,
        viewer: &Viewer,
    ) -> Result<bool, DbError> {
        let sql = viewer.splice(
            "SELECT EXISTS (SELECT 1 FROM syntheses s
                             WHERE s.id = $1 AND s.status <> 'deleted' /* {VISIBILITY:s} */)",
            2,
        );
        let mut q = sqlx::query_scalar::<_, bool>(&sql).bind(id);
        if let Some(groups) = viewer.group_bind() {
            q = q.bind(groups);
        }
        Ok(q.fetch_one(executor).await?)
    }

    /// Whether `viewer` may EDIT synthesis `id`: it is owned by one of the
    /// viewer's writable groups (role admin or writer).
    pub async fn writable_by<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        id: Uuid,
        viewer: &Viewer,
    ) -> Result<bool, DbError> {
        let sql = viewer.splice_write(
            "SELECT EXISTS (SELECT 1 FROM syntheses s WHERE s.id = $1 /* {WRITABLE:s} */)",
            2,
        );
        let mut q = sqlx::query_scalar::<_, bool>(&sql).bind(id);
        if let Some(groups) = viewer.writable_bind() {
            q = q.bind(groups);
        }
        Ok(q.fetch_one(executor).await?)
    }

    /// List syntheses readable by `viewer`, newest first. Soft-deleted rows
    /// (status='deleted') are excluded.
    ///
    /// `include_stale = false` (the default for the REST/MCP surface) hides
    /// rows whose `stale_since IS NOT NULL`. `skill_name = Some(..)` filters
    /// to syntheses produced by the named skill. The narrative and the
    /// snapshot are not read. The caller bounds `limit` and `offset`
    /// (Postgres refuses a negative one).
    pub async fn list_readable_by<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        viewer: &Viewer,
        limit: i64,
        offset: i64,
        include_stale: bool,
        skill_name: Option<&str>,
    ) -> Result<Vec<SynthesisSummary>, DbError> {
        let sql = viewer.splice(
            "SELECT s.id, s.query, s.agent_id, s.status, s.parent_synthesis_id,
                    s.narrative_format, s.clustering_method, s.llm_provider, s.llm_model,
                    s.llm_call_count, s.prereq_synthesis_ids, s.created_at, s.completed_at,
                    s.stale_since, s.stale_reason, s.content_hash, s.visibility,
                    s.owner_group_id, s.failure_reason, s.autonomy_level
               FROM syntheses s
              WHERE s.status != 'deleted'
                AND ($3 OR s.stale_since IS NULL)
                AND ($4::text IS NULL OR s.skill_name = $4)
                /* {VISIBILITY:s} */
              ORDER BY s.created_at DESC
              LIMIT $1 OFFSET $2",
            5,
        );
        let mut q = sqlx::query(&sql)
            .bind(limit)
            .bind(offset)
            .bind(include_stale)
            .bind(skill_name);
        if let Some(groups) = viewer.group_bind() {
            q = q.bind(groups);
        }
        let rows = q.fetch_all(executor).await?;
        rows.iter().map(row_to_summary).collect()
    }

    /// Set the status of a synthesis `viewer` may edit. `NotFound` when the
    /// row is absent or not owned by one of the viewer's writable groups (the
    /// authorization and the write are one statement).
    pub async fn update_status_as<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        id: Uuid,
        status: SynthesisStatus,
        viewer: &Viewer,
    ) -> Result<(), DbError> {
        let sql = viewer.splice_write(
            "UPDATE syntheses s SET status = $2 WHERE s.id = $1 /* {WRITABLE:s} */",
            3,
        );
        let mut q = sqlx::query(&sql).bind(id).bind(status.as_str());
        if let Some(groups) = viewer.writable_bind() {
            q = q.bind(groups);
        }
        expect_rows(q.execute(executor).await?, 1, "synthesis", id)
    }

    /// Set the visibility of a synthesis `viewer` may edit, in one
    /// transaction. Widening to `public` raises the EpiScience widening
    /// interlock (`episcience.allow_widen`, transaction-local) that the
    /// database's widening guard requires, and clears the `private` deferral
    /// on the synthesis' outbox rows so their kernel edges are written by the
    /// next reconcile. `NotFound` when the row is absent or not writable.
    pub async fn set_visibility_as(
        conn: &mut sqlx::PgConnection,
        id: Uuid,
        visibility: Visibility,
        viewer: &Viewer,
    ) -> Result<(), DbError> {
        let mut tx = sqlx::Connection::begin(&mut *conn).await?;
        if visibility == Visibility::Public {
            // The widening guard's rule, checked here too so that it holds
            // before the guard exists (the deploy window at 5034): every
            // member claim, the parent and every prerequisite public. On the
            // privileged runtime this reads every row. On a row-secured
            // session it cannot see a membership row whose claim is hidden
            // from the caller, so there the guard (5035, member half counted
            // by a definer since 5037) is the authoritative check and refuses
            // the UPDATE below with 42501.
            let publishable: Option<bool> = sqlx::query_scalar(
                "SELECT NOT EXISTS (SELECT 1 FROM synthesis_claim_membership m
                                      LEFT JOIN claims c ON c.id = m.claim_id
                                     WHERE m.synthesis_id = s.id
                                       AND (c.id IS NULL OR c.visibility::text <> 'public'))
                    AND (s.parent_synthesis_id IS NULL
                         OR EXISTS (SELECT 1 FROM syntheses p
                                     WHERE p.id = s.parent_synthesis_id AND p.visibility = 'public'))
                    AND NOT EXISTS (SELECT 1 FROM unnest(coalesce(s.prereq_synthesis_ids, '{}'::uuid[])) x(id)
                                      LEFT JOIN syntheses p ON p.id = x.id
                                     WHERE p.id IS NULL OR p.visibility <> 'public')
                   FROM syntheses s WHERE s.id = $1",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            if publishable == Some(false) {
                return Err(DbError::TenancyRefused(format!(
                    "synthesis {id} cannot be public: a member claim, its parent or a prerequisite is not public"
                )));
            }
            sqlx::query("SELECT set_config('episcience.allow_widen', 'yes', true)")
                .execute(&mut *tx)
                .await?;
        }
        let sql = viewer.splice_write(
            "UPDATE syntheses s SET visibility = $2 WHERE s.id = $1 /* {WRITABLE:s} */",
            3,
        );
        let mut q = sqlx::query(&sql).bind(id).bind(visibility.as_str());
        if let Some(groups) = viewer.writable_bind() {
            q = q.bind(groups);
        }
        expect_rows(q.execute(&mut *tx).await?, 1, "synthesis", id)?;
        if visibility == Visibility::Public {
            // Idempotent: 0..n outbox rows carry the deferral.
            sqlx::query(
                "UPDATE synthesis_provo_edges SET deferred_reason = NULL
                  WHERE synthesis_id = $1 AND deferred_reason = 'private'",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Worker: set the status of synthesis `id` (the job's own row).
    pub async fn update_status<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        id: Uuid,
        status: SynthesisStatus,
    ) -> Result<(), DbError> {
        let res = sqlx::query("UPDATE syntheses SET status = $2 WHERE id = $1")
            .bind(id)
            .bind(status.as_str())
            .execute(executor)
            .await?;
        expect_rows(res, 1, "synthesis", id)
    }

    /// Worker, Stage 1: move synthesis `id` to `running`, dropping the reason
    /// an earlier attempt failed with, unless it is
    /// `complete`, `rejected` or `deleted`, so a queue retry never restarts
    /// a row the user deleted nor re-runs one a job already finished (a
    /// rejected row rerun would be refined a second time). `Live` when the
    /// row moved to `running`; `Complete` / `Rejected` / `Deleted` when it is
    /// one of those (nothing written); `NotFound` when it is absent.
    pub async fn mark_running(
        conn: &mut sqlx::PgConnection,
        id: Uuid,
    ) -> Result<RowLiveness, DbError> {
        let res = sqlx::query(
            "UPDATE syntheses SET status = 'running', failure_reason = NULL
             WHERE id = $1 AND status NOT IN ('complete', 'deleted', 'rejected')",
        )
        .bind(id)
        .execute(&mut *conn)
        .await?;
        if res.rows_affected() == 1 {
            return Ok(RowLiveness::Live);
        }
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM syntheses WHERE id = $1")
                .bind(id)
                .fetch_optional(&mut *conn)
                .await?;
        match status.as_deref().map(RowLiveness::of_status) {
            Some(RowLiveness::Live) => Err(DbError::Constraint(format!(
                "synthesis {id}: not moved to running, yet it is not complete, deleted or rejected"
            ))),
            Some(blocked) => Ok(blocked),
            None => Err(DbError::NotFound {
                entity: "synthesis".into(),
                id: id.to_string(),
            }),
        }
    }

    /// Worker, after stage 9b: lock synthesis `id` for the rest of the
    /// caller's transaction (`FOR NO KEY UPDATE`, the lock the soft delete's
    /// UPDATE also takes) and report whether it is still live. A stage that
    /// writes only after `Live` cannot land on a row the user deleted: a
    /// delete committed first is seen here, and one issued later waits for
    /// the stage to commit. `NotFound` when the row is absent.
    pub async fn lock_live(
        conn: &mut sqlx::PgConnection,
        id: Uuid,
    ) -> Result<RowLiveness, DbError> {
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM syntheses WHERE id = $1 FOR NO KEY UPDATE")
                .bind(id)
                .fetch_optional(&mut *conn)
                .await?;
        status
            .map(|s| RowLiveness::of_status(&s))
            .ok_or_else(|| DbError::NotFound {
                entity: "synthesis".into(),
                id: id.to_string(),
            })
    }

    pub async fn save_snapshot<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        id: Uuid,
        snap: &SubgraphSnapshot,
    ) -> Result<(), DbError> {
        let json = serde_json::to_value(snap).map_err(|e| DbError::Serialization(e.to_string()))?;
        let res = sqlx::query("UPDATE syntheses SET subgraph_snapshot = $2 WHERE id = $1")
            .bind(id)
            .bind(json)
            .execute(executor)
            .await?;
        expect_rows(res, 1, "synthesis", id)
    }

    /// Transaction-based variant of [`Self::save_snapshot`], used by Stage 2
    /// to persist the snapshot and the membership in one transaction.
    pub async fn save_snapshot_tx(
        conn: &mut sqlx::PgConnection,
        id: Uuid,
        snap: &SubgraphSnapshot,
    ) -> Result<(), DbError> {
        let json = serde_json::to_value(snap).map_err(|e| DbError::Serialization(e.to_string()))?;
        let res = sqlx::query("UPDATE syntheses SET subgraph_snapshot = $2 WHERE id = $1")
            .bind(id)
            .bind(json)
            .execute(&mut *conn)
            .await?;
        expect_rows(res, 1, "synthesis", id)
    }

    /// Store the narrative and mark synthesis `id` complete, unless it is
    /// already `complete`, `rejected` or `deleted`. `NotFound` when no row
    /// was written (absent, complete, rejected or deleted).
    pub async fn save_narrative<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        id: Uuid,
        narrative: &str,
        content_hash: &[u8; 32],
    ) -> Result<(), DbError> {
        // Never completes a row the user deleted or the verifier rejected
        // (nor re-completes one): a 0-row result is `NotFound`, as for an
        // absent row.
        let res = sqlx::query(
            "UPDATE syntheses
             SET narrative = $2, narrative_format = 'markdown',
                 content_hash = $3, status = 'complete', completed_at = now()
             WHERE id = $1
               AND status NOT IN ('complete', 'deleted', 'rejected')",
        )
        .bind(id)
        .bind(narrative)
        .bind(&content_hash[..])
        .execute(executor)
        .await?;
        expect_rows(res, 1, "synthesis", id)
    }

    /// Charge synthesis `id` one model call, before it is made, so that a run
    /// cut off at any point leaves its calls on the row. The addition and the
    /// `ceiling` check are one statement: two workers on one synthesis lose no
    /// call and cannot pass the ceiling together.
    ///
    /// # Errors
    /// [`DbError::NotFound`] when the row is absent; a database failure.
    pub async fn charge_llm_call(
        conn: &mut sqlx::PgConnection,
        id: Uuid,
        ceiling: u32,
    ) -> Result<CallCharge, DbError> {
        let res = sqlx::query(
            "UPDATE syntheses SET llm_call_count = llm_call_count + 1
             WHERE id = $1
               AND llm_call_count < $2
               AND status NOT IN ('complete', 'deleted', 'rejected')",
        )
        .bind(id)
        .bind(i32::try_from(ceiling).unwrap_or(i32::MAX))
        .execute(&mut *conn)
        .await?;
        if res.rows_affected() == 1 {
            return Ok(CallCharge::Charged);
        }
        Ok(match Self::lock_live(conn, id).await? {
            RowLiveness::Live => CallCharge::AtCeiling,
            seen => CallCharge::NotLive(seen),
        })
    }

    /// Take back one [`Self::charge_llm_call`]: the provider turned the call
    /// away, so nothing was paid for. Returns whether a row was written.
    pub async fn refund_llm_call<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        id: Uuid,
    ) -> Result<bool, DbError> {
        let res = sqlx::query(
            "UPDATE syntheses SET llm_call_count = llm_call_count - 1
             WHERE id = $1 AND llm_call_count > 0",
        )
        .bind(id)
        .execute(executor)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    /// Record the LLM that ran synthesis `id`: the provider's `name()` and the
    /// model the attempt's own calls ran on (the worker passes its
    /// per-attempt `ArcLlm::model_name()`, never a process-wide value). They
    /// are the latest attempt's; the number of calls is kept by
    /// [`Self::charge_llm_call`].
    /// The worker records every attempt that built its pipeline, after
    /// stage 6 and on a failure.
    ///
    /// Conditional, like [`Self::mark_failed`]: a row that is `complete`,
    /// `rejected` or `deleted` keeps its columns, so a job still running
    /// when the user deletes its synthesis records nothing on it. Returns
    /// whether the row was written; `false` (absent, terminal: the UPDATE cannot
    /// tell these apart, and the worker does not need to) tells the worker
    /// the synthesis is no longer its to finish. The returned bool IS this
    /// write's row-count check (`zero_row_writes.rs`): the caller acts on a
    /// 0-row outcome, so it is not registered as an unchecked write.
    pub async fn record_llm_usage<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        id: Uuid,
        provider: &str,
        model: &str,
    ) -> Result<bool, DbError> {
        let res = sqlx::query(
            "UPDATE syntheses
             SET llm_provider = $2, llm_model = $3
             WHERE id = $1
               AND status NOT IN ('complete', 'deleted', 'rejected')",
        )
        .bind(id)
        .bind(provider)
        .bind(model)
        .execute(executor)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    /// Mark a synthesis failed unless it already reached a terminal state.
    /// Returns whether this call failed it: `false` when it was already
    /// `complete`, `rejected`, `deleted` or `failed` (a late failure overwrites
    /// none of them), and then there is no failure to announce.
    pub async fn mark_failed<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        id: Uuid,
        reason: &str,
    ) -> Result<bool, DbError> {
        // NOTE: the table has CHECK ((status='complete') = (completed_at IS
        // NOT NULL)) for every row not `deleted`, so a `failed` row keeps `completed_at` NULL.
        let res = sqlx::query(
            "UPDATE syntheses
             SET status = 'failed',
                 failure_reason = $2
             WHERE id = $1
               AND status NOT IN ('complete', 'deleted', 'rejected', 'failed')",
        )
        .bind(id)
        .bind(reason)
        .execute(executor)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    /// Worker: put a synthesis in progress back to `pending`, because its job
    /// goes back to the queue (the model could not answer, or the attempt
    /// failed and another follows). Conditional: a row the user deleted
    /// meanwhile stays deleted, so 0 rows is legitimate (registered in
    /// `zero_row_writes.rs`).
    pub async fn mark_waiting<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        id: Uuid,
    ) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE syntheses SET status = 'pending'
             WHERE id = $1 AND status IN ('running', 'verifying')",
        )
        .bind(id)
        .execute(executor)
        .await?;
        Ok(())
    }

    /// The `(id, query, narrative)` of synthesis `id`'s prerequisites that are
    /// complete, in the order the row names them, for the compose stage. The
    /// audience rule is the seed filter's: a public synthesis gets public
    /// prerequisites only, a group synthesis also those of its own owner group.
    pub async fn prerequisite_narratives<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        id: Uuid,
    ) -> Result<Vec<(Uuid, String, String)>, DbError> {
        Ok(sqlx::query_as(
            "SELECT p.id, p.query, p.narrative
               FROM syntheses s
              CROSS JOIN LATERAL unnest(s.prereq_synthesis_ids) WITH ORDINALITY AS x(id, ord)
               JOIN syntheses p ON p.id = x.id
              WHERE s.id = $1
                AND p.status = 'complete'
                AND p.narrative IS NOT NULL
                AND (p.visibility = 'public'
                     OR (s.visibility = 'group' AND p.owner_group_id = s.owner_group_id))
              ORDER BY x.ord
              LIMIT $2",
        )
        .bind(id)
        .bind(Self::MAX_PREREQUISITES as i64)
        .fetch_all(executor)
        .await?)
    }

    /// Mark a synthesis stale. Idempotent (`WHERE stale_since IS NULL`): an
    /// already-stale row keeps its first reason, so 0 rows is legitimate
    /// (registered in `zero_row_writes.rs`).
    pub async fn mark_stale<'e, E: sqlx::PgExecutor<'e>>(
        executor: E,
        id: Uuid,
        reason: &str,
    ) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE syntheses SET stale_since = now(), stale_reason = $2
             WHERE id = $1 AND stale_since IS NULL",
        )
        .bind(id)
        .bind(reason)
        .execute(executor)
        .await?;
        Ok(())
    }
}

fn status_and_visibility(
    row: &sqlx::postgres::PgRow,
) -> Result<(SynthesisStatus, Visibility), DbError> {
    let status = row
        .get::<String, _>("status")
        .parse::<SynthesisStatus>()
        .map_err(|e| DbError::Serialization(format!("invalid status: {e}")))?;
    let visibility = row
        .get::<String, _>("visibility")
        .parse::<Visibility>()
        .map_err(|e| DbError::Serialization(format!("invalid visibility: {e}")))?;
    Ok((status, visibility))
}

fn row_to_summary(row: &sqlx::postgres::PgRow) -> Result<SynthesisSummary, DbError> {
    let (status, visibility) = status_and_visibility(row)?;
    Ok(SynthesisSummary {
        id: row.get("id"),
        query: row.get("query"),
        agent_id: row.get("agent_id"),
        status,
        parent_synthesis_id: row.get("parent_synthesis_id"),
        narrative_format: row.get("narrative_format"),
        clustering_method: row.get("clustering_method"),
        llm_provider: row.get("llm_provider"),
        llm_model: row.get("llm_model"),
        llm_call_count: row.get("llm_call_count"),
        prereq_synthesis_ids: row.get("prereq_synthesis_ids"),
        created_at: row.get("created_at"),
        completed_at: row.get("completed_at"),
        stale_since: row.get("stale_since"),
        stale_reason: row.get("stale_reason"),
        content_hash: row.get("content_hash"),
        visibility,
        owner_group_id: row.get("owner_group_id"),
        failure_reason: row.get("failure_reason"),
        autonomy_level: row.get("autonomy_level"),
    })
}

fn row_to_synthesis(row: &sqlx::postgres::PgRow) -> Result<Synthesis, DbError> {
    let (status, visibility) = status_and_visibility(row)?;

    let snap_json: serde_json::Value = row.get("subgraph_snapshot");
    let subgraph_snapshot: SubgraphSnapshot = serde_json::from_value(snap_json.clone())
        .unwrap_or_else(|_| {
            // If stored as empty object `{}`, reconstruct a minimal valid snapshot
            SubgraphSnapshot {
                claim_ids: vec![],
                edge_ids: vec![],
                belief_intervals: vec![],
                traversal_config: snap_json,
                captured_at: chrono::Utc::now(),
            }
        });

    Ok(Synthesis {
        id: row.get("id"),
        query: row.get("query"),
        agent_id: row.get("agent_id"),
        status,
        parent_synthesis_id: row.get("parent_synthesis_id"),
        narrative: row.get("narrative"),
        narrative_format: row.get("narrative_format"),
        subgraph_snapshot,
        clustering_method: row.get("clustering_method"),
        llm_provider: row.get("llm_provider"),
        llm_model: row.get("llm_model"),
        llm_call_count: row.get("llm_call_count"),
        prereq_synthesis_ids: row.get("prereq_synthesis_ids"),
        created_at: row.get("created_at"),
        completed_at: row.get("completed_at"),
        stale_since: row.get("stale_since"),
        stale_reason: row.get("stale_reason"),
        content_hash: row.get("content_hash"),
        visibility,
        owner_group_id: row
            .try_get::<Option<Uuid>, _>("owner_group_id")
            .ok()
            .flatten(),
        failure_reason: row
            .try_get::<Option<String>, _>("failure_reason")
            .ok()
            .flatten(),
        autonomy_level: row
            .try_get::<Option<String>, _>("autonomy_level")
            .ok()
            .flatten(),
    })
}
