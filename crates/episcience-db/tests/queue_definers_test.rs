//! The definers of migrations 5037 and 5047, called on the REAL logins they are
//! granted to: the worker login (`episcience_worker`, member of
//! `episcience_queue`), the application login (`episcience_app`, member of
//! `episcience_rw`) and the maintenance login (`episcience_maint`, member of
//! `episcience_maint_ops` only). Each test names the mutation it kills.
//!
//! Cast: H1, H2 (personal groups H1pg, H2pg).
mod support;
use support::{
    human_operator, principal, team_group, viewer_of, Principal, TestDb, APP_LOGIN, MAINT_LOGIN,
    WORKER_LOGIN,
};

use epigraph_core::TenancyDecl;
use epigraph_db::{ScopedPool, ScopedPoolOptions, SessionGucMode};
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

async fn login_pool(db: &TestDb, login: (&str, &str)) -> PgPool {
    PgPoolOptions::new()
        .max_connections(3)
        .connect_with(db.login_options(login))
        .await
        .unwrap_or_else(|e| panic!("connect as {}: {e}", login.0))
}

/// The brief's precondition for every login under test.
async fn assert_unprivileged(conn: &mut PgConnection) {
    let (sup, bypass, maint): (bool, bool, bool) = sqlx::query_as(
        "SELECT r.rolsuper, r.rolbypassrls, pg_has_role(session_user, 'epigraph_maintenance', 'MEMBER') \
           FROM pg_roles r WHERE r.rolname = session_user",
    )
    .fetch_one(&mut *conn)
    .await
    .expect("role attributes");
    assert!(
        !sup && !bypass && !maint,
        "the login under test must be unprivileged"
    );
}

fn err<T>(r: &Result<T, sqlx::Error>) -> (String, String) {
    match r {
        Ok(_) => (String::new(), String::new()),
        Err(sqlx::Error::Database(d)) => (
            d.code().map(|c| c.to_string()).unwrap_or_default(),
            d.message().to_string(),
        ),
        Err(e) => ("non-db".into(), e.to_string()),
    }
}

/// A synthesis written on the admin pool (privileged). `complete` fills the
/// columns the completion CHECKs require.
async fn admin_synthesis(
    a: &PgPool,
    author: Uuid,
    status: &str,
    vis: &str,
    owner: Uuid,
    parent: Option<Uuid>,
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO syntheses (id, query, agent_id, status, subgraph_snapshot, clustering_method, \
             llm_provider, llm_model, content_hash, visibility, owner_group_id, parent_synthesis_id, \
             narrative, completed_at) \
         VALUES ($1, 'definer test', $2, $3, '{}'::jsonb, 'signed_louvain', 'p', 'm', \
                 decode(repeat('00', 32), 'hex'), $4, $5, $6, \
                 CASE WHEN $3 = 'complete' THEN 'n' END, CASE WHEN $3 = 'complete' THEN now() END)",
    )
    .bind(id)
    .bind(author)
    .bind(status)
    .bind(vis)
    .bind(owner)
    .bind(parent)
    .execute(a)
    .await
    .expect("admin synthesis");
    id
}

/// The job row of `synthesis`, acting as `principal`, in `state`, due
/// `due_in` from now.
async fn admin_job(a: &PgPool, synthesis: Uuid, principal: Uuid, state: &str, due_in: &str) {
    sqlx::query(
        "INSERT INTO synthesis_jobs (id, payload, state, principal_id, scheduled_at) \
         VALUES ($1, '{}'::jsonb, $2, $3, now() + $4::interval)",
    )
    .bind(synthesis)
    .bind(state)
    .bind(principal)
    .bind(due_in)
    .execute(a)
    .await
    .expect("admin job");
}

async fn job_state(a: &PgPool, id: Uuid) -> (String, i32, Option<String>) {
    sqlx::query_as("SELECT state, attempts, last_error FROM synthesis_jobs WHERE id = $1")
        .bind(id)
        .fetch_one(a)
        .await
        .unwrap()
}

async fn public_claim(a: &PgPool, author: &Principal) -> Uuid {
    support::claim(
        a,
        author.agent,
        &format!("definer claim {}", Uuid::new_v4()),
        0.8,
        TenancyDecl::public(author.personal_group),
    )
    .await
}

// ─── T-J0: the queue definers on the worker login ───────────────────────────

/// T-J0 (R-M2): on the worker login, `episcience_queue_claim` returns the one
/// DUE queued job (with the job's principal, one more attempt) and marks it
/// running; `defer` returns the attempt; `retry` puts it back (never a second row); `finish` ends it; each
/// refuses a job that is not running under the caller's claim token, an unknown
/// state, and a retry past the attempt limit. Two workers claiming at once get different jobs without
/// waiting. Kills: `synthesis_jobs_bypass_update` dropped (the claim then
/// updates nothing and returns no row), `SKIP LOCKED` removed (the second
/// claim blocks and hits its lock timeout), the due-time filter removed, the
/// claim-token check of finish or retry removed, a retry that inserts.
#[tokio::test]
async fn the_queue_claims_retries_and_finishes_jobs_on_the_worker_login() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = principal(a, "h1").await;
    let g = h1.personal_group;
    let due = admin_synthesis(a, h1.agent, "pending", "group", g, None).await;
    let later = admin_synthesis(a, h1.agent, "pending", "group", g, None).await;
    let done = admin_synthesis(a, h1.agent, "complete", "group", g, None).await;
    admin_job(a, due, h1.agent, "queued", "-1 minute").await;
    admin_job(a, later, h1.agent, "queued", "1 hour").await;
    admin_job(a, done, h1.agent, "complete", "-1 hour").await;

    let worker = login_pool(&db, WORKER_LOGIN).await;
    let mut w = worker.acquire().await.unwrap();
    assert_unprivileged(&mut w).await;
    let claim = "SELECT job_id, synthesis_id, principal_id, attempts, claim_token \
                   FROM public.episcience_queue_claim($1, interval '10 minutes')";
    type Claimed = (Uuid, Uuid, Uuid, i32, Uuid);
    let token = |c: &[Claimed], attempts: i32, what: &str| {
        assert_eq!(c.len(), 1, "{what}: {c:?}");
        assert_eq!(
            (c[0].0, c[0].1, c[0].2, c[0].3),
            (due, due, h1.agent, attempts),
            "{what}"
        );
        c[0].4
    };
    let got: Vec<Claimed> = sqlx::query_as(claim)
        .bind("w1")
        .fetch_all(&mut *w)
        .await
        .expect("claim");
    let t1 = token(&got, 1, "the one due job");
    assert_eq!(job_state(a, due).await.0, "running");
    let none: Vec<Claimed> = sqlx::query_as(claim)
        .bind("w1")
        .fetch_all(&mut *w)
        .await
        .unwrap();
    assert!(none.is_empty(), "nothing else is due: {none:?}");

    for (args, want) in [
        ("'', interval '1 minute'", "22004"),
        ("'w1', interval '0'", "22023"),
        ("'w1', NULL", "22023"),
    ] {
        let r = sqlx::query(&format!("SELECT public.episcience_queue_claim({args})"))
            .execute(&mut *w)
            .await;
        assert_eq!(err(&r).0, want, "claim({args})");
    }

    sqlx::query("SELECT public.episcience_queue_retry($1, $2, interval '0', 'transient')")
        .bind(due)
        .bind(t1)
        .execute(&mut *w)
        .await
        .expect("retry a running job");
    assert_eq!(
        job_state(a, due).await,
        ("queued".to_string(), 1, Some("transient".to_string()))
    );
    let again: Vec<Claimed> = sqlx::query_as(claim)
        .bind("w1")
        .fetch_all(&mut *w)
        .await
        .unwrap();
    let t2 = token(&again, 2, "claimed again");
    assert_ne!(t1, t2, "each claim has its own token");

    // Defer: back to queued, later, with the attempt of that claim returned.
    sqlx::query("SELECT public.episcience_queue_defer($1, $2, interval '1 hour', 'usage limit')")
        .bind(due)
        .bind(t2)
        .execute(&mut *w)
        .await
        .expect("defer a running job");
    assert_eq!(
        job_state(a, due).await,
        ("queued".to_string(), 1, Some("usage limit".to_string()))
    );
    let r = sqlx::query("SELECT public.episcience_queue_defer($1, $2, interval '0', NULL)")
        .bind(due)
        .bind(t2)
        .execute(&mut *w)
        .await;
    assert_eq!(err(&r).0, "QC001", "a queued job cannot be deferred");
    let early: Vec<Claimed> = sqlx::query_as(claim)
        .bind("w1")
        .fetch_all(&mut *w)
        .await
        .unwrap();
    assert!(early.is_empty(), "not due before the delay: {early:?}");
    sqlx::query(
        "UPDATE synthesis_jobs SET scheduled_at = now() - interval '1 minute' WHERE id = $1",
    )
    .bind(due)
    .execute(a)
    .await
    .unwrap();
    let again: Vec<Claimed> = sqlx::query_as(claim)
        .bind("w1")
        .fetch_all(&mut *w)
        .await
        .unwrap();
    let t3 = token(&again, 2, "the same attempt again");

    for (job, state, want) in [
        (due, "queued", "22023"),
        (later, "failed", "QC001"),
        (done, "complete", "QC001"),
    ] {
        let r = sqlx::query("SELECT public.episcience_queue_finish($1, $2, $3, NULL)")
            .bind(job)
            .bind(t3)
            .bind(state)
            .execute(&mut *w)
            .await;
        assert_eq!(err(&r).0, want, "finish({state}) of {job}");
    }
    let r = sqlx::query("SELECT public.episcience_queue_retry($1, $2, interval '0', NULL)")
        .bind(later)
        .bind(t3)
        .execute(&mut *w)
        .await;
    assert_eq!(err(&r).0, "QC001", "a queued job cannot be retried");

    sqlx::query("UPDATE synthesis_jobs SET max_attempts = 2 WHERE id = $1")
        .bind(due)
        .execute(a)
        .await
        .unwrap();
    let r = sqlx::query("SELECT public.episcience_queue_retry($1, $2, interval '0', NULL)")
        .bind(due)
        .bind(t3)
        .execute(&mut *w)
        .await;
    let (code, msg) = err(&r);
    assert_eq!(code, "55000");
    assert!(msg.contains("used all its attempts"), "{msg}");
    sqlx::query("SELECT public.episcience_queue_finish($1, $2, 'failed', 'expired')")
        .bind(due)
        .bind(t3)
        .execute(&mut *w)
        .await
        .expect("finish a running job");
    assert_eq!(
        job_state(a, due).await,
        ("failed".to_string(), 2, Some("expired".to_string()))
    );
    let completed: bool =
        sqlx::query_scalar("SELECT completed_at IS NOT NULL FROM synthesis_jobs WHERE id = $1")
            .bind(due)
            .fetch_one(a)
            .await
            .unwrap();
    assert!(completed);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM synthesis_jobs WHERE id = ANY($1)")
        .bind(vec![due, later, done])
        .fetch_one(a)
        .await
        .unwrap();
    assert_eq!(rows, 3, "one job row per synthesis, throughout");
    drop(w);

    // Two claims at once: the first holds its row (transaction open), the
    // second must take the other due job at once, not wait.
    let s1 = admin_synthesis(a, h1.agent, "pending", "group", g, None).await;
    let s2 = admin_synthesis(a, h1.agent, "pending", "group", g, None).await;
    admin_job(a, s1, h1.agent, "queued", "-2 minutes").await;
    admin_job(a, s2, h1.agent, "queued", "-1 minute").await;
    let mut t1 = worker.begin().await.unwrap();
    let first: Uuid = sqlx::query_scalar(
        "SELECT job_id FROM public.episcience_queue_claim('w1', interval '1 minute')",
    )
    .fetch_one(&mut *t1)
    .await
    .unwrap();
    let mut t2 = worker.begin().await.unwrap();
    sqlx::query("SET LOCAL lock_timeout = '2s'")
        .execute(&mut *t2)
        .await
        .unwrap();
    let second: Vec<Uuid> = sqlx::query_scalar(
        "SELECT job_id FROM public.episcience_queue_claim('w2', interval '1 minute')",
    )
    .fetch_all(&mut *t2)
    .await
    .expect("the second claim does not wait for the first");
    assert_eq!(first, s1, "the earliest due job first");
    assert_eq!(second, vec![s2], "the other worker takes the next job");
    t2.rollback().await.unwrap();
    t1.rollback().await.unwrap();
}

// ─── T-J10: leases, turns and prerequisites (5047) ──────────────────────────

/// One claim on `pool` with a lease of 10 minutes: `(job, attempts, token)`.
async fn claim_next(pool: &PgPool) -> Option<(Uuid, i32, Uuid)> {
    sqlx::query_as(
        "SELECT job_id, attempts, claim_token \
           FROM public.episcience_queue_claim('w', interval '10 minutes')",
    )
    .fetch_optional(pool)
    .await
    .expect("claim")
}

/// End `job` under `token` in `state`.
async fn finish(pool: &PgPool, job: Uuid, token: Uuid, state: &str, error: Option<&str>) {
    sqlx::query("SELECT public.episcience_queue_finish($1, $2, $3, $4)")
        .bind(job)
        .bind(token)
        .bind(state)
        .bind(error)
        .execute(pool)
        .await
        .expect("finish");
}

async fn set_job(a: &PgPool, job: Uuid, set: &str) {
    let n = sqlx::query(&format!("UPDATE synthesis_jobs SET {set} WHERE id = $1"))
        .bind(job)
        .execute(a)
        .await
        .expect("set job")
        .rows_affected();
    assert_eq!(n, 1);
}

async fn synthesis_end(a: &PgPool, id: Uuid) -> (String, Option<String>) {
    sqlx::query_as("SELECT status, failure_reason FROM syntheses WHERE id = $1")
        .bind(id)
        .fetch_one(a)
        .await
        .unwrap()
}

/// A running job is claimed again once its lease is out, and only then, with a
/// new token; the earlier token then renews, finishes, retries and defers
/// nothing. A renewed lease keeps the job. A job that is `running` with no
/// lease (claimed before 5047) counts from `started_at`. Kills: the claim
/// never taking a job past its lease, the claim ignoring the lease, a token
/// ignored by any of the four calls, a renew that does not move the lease.
#[tokio::test]
async fn a_job_past_its_lease_is_claimed_again_and_the_old_claim_is_refused() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = principal(a, "h1").await;
    let s = admin_synthesis(a, h1.agent, "running", "group", h1.personal_group, None).await;
    admin_job(a, s, h1.agent, "queued", "-1 minute").await;
    let w = login_pool(&db, WORKER_LOGIN).await;

    let (_, _, old) = claim_next(&w).await.expect("claimed");
    assert_eq!(claim_next(&w).await, None, "the lease holds the job");
    set_job(a, s, "lease_expires_at = now() + interval '1 second'").await;
    sqlx::query("SELECT public.episcience_queue_renew($1, $2, interval '10 minutes')")
        .bind(s)
        .bind(old)
        .execute(&w)
        .await
        .expect("renew");
    let left: bool = sqlx::query_scalar(
        "SELECT lease_expires_at > now() + interval '9 minutes' FROM synthesis_jobs WHERE id = $1",
    )
    .bind(s)
    .fetch_one(a)
    .await
    .unwrap();
    assert!(left, "the lease is ten minutes from the renewal");

    set_job(a, s, "lease_expires_at = now() - interval '1 second'").await;
    let (job, attempts, new) = claim_next(&w).await.expect("claimed again");
    assert_eq!((job, attempts), (s, 2));
    assert_ne!(old, new);
    for call in [
        "episcience_queue_renew($1, $2, interval '1 hour')",
        "episcience_queue_finish($1, $2, 'complete', NULL)",
        "episcience_queue_finish($1, $2, 'failed', 'late')",
        "episcience_queue_retry($1, $2, interval '0', 'late')",
        "episcience_queue_defer($1, $2, interval '0', 'late')",
        "episcience_queue_hold($1, $2)",
    ] {
        let r = sqlx::query(&format!("SELECT public.{call}"))
            .bind(s)
            .bind(old)
            .execute(&w)
            .await;
        assert_eq!(err(&r).0, "QC001", "{call}");
    }
    assert_eq!(job_state(a, s).await, ("running".to_string(), 2, None));
    assert_eq!(synthesis_end(a, s).await.0, "running");
    // The holder's transaction keeps the job from every other claim.
    let mut held = w.begin().await.unwrap();
    sqlx::query("SELECT public.episcience_queue_hold($1, $2)")
        .bind(s)
        .bind(new)
        .execute(&mut *held)
        .await
        .expect("still this claim's");
    assert_locked(a, s).await;
    held.rollback().await.unwrap();
    finish(&w, s, new, "complete", None).await;
    assert_eq!(job_state(a, s).await.0, "complete");

    let legacy = admin_synthesis(a, h1.agent, "running", "group", h1.personal_group, None).await;
    admin_job(a, legacy, h1.agent, "running", "-1 hour").await;
    set_job(a, legacy, "attempts = 1, started_at = now()").await;
    assert_eq!(claim_next(&w).await, None, "started just now");
    set_job(a, legacy, "started_at = now() - interval '11 minutes'").await;
    let (job, attempts, _) = claim_next(&w).await.expect("the old running job");
    assert_eq!((job, attempts), (legacy, 2));
}

/// Nobody else can lock the job row now.
async fn assert_locked(a: &PgPool, id: Uuid) {
    let r = sqlx::query("SELECT 1 FROM synthesis_jobs WHERE id = $1 FOR UPDATE NOWAIT")
        .bind(id)
        .execute(a)
        .await;
    assert_eq!(err(&r).0, "55P03", "the job row is locked");
}

/// A job cut off on its LAST attempt is not run again: the next claim call
/// ends it `failed` and its synthesis with it; when the synthesis had already
/// reached its end, only the job's end was lost and it ends `complete`. One
/// still inside its lease is left alone. Kills: the clean-up dropped, its
/// lease condition dropped, the synthesis left `running`, a finished synthesis
/// overwritten.
#[tokio::test]
async fn a_job_cut_off_on_its_last_attempt_ends_with_its_synthesis() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = principal(a, "h1").await;
    let g = h1.personal_group;
    let mut ids = vec![];
    for (status, lease) in [
        ("running", "-1 second"),
        ("complete", "-1 second"),
        ("running", "5 minutes"),
        ("verifying", "-1 second"),
    ] {
        let s = admin_synthesis(a, h1.agent, status, "group", g, None).await;
        admin_job(a, s, h1.agent, "running", "-1 hour").await;
        set_job(
            a,
            s,
            &format!("attempts = max_attempts, lease_expires_at = now() + interval '{lease}'"),
        )
        .await;
        ids.push(s);
    }
    let w = login_pool(&db, WORKER_LOGIN).await;
    assert_eq!(claim_next(&w).await, None, "none of them runs again");
    let (state, attempts, error) = job_state(a, ids[0]).await;
    assert_eq!((state.as_str(), attempts), ("failed", 3));
    assert!(error.unwrap_or_default().contains("no result recorded"));
    let (status, reason) = synthesis_end(a, ids[0]).await;
    assert_eq!(status, "failed");
    assert!(reason.unwrap_or_default().contains("last attempt"));
    assert_eq!(job_state(a, ids[1]).await.0, "complete");
    assert_eq!(
        synthesis_end(a, ids[1]).await,
        ("complete".to_string(), None)
    );
    assert_eq!(job_state(a, ids[2]).await.0, "running");
    assert_eq!(synthesis_end(a, ids[2]).await.0, "running");
    assert_eq!(synthesis_end(a, ids[3]).await.0, "failed");
    // The claim marked the two it ended, and only those, for their events.
    let mut taken = std::collections::BTreeSet::new();
    while let Some(id) = sqlx::query_scalar::<_, Uuid>(
        "SELECT synthesis_id FROM public.episcience_queue_take_failure()",
    )
    .fetch_optional(&w)
    .await
    .unwrap()
    {
        assert!(taken.insert(id), "taken once");
    }
    assert_eq!(taken, [ids[0], ids[3]].into());
}

/// A job finished `failed` marks its synthesis failed, with a reason that
/// never carries the job's error text; a synthesis that reached its own end
/// keeps it, and a job finished `complete` changes no synthesis. Kills: the
/// synthesis left `pending`, a finished one overwritten, the raw error shown.
#[tokio::test]
async fn a_failed_job_marks_an_unfinished_synthesis_failed() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = principal(a, "h1").await;
    let w = login_pool(&db, WORKER_LOGIN).await;
    let ended = Some("the job ended before the synthesis was finished");
    for (before, state, error, after, reason) in [
        (
            "pending",
            "failed",
            Some("expired"),
            "failed",
            Some("expired: the job was more than 24 hours old"),
        ),
        ("pending", "failed", Some("authority: raw"), "failed", ended),
        ("running", "failed", None, "failed", ended),
        ("verifying", "failed", None, "failed", ended),
        ("complete", "failed", Some("late"), "complete", None),
        ("rejected", "failed", Some("late"), "rejected", None),
        ("running", "complete", None, "running", None),
    ] {
        let s = admin_synthesis(a, h1.agent, before, "group", h1.personal_group, None).await;
        admin_job(a, s, h1.agent, "queued", "-1 minute").await;
        let (job, _, token) = claim_next(&w).await.expect("claimed");
        assert_eq!(job, s);
        finish(&w, s, token, state, error).await;
        assert_eq!(
            synthesis_end(a, s).await,
            (after.to_string(), reason.map(str::to_string)),
            "{before} after {state} ({error:?})"
        );
    }
}

/// A synthesis the queue marked failed is handed out for its event once, and
/// again when the transaction that took it did not commit. One that had
/// reached its own end is never handed out. Kills: the mark set whether or not
/// the synthesis was marked, the mark not cleared.
#[tokio::test]
async fn a_failure_the_queue_recorded_is_taken_once() {
    const TAKE: &str = "SELECT synthesis_id, principal_id, failure_reason \
                          FROM public.episcience_queue_take_failure()";
    type Taken = Option<(Uuid, Option<Uuid>, Option<String>)>;
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = principal(a, "h1").await;
    let w = login_pool(&db, WORKER_LOGIN).await;
    for (before, state) in [
        ("pending", "failed"),
        ("failed", "failed"),
        ("rejected", "failed"),
        ("running", "complete"),
    ] {
        let s = admin_synthesis(a, h1.agent, before, "group", h1.personal_group, None).await;
        admin_job(a, s, h1.agent, "queued", "-1 minute").await;
        let (_, _, token) = claim_next(&w).await.expect("claimed");
        finish(&w, s, token, state, Some("raw")).await;
        let want = (before == "pending").then(|| {
            (
                s,
                Some(h1.agent),
                Some("the job ended before the synthesis was finished".to_string()),
            )
        });
        let mut tx = w.begin().await.unwrap();
        let taken: Taken = sqlx::query_as(TAKE).fetch_optional(&mut *tx).await.unwrap();
        assert_eq!(taken, want, "{before}");
        tx.rollback().await.unwrap();
        let taken: Taken = sqlx::query_as(TAKE).fetch_optional(&w).await.unwrap();
        assert_eq!(taken, want, "{before}: not taken before the commit");
        let taken: Taken = sqlx::query_as(TAKE).fetch_optional(&w).await.unwrap();
        assert_eq!(taken, None, "{before}: once");
    }
}

/// The 5047 undo sends a job left `running` back to the queue: the 5037 claim
/// it restores never takes a `running` one. Kills: the reset dropped.
#[tokio::test]
async fn the_5047_undo_puts_running_jobs_back() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = principal(a, "h1").await;
    let s = admin_synthesis(a, h1.agent, "running", "group", h1.personal_group, None).await;
    admin_job(a, s, h1.agent, "queued", "-1 minute").await;
    let w = login_pool(&db, WORKER_LOGIN).await;
    assert_eq!(claim_next(&w).await.expect("claimed").0, s);
    sqlx::raw_sql(include_str!("../../../docs/runbooks/5059-undo.sql"))
        .execute(a)
        .await
        .expect("5059 is undone first");
    sqlx::raw_sql(include_str!("../../../docs/runbooks/5058-undo.sql"))
        .execute(a)
        .await
        .expect("5058 is undone next");
    sqlx::raw_sql(include_str!("../../../docs/runbooks/5057-undo.sql"))
        .execute(a)
        .await
        .expect("5057 is undone next");
    sqlx::raw_sql(include_str!("../../../docs/runbooks/5056-undo.sql"))
        .execute(a)
        .await
        .expect("5056 is undone next");
    sqlx::raw_sql(include_str!("../../../docs/runbooks/5054-undo.sql"))
        .execute(a)
        .await
        .expect("5054 is undone next");
    sqlx::raw_sql(include_str!("../../../docs/runbooks/5052-undo.sql"))
        .execute(a)
        .await
        .expect("5052 is undone next");
    sqlx::raw_sql(include_str!("../../../docs/runbooks/5051-undo.sql"))
        .execute(a)
        .await
        .expect("5051 is undone next");
    sqlx::raw_sql(include_str!("../../../docs/runbooks/5050-undo.sql"))
        .execute(a)
        .await
        .expect("5050 is undone next");
    sqlx::raw_sql(include_str!("../../../docs/runbooks/5048-undo.sql"))
        .execute(a)
        .await
        .expect("5048 is undone next");
    sqlx::raw_sql(include_str!("../../../docs/runbooks/5047-undo.sql"))
        .execute(a)
        .await
        .expect("5047-undo");
    let claimed: Option<Uuid> =
        sqlx::query_scalar("SELECT job_id FROM public.episcience_queue_claim('old')")
            .fetch_optional(&w)
            .await
            .unwrap();
    assert_eq!(claimed, Some(s));
}

/// A PUBLIC synthesis whose prerequisite stopped being public is narrowed as it
/// is marked failed (5035's publish rule), its job row with it, on both ways a
/// job ends `failed`. And a synthesis whose row cannot be updated at all stops
/// neither its own job's end nor the queue: the job still ends, and the next
/// principal's job is handed out. Kills: the per-row sub-block removed from the
/// clean-up (every claim would raise) or from the finish (the job would stay
/// `running`).
#[tokio::test]
async fn a_synthesis_that_cannot_be_marked_failed_does_not_stop_the_queue() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = principal(a, "h1").await;
    let h2 = principal(a, "h2").await;
    let w = login_pool(&db, WORKER_LOGIN).await;
    sqlx::raw_sql(
        "CREATE TABLE public.test_blocked (id uuid);
         GRANT SELECT ON public.test_blocked TO PUBLIC;
         CREATE FUNCTION public.test_block() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF EXISTS (SELECT 1 FROM public.test_blocked b WHERE b.id = NEW.id) THEN
                 RAISE EXCEPTION 'test: this row cannot be updated';
             END IF;
             RETURN NEW;
         END $$;
         CREATE TRIGGER test_block BEFORE UPDATE ON public.syntheses
             FOR EACH ROW EXECUTE FUNCTION public.test_block();",
    )
    .execute(a)
    .await
    .expect("a row that cannot be updated");

    for blocked in [false, true] {
        for cut_off in [false, true] {
            let what = format!("blocked {blocked}, cut off {cut_off}");
            let pre =
                admin_synthesis(a, h1.agent, "complete", "public", h1.personal_group, None).await;
            let s = Uuid::now_v7();
            episcience_db::SynthesisRepository::create_pending(
                a,
                s,
                "narrowed input",
                h1.agent,
                None,
                &[pre],
                "p",
                "m",
                episcience_core::Ownership::new(
                    h1.personal_group,
                    episcience_core::Visibility::Public,
                ),
            )
            .await
            .unwrap();
            admin_job(a, s, h1.agent, "queued", "-1 minute").await;
            let (job, _, token) = claim_next(&w).await.expect("claimed");
            assert_eq!(job, s, "{what}");
            sqlx::query("UPDATE syntheses SET visibility = 'group' WHERE id = $1")
                .bind(pre)
                .execute(a)
                .await
                .expect("narrow the prerequisite");
            if blocked {
                sqlx::query("INSERT INTO public.test_blocked VALUES ($1)")
                    .bind(s)
                    .execute(a)
                    .await
                    .unwrap();
            }
            let next =
                admin_synthesis(a, h2.agent, "pending", "group", h2.personal_group, None).await;
            admin_job(a, next, h2.agent, "queued", "-1 minute").await;
            if cut_off {
                set_job(
                    a,
                    s,
                    "attempts = max_attempts, lease_expires_at = now() - interval '1 second'",
                )
                .await;
            } else {
                finish(&w, s, token, "failed", Some("x")).await;
            }
            let (job, _, token) = claim_next(&w).await.expect("the queue goes on");
            assert_eq!(job, next, "{what}");
            finish(&w, next, token, "complete", None).await;
            assert_eq!(job_state(a, s).await.0, "failed", "{what}");
            let (status, vis, job_vis): (String, String, String) = sqlx::query_as(
                "SELECT s.status, s.visibility, j.visibility \
                   FROM syntheses s JOIN synthesis_jobs j ON j.id = s.id WHERE s.id = $1",
            )
            .bind(s)
            .fetch_one(a)
            .await
            .unwrap();
            let want = if blocked {
                ("pending", "public", "public")
            } else {
                ("failed", "group", "group")
            };
            assert_eq!((&*status, &*vis, &*job_vis), want, "{what}");
        }
    }
}

/// The claim takes principals in turn: with three jobs of A due before the one
/// of B, B's runs second, and a retried or deferred job of A keeps the turn A
/// used. Kills: the claim ordered by due time alone, the turn given back by a
/// retry or a defer.
#[tokio::test]
async fn the_claim_takes_principals_in_turn() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let pa = principal(a, "a").await;
    let pb = principal(a, "b").await;
    let w = login_pool(&db, WORKER_LOGIN).await;
    let mk = |p: Principal, due: &'static str| async move {
        let s = admin_synthesis(a, p.agent, "pending", "group", p.personal_group, None).await;
        admin_job(a, s, p.agent, "queued", due).await;
        s
    };
    let a1 = mk(pa, "-9 minutes").await;
    let a2 = mk(pa, "-8 minutes").await;
    let a3 = mk(pa, "-7 minutes").await;
    let b1 = mk(pb, "-1 minute").await;
    let b2 = mk(pb, "-30 seconds").await;

    let (j, _, t) = claim_next(&w).await.unwrap();
    assert_eq!(j, a1, "nobody has had a turn: the earliest due");
    // Put back at once, twice due first, and A has still had its turn.
    sqlx::query("SELECT public.episcience_queue_retry($1, $2, interval '0', 'x')")
        .bind(a1)
        .bind(t)
        .execute(&w)
        .await
        .unwrap();
    set_job(a, a1, "scheduled_at = now() - interval '1 hour'").await;
    let (j, _, t) = claim_next(&w).await.unwrap();
    assert_eq!(j, b1, "B's turn, behind A's backlog");
    sqlx::query("SELECT public.episcience_queue_defer($1, $2, interval '0', 'x')")
        .bind(b1)
        .bind(t)
        .execute(&w)
        .await
        .unwrap();
    set_job(a, b1, "scheduled_at = now() - interval '2 hours'").await;
    let mut order = vec![];
    for _ in 0..5 {
        order.push(claim_next(&w).await.expect("due").0);
    }
    assert_eq!(
        order,
        vec![a1, b1, a2, b2, a3],
        "in turn, then what is left"
    );
}

/// A job is not claimed while a prerequisite of its synthesis has an open job
/// (queued, put back by a defer, or running), and is once that job ended,
/// `failed` included. Past the 24-hour age cap it is claimed regardless, so
/// that the worker can end it. Kills: the hold dropped, the hold reading the
/// prerequisite's status (a deferred one is `failed` between two tries), a
/// failed prerequisite holding for good, a held job that never expires.
#[tokio::test]
async fn a_job_waits_for_its_prerequisites_jobs() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = principal(a, "h1").await;
    let g = h1.personal_group;
    let w = login_pool(&db, WORKER_LOGIN).await;
    let pre = admin_synthesis(a, h1.agent, "pending", "group", g, None).await;
    admin_job(a, pre, h1.agent, "queued", "1 hour").await;
    let s = Uuid::now_v7();
    episcience_db::SynthesisRepository::create_pending(
        a,
        s,
        "the next step",
        h1.agent,
        None,
        &[pre],
        "p",
        "m",
        episcience_core::Ownership::new(g, episcience_core::Visibility::Group),
    )
    .await
    .expect("a synthesis with a prerequisite");
    admin_job(a, s, h1.agent, "queued", "-1 hour").await;

    assert_eq!(claim_next(&w).await, None, "the prerequisite is queued");
    set_job(a, pre, "scheduled_at = now()").await;
    let (j, _, t) = claim_next(&w).await.unwrap();
    assert_eq!(j, pre);
    assert_eq!(claim_next(&w).await, None, "the prerequisite is running");
    sqlx::query("UPDATE syntheses SET status = 'failed' WHERE id = $1")
        .bind(pre)
        .execute(a)
        .await
        .unwrap();
    sqlx::query("SELECT public.episcience_queue_defer($1, $2, interval '1 hour', 'limit')")
        .bind(pre)
        .bind(t)
        .execute(&w)
        .await
        .unwrap();
    assert_eq!(claim_next(&w).await, None, "the prerequisite is deferred");

    set_job(a, s, "created_at = now() - interval '24 hours 6 minutes'").await;
    let (j, _, t) = claim_next(&w).await.expect("past the age cap");
    assert_eq!(j, s);
    sqlx::query("SELECT public.episcience_queue_retry($1, $2, interval '0', 'x')")
        .bind(s)
        .bind(t)
        .execute(&w)
        .await
        .unwrap();
    set_job(a, s, "created_at = now()").await;
    assert_eq!(claim_next(&w).await, None, "held again");

    set_job(a, pre, "scheduled_at = now()").await;
    let (j, _, t) = claim_next(&w).await.unwrap();
    assert_eq!(j, pre);
    finish(&w, pre, t, "failed", Some("x")).await;
    let (j, _, _) = claim_next(&w).await.expect("released");
    assert_eq!(j, s);
}

// ─── T-J3: who may execute what ─────────────────────────────────────────────

/// T-J3: each definer is executable by exactly its role's login, and the
/// maintenance login holds no table privilege at all. Checked two ways: the
/// catalog (`has_function_privilege` for every definer x login) and real
/// calls (the application login is refused the queue and the sweep, the
/// worker the sweep, the maintenance login the queue and every table).
/// Kills: `GRANT EXECUTE` of a queue definer to `episcience_rw`, of the
/// sweep to `episcience_queue`, `EXECUTE` left to PUBLIC, a table grant to
/// `episcience_maint_ops`.
#[tokio::test]
async fn each_definer_runs_only_for_its_role_and_the_maintenance_login_holds_no_table() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    // (signature, which of app / worker / maint may execute it)
    let expected: [(&str, [bool; 3]); 15] = [
        ("episcience_lock_readable(text,uuid)", [true, true, false]),
        (
            "episcience_lock_widening_inputs(text,uuid[])",
            [true, true, false],
        ),
        (
            "episcience_members_all_public(text,uuid)",
            [true, true, false],
        ),
        (
            "episcience_queue_claim(text,interval)",
            [false, true, false],
        ),
        (
            "episcience_queue_renew(uuid,uuid,interval)",
            [false, true, false],
        ),
        (
            "episcience_queue_finish(uuid,uuid,text,text)",
            [false, true, false],
        ),
        (
            "episcience_queue_retry(uuid,uuid,interval,text)",
            [false, true, false],
        ),
        (
            "episcience_queue_defer(uuid,uuid,interval,text)",
            [false, true, false],
        ),
        ("episcience_queue_hold(uuid,uuid)", [false, true, false]),
        ("episcience_queue_take_failure()", [false, true, false]),
        (
            "episcience_owner_worklist(text,integer)",
            [false, true, false],
        ),
        (
            "episcience_countersign_chain_head(uuid)",
            [true, true, false],
        ),
        ("episcience_maint_sweep_narrowed()", [false, false, true]),
        (
            "episcience_maint_backfill_owners(uuid,boolean)",
            [false, false, true],
        ),
        (
            "episcience_maint_backfill_reverse(jsonb)",
            [false, false, true],
        ),
    ];
    for (f, want) in expected {
        for (i, login) in [APP_LOGIN.0, WORKER_LOGIN.0, MAINT_LOGIN.0]
            .iter()
            .enumerate()
        {
            let can: bool = sqlx::query_scalar("SELECT has_function_privilege($1, $2, 'EXECUTE')")
                .bind(login)
                .bind(format!("public.{f}"))
                .fetch_one(a)
                .await
                .unwrap();
            assert_eq!(can, want[i], "{login} EXECUTE {f}");
        }
    }

    let app = login_pool(&db, APP_LOGIN).await;
    let worker = login_pool(&db, WORKER_LOGIN).await;
    let maint = login_pool(&db, MAINT_LOGIN).await;
    for (pool, sql, who) in [
        (
            &app,
            "SELECT * FROM public.episcience_queue_claim('x', interval '1 minute')",
            "app",
        ),
        (
            &app,
            "SELECT public.episcience_maint_sweep_narrowed()",
            "app",
        ),
        (
            &worker,
            "SELECT public.episcience_maint_sweep_narrowed()",
            "worker",
        ),
        (
            &maint,
            "SELECT * FROM public.episcience_queue_claim('x', interval '1 minute')",
            "maint",
        ),
        (
            &maint,
            "SELECT * FROM public.episcience_owner_worklist('staleness_check', 1)",
            "maint",
        ),
    ] {
        let r = sqlx::query(sql).execute(pool).await;
        let (code, msg) = err(&r);
        assert_eq!(code, "42501", "{who}: {sql}");
        assert!(
            msg.contains("permission denied for function"),
            "{who}: {msg}"
        );
    }
    let n: i32 = sqlx::query_scalar("SELECT public.episcience_maint_sweep_narrowed()")
        .fetch_one(&maint)
        .await
        .expect("the maintenance login runs the sweep");
    assert_eq!(n, 0);

    for table in episcience_db::ledger::EPISCIENCE_TABLES {
        for privilege in ["SELECT", "INSERT", "UPDATE", "DELETE"] {
            let has: bool = sqlx::query_scalar("SELECT has_table_privilege($1, $2, $3)")
                .bind(MAINT_LOGIN.0)
                .bind(format!("public.{table}"))
                .bind(privilege)
                .fetch_one(a)
                .await
                .unwrap();
            assert!(!has, "{} holds {privilege} on {table}", MAINT_LOGIN.0);
        }
        let r = sqlx::query(&format!("SELECT 1 FROM public.{table} LIMIT 1"))
            .execute(&maint)
            .await;
        let (code, msg) = err(&r);
        assert_eq!(code, "42501", "maint reads {table}");
        assert!(msg.contains("permission denied for table"), "{msg}");
    }
}

// ─── The worklist ───────────────────────────────────────────────────────────

/// `episcience_owner_worklist` returns (synthesis, JOB principal) pairs, the
/// principal being the job's and not the synthesis' author:
/// - `stage6_pending`: complete AND public AND an outbox row that is
///   unwritten, not deferred and under the retry cap;
/// - `staleness_check`: complete AND not stale AND not checked in the last
///   15 minutes (public or group alike).
///
/// Kills: the principal read from `syntheses.agent_id`, each filter of
/// either kind dropped (deferred, written, cap, public, complete, stale,
/// window), the limit ignored.
#[tokio::test]
async fn the_worklist_names_each_synthesis_with_its_job_principal() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let author = principal(a, "author").await;
    let acting = principal(a, "acting").await;
    // The acting principal writes the owner group (a principal that cannot
    // is filtered out: see the starvation test below).
    let g = team_group(a, &author, &[(acting.agent, "writer")]).await;
    let mk = |status: &'static str, vis: &'static str| async move {
        let s = admin_synthesis(a, author.agent, status, vis, g, None).await;
        admin_job(a, s, acting.agent, "complete", "0").await;
        s
    };
    let outbox = |s: Uuid, written: bool, deferred: Option<&'static str>, attempts: i32| async move {
        sqlx::query(
            "INSERT INTO synthesis_provo_edges (synthesis_id, predicate, target_kind, target_id, \
                 written_at, deferred_reason, attempt_count) \
             VALUES ($1, 'ATTRIBUTED_TO', 'agent', gen_random_uuid(), \
                     CASE WHEN $2 THEN now() END, $3, $4)",
        )
        .bind(s)
        .bind(written)
        .bind(deferred)
        .bind(attempts)
        .execute(a)
        .await
        .unwrap();
    };
    let pending = mk("complete", "public").await;
    outbox(pending, false, None, 9).await;
    let deferred = mk("complete", "public").await;
    outbox(deferred, false, Some("private"), 0).await;
    let written = mk("complete", "public").await;
    outbox(written, true, None, 0).await;
    let capped = mk("complete", "public").await;
    outbox(capped, false, None, 10).await;
    let grouped = mk("complete", "group").await;
    outbox(grouped, false, None, 0).await;
    let running = mk("running", "public").await;
    outbox(running, false, None, 0).await;
    let recent = mk("complete", "public").await;
    let old = mk("complete", "group").await;
    let stale = mk("complete", "public").await;
    for (s, set) in [
        (recent, "staleness_checked_at = now() - interval '1 minute'"),
        (old, "staleness_checked_at = now() - interval '20 minutes'"),
        (stale, "stale_since = now(), stale_reason = 'belief_drift'"),
        // everything else in this fixture was checked recently, so the
        // staleness list is exactly the three below
        (deferred, "staleness_checked_at = now()"),
        (written, "staleness_checked_at = now()"),
        (capped, "staleness_checked_at = now()"),
    ] {
        sqlx::query(&format!("UPDATE syntheses SET {set} WHERE id = $1"))
            .bind(s)
            .execute(a)
            .await
            .unwrap();
    }

    let worker = login_pool(&db, WORKER_LOGIN).await;
    let list = |kind: &'static str, limit: i32| {
        let worker = worker.clone();
        async move {
            let mut rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
                "SELECT synthesis_id, principal_id FROM public.episcience_owner_worklist($1, $2)",
            )
            .bind(kind)
            .bind(limit)
            .fetch_all(&worker)
            .await
            .unwrap_or_else(|e| panic!("worklist {kind}: {e}"));
            rows.sort();
            rows
        }
    };
    assert_eq!(
        list("stage6_pending", 50).await,
        vec![(pending, acting.agent)],
        "stage6_pending"
    );
    let mut want = vec![
        (pending, acting.agent),
        (grouped, acting.agent),
        (old, acting.agent),
    ];
    want.sort();
    assert_eq!(list("staleness_check", 50).await, want, "staleness_check");
    assert_eq!(list("staleness_check", 2).await.len(), 2, "the limit");
    for (kind, limit) in [("everything", 5), ("staleness_check", 0)] {
        let r = sqlx::query("SELECT * FROM public.episcience_owner_worklist($1, $2)")
            .bind(kind)
            .bind(limit)
            .execute(&worker)
            .await;
        assert_eq!(err(&r).0, "22023", "{kind} / {limit}");
    }
}

/// The worklist only names a synthesis whose job principal can still WRITE
/// its owner group (a live `admin` or `writer` membership): 60 complete public
/// syntheses of team T with a pending outbox row, whose job principals lost
/// that (30 acting as a writer whose membership was revoked, 30 as a
/// reader), all sorting BEFORE one valid synthesis acting as T's admin; with
/// the worker's limit of 50, both kinds still return the valid one, and none
/// of the 60. Kills: the membership filter dropped from either kind (the 60
/// fill the limit and the valid synthesis is never returned: the worker
/// writes nothing for them, so their position never advances), a filter that
/// admits a revoked membership or a reader.
#[tokio::test]
async fn the_worklist_never_starves_behind_principals_that_lost_write_authority() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let admin = principal(a, "admin").await;
    let revoked = principal(a, "revoked").await;
    let reader = principal(a, "reader").await;
    let t = team_group(
        a,
        &admin,
        &[(revoked.agent, "writer"), (reader.agent, "reader")],
    )
    .await;
    sqlx::query(
        "UPDATE group_memberships SET revoked_at = now() WHERE group_id = $1 AND agent_id = $2",
    )
    .bind(t)
    .bind(revoked.agent)
    .execute(a)
    .await
    .unwrap();
    let pending = |s: Uuid| async move {
        sqlx::query(
            "INSERT INTO synthesis_provo_edges (synthesis_id, predicate, target_kind, target_id) \
             VALUES ($1, 'ATTRIBUTED_TO', 'agent', gen_random_uuid())",
        )
        .bind(s)
        .execute(a)
        .await
        .unwrap();
    };
    let mut lost = Vec::new();
    for i in 0..60 {
        let acting = if i % 2 == 0 {
            revoked.agent
        } else {
            reader.agent
        };
        let s = admin_synthesis(a, admin.agent, "complete", "public", t, None).await;
        admin_job(a, s, acting, "complete", "0").await;
        pending(s).await;
        lost.push(s);
    }
    let valid = admin_synthesis(a, admin.agent, "complete", "public", t, None).await;
    admin_job(a, valid, admin.agent, "complete", "0").await;
    pending(valid).await;

    let worker = login_pool(&db, WORKER_LOGIN).await;
    for kind in ["stage6_pending", "staleness_check"] {
        let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT synthesis_id, principal_id FROM public.episcience_owner_worklist($1, 50)",
        )
        .bind(kind)
        .fetch_all(&worker)
        .await
        .unwrap_or_else(|e| panic!("worklist {kind}: {e}"));
        assert_eq!(rows, vec![(valid, admin.agent)], "{kind}");
        assert!(rows.iter().all(|(s, _)| !lost.contains(s)), "{kind}");
    }
}

/// A role of the kernel (`role:<random>`) that confers `member_role` in
/// `group` on its holders; returns its key.
async fn group_role(a: &PgPool, group: Uuid, member_role: &str) -> String {
    let key = format!("role:t{}", Uuid::new_v4().simple());
    sqlx::query(
        "SELECT public.epigraph_define_group_role($1, 'fixture', $2, $3, 'holder_only', 'fixture')",
    )
    .bind(&key)
    .bind(group)
    .bind(member_role)
    .execute(a)
    .await
    .expect("define the group role");
    key
}

/// Assign `role` to `holder` from `from` to `to` (offsets from now; no end
/// when `to` is `None`).
async fn assign(a: &PgPool, role: &str, holder: Uuid, from: &str, to: Option<&str>) -> Uuid {
    sqlx::query_scalar(
        "SELECT public.epigraph_grant_role($1, $2, now() + $3::interval, now() + $4::interval, \
                                           NULL, 'fixture', NULL)",
    )
    .bind(role)
    .bind(holder)
    .bind(from)
    .bind(to)
    .fetch_one(a)
    .await
    .expect("assign the role")
}

/// The worklist decides write authority by the kernel's LIVE memberships, the
/// rule the worker's own session is resolved by. Team T is made by the
/// kernel's verb and each principal below has one due synthesis in it:
/// - T's admin (a membership row) and the holder of a writer role (no row at
///   all) are listed, in both kinds;
/// - the holder of a reader role, of an ended, an expired and a not yet
///   started assignment, and a writer whose row is still stored but who is no
///   longer a registered human, are not.
///
/// Each listed principal, and only those, can write T by `Viewer::resolve`.
/// Ending the listed holder's assignment takes it off the list. Kills: reading
/// `group_memberships` directly (misses the role holder, lists the lapsed
/// row), the principal-bound read (the worker's session has no principal: an
/// empty list), and the role filter dropped (lists the reader).
#[tokio::test]
async fn the_worklist_decides_by_the_kernels_live_memberships() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let mut cast = Vec::new();
    for label in [
        "admin", "writer", "reader", "ended", "expired", "future", "lapsed",
    ] {
        let p = principal(a, label).await;
        assert!(human_operator(a, &p).await, "the pinned kernel registers");
        cast.push(p);
    }
    let [admin, writer, reader, ended, expired, future, lapsed] = cast[..] else {
        unreachable!()
    };
    let t: Uuid = sqlx::query_scalar(
        "SELECT public.epigraph_create_team_group('live worklist team', $1, 'fixture')",
    )
    .bind(admin.agent)
    .fetch_one(a)
    .await
    .expect("create the team");
    sqlx::query("SELECT * FROM public.epigraph_team_group_add_member($1, $2, 'writer', 'fixture')")
        .bind(t)
        .bind(lapsed.agent)
        .execute(a)
        .await
        .expect("add the member");
    let writes = group_role(a, t, "writer").await;
    let reads = group_role(a, t, "reader").await;
    let live = assign(a, &writes, writer.agent, "0", None).await;
    assign(a, &reads, reader.agent, "0", None).await;
    let over = assign(a, &writes, ended.agent, "0", None).await;
    assign(a, &writes, expired.agent, "0", Some("1 second")).await;
    assign(a, &writes, future.agent, "1 hour", None).await;
    let end = |id: Uuid| async move {
        let ended: bool =
            sqlx::query_scalar("SELECT public.epigraph_end_role_assignment($1, 'fixture', NULL)")
                .bind(id)
                .fetch_one(a)
                .await
                .expect("end the assignment");
        assert!(ended);
    };
    end(over).await;
    sqlx::query("UPDATE oauth_clients SET status = 'suspended' WHERE agent_id = $1")
        .bind(lapsed.agent)
        .execute(a)
        .await
        .expect("the lapsed member's human client is no longer active");
    // The kernel refuses a back-dated assignment, so the short one runs out here.
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;

    let rows: Vec<Uuid> = sqlx::query_scalar(
        "SELECT agent_id FROM group_memberships WHERE group_id = $1 AND revoked_at IS NULL",
    )
    .bind(t)
    .fetch_all(a)
    .await
    .unwrap();
    assert!(
        rows.len() == 2 && rows.contains(&admin.agent) && rows.contains(&lapsed.agent),
        "stored rows: the admin and the lapsed member only"
    );

    let mut due = std::collections::HashMap::new();
    for p in &cast {
        let s = admin_synthesis(a, admin.agent, "complete", "public", t, None).await;
        admin_job(a, s, p.agent, "complete", "0").await;
        sqlx::query(
            "INSERT INTO synthesis_provo_edges (synthesis_id, predicate, target_kind, target_id) \
             VALUES ($1, 'ATTRIBUTED_TO', 'agent', gen_random_uuid())",
        )
        .bind(s)
        .execute(a)
        .await
        .unwrap();
        due.insert(p.agent, s);
        let can_write = viewer_of(a, p.agent).await.writable_groups().contains(&t);
        assert_eq!(
            can_write,
            [admin.agent, writer.agent].contains(&p.agent),
            "the kernel's own answer"
        );
    }

    let worker = login_pool(&db, WORKER_LOGIN).await;
    let check = |want: Vec<Uuid>, when: &'static str| {
        let mut want: Vec<(Uuid, Uuid)> = want.iter().map(|p| (due[p], *p)).collect();
        want.sort();
        let worker = worker.clone();
        async move {
            for kind in ["stage6_pending", "staleness_check"] {
                let mut rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
                    "SELECT synthesis_id, principal_id \
                       FROM public.episcience_owner_worklist($1, 50)",
                )
                .bind(kind)
                .fetch_all(&worker)
                .await
                .unwrap_or_else(|e| panic!("worklist {kind}: {e}"));
                rows.sort();
                assert_eq!(rows, want, "{kind}, {when}");
            }
        }
    };
    check(vec![admin.agent, writer.agent], "while the role is held").await;
    end(live).await;
    check(vec![admin.agent], "once the role is over").await;
}

// ─── The countersignature chain head ────────────────────────────────────────

/// One countersignature of `claim`, recorded by `by` into `(vis, owner)`,
/// with `signature` and, when `hashed`, the stored hash of its signature
/// (rows written before 5037, or by an older binary, carry none).
#[allow(clippy::too_many_arguments)]
async fn admin_countersignature(
    a: &PgPool,
    claim: Uuid,
    by: Uuid,
    meaning: &str,
    signature: &[u8],
    hashed: bool,
    vis: &str,
    owner: Uuid,
) {
    sqlx::query(
        "INSERT INTO countersignatures (claim_id, signer_id, signature_meaning, content_hash, \
             signature, countersigned_by, owner_group_id, visibility, created_at, signature_hash) \
         VALUES ($1, $2, $3, decode(repeat('01', 32), 'hex'), $4, $2, $5, $6, clock_timestamp(), \
                 CASE WHEN $7 THEN sha256($4) END)",
    )
    .bind(claim)
    .bind(by)
    .bind(meaning)
    .bind(signature)
    .bind(owner)
    .bind(vis)
    .bind(hashed)
    .execute(a)
    .await
    .unwrap();
}

/// The chain head spans writers and returns the head's stored LINK HASH,
/// never its signature: H2, on the application login, gets the stored hash
/// of the latest countersignature of H1's PUBLIC claim even though H1's
/// attestation is `group` (invisible to H2), and never the signature bytes
/// (with the claim and content known and the signer and meaning
/// enumerable, those would identify who attested and how). A claim with no
/// countersignature yet gives no head; a `group` claim of H1 and a claim that
/// does not exist are refused (42501, never a NULL head). H1 reads its own
/// group claim's head.
///
/// An older head (no stored hash): the raw signature comes back only to a
/// caller that may read that row (H1 for its own attestation, anyone for a
/// public one); H2 asking about H1's hidden older head is refused (55000).
///
/// Kills: the definer made INVOKER (H2 would get no head for the public
/// claim), the claim visibility check removed (H2 would get H1's group-claim
/// head), the raw signature returned for a hashed head, the head-row check
/// removed from the older-head arm (H2 gets H1's signature), a NULL instead
/// of the 55000 refusal.
#[tokio::test]
async fn the_chain_head_spans_writers_and_never_hands_out_a_hidden_signature() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = principal(a, "h1").await;
    let h2 = principal(a, "h2").await;
    let g1 = h1.personal_group;
    let public = public_claim(a, &h1).await;
    let private = support::claim(
        a,
        h1.agent,
        &format!("group claim {}", Uuid::new_v4()),
        0.8,
        TenancyDecl::group(g1),
    )
    .await;
    let bare = public_claim(a, &h1).await;
    let older_hidden = public_claim(a, &h1).await;
    let older_public = public_claim(a, &h1).await;
    for (claim, sig, meaning, hashed, vis) in [
        (public, 0x0a_u8, "witnessed", true, "group"),
        (public, 0x0b, "approved", true, "group"),
        (private, 0x0c, "witnessed", true, "group"),
        (older_hidden, 0x0d, "witnessed", false, "group"),
        (older_public, 0x0e, "witnessed", false, "public"),
    ] {
        admin_countersignature(a, claim, h1.agent, meaning, &[sig; 64], hashed, vis, g1).await;
    }
    // The fixture's stand-in link hash (any value the writer stored).
    let mut sha = std::collections::HashMap::new();
    for b in [0x0b_u8, 0x0c] {
        let h: Vec<u8> = sqlx::query_scalar("SELECT sha256($1)")
            .bind(vec![b; 64])
            .fetch_one(a)
            .await
            .unwrap();
        sha.insert(b, h);
    }
    let sha = |b: u8| sha[&b].clone();
    let app = ScopedPool::connect_with_options(
        &db.login_url(APP_LOGIN),
        SessionGucMode::Session,
        ScopedPoolOptions::default(),
    )
    .await
    .unwrap();
    let head = "SELECT head_hash, head_signature FROM public.episcience_countersign_chain_head($1)";
    type Head = (Option<Vec<u8>>, Option<Vec<u8>>);

    let v2 = viewer_of(a, h2.agent).await;
    let mut tx = app.begin_as(&v2).await.unwrap();
    assert_unprivileged(&mut tx).await;
    let own_view: i64 =
        sqlx::query_scalar("SELECT count(*) FROM countersignatures WHERE claim_id = $1")
            .bind(public)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!(own_view, 0, "H1's group attestations are invisible to H2");
    let h: Head = sqlx::query_as(head)
        .bind(public)
        .fetch_one(&mut *tx)
        .await
        .expect("head of a public claim");
    assert_eq!(
        h,
        (Some(sha(0x0b)), None),
        "the latest link hash, whoever wrote it, and no signature"
    );
    let h: Head = sqlx::query_as(head)
        .bind(older_public)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(h, (None, Some(vec![0x0e; 64])), "an older PUBLIC head");
    let h: Head = sqlx::query_as(head)
        .bind(bare)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(h, (None, None), "no attestation yet");
    drop(tx);
    for (claim, want_code, want_msg) in [
        (private, "42501", "is not visible"),
        (Uuid::new_v4(), "42501", "is not visible"),
        (older_hidden, "55000", "predates chain hashes"),
    ] {
        let mut tx = app.begin_as(&v2).await.unwrap();
        let r = sqlx::query(head).bind(claim).execute(&mut *tx).await;
        let (code, msg) = err(&r);
        assert_eq!(code, want_code, "{claim}: {msg}");
        assert!(msg.contains(want_msg), "{msg}");
    }

    let v1 = viewer_of(a, h1.agent).await;
    let mut tx = app.begin_as(&v1).await.unwrap();
    let h: Head = sqlx::query_as(head)
        .bind(private)
        .fetch_one(&mut *tx)
        .await
        .expect("H1 reads its own group claim's head");
    assert_eq!(h, (Some(sha(0x0c)), None));
    let h: Head = sqlx::query_as(head)
        .bind(older_hidden)
        .fetch_one(&mut *tx)
        .await
        .expect("H1 reads its own older head");
    assert_eq!(h, (None, Some(vec![0x0d; 64])));
}

/// Countersignature uniqueness is per RECORDING principal: H1 records signer
/// S's `witnessed` attestation of a public claim into its own group; H2
/// recording the same signer's `witnessed` attestation of the same claim
/// (one signer key may sign for several principals) succeeds, and learns
/// nothing about H1's hidden row; H2 recording it a second time is refused
/// (23505). Kills: the unique key without the recording principal (H2's first
/// insert fails 23505 on a row it cannot see).
#[tokio::test]
async fn countersignature_uniqueness_is_per_recording_principal() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = principal(a, "h1").await;
    let h2 = principal(a, "h2").await;
    let signer = principal(a, "signer").await;
    let claim = public_claim(a, &h1).await;
    let app = ScopedPool::connect_with_options(
        &db.login_url(APP_LOGIN),
        SessionGucMode::Session,
        ScopedPoolOptions::default(),
    )
    .await
    .unwrap();
    let ok = (String::new(), String::new());
    assert_eq!(record(&app, a, &h1, signer.agent, claim).await, ok, "H1");
    assert_eq!(
        record(&app, a, &h2, signer.agent, claim).await,
        ok,
        "H2 records the same signer's attestation"
    );
    assert_eq!(
        record(&app, a, &h2, signer.agent, claim).await.0,
        "23505",
        "H2 twice"
    );
}

/// `who` records `signer`'s `witnessed` attestation of `claim` into its own
/// personal group, stamped; returns `(SQLSTATE, message)`.
async fn record(
    app: &ScopedPool,
    a: &PgPool,
    who: &Principal,
    signer: Uuid,
    claim: Uuid,
) -> (String, String) {
    let v = viewer_of(a, who.agent).await;
    let mut tx = app.begin_as(&v).await.unwrap();
    assert_unprivileged(&mut tx).await;
    let r = sqlx::query(
        "INSERT INTO countersignatures (claim_id, signer_id, signature_meaning, content_hash, \
             signature, countersigned_by, owner_group_id, visibility, signature_hash) \
         VALUES ($1, $2, 'witnessed', decode(repeat('01', 32), 'hex'), \
                 decode(repeat('02', 64), 'hex'), $3, $4, 'group', decode(repeat('04', 32), 'hex'))",
    )
    .bind(claim)
    .bind(signer)
    .bind(who.agent)
    .bind(who.personal_group)
    .execute(&mut *tx)
    .await;
    if r.is_ok() {
        tx.commit().await.unwrap();
    }
    err(&r)
}

// ─── The narrowing sweep ────────────────────────────────────────────────────

/// T-M1 (database half): after H1's member claim is narrowed out of band,
/// the sweep, run on the maintenance login, narrows the public synthesis
/// citing it AND (to a fixpoint) its public refinement, whose parent is no
/// longer public; each is marked stale `input_narrowed`, gets one staleness
/// event (naming the non-public member for the first, none for the second)
/// and one audit row; the children follow. An unrelated public synthesis is
/// untouched, and a second run changes nothing. Kills: the fixpoint loop
/// removed, the staleness event or the audit row removed, the stale mark
/// removed, a sweep that is not idempotent.
#[tokio::test]
async fn the_sweep_narrows_what_stopped_being_publishable_exactly_once() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = principal(a, "h1").await;
    let g = h1.personal_group;
    let member = public_claim(a, &h1).await;
    let other = public_claim(a, &h1).await;
    let s = admin_synthesis(a, h1.agent, "complete", "public", g, None).await;
    let child = admin_synthesis(a, h1.agent, "complete", "public", g, Some(s)).await;
    let untouched = admin_synthesis(a, h1.agent, "complete", "public", g, None).await;
    for (syn, claim) in [(s, member), (child, other), (untouched, other)] {
        sqlx::query(
            "INSERT INTO synthesis_claim_membership (synthesis_id, claim_id) VALUES ($1, $2)",
        )
        .bind(syn)
        .bind(claim)
        .execute(a)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO synthesis_clusters (id, synthesis_id, cluster_index, title, summary, \
             member_claim_ids, support_count, contradict_count) \
         VALUES (gen_random_uuid(), $1, 0, 't', 's', ARRAY[gen_random_uuid()], 0, 0)",
    )
    .bind(s)
    .execute(a)
    .await
    .unwrap();
    sqlx::query("UPDATE claims SET visibility = 'group' WHERE id = $1")
        .bind(member)
        .execute(a)
        .await
        .expect("narrow the member claim out of band");

    let maint = login_pool(&db, MAINT_LOGIN).await;
    let mut m = maint.acquire().await.unwrap();
    assert_unprivileged(&mut m).await;
    let n: i32 = sqlx::query_scalar("SELECT public.episcience_maint_sweep_narrowed()")
        .fetch_one(&mut *m)
        .await
        .expect("sweep");
    assert_eq!(n, 2, "the synthesis and its public refinement");

    for (syn, want_vis, want_reason) in [
        (s, "group", Some("input_narrowed")),
        (child, "group", Some("input_narrowed")),
        (untouched, "public", None),
    ] {
        let (vis, reason): (String, Option<String>) =
            sqlx::query_as("SELECT visibility::text, stale_reason FROM syntheses WHERE id = $1")
                .bind(syn)
                .fetch_one(a)
                .await
                .unwrap();
        assert_eq!(
            (vis.as_str(), reason.as_deref()),
            (want_vis, want_reason),
            "{syn}"
        );
    }
    let cluster_vis: String = sqlx::query_scalar(
        "SELECT visibility::text FROM synthesis_clusters WHERE synthesis_id = $1",
    )
    .bind(s)
    .fetch_one(a)
    .await
    .unwrap();
    assert_eq!(cluster_vis, "group", "the children follow");
    let events: Vec<(Uuid, Vec<Uuid>)> = sqlx::query_as(
        "SELECT synthesis_id, affected_claim_ids FROM synthesis_staleness_events \
          WHERE trigger = 'input_narrowed' ORDER BY synthesis_id",
    )
    .fetch_all(a)
    .await
    .unwrap();
    let mut want = vec![(s, vec![member]), (child, vec![])];
    want.sort();
    assert_eq!(events, want, "one staleness event each");
    let audits = || async {
        let rows = sqlx::query(
            "SELECT details->>'synthesis_id' AS s, agent_id FROM security_events \
              WHERE event_type = 'episcience.maint.sweep_narrowed' ORDER BY 1",
        )
        .fetch_all(a)
        .await
        .unwrap();
        rows.iter()
            .map(|r| {
                (
                    r.get::<String, _>("s"),
                    r.get::<Option<Uuid>, _>("agent_id"),
                )
            })
            .collect::<Vec<_>>()
    };
    let mut want = vec![(s.to_string(), None), (child.to_string(), None)];
    want.sort();
    assert_eq!(audits().await, want, "one audit row each, no agent");

    let again: i32 = sqlx::query_scalar("SELECT public.episcience_maint_sweep_narrowed()")
        .fetch_one(&mut *m)
        .await
        .unwrap();
    assert_eq!(again, 0, "idempotent");
    assert_eq!(audits().await.len(), 2, "no new audit rows");
    let n_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM synthesis_staleness_events WHERE trigger = 'input_narrowed'",
    )
    .fetch_one(a)
    .await
    .unwrap();
    assert_eq!(n_events, 2, "no new staleness events");
}

/// The sweep's staleness event names only the non-public member claims the
/// synthesis' OWNER GROUP owns: H1's public synthesis cites H1's claim and
/// X's claim; both are narrowed out of band, H1's to H1's group and X's to
/// X's group. After the sweep, the event (read by H1, stamped, on the
/// application login) names H1's claim and not X's, whose membership row row
/// security already hides from H1. Kills: the owner-group filter removed
/// from the event's claim list (X's id comes back to H1).
#[tokio::test]
async fn the_sweep_event_never_names_a_claim_hidden_from_the_synthesis_readers() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = principal(a, "h1").await;
    let x = principal(a, "x").await;
    let g = h1.personal_group;
    let own = public_claim(a, &h1).await;
    let foreign = public_claim(a, &x).await;
    let s = admin_synthesis(a, h1.agent, "complete", "public", g, None).await;
    for claim in [own, foreign] {
        sqlx::query(
            "INSERT INTO synthesis_claim_membership (synthesis_id, claim_id) VALUES ($1, $2)",
        )
        .bind(s)
        .bind(claim)
        .execute(a)
        .await
        .unwrap();
        sqlx::query("UPDATE claims SET visibility = 'group' WHERE id = $1")
            .bind(claim)
            .execute(a)
            .await
            .unwrap();
    }
    assert_eq!(
        support::claim_pair(a, foreign).await,
        ("group".to_string(), x.personal_group)
    );
    let maint = login_pool(&db, MAINT_LOGIN).await;
    let n: i32 = sqlx::query_scalar("SELECT public.episcience_maint_sweep_narrowed()")
        .fetch_one(&maint)
        .await
        .expect("sweep");
    assert_eq!(n, 1);

    let app = ScopedPool::connect_with_options(
        &db.login_url(APP_LOGIN),
        SessionGucMode::Session,
        ScopedPoolOptions::default(),
    )
    .await
    .unwrap();
    let v1 = viewer_of(a, h1.agent).await;
    let mut tx = app.begin_as(&v1).await.unwrap();
    assert_unprivileged(&mut tx).await;
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT unnest(affected_claim_ids) FROM synthesis_staleness_events \
          WHERE synthesis_id = $1 AND trigger = 'input_narrowed'",
    )
    .bind(s)
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    assert_eq!(ids, vec![own], "only the claim H1's group owns");
}
