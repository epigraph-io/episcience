//! Repository for the `synthesis_jobs` queue table.
//!
//! `synthesis_jobs.id` is `REFERENCES syntheses(id) ON DELETE CASCADE`, so
//! enqueueing reuses the synthesis id as the job id (no separate
//! `synthesis_id` column exists in the table — see migration 5014).
//!
//! `episcience-worker` consumes these rows through the queue definers
//! (`episcience_queue_claim` / `_renew` / `_finish` / `_retry` / `_defer`); this repo just provides
//! a transaction-aware enqueue
//! helper for the Phase-3 REST handler so the synthesis row and its job row
//! are inserted in one atomic step.

use uuid::Uuid;

use crate::errors::DbError;

pub struct SynthesisJobsRepository;

/// The most jobs one principal may have open (queued, running, or waiting for
/// a retry) at once.
pub const MAX_OPEN_JOBS_PER_PRINCIPAL: i64 = 50;

impl SynthesisJobsRepository {
    /// Enqueue a synthesis job in the same transaction that creates the
    /// `syntheses` row (pass that transaction's connection).
    ///
    /// The `synthesis_id` is reused as the `synthesis_jobs.id` (the FK
    /// constraint forces this). `principal_id` is the principal the job acts
    /// as (the request's authenticated caller) and is always supplied
    /// explicitly: on a privileged, unstamped session the database cannot
    /// derive it and refuses a job without one. The payload's `agent_id` is
    /// the same principal. `ON CONFLICT (id) DO NOTHING` makes the call
    /// idempotent against retries of the same synthesis id.
    ///
    /// Two enqueues of one principal wait for each other (an advisory lock held
    /// to the end of the transaction), so together they cannot pass the limit.
    /// The worker's own refinement child does not come through here: it takes
    /// the place of the job that spawned it.
    ///
    /// # Errors
    /// [`DbError::Conflict`] when the principal already has
    /// [`MAX_OPEN_JOBS_PER_PRINCIPAL`] open jobs; any database failure.
    pub async fn enqueue_tx(
        conn: &mut sqlx::PgConnection,
        synthesis_id: Uuid,
        principal_id: Uuid,
        payload: &serde_json::Value,
    ) -> Result<(), DbError> {
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtextextended('episcience_open_jobs:' || $1::text, 0))",
        )
        .bind(principal_id)
        .execute(&mut *conn)
        .await?;
        let open: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM synthesis_jobs
              WHERE principal_id = $1 AND id <> $2
                AND state IN ('queued', 'retry', 'running')",
        )
        .bind(principal_id)
        .bind(synthesis_id)
        .fetch_one(&mut *conn)
        .await?;
        if open >= MAX_OPEN_JOBS_PER_PRINCIPAL {
            return Err(DbError::Conflict(format!(
                "too many open synthesis jobs: you have {open} queued or running and the limit is \
                 {MAX_OPEN_JOBS_PER_PRINCIPAL}; wait for one to finish"
            )));
        }
        sqlx::query(
            "INSERT INTO synthesis_jobs (id, job_type, payload, state, max_attempts, principal_id)
             VALUES ($1, 'synthesis', $2, 'queued', 3, $3)
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(synthesis_id)
        .bind(payload)
        .bind(principal_id)
        .execute(&mut *conn)
        .await?;
        Ok(())
    }
}
