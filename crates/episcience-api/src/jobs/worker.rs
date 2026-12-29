//! The `episcience-worker` loop (E1f).
//!
//! A plain loop over the queue definers, not `epigraph_jobs::JobRunner`: the
//! runner re-enqueues retries through `JobQueue::enqueue` (an INSERT … ON
//! CONFLICT DO UPDATE), and after row security the application role has no
//! UPDATE on `synthesis_jobs`. Every queue transition goes through a
//! maintenance-owned definer the worker login may EXECUTE
//! (`episcience_queue_claim` / `_renew` / `_finish` / `_retry` / `_defer`), and no job row is ever
//! created for an existing synthesis: rechecks and stage-6 retries come from
//! `episcience_owner_worklist`, which returns `(synthesis, principal)` pairs
//! only.
//!
//! Per job:
//! 1. claim (the definer marks it `running`, one more attempt, and returns a
//!    claim token with a lease of [`CLAIM_LEASE`]; principals take turns, and
//!    a job whose prerequisites still have an open job is not offered). The
//!    lease is renewed while the job runs; a job whose worker was killed is
//!    claimed again once its lease has run out, and the earlier claim's token
//!    then moves nothing ([`JobOutcome::Lost`]);
//! 2. older than [`JOB_MAX_AGE`] → `failed: expired`, never run;
//! 3. authorize the queue row's `principal_id` ([`Worker::authorize`]):
//!    unresolvable → `failed: authority: …`; any operator link →
//!    `failed: principal_operated` (kernel parity: the kernel refuses that
//!    principal's tokens); no writable group → `failed: authority: …`. Nothing
//!    is written for a refused job. A database failure of these checks that
//!    may pass (connection, pool, lock timeout, a schema being changed) is not
//!    a refusal: the job goes back to the queue;
//! 4. run every stage stamped as that principal
//!    ([`SynthesisJobHandler::run`] on a [`StageSession::Owner`]); a stage
//!    refused for authority ends the job `failed: authority: …` and is never
//!    retried; a failure the handler reports as not retryable
//!    (`JobError::should_retry` is false: an invalid payload, or the model
//!    refusing the prompt) ends the job `failed` with its reason at once; a
//!    model that can serve no request now (a usage limit, an outage) sends the
//!    job back with its attempt returned, and no job is claimed until the pause
//!    ends ([`ModelPause`]), so an outage does not fail the queue job by job;
//!    any other failure is retried until the row's `max_attempts`, then
//!    `failed`;
//! 5. `complete`.
//!
//! A job that ends `failed` before its synthesis did leaves the synthesis
//! `failed` too: the finish definer writes that, since the worker may hold no
//! authority to. So does the claim, for a job cut off on its last attempt. The
//! worker then publishes `synthesis.failed` for it ([`announce`]).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use epigraph_db::{AgentRepository, ScopedPool, Viewer};
use episcience_db::synthesis::{publish, staleness};
use episcience_db::{SynthesisRepository, SynthesisStalenessRepository};
use sqlx::PgPool;
use uuid::Uuid;

use crate::jobs::announce;
use crate::jobs::session::{is_retryable_db, is_transient_sqlx, OwnerSession, StageSession};
use crate::jobs::synthesis_job::{RunError, SynthesisJobHandler, SynthesisJobPayload};

/// Jobs older than this are failed unrun (`expired`): a principal whose
/// client was suspended keeps its queued jobs only this long.
pub const JOB_MAX_AGE: chrono::Duration = chrono::Duration::hours(24);

/// How often the owner worklist runs.
pub const WORKLIST_PERIOD: Duration = Duration::from_secs(60);

/// Items per worklist kind per period.
pub const WORKLIST_LIMIT: i32 = 50;

/// The worklist definer's own upper bound on `p_limit` (5037).
const WORKLIST_DEFINER_MAX: usize = 1000;

/// A skipped item is held back for `2^(skips-1)` periods, at most this many.
pub const WORKLIST_MAX_HOLD_PERIODS: u64 = 64;

/// Every this many consecutive skips of one item, the worker logs an ERROR
/// (the item is not advancing; an operator should look at it).
pub const WORKLIST_PERSISTENT_SKIPS: u32 = 5;

/// How many times a queue-definer call is made before a TRANSIENT failure
/// is returned (the first try included).
pub const QUEUE_CALL_TRIES: u32 = 4;

/// The pause before the second try of a queue-definer call (doubled after
/// each further try).
const QUEUE_CALL_FIRST_PAUSE: Duration = Duration::from_millis(500);

/// The pause after the first job in a row that found the model unavailable;
/// it doubles with each further one, up to [`MODEL_PAUSE_MAX`].
pub const MODEL_PAUSE_FIRST: Duration = Duration::from_secs(60);

/// The pause of [`announce`] after a pass that failed.
pub const ANNOUNCE_DELAY: Duration = Duration::from_secs(60);

/// The longest pause between two tries of an unavailable model (a longer
/// retry time given by the provider wins, up to [`MODEL_RETRY_AFTER_MAX`]).
pub const MODEL_PAUSE_MAX: Duration = Duration::from_secs(15 * 60);

/// The longest retry time given by the provider that is honoured; a longer one
/// counts as this.
pub const MODEL_RETRY_AFTER_MAX: Duration = Duration::from_secs(24 * 60 * 60);

/// The arguments of a queue-definer call after the job id.
#[derive(Clone, Copy)]
enum QueueArgs<'a> {
    Finish {
        state: &'a str,
        error: Option<&'a str>,
    },
    /// `retry` and `defer`: the delay, and why.
    Retry { delay_secs: f64, error: &'a str },
}

/// How long a claim holds a job without being renewed.
pub const CLAIM_LEASE: Duration = Duration::from_secs(10 * 60);

/// A claim is renewed this many times per lease.
const RENEWALS_PER_LEASE: u32 = 5;

/// The SQLSTATE a queue definer raises when the job is no longer running under
/// the caller's claim token (5047).
const CLAIM_LOST: &str = "QC001";

fn is_claim_lost(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(d) if d.code().as_deref() == Some(CLAIM_LOST))
}

/// The SQLSTATE the retry definer raises when the job has used its attempts
/// (5047).
const ATTEMPTS_USED: &str = "55000";

fn is_attempts_used(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(d) if d.code().as_deref() == Some(ATTEMPTS_USED))
}

/// The failure reason for an expired job (5047's finish definer knows it).
pub const REASON_EXPIRED: &str = "expired";

/// The failure reason for a principal with an operator link.
pub const REASON_OPERATED: &str = "principal_operated";

/// One job, as the claim definer returns it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ClaimedJob {
    pub job_id: Uuid,
    pub synthesis_id: Uuid,
    pub principal_id: Uuid,
    pub job_type: String,
    pub payload: serde_json::Value,
    pub attempts: i32,
    pub created_at: DateTime<Utc>,
    /// Proves this claim to every later queue call.
    pub claim_token: Uuid,
}

/// What one [`Worker::run_once`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobOutcome {
    /// No job was due.
    Idle,
    /// The job ran to its end (`complete`; a rejected synthesis is a
    /// complete job).
    Completed(Uuid),
    /// The job was finished `failed` with this reason.
    Failed { job: Uuid, reason: String },
    /// The job went back to the queue with this error.
    Retried { job: Uuid, reason: String },
    /// The model was unavailable: the job went back to the queue with its
    /// attempt returned, and claiming is paused.
    Deferred { job: Uuid, reason: String },
    /// The claim ran out and the job is another claim's now: the run was
    /// dropped and nothing more was written for it.
    Lost(Uuid),
    /// Claiming is paused until the model is worth trying again; no job was
    /// claimed.
    Paused,
}

/// What one worklist period did (counts, for the log and the tests).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorklistReport {
    /// `stage6_pending` items that advanced: every edge the principal can see
    /// written, or rows deferred or discarded (an item on which nothing
    /// happened is a skip).
    pub edges_written: usize,
    /// Outbox rows those items deferred as `private` (the synthesis is not
    /// public and publishable), summed over the period.
    pub edges_deferred: u64,
    /// `staleness_check` items rechecked (`staleness_checked_at` advanced).
    pub rechecked: usize,
    /// Of those, the ones marked stale.
    pub marked_stale: usize,
    /// Items skipped (refused authority, a failure): each is held back for a
    /// growing number of periods ([`WorklistBackoff`]).
    pub skipped: usize,
    /// Items the definer offered that were still held back from an earlier
    /// skip (not attempted this period).
    pub held_back: usize,
}

/// The two worklist kinds (5037's `episcience_owner_worklist`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorklistKind {
    Stage6Pending,
    StalenessCheck,
}

impl WorklistKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Stage6Pending => "stage6_pending",
            Self::StalenessCheck => "staleness_check",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Hold {
    skips: u32,
    /// The first period in which the item is attempted again.
    eligible_at: u64,
}

/// Per-item backoff of the owner worklist, shared by every clone of a
/// [`Worker`].
///
/// The definer orders each kind deterministically (`stage6_pending` by
/// completion time, `staleness_check` oldest check first) and returns at most
/// `limit` items. An item the worker skips never advances its own position:
/// a refused principal writes nothing, and an engine failure leaves
/// `staleness_checked_at` as it was, so without this `limit` such items would
/// be offered first in every period and no other synthesis would ever be
/// processed. A skipped item is held back for `2^(skips-1)` periods (at most
/// [`WORKLIST_MAX_HOLD_PERIODS`]); the worker then asks the definer for
/// `limit` + the held items (at most the definer's bound) and attempts the
/// first `limit` that are not held, so held items never take a slot. A
/// success clears the item's record.
#[derive(Clone, Default)]
pub struct WorklistBackoff {
    inner: Arc<Mutex<BackoffState>>,
}

#[derive(Default)]
struct BackoffState {
    period: u64,
    holds: HashMap<(WorklistKind, Uuid), Hold>,
}

impl WorklistBackoff {
    /// Start a period; returns its number.
    fn begin_period(&self) -> u64 {
        let mut st = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.period += 1;
        let now = st.period;
        // Forget records of items long past their hold that were not skipped
        // again (they left the worklist, or succeeded elsewhere).
        st.holds
            .retain(|_, h| h.eligible_at + 2 * WORKLIST_MAX_HOLD_PERIODS > now);
        now
    }

    /// The items of `kind` held back in `period`.
    fn held(&self, kind: WorklistKind, period: u64) -> HashSet<Uuid> {
        let st = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.holds
            .iter()
            .filter(|((k, _), h)| *k == kind && h.eligible_at > period)
            .map(|((_, id), _)| *id)
            .collect()
    }

    /// Record a skip of `id` in `period`; returns its consecutive skip count.
    fn skipped(&self, kind: WorklistKind, id: Uuid, period: u64) -> u32 {
        let mut st = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let h = st.holds.entry((kind, id)).or_insert(Hold {
            skips: 0,
            eligible_at: 0,
        });
        h.skips = h.skips.saturating_add(1);
        let hold = (1u64 << (h.skips - 1).min(6)).min(WORKLIST_MAX_HOLD_PERIODS);
        h.eligible_at = period + 1 + hold;
        h.skips
    }

    /// Clear `id`'s record after a success.
    fn succeeded(&self, kind: WorklistKind, id: Uuid) {
        let mut st = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.holds.remove(&(kind, id));
    }
}

/// Whether `skips` consecutive skips of one item call for an ERROR (every
/// [`WORKLIST_PERSISTENT_SKIPS`]-th skip; the others are WARN).
fn is_persistent(skips: u32) -> bool {
    skips > 0 && skips % WORKLIST_PERSISTENT_SKIPS == 0
}

/// The pause of job claiming while the model is unavailable, shared by every
/// clone of a [`Worker`]. In memory only: a restarted worker tries at once.
#[derive(Clone, Default)]
pub struct ModelPause {
    inner: Arc<Mutex<PauseState>>,
}

#[derive(Default)]
struct PauseState {
    until: Option<std::time::Instant>,
    /// Jobs in a row that found the model unavailable.
    in_a_row: u32,
}

impl ModelPause {
    fn active(&self) -> bool {
        let st = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.until.is_some_and(|t| std::time::Instant::now() < t)
    }

    /// Start (or lengthen) the pause; returns its length.
    fn start(&self, first: Duration, retry_after: Option<Duration>) -> Duration {
        let mut st = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let backoff = first
            .saturating_mul(1u32 << st.in_a_row.min(16))
            .min(MODEL_PAUSE_MAX);
        st.in_a_row = st.in_a_row.saturating_add(1);
        let told = retry_after.unwrap_or_default().min(MODEL_RETRY_AFTER_MAX);
        let pause = backoff.max(told);
        // `None` past the clock's range, which the caps keep out of reach.
        st.until = std::time::Instant::now().checked_add(pause);
        pause
    }

    /// A job completed: the model answers again.
    fn clear(&self) {
        *self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = PauseState::default();
    }
}

/// How long a job that met an unavailable model waits. After a usage limit,
/// the pause. After an outage, at least a quarter of the job's age as well:
/// should the provider's error depend on this one job's prompt, the job is
/// re-run a few dozen times before [`JOB_MAX_AGE`] ends it, not once a pause.
fn deferred_delay(pause: Duration, is_limit: bool, age: chrono::Duration) -> Duration {
    if is_limit {
        pause
    } else {
        pause.max(age.to_std().unwrap_or_default() / 4)
    }
}

/// What [`Refusal::reason`] puts before a check that is made again on the job's
/// next attempt.
const TRANSIENT: &str = "transient: ";

/// A refusal to act as a job's principal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The principal has an operator link (`principal_operated`).
    Operated,
    /// Anything else, with the reason (`authority: …`).
    Authority(String),
    /// The checks could not be made NOW ([`is_retryable_db`]): not
    /// an answer about the principal. A job is retried, never failed for it.
    Transient(String),
}

impl Refusal {
    /// The `synthesis_jobs.last_error` text for this refusal.
    #[must_use]
    pub fn reason(&self) -> String {
        match self {
            Self::Operated => REASON_OPERATED.to_string(),
            Self::Authority(m) => format!("authority: {m}"),
            Self::Transient(m) => format!("{TRANSIENT}{m}"),
        }
    }
}

/// The [`Refusal`] for an authority read that failed. Its reason is stored with
/// the job, so it is `what` alone; the database's error goes to the log.
fn unanswered(what: &str, e: &epigraph_db::DbError) -> Refusal {
    tracing::warn!(error = %e, "{what}");
    if is_retryable_db(e) {
        Refusal::Transient(what.to_string())
    } else {
        Refusal::Authority(what.to_string())
    }
}

/// The worker. See the module documentation.
#[derive(Clone)]
pub struct Worker {
    /// The name the claim definer logs.
    pub name: String,
    /// The stamped pool every stage transaction comes from.
    pub scoped: Arc<ScopedPool>,
    /// `RESOLVE_POOL`: unstamped, same login. Viewer resolution, the parity
    /// check and the queue/worklist definers (all definers or kernel-parity
    /// resolve reads; none reads an EpiScience table under row security).
    pub resolve_pool: PgPool,
    /// The handler; its `pool` is `ENGINE_POOL` (unstamped, same login).
    pub handler: SynthesisJobHandler,
    /// A failed attempt's delay before the job is due again (times the
    /// attempts used).
    pub retry_delay: Duration,
    /// The worklist's per-item backoff (shared by clones).
    pub backoff: WorklistBackoff,
    /// The pause while the model is unavailable (shared by clones).
    pub model_pause: ModelPause,
    /// The first such pause ([`MODEL_PAUSE_FIRST`]; tests shorten it).
    pub model_pause_first: Duration,
    /// How long failures are not announced after a pass that failed
    /// ([`ANNOUNCE_DELAY`]; tests shorten it).
    pub announce_delay: Duration,
    /// When that pause ends (shared by clones; a restarted worker tries at
    /// once).
    announce_after: Arc<Mutex<Option<std::time::Instant>>>,
    /// The claim lease ([`CLAIM_LEASE`]; tests shorten it).
    pub lease: Duration,
}

impl Worker {
    /// A worker with an empty worklist backoff and no pause.
    #[must_use]
    pub fn new(
        name: String,
        scoped: Arc<ScopedPool>,
        resolve_pool: PgPool,
        handler: SynthesisJobHandler,
        retry_delay: Duration,
    ) -> Self {
        Self {
            name,
            scoped,
            resolve_pool,
            handler,
            retry_delay,
            backoff: WorklistBackoff::default(),
            model_pause: ModelPause::default(),
            model_pause_first: MODEL_PAUSE_FIRST,
            announce_delay: ANNOUNCE_DELAY,
            announce_after: Arc::default(),
            lease: CLAIM_LEASE,
        }
    }

    /// Resolve `principal` and refuse to act as it unless it has no operator
    /// link and may write at least one group. Kernel parity: the kernel
    /// refuses the tokens of an agent that has an operator.
    ///
    /// # Errors
    /// The [`Refusal`]. A database failure that may pass (a connection, pool
    /// or lock-timeout failure, or a schema being changed:
    /// [`is_retryable_db`]) is [`Refusal::Transient`] and the job is retried;
    /// any other database failure is an authority refusal (fail closed): the
    /// job is then failed, not run.
    pub async fn authorize(&self, principal: Uuid) -> Result<Viewer, Refusal> {
        let viewer = Viewer::resolve(&self.resolve_pool, principal)
            .await
            .map_err(|e| unanswered("the principal could not be resolved", &e))?;
        let operated = AgentRepository::operator_of_author_pool(&self.resolve_pool, principal)
            .await
            .map_err(|e| unanswered("the operator check could not run", &e))?;
        if operated.is_some() {
            return Err(Refusal::Operated);
        }
        if viewer.writable_groups().is_empty() {
            return Err(Refusal::Authority(
                "the principal may write no group".into(),
            ));
        }
        Ok(viewer)
    }

    fn session(&self, principal: Uuid, synthesis_id: Uuid, claim: Option<Uuid>) -> StageSession {
        StageSession::Owner(OwnerSession {
            scoped: self.scoped.clone(),
            resolve_pool: self.resolve_pool.clone(),
            principal,
            synthesis_id,
            claim,
        })
    }

    /// Run one queue-definer call, again on a TRANSIENT failure
    /// ([`is_transient_sqlx`]) up to [`QUEUE_CALL_TRIES`] times with a growing
    /// pause: a job whose `finish` or `retry` is lost to a connection blip
    /// would otherwise run again once its lease is out. A deterministic failure
    /// (a RAISE) is returned at once.
    async fn queue_call(
        &self,
        sql: &'static str,
        job: &ClaimedJob,
        a: QueueArgs<'_>,
    ) -> Result<(), sqlx::Error> {
        let mut pause = QUEUE_CALL_FIRST_PAUSE;
        let mut tries = 0u32;
        loop {
            tries += 1;
            let q = sqlx::query(sql).bind(job.job_id).bind(job.claim_token);
            let q = match a {
                QueueArgs::Finish { state, error } => q.bind(state).bind(error),
                QueueArgs::Retry { delay_secs, error } => q.bind(delay_secs).bind(error),
            };
            match q.execute(&self.resolve_pool).await {
                Ok(_) => return Ok(()),
                Err(e) if is_transient_sqlx(&e) && tries < QUEUE_CALL_TRIES => {
                    tracing::warn!(job = %job.job_id, tries, error = %e, "queue call failed transiently; trying again");
                    tokio::time::sleep(pause).await;
                    pause = pause.saturating_mul(2);
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn finish(
        &self,
        job: &ClaimedJob,
        state: &str,
        error: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        self.queue_call(
            "SELECT public.episcience_queue_finish($1, $2, $3, $4)",
            job,
            QueueArgs::Finish { state, error },
        )
        .await
    }

    /// Send a job back to the queue (a transient failure), or finish it
    /// `failed` when the retry definer says the job used its attempts
    /// ([`ATTEMPTS_USED`]). Any other failure of the call says nothing about
    /// the attempts and is returned as an error (logged by the loop): once the
    /// lease is out the claim definer hands the job out again, or ends it if
    /// this was its last attempt.
    async fn retry_or_fail(
        &self,
        job: &ClaimedJob,
        reason: String,
    ) -> Result<JobOutcome, sqlx::Error> {
        let delay = self
            .retry_delay
            .saturating_mul(u32::try_from(job.attempts.max(1)).unwrap_or(1));
        let delay_secs = i64::try_from(delay.as_secs()).unwrap_or(i64::MAX) as f64;
        let retried = self
            .queue_call(
                "SELECT public.episcience_queue_retry($1, $2, make_interval(secs => $3::double precision), $4)",
                job,
                QueueArgs::Retry {
                    delay_secs,
                    error: &reason,
                },
            )
            .await;
        match retried {
            Ok(()) => {
                tracing::info!(job = %job.job_id, %reason, "synthesis job retried");
                Ok(JobOutcome::Retried {
                    job: job.job_id,
                    reason,
                })
            }
            // Still this worker's claim, and no attempt is left: finish the
            // job failed, and its synthesis if the attempt left it waiting.
            Err(e) if is_attempts_used(&e) => {
                // `transient` promises another attempt, and none follows.
                let reason = match reason.strip_prefix(TRANSIENT) {
                    Some(what) => what.to_string(),
                    None => reason,
                };
                let workflow = job.payload["workflow_run_id"].as_str();
                self.handler
                    .no_attempt_follows(
                        &self.session(job.principal_id, job.synthesis_id, Some(job.claim_token)),
                        job.synthesis_id,
                        workflow.and_then(|w| w.parse().ok()),
                        job.principal_id,
                        &reason,
                    )
                    .await;
                self.failed(job, reason).await
            }
            Err(e) => {
                tracing::warn!(job = %job.job_id, %reason, "the job was not put back; its claim runs out instead");
                Err(e)
            }
        }
    }

    /// Send a job that met an unavailable model back to the queue with its
    /// attempt returned, and pause claiming. Should the defer definer be
    /// refused, the job is retried as an ordinary failure instead.
    async fn defer(
        &self,
        job: &ClaimedJob,
        reason: String,
        retry_after: Option<Duration>,
    ) -> Result<JobOutcome, sqlx::Error> {
        let pause = self.model_pause.start(self.model_pause_first, retry_after);
        let delay = deferred_delay(pause, retry_after.is_some(), Utc::now() - job.created_at);
        tracing::warn!(
            job = %job.job_id, %reason, pause_secs = pause.as_secs(), delay_secs = delay.as_secs(),
            "the model is unavailable; job put back and claiming paused"
        );
        let deferred = self
            .queue_call(
                "SELECT public.episcience_queue_defer($1, $2, make_interval(secs => $3::double precision), $4)",
                job,
                QueueArgs::Retry {
                    delay_secs: delay.as_secs_f64(),
                    error: &reason,
                },
            )
            .await;
        match deferred {
            Ok(()) => Ok(JobOutcome::Deferred {
                job: job.job_id,
                reason,
            }),
            Err(e) if is_transient_sqlx(&e) || is_claim_lost(&e) => Err(e),
            Err(e) => {
                tracing::error!(job = %job.job_id, error = %e, "defer refused; retrying the job instead");
                self.retry_or_fail(job, reason).await
            }
        }
    }

    async fn failed(&self, job: &ClaimedJob, reason: String) -> Result<JobOutcome, sqlx::Error> {
        self.finish(job, "failed", Some(&reason)).await?;
        tracing::warn!(job = %job.job_id, %reason, "synthesis job failed");
        self.announce_failures().await;
        Ok(JobOutcome::Failed {
            job: job.job_id,
            reason,
        })
    }

    /// Publish `synthesis.failed` for the syntheses the queue itself ended
    /// ([`announce::announce_failures`]). A failure is logged, and the first
    /// claim after [`Self::announce_delay`] tries again.
    async fn announce_failures(&self) {
        let after = || {
            self.announce_after
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        let paused = after().is_some_and(|t| std::time::Instant::now() < t);
        if paused || !self.handler.publish_events {
            return;
        }
        if let Err(e) = announce::announce_failures(&self.scoped).await {
            tracing::warn!(error = %e, "a failed synthesis was not announced; trying again later");
            *after() = Some(std::time::Instant::now() + self.announce_delay);
        }
    }

    /// Renew the claim until it is lost; returns only then. A claim that could
    /// not be renewed counts as lost while the lease still runs (after 3/5 of
    /// it: the next sleep and call take up to 2/5), so this run has stopped
    /// before another worker can claim the job.
    async fn hold_claim(&self, job: &ClaimedJob, claimed: std::time::Instant) {
        let step = self.lease / RENEWALS_PER_LEASE;
        let mut renewed = claimed;
        loop {
            tokio::time::sleep(step).await;
            let started = std::time::Instant::now();
            let call = sqlx::query(
                "SELECT public.episcience_queue_renew($1, $2, make_interval(secs => $3::double precision))",
            )
            .bind(job.job_id)
            .bind(job.claim_token)
            .bind(self.lease.as_secs_f64())
            .execute(&self.resolve_pool);
            match tokio::time::timeout(step, call).await {
                Ok(Ok(_)) => {
                    renewed = started;
                    continue;
                }
                Ok(Err(e)) if is_claim_lost(&e) => return,
                Ok(Err(e)) => {
                    tracing::warn!(job = %job.job_id, error = %e, "claim not renewed; trying again");
                }
                Err(_) => {
                    tracing::warn!(job = %job.job_id, "claim renewal timed out; trying again");
                }
            }
            if renewed.elapsed() >= step * (RENEWALS_PER_LEASE - 2) {
                return;
            }
        }
    }

    /// Claim the next due job and run it to one of its ends; claim nothing
    /// while the model is unavailable ([`ModelPause`]).
    ///
    /// # Errors
    /// A database failure on a queue definer (the claim, or a finish, retry
    /// or defer that did not go through; a transient failure is tried
    /// [`QUEUE_CALL_TRIES`] times first). A claimed job is claimed again once
    /// its lease is out.
    pub async fn run_once(&self) -> Result<JobOutcome, sqlx::Error> {
        if self.model_pause.active() {
            return Ok(JobOutcome::Paused);
        }
        let claimed_at = std::time::Instant::now();
        let claimed: Option<ClaimedJob> = sqlx::query_as(
            "SELECT job_id, synthesis_id, principal_id, job_type, payload, attempts, created_at, \
                    claim_token \
               FROM public.episcience_queue_claim($1, make_interval(secs => $2::double precision))",
        )
        .bind(&self.name)
        .bind(self.lease.as_secs_f64())
        .fetch_optional(&self.resolve_pool)
        .await?;
        // The claim may have ended jobs that were cut off.
        self.announce_failures().await;
        let Some(job) = claimed else {
            return Ok(JobOutcome::Idle);
        };
        match self.run_claimed(&job, claimed_at).await {
            Err(e) if is_claim_lost(&e) => {
                tracing::warn!(job = %job.job_id, "the claim ran out; the job is another claim's now");
                Ok(JobOutcome::Lost(job.job_id))
            }
            outcome => outcome,
        }
    }

    /// Run a claimed job to one of its ends, renewing the claim meanwhile.
    async fn run_claimed(
        &self,
        job: &ClaimedJob,
        claimed_at: std::time::Instant,
    ) -> Result<JobOutcome, sqlx::Error> {
        if Utc::now() - job.created_at > JOB_MAX_AGE {
            return self.failed(job, REASON_EXPIRED.into()).await;
        }
        if job.job_type != "synthesis" {
            return self
                .failed(job, format!("unknown job type {}", job.job_type))
                .await;
        }
        match self.authorize(job.principal_id).await {
            Ok(_) => {}
            Err(r @ Refusal::Transient(_)) => return self.retry_or_fail(job, r.reason()).await,
            Err(r) => return self.failed(job, r.reason()).await,
        }
        let payload: SynthesisJobPayload = match serde_json::from_value(job.payload.clone()) {
            Ok(p) => p,
            Err(e) => {
                return self
                    .failed(job, format!("invalid synthesis payload: {e}"))
                    .await
            }
        };
        if payload.synthesis_id != job.synthesis_id {
            return self
                .failed(
                    job,
                    "invalid synthesis payload: it names another synthesis".into(),
                )
                .await;
        }

        let session = self.session(job.principal_id, job.synthesis_id, Some(job.claim_token));
        // Dropping the run rolls its open stage back and kills its model call.
        let ran = tokio::select! {
            biased;
            ran = self.handler.run(&session, payload, job.principal_id) => ran,
            () = self.hold_claim(job, claimed_at) => return Ok(JobOutcome::Lost(job.job_id)),
        };
        match ran {
            Ok(_) => {
                self.model_pause.clear();
                self.finish(job, "complete", None).await?;
                Ok(JobOutcome::Completed(job.job_id))
            }
            Err(RunError::Authority(m)) => self.failed(job, format!("authority: {m}")).await,
            Err(RunError::Unavailable {
                reason,
                retry_after,
            }) => self.defer(job, reason, retry_after).await,
            Err(RunError::Failed(e)) => {
                let reason = e.to_string();
                // Not retryable (an invalid payload, a refusal): a re-run
                // would fail the same way, and a refused prompt would be paid
                // for again.
                if !e.should_retry() {
                    return self.failed(job, reason).await;
                }
                self.retry_or_fail(job, reason).await
            }
        }
    }

    /// One worklist period: `stage6_pending`, then `staleness_check`, each
    /// item stamped as its own principal with the same authority checks as a
    /// job. A refused or failing item is skipped and held back for a growing
    /// number of periods ([`WorklistBackoff`]), so it cannot starve the items
    /// behind it; an item skipped [`WORKLIST_PERSISTENT_SKIPS`] times in a row
    /// is logged as an ERROR (again every that many skips).
    ///
    /// # Errors
    /// A failure of the worklist definer itself.
    pub async fn run_worklist(&self, limit: i32) -> Result<WorklistReport, sqlx::Error> {
        let mut report = WorklistReport::default();
        let period = self.backoff.begin_period();
        for kind in [WorklistKind::Stage6Pending, WorklistKind::StalenessCheck] {
            let held = self.backoff.held(kind, period);
            let want = usize::try_from(limit.max(1)).unwrap_or(1);
            let fetch = (want + held.len()).min(WORKLIST_DEFINER_MAX);
            let offered: Vec<(Uuid, Uuid)> = sqlx::query_as(
                "SELECT synthesis_id, principal_id FROM public.episcience_owner_worklist($1, $2)",
            )
            .bind(kind.as_str())
            .bind(i32::try_from(fetch).unwrap_or(limit))
            .fetch_all(&self.resolve_pool)
            .await?;
            let mut attempted = 0usize;
            for (synthesis_id, principal) in offered {
                if held.contains(&synthesis_id) {
                    report.held_back += 1;
                    continue;
                }
                if attempted == want {
                    break;
                }
                attempted += 1;
                // `(stale, deferred)`: what the item did.
                let outcome = match kind {
                    WorklistKind::Stage6Pending => self
                        .write_pending_edges(synthesis_id, principal)
                        .await
                        .map(|deferred| (false, deferred)),
                    WorklistKind::StalenessCheck => self
                        .recheck_staleness(synthesis_id, principal)
                        .await
                        .map(|stale| (stale, 0)),
                };
                match outcome {
                    Ok((stale, deferred)) => {
                        self.backoff.succeeded(kind, synthesis_id);
                        match kind {
                            WorklistKind::Stage6Pending => {
                                report.edges_written += 1;
                                report.edges_deferred += deferred;
                            }
                            WorklistKind::StalenessCheck => {
                                report.rechecked += 1;
                                if stale {
                                    report.marked_stale += 1;
                                }
                            }
                        }
                    }
                    Err(e) => {
                        report.skipped += 1;
                        let skips = self.backoff.skipped(kind, synthesis_id, period);
                        if is_persistent(skips) {
                            tracing::error!(
                                kind = kind.as_str(), %synthesis_id, skips, error = %e,
                                "worklist item keeps failing; it is not advancing"
                            );
                        } else {
                            tracing::warn!(
                                kind = kind.as_str(), %synthesis_id, skips, error = %e,
                                "worklist item skipped; held back"
                            );
                        }
                    }
                }
            }
        }
        Ok(report)
    }

    /// A `stage6_pending` item: write the synthesis' pending kernel edges as
    /// its principal (public and publishable only; otherwise deferred).
    ///
    /// An item on which the write does nothing (no edge written, no row
    /// deferred or discarded) is NOT a success: the definer reads the outbox
    /// with the bypass and offers the synthesis because of an unwritten row
    /// the principal's session cannot see (its claim was narrowed out of the
    /// principal's reach). Counting that as progress would give the item a
    /// slot in every period forever; as a skip, the backoff holds it back.
    ///
    /// Returns how many rows it deferred (logged after the commit, and summed
    /// into [`WorklistReport::edges_deferred`]).
    async fn write_pending_edges(
        &self,
        synthesis_id: Uuid,
        principal: Uuid,
    ) -> Result<u64, String> {
        self.authorize(principal).await.map_err(|r| r.reason())?;
        let session = self.session(principal, synthesis_id, None);
        let mut tx = session.begin().await.map_err(|e| e.to_string())?;
        let outcome = publish::stage6_write_edges_conn(&mut tx, synthesis_id, Some(principal))
            .await
            .map_err(|e| e.to_string())?;
        tx.commit().await?;
        outcome.log_deferred(synthesis_id);
        if let Some(f) = outcome.failure {
            return Err(format!("edge write failed: {f}"));
        }
        if outcome.written.is_empty() && outcome.deferred == 0 && outcome.discarded == 0 {
            return Err(
                "no progress: no unwritten outbox row of this synthesis is visible to its principal"
                    .into(),
            );
        }
        Ok(outcome.deferred)
    }

    /// A `staleness_check` item: compare the recorded belief intervals with
    /// the engine's current ones as the principal, mark stale on drift or when
    /// a cited claim is no longer current (superseded or retracted), and
    /// advance `staleness_checked_at` (exactly one row). An engine failure
    /// other than "claim not found" skips the item WITHOUT advancing it.
    /// Returns whether the synthesis was marked stale.
    async fn recheck_staleness(&self, synthesis_id: Uuid, principal: Uuid) -> Result<bool, String> {
        let viewer = self.authorize(principal).await.map_err(|r| r.reason())?;
        let session = self.session(principal, synthesis_id, None);
        let snapshot = {
            let mut tx = session.begin().await.map_err(|e| e.to_string())?;
            let s = SynthesisRepository::get_by_id(&mut *tx, synthesis_id)
                .await
                .map_err(|e| e.to_string())?;
            tx.commit().await?;
            s.subgraph_snapshot
        };
        let recheck = staleness::recheck_beliefs(
            &self.handler.pool,
            &viewer,
            &snapshot,
            staleness::DRIFT_EPSILON,
        )
        .await
        .map_err(|e| e.to_string())?;

        let mut tx = session.begin().await.map_err(|e| e.to_string())?;
        // The synthesis row first: the event's insert guard takes a shared
        // lock on it (5050), and two transactions that each hold one and then
        // update the row would deadlock.
        let r = sqlx::query("UPDATE syntheses SET staleness_checked_at = now() WHERE id = $1")
            .bind(synthesis_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        if r.rows_affected() != 1 {
            return Err(format!(
                "staleness_checked_at: {} rows affected, expected 1",
                r.rows_affected()
            ));
        }
        let retired = staleness::retired_cited_claims(&mut tx, &viewer, synthesis_id)
            .await
            .map_err(|e| e.to_string())?;
        // One event per finding. The row keeps its FIRST reason, so a retired
        // claim is the one it reports when a belief moved as well.
        let findings = [
            ("claim_superseded", &retired),
            ("belief_drift", &recheck.drifted),
        ];
        for (reason, claims) in findings.into_iter().filter(|(_, c)| !c.is_empty()) {
            SynthesisStalenessRepository::record_event(
                &mut *tx,
                synthesis_id,
                reason,
                claims,
                Some(&serde_json::json!({ "source": "worker recheck" })),
            )
            .await
            .map_err(|e| e.to_string())?;
            SynthesisRepository::mark_stale(&mut *tx, synthesis_id, reason)
                .await
                .map_err(|e| e.to_string())?;
        }
        tx.commit().await?;
        Ok(recheck.is_stale() || !retired.is_empty())
    }

    /// Run until `stop` turns true: drain due jobs (sleeping `idle` between
    /// empty polls) and run the worklist every [`WORKLIST_PERIOD`]. `stop` is
    /// checked only BETWEEN jobs, so a job in flight runs to one of its ends
    /// (a job cut off mid-stage uses an attempt and waits for its lease to run
    /// out). Errors are logged; the loop keeps
    /// running.
    pub async fn run_until(self, idle: Duration, mut stop: tokio::sync::watch::Receiver<bool>) {
        let mut last_worklist: Option<std::time::Instant> = None;
        while !*stop.borrow() {
            if last_worklist.map_or(true, |t| t.elapsed() >= WORKLIST_PERIOD) {
                match self.run_worklist(WORKLIST_LIMIT).await {
                    Ok(r) => tracing::info!(?r, "worklist period"),
                    Err(e) => tracing::error!(error = %e, "worklist period failed"),
                }
                last_worklist = Some(std::time::Instant::now());
            }
            let pause = match self.run_once().await {
                Ok(JobOutcome::Idle | JobOutcome::Paused) => true,
                Ok(o) => {
                    tracing::info!(?o, "synthesis job");
                    false
                }
                Err(e) => {
                    tracing::error!(error = %e, "queue call failed");
                    true
                }
            };
            if pause {
                tokio::select! {
                    () = tokio::time::sleep(idle) => {}
                    _ = stop.changed() => {}
                }
            }
        }
        tracing::info!("worker stopped between jobs");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The documented backoff shape, driven period by period with the item
    /// attempted (and skipped again) whenever it is not held: after its k-th
    /// consecutive skip an item is held for min(2^(k-1), 64) periods, so the
    /// gaps between attempts are 2, 3, 5, 9, 17, 33, 65 and then stay 65.
    /// Kills: a constant hold (a refused item retried every other period), a
    /// hold that grows past the cap, and an off-by-one in the eligibility.
    #[test]
    fn a_skipped_item_is_held_for_doubling_periods_up_to_the_cap() {
        let b = WorklistBackoff::default();
        let id = Uuid::now_v7();
        let kind = WorklistKind::StalenessCheck;
        let mut attempts = Vec::new();
        for _ in 0..265 {
            let p = b.begin_period();
            if !b.held(kind, p).contains(&id) {
                attempts.push(p);
                b.skipped(kind, id, p);
            }
        }
        assert_eq!(attempts, vec![1, 3, 6, 11, 20, 37, 70, 135, 200, 265]);
        // The other kind is independent.
        assert!(b.held(WorklistKind::Stage6Pending, 266).is_empty());
    }

    /// A success clears the record: the next skip is a FIRST skip again (held
    /// one period), not the continuation of the earlier run. Kills:
    /// `succeeded` keeping the count.
    #[test]
    fn a_success_resets_the_consecutive_skip_count() {
        let b = WorklistBackoff::default();
        let id = Uuid::now_v7();
        let kind = WorklistKind::Stage6Pending;
        for _ in 0..4 {
            let mut p = b.begin_period();
            while b.held(kind, p).contains(&id) {
                p = b.begin_period();
            }
            b.skipped(kind, id, p);
        }
        b.succeeded(kind, id);
        let p = b.begin_period();
        assert!(
            !b.held(kind, p).contains(&id),
            "a success releases the item"
        );
        assert_eq!(b.skipped(kind, id, p), 1, "the count starts again");
        assert!(b.held(kind, p + 1).contains(&id), "held one period");
        assert!(!b.held(kind, p + 2).contains(&id), "and only one");
    }

    /// The pause doubles from the first value to the cap, a longer retry time
    /// from the provider wins, and a completed job starts it over. Kills: a
    /// constant pause, one that grows past the cap, an ignored retry time.
    #[test]
    fn the_model_pause_doubles_up_to_the_cap_and_a_success_resets_it() {
        let p = ModelPause::default();
        assert!(!p.active());
        let secs: Vec<u64> = (0..7)
            .map(|_| p.start(MODEL_PAUSE_FIRST, None).as_secs())
            .collect();
        assert_eq!(secs, vec![60, 120, 240, 480, 900, 900, 900]);
        let told = Duration::from_secs(3600);
        assert_eq!(p.start(MODEL_PAUSE_FIRST, Some(told)), told);
        assert!(p.active());
        p.clear();
        assert!(!p.active());
        assert_eq!(p.start(MODEL_PAUSE_FIRST, None), MODEL_PAUSE_FIRST);
    }

    /// The longest retry time there is pauses for the cap, and the pause is
    /// active. Kills: no cap, an addition that panics.
    #[test]
    fn a_retry_time_past_the_cap_pauses_for_the_cap() {
        let p = ModelPause::default();
        let pause = p.start(MODEL_PAUSE_FIRST, Some(Duration::MAX));
        assert_eq!(pause, Duration::from_secs(24 * 60 * 60));
        assert!(p.active());
    }

    /// A retry time between [`MODEL_PAUSE_MAX`] and the cap is honoured in
    /// full. Kills: a stated time cut to the backoff's own maximum, or a lower
    /// cap.
    #[test]
    fn a_retry_time_below_the_cap_is_honoured_in_full() {
        for told in [
            MODEL_PAUSE_MAX + Duration::from_secs(1),
            MODEL_RETRY_AFTER_MAX - Duration::from_secs(1),
        ] {
            let p = ModelPause::default();
            assert_eq!(p.start(MODEL_PAUSE_FIRST, Some(told)), told);
            assert!(p.active());
        }
    }

    /// A limit delays the job by the pause alone; an outage by a quarter of
    /// the job's age when that is longer, so a job whose own prompt causes the
    /// error ends after a few dozen runs. Kills: the age rule dropped, or
    /// applied to a limit.
    #[test]
    fn an_outage_delays_an_old_job_longer_and_a_limit_does_not() {
        let min = |m: u64| Duration::from_secs(m * 60);
        let old = chrono::Duration::hours(4);
        assert_eq!(deferred_delay(min(1), true, old), min(1));
        assert_eq!(deferred_delay(min(1), false, old), min(60));
        assert_eq!(
            deferred_delay(min(15), false, chrono::Duration::zero()),
            min(15)
        );
        let (mut age, mut runs) = (chrono::Duration::zero(), 0);
        while age <= JOB_MAX_AGE {
            age += chrono::Duration::from_std(deferred_delay(min(1), false, age)).unwrap();
            runs += 1;
        }
        assert!(runs < 40, "{runs} runs in a day");
    }

    /// The ERROR fires on every 5th consecutive skip only. Kills: logging
    /// every skip as an ERROR (alert noise), or never.
    #[test]
    fn every_fifth_consecutive_skip_is_an_error() {
        let persistent: Vec<u32> = (0..=16).filter(|&k| is_persistent(k)).collect();
        assert_eq!(persistent, vec![5, 10, 15]);
    }
}
