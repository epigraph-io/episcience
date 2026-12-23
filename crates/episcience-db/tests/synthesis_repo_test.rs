//! `SynthesisRepository`: the group-owned read and write predicates (E1d) and
//! the worker's row-count-checked writes.
//!
//! Reads splice the kernel viewer (`public` OR owned by one of the viewer's
//! groups); edits need the owner group in the viewer's WRITABLE set (admin or
//! writer). Authorship is never consulted.
mod support;
use episcience_core::synthesis::{SynthesisStatus, Visibility};
use episcience_db::errors::DbError;
use episcience_db::repos::synthesis::RowLiveness;
use episcience_db::SynthesisRepository;
use support::{pending_synthesis, principal, team_group, viewer_of, TestDb};
use uuid::Uuid;

#[tokio::test]
async fn create_then_get_round_trip_records_the_declared_pair() {
    let db = TestDb::fresh().await;
    let pool = db.admin.clone();
    let h1 = principal(&pool, "h1").await;
    let id = pending_synthesis(&pool, &h1, Visibility::Group).await;
    let s = SynthesisRepository::get_by_id(&pool, id).await.unwrap();
    assert_eq!(s.id, id);
    assert!(matches!(s.status, SynthesisStatus::Pending));
    assert_eq!(s.agent_id, h1.agent);
    assert_eq!(s.visibility, Visibility::Group);
    assert_eq!(s.owner_group_id, Some(h1.personal_group));
    let raw: String = sqlx::query_scalar("SELECT visibility FROM syntheses WHERE id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(raw, "group", "writes emit the kernel vocabulary");
}

#[tokio::test]
async fn get_by_id_not_found() {
    let db = TestDb::fresh().await;
    let result = SynthesisRepository::get_by_id(&db.admin, Uuid::now_v7()).await;
    assert!(matches!(result.unwrap_err(), DbError::NotFound { .. }));
}

/// A group synthesis is readable by the members of its owner group only; a
/// public one by everyone. Kills: the splice dropped (a stranger reads),
/// the public arm dropped, or an authorship arm reintroduced (a stranger who
/// "authored" nothing is still blocked; covered by the team test below).
#[tokio::test]
async fn readable_by_is_group_membership_or_public() {
    let db = TestDb::fresh().await;
    let pool = db.admin.clone();
    let h1 = principal(&pool, "h1").await;
    let h2 = principal(&pool, "h2").await;
    let private = pending_synthesis(&pool, &h1, Visibility::Group).await;
    let public = pending_synthesis(&pool, &h1, Visibility::Public).await;
    let v1 = viewer_of(&pool, h1.agent).await;
    let v2 = viewer_of(&pool, h2.agent).await;

    assert!(SynthesisRepository::readable_by(&pool, private, &v1)
        .await
        .unwrap());
    assert!(!SynthesisRepository::readable_by(&pool, private, &v2)
        .await
        .unwrap());
    assert!(SynthesisRepository::readable_by(&pool, public, &v2)
        .await
        .unwrap());
    assert!(matches!(
        SynthesisRepository::get_readable(&pool, private, &v2).await,
        Err(DbError::NotFound { .. })
    ));
    let listed: Vec<Uuid> = SynthesisRepository::list_readable_by(&pool, &v2, 100, 0, false, None)
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.id)
        .collect();
    assert!(listed.contains(&public) && !listed.contains(&private));
}

/// T-U1 at the repository level (the seamless UX): H2, a WRITER in team T,
/// reads and edits the `group(T)` synthesis H1 created; R, a READER in T,
/// reads it but every edit matches no row; H2 never sees H1's personal
/// synthesis. Kills: the write predicate using the read set (R could edit),
/// an author-equality check (H2 could not edit), or the writable splice
/// dropped.
#[tokio::test]
async fn a_team_writer_edits_and_a_team_reader_only_reads() {
    let db = TestDb::fresh().await;
    let pool = db.admin.clone();
    let h1 = principal(&pool, "h1").await;
    let h2 = principal(&pool, "h2").await;
    let r = principal(&pool, "reader").await;
    let t = team_group(&pool, &h1, &[(h2.agent, "writer"), (r.agent, "reader")]).await;
    let id = Uuid::now_v7();
    SynthesisRepository::create_pending(
        &pool,
        id,
        "team synthesis",
        h1.agent,
        None,
        &[],
        "anthropic",
        "claude-3-7",
        episcience_core::Ownership::group(t),
    )
    .await
    .unwrap();
    let personal = pending_synthesis(&pool, &h1, Visibility::Group).await;
    let v2 = viewer_of(&pool, h2.agent).await;
    let vr = viewer_of(&pool, r.agent).await;

    assert!(SynthesisRepository::readable_by(&pool, id, &v2)
        .await
        .unwrap());
    assert!(SynthesisRepository::readable_by(&pool, id, &vr)
        .await
        .unwrap());
    assert!(!SynthesisRepository::readable_by(&pool, personal, &v2)
        .await
        .unwrap());

    assert!(SynthesisRepository::writable_by(&pool, id, &v2)
        .await
        .unwrap());
    assert!(!SynthesisRepository::writable_by(&pool, id, &vr)
        .await
        .unwrap());

    // The reader's edit matches nothing and changes nothing.
    assert!(matches!(
        SynthesisRepository::update_status_as(&pool, id, SynthesisStatus::Deleted, &vr).await,
        Err(DbError::NotFound { .. })
    ));
    assert!(matches!(
        SynthesisRepository::set_visibility_as(
            &mut pool.acquire().await.unwrap(),
            id,
            Visibility::Public,
            &vr
        )
        .await,
        Err(DbError::NotFound { .. })
    ));
    let s = SynthesisRepository::get_by_id(&pool, id).await.unwrap();
    assert!(matches!(s.status, SynthesisStatus::Pending));
    assert_eq!(s.visibility, Visibility::Group);

    // The writer's edit lands.
    SynthesisRepository::update_status_as(&pool, id, SynthesisStatus::Deleted, &v2)
        .await
        .expect("a team writer edits the team synthesis");
    let s = SynthesisRepository::get_by_id(&pool, id).await.unwrap();
    assert!(matches!(s.status, SynthesisStatus::Deleted));
}

/// Widening releases the synthesis' deferred outbox rows in the same
/// transaction; narrowing does not touch them. Kills: the clear dropped, or
/// run on a narrowing.
#[tokio::test]
async fn widening_releases_deferred_outbox_rows() {
    let db = TestDb::fresh().await;
    let pool = db.admin.clone();
    let h1 = principal(&pool, "h1").await;
    let id = pending_synthesis(&pool, &h1, Visibility::Group).await;
    sqlx::query(
        "INSERT INTO synthesis_provo_edges (synthesis_id, predicate, target_kind, target_id, deferred_reason) \
         VALUES ($1, 'ATTRIBUTED_TO', 'agent', $2, 'private')",
    )
    .bind(id)
    .bind(h1.agent)
    .execute(&pool)
    .await
    .unwrap();
    let v1 = viewer_of(&pool, h1.agent).await;
    let deferred = |pool: sqlx::PgPool| async move {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM synthesis_provo_edges WHERE synthesis_id = $1 AND deferred_reason IS NOT NULL",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    SynthesisRepository::set_visibility_as(
        &mut pool.acquire().await.unwrap(),
        id,
        Visibility::Group,
        &v1,
    )
    .await
    .unwrap();
    assert_eq!(deferred(pool.clone()).await, 1);
    SynthesisRepository::set_visibility_as(
        &mut pool.acquire().await.unwrap(),
        id,
        Visibility::Public,
        &v1,
    )
    .await
    .unwrap();
    assert_eq!(deferred(pool.clone()).await, 0);
}

/// The worker's writes report a write that matched nothing (B-M1). Kills:
/// dropping the rows-affected check (the call would return Ok on a missing
/// row).
#[tokio::test]
async fn worker_writes_refuse_a_missing_row() {
    let db = TestDb::fresh().await;
    let pool = db.admin.clone();
    let missing = Uuid::now_v7();
    assert!(matches!(
        SynthesisRepository::update_status(&pool, missing, SynthesisStatus::Running).await,
        Err(DbError::NotFound { .. })
    ));
    assert!(matches!(
        SynthesisRepository::save_narrative(&pool, missing, "n", &[0u8; 32]).await,
        Err(DbError::NotFound { .. })
    ));
}

#[tokio::test]
async fn save_narrative_marks_complete() {
    let db = TestDb::fresh().await;
    let pool = db.admin.clone();
    let h1 = principal(&pool, "h1").await;
    let id = pending_synthesis(&pool, &h1, Visibility::Group).await;
    let hash = [7u8; 32];
    SynthesisRepository::save_narrative(&pool, id, "# Title\nbody", &hash)
        .await
        .unwrap();
    let s = SynthesisRepository::get_by_id(&pool, id).await.unwrap();
    assert!(matches!(s.status, SynthesisStatus::Complete));
    assert_eq!(s.narrative.as_deref(), Some("# Title\nbody"));
    assert!(s.completed_at.is_some());
}

#[tokio::test]
async fn mark_failed_sets_status_and_never_clobbers_a_terminal_state() {
    let db = TestDb::fresh().await;
    let pool = db.admin.clone();
    let h1 = principal(&pool, "h1").await;
    let id = pending_synthesis(&pool, &h1, Visibility::Group).await;
    assert!(SynthesisRepository::mark_failed(&pool, id, "timeout")
        .await
        .unwrap());
    // Already failed: the first reason stays, and there is nothing to announce.
    assert!(!SynthesisRepository::mark_failed(&pool, id, "again")
        .await
        .unwrap());
    let s = SynthesisRepository::get_by_id(&pool, id).await.unwrap();
    assert!(matches!(s.status, SynthesisStatus::Failed));
    assert_eq!(s.failure_reason.as_deref(), Some("timeout"));
    assert!(s.completed_at.is_none());

    let complete_id = pending_synthesis(&pool, &h1, Visibility::Group).await;
    SynthesisRepository::save_narrative(&pool, complete_id, "done", &[0u8; 32])
        .await
        .unwrap();
    assert!(
        !SynthesisRepository::mark_failed(&pool, complete_id, "should be ignored")
            .await
            .unwrap()
    );
    let still = SynthesisRepository::get_by_id(&pool, complete_id)
        .await
        .unwrap();
    assert!(matches!(still.status, SynthesisStatus::Complete));
    assert!(still.failure_reason.is_none());

    // A rejected row is terminal too: a late failure of a duplicate delivery
    // must not turn it `failed`, which the retry would then restart.
    let rejected_id = pending_synthesis(&pool, &h1, Visibility::Group).await;
    SynthesisRepository::update_status(&pool, rejected_id, SynthesisStatus::Rejected)
        .await
        .unwrap();
    SynthesisRepository::mark_failed(&pool, rejected_id, "should be ignored")
        .await
        .unwrap();
    let still = SynthesisRepository::get_by_id(&pool, rejected_id)
        .await
        .unwrap();
    assert!(matches!(still.status, SynthesisStatus::Rejected));
    assert!(still.failure_reason.is_none());
}

#[tokio::test]
async fn mark_stale_sets_stale_since() {
    let db = TestDb::fresh().await;
    let pool = db.admin.clone();
    let h1 = principal(&pool, "h1").await;
    let id = pending_synthesis(&pool, &h1, Visibility::Group).await;
    SynthesisRepository::mark_stale(&pool, id, "belief_drift")
        .await
        .unwrap();
    let s = SynthesisRepository::get_by_id(&pool, id).await.unwrap();
    assert!(s.stale_since.is_some());
    assert_eq!(s.stale_reason.as_deref(), Some("belief_drift"));
}

/// Every skill the registry resolves (`skills::registered_names`) is a value
/// the `syntheses_skill_name_known` CHECK accepts: `create_pending_tx` with
/// that name persists a row carrying it. A name nothing registers is refused
/// by that same CHECK (SQLSTATE 23514), so the constraint is still there and
/// still closed. Kills: a skill registered without its CHECK migration (every
/// job for it would fail at enqueue with a 500, the gap `wiki_article` shipped
/// with before 5041), and a migration that drops the CHECK instead of widening
/// it (the negative control would persist).
#[tokio::test]
async fn every_registered_skill_name_is_accepted_and_others_are_refused() {
    let db = TestDb::fresh().await;
    let pool = db.admin.clone();
    let h1 = principal(&pool, "skills").await;
    let insert = |name: &'static str| {
        let pool = pool.clone();
        async move {
            let id = Uuid::now_v7();
            let r = SynthesisRepository::create_pending_tx(
                &pool,
                id,
                "skill name round trip",
                h1.agent,
                None,
                &[],
                "anthropic",
                "claude-3-7",
                episcience_core::Ownership::group(h1.personal_group),
                name,
                None,
            )
            .await;
            (id, r)
        }
    };

    let names: Vec<&'static str> = episcience_core::synthesis::skills::registered_names().collect();
    assert!(names.contains(&episcience_core::wiki::WIKI_SKILL_NAME));
    for name in names {
        let (id, r) = insert(name).await;
        r.unwrap_or_else(|e| panic!("skill {name:?} refused by the database: {e}"));
        let stored: String = sqlx::query_scalar("SELECT skill_name FROM syntheses WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, name);
    }

    let (id, r) = insert("not_a_registered_skill").await;
    match r {
        Err(DbError::Sqlx(sqlx::Error::Database(e))) => {
            assert_eq!(e.code().as_deref(), Some("23514"), "{e}");
            assert_eq!(e.constraint(), Some("syntheses_skill_name_known"), "{e}");
        }
        other => panic!("an unregistered skill name must hit the CHECK, got {other:?}"),
    }
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM syntheses WHERE id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

/// 5042: `set_wiki_seed_tx` records a wiki page key (`WikiKey::as_slug`, with
/// and without a split part) and its seed theme on the row. The
/// `syntheses_wiki_key_shape` CHECK refuses anything that is not a canonical
/// slug, `syntheses_wiki_pair` refuses a key without a seed theme and a seed
/// theme without a key (SQLSTATE 23514 on the named constraint, row
/// unchanged), and an unknown synthesis is `NotFound`. Kills: a migration
/// without either CHECK (the garbage would persist, and Task 5's registry
/// would serve a page no slug route can name), a CHECK that refuses the
/// split-part slug, and a repository write that silently matches no row.
#[tokio::test]
async fn set_wiki_seed_records_a_page_key_and_the_checks_pin_its_shape() {
    let db = TestDb::fresh().await;
    let pool = db.admin.clone();
    let h1 = principal(&pool, "wiki").await;
    let theme = Uuid::new_v4(); // provenance only: no FK (themes are re-projected)
    let run = Uuid::now_v7();
    let key = |split_part| {
        episcience_core::wiki::WikiKey {
            run_id: run,
            cluster_id: 197,
            split_part,
        }
        .as_slug()
    };
    let wiki_cols = |id: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_as::<_, (Option<Uuid>, Option<String>)>(
                "SELECT seed_theme_id, wiki_key FROM syntheses WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };

    for k in [key(None), key(Some(1))] {
        let id = pending_synthesis(&pool, &h1, Visibility::Group).await;
        assert_eq!(wiki_cols(id).await, (None, None), "a plain synthesis");
        SynthesisRepository::set_wiki_seed_tx(&pool, id, theme, &k)
            .await
            .unwrap_or_else(|e| panic!("{k}: {e}"));
        assert_eq!(wiki_cols(id).await, (Some(theme), Some(k)));
    }

    let id = pending_synthesis(&pool, &h1, Visibility::Group).await;
    let check_of = |r: Result<(), DbError>| match r {
        Err(DbError::Sqlx(sqlx::Error::Database(e))) => {
            assert_eq!(e.code().as_deref(), Some("23514"), "{e}");
            e.constraint().map(str::to_string)
        }
        other => panic!("expected a CHECK violation, got {other:?}"),
    };
    let simple = run.simple().to_string();
    for bad in [
        String::new(),
        "Origami folding".to_string(),
        format!("r{}-c197", run.hyphenated()),
        format!("r{}-c197", simple.to_uppercase()),
        format!("r{}-c197", &simple[..31]),
        format!("r{simple}-c"),
        format!("r{simple}-c197-s"),
        format!("r{simple}-c197-s1-x"),
        format!("x{simple}-c197"),
    ] {
        let c = check_of(SynthesisRepository::set_wiki_seed_tx(&pool, id, theme, &bad).await);
        assert_eq!(c.as_deref(), Some("syntheses_wiki_key_shape"), "{bad:?}");
    }
    for (sql, what) in [
        (
            "UPDATE syntheses SET wiki_key = $2 WHERE id = $1",
            "a key without a seed theme",
        ),
        (
            "UPDATE syntheses SET seed_theme_id = $3 WHERE id = $1",
            "a seed theme without a key",
        ),
    ] {
        let r = sqlx::query(sql)
            .bind(id)
            .bind(key(None))
            .bind(theme)
            .execute(&pool)
            .await
            .map(|_| ())
            .map_err(DbError::from);
        assert_eq!(
            check_of(r).as_deref(),
            Some("syntheses_wiki_pair"),
            "{what}"
        );
    }
    assert_eq!(
        wiki_cols(id).await,
        (None, None),
        "every refusal left the row"
    );

    let missing = SynthesisRepository::set_wiki_seed_tx(&pool, Uuid::now_v7(), theme, &key(None))
        .await
        .unwrap_err();
    assert!(matches!(missing, DbError::NotFound { .. }), "{missing:?}");
}

/// One row per worker-visible status of `h1`'s: running, complete, deleted
/// (the owner's soft delete, the route's write), failed and rejected (the
/// verifier's terminal outcome), plus an absent id.
struct StatusRows {
    running: Uuid,
    complete: Uuid,
    deleted: Uuid,
    failed: Uuid,
    rejected: Uuid,
    absent: Uuid,
}

async fn status_rows(pool: &sqlx::PgPool, h1: &support::Principal) -> StatusRows {
    let mk = || pending_synthesis(pool, h1, Visibility::Group);
    let (running, complete, deleted, failed, rejected) =
        (mk().await, mk().await, mk().await, mk().await, mk().await);
    SynthesisRepository::update_status(pool, running, SynthesisStatus::Running)
        .await
        .unwrap();
    SynthesisRepository::save_narrative(pool, complete, "done", &[3u8; 32])
        .await
        .unwrap();
    let v1 = viewer_of(pool, h1.agent).await;
    SynthesisRepository::update_status_as(pool, deleted, SynthesisStatus::Deleted, &v1)
        .await
        .unwrap();
    SynthesisRepository::mark_failed(pool, failed, "boom")
        .await
        .unwrap();
    SynthesisRepository::update_status(pool, rejected, SynthesisStatus::Rejected)
        .await
        .unwrap();
    StatusRows {
        running,
        complete,
        deleted,
        failed,
        rejected,
        absent: Uuid::now_v7(),
    }
}

/// `(status, narrative, completed_at, llm_provider, llm_model, llm_call_count)`.
type RowState = (
    String,
    Option<String>,
    Option<chrono::DateTime<chrono::Utc>>,
    String,
    String,
    i32,
);

async fn row_state(pool: &sqlx::PgPool, id: Uuid) -> RowState {
    sqlx::query_as(
        "SELECT status, narrative, completed_at, llm_provider, llm_model, llm_call_count \
           FROM syntheses WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// `record_llm_usage` writes a live row only, and says whether it did: true
/// on a running row (its columns now name the attempt), false on a
/// complete, deleted or rejected row (every part of the guard; the row is
/// left exactly as it was) and on an absent id. Kills: the guard narrowed to
/// `status <> 'deleted'` (the complete row is overwritten), missing
/// `rejected`, dropped (all three), or the bool hard-wired.
#[tokio::test]
async fn record_llm_usage_writes_only_a_live_row() {
    let db = TestDb::fresh().await;
    let pool = db.admin.clone();
    let h1 = principal(&pool, "h1").await;
    let rows = status_rows(&pool, &h1).await;

    assert!(
        SynthesisRepository::record_llm_usage(&pool, rows.running, "p", "m")
            .await
            .unwrap()
    );
    let (status, _, _, provider, model, _) = row_state(&pool, rows.running).await;
    assert_eq!(
        (status.as_str(), provider.as_str(), model.as_str()),
        ("running", "p", "m")
    );

    for (what, id) in [
        ("complete", rows.complete),
        ("deleted", rows.deleted),
        ("rejected", rows.rejected),
    ] {
        let before = row_state(&pool, id).await;
        assert!(
            !SynthesisRepository::record_llm_usage(&pool, id, "p", "m")
                .await
                .unwrap(),
            "{what}: nothing recorded"
        );
        assert_eq!(row_state(&pool, id).await, before, "{what}: row untouched");
    }
    assert!(
        !SynthesisRepository::record_llm_usage(&pool, rows.absent, "p", "m")
            .await
            .unwrap(),
        "absent: false, not an error (the worker's 0-row stop)"
    );
}

/// Each charge adds one call to a live row up to the ceiling, also when many
/// run at once; a refund takes one back, never below 0; a row that is not live
/// is left as it was. Kills: a count read before it is written, a ceiling off
/// by one or missing, and a missing status guard.
#[tokio::test]
async fn a_model_call_is_charged_to_a_live_row_up_to_the_ceiling() {
    use episcience_db::repos::synthesis::CallCharge;
    let db = TestDb::fresh().await;
    let pool = db.admin.clone();
    let h1 = principal(&pool, "h1").await;
    let rows = status_rows(&pool, &h1).await;
    let charge = |id| {
        let pool = pool.clone();
        async move {
            let mut conn = pool.acquire().await.unwrap();
            SynthesisRepository::charge_llm_call(&mut conn, id, 5)
                .await
                .unwrap()
        }
    };
    let mut all = tokio::task::JoinSet::new();
    for _ in 0..8 {
        all.spawn(charge(rows.running));
    }
    let got = all.join_all().await;
    let charged = got.iter().filter(|c| **c == CallCharge::Charged).count();
    let refused = got.iter().filter(|c| **c == CallCharge::AtCeiling).count();
    assert_eq!((charged, refused), (5, 3));
    assert_eq!(row_state(&pool, rows.running).await.5, 5);
    for left in [Some(4), Some(3), Some(2), Some(1), Some(0), None] {
        let refunded = SynthesisRepository::refund_llm_call(&pool, rows.running)
            .await
            .unwrap();
        assert_eq!(refunded, left.is_some());
        assert_eq!(row_state(&pool, rows.running).await.5, left.unwrap_or(0));
    }
    for id in [rows.complete, rows.deleted, rows.rejected] {
        let before = row_state(&pool, id).await;
        let got = charge(id).await;
        assert!(matches!(got, CallCharge::NotLive(_)), "{got:?}");
        assert_eq!(row_state(&pool, id).await, before);
    }
}

/// `mark_running` moves a pending or failed row (a retry) to `running`, and
/// leaves a complete, deleted or rejected row exactly as it was, saying
/// which; an absent id is `NotFound`. Kills: an unconditional transition
/// (the deleted row restarted, the complete one hitting the completion
/// CHECK), the guard narrowed to `deleted` only (the complete row moved) or
/// missing `rejected` (a redelivered job reruns a rejected synthesis and
/// can refine it twice), one terminal status reported as another.
#[tokio::test]
async fn mark_running_starts_only_a_live_row() {
    let db = TestDb::fresh().await;
    let pool = db.admin.clone();
    let h1 = principal(&pool, "h1").await;
    let rows = status_rows(&pool, &h1).await;
    let pending = pending_synthesis(&pool, &h1, Visibility::Group).await;
    let mut conn = pool.acquire().await.unwrap();

    for (what, id) in [("pending", pending), ("failed", rows.failed)] {
        assert_eq!(
            SynthesisRepository::mark_running(&mut conn, id)
                .await
                .unwrap(),
            RowLiveness::Live,
            "{what}"
        );
        assert_eq!(row_state(&pool, id).await.0, "running", "{what}");
    }
    for (want, id) in [
        (RowLiveness::Complete, rows.complete),
        (RowLiveness::Deleted, rows.deleted),
        (RowLiveness::Rejected, rows.rejected),
    ] {
        let before = row_state(&pool, id).await;
        assert_eq!(
            SynthesisRepository::mark_running(&mut conn, id)
                .await
                .unwrap(),
            want
        );
        assert_eq!(
            row_state(&pool, id).await,
            before,
            "{want:?}: row untouched"
        );
    }
    assert!(matches!(
        SynthesisRepository::mark_running(&mut conn, rows.absent).await,
        Err(DbError::NotFound { .. })
    ));
}

/// `lock_live` reports a running row live and a complete, deleted or
/// rejected one as such (`NotFound` for an absent id), and HOLDS the row: while the locking
/// transaction is open, the soft delete's UPDATE waits (here: times out);
/// once it ends, the delete lands. Kills: the lock dropped (the delete would
/// land under the stage, between its check and its writes), the status
/// mapping inverted or collapsed.
#[tokio::test]
async fn lock_live_reports_the_row_state_and_holds_the_row() {
    let db = TestDb::fresh().await;
    let pool = db.admin.clone();
    let h1 = principal(&pool, "h1").await;
    let rows = status_rows(&pool, &h1).await;
    let mut conn = pool.acquire().await.unwrap();
    for (want, id) in [
        (RowLiveness::Live, rows.running),
        (RowLiveness::Complete, rows.complete),
        (RowLiveness::Deleted, rows.deleted),
        (RowLiveness::Rejected, rows.rejected),
    ] {
        assert_eq!(
            SynthesisRepository::lock_live(&mut conn, id).await.unwrap(),
            want
        );
    }
    assert!(matches!(
        SynthesisRepository::lock_live(&mut conn, rows.absent).await,
        Err(DbError::NotFound { .. })
    ));
    drop(conn);

    let mut stage = pool.begin().await.unwrap();
    assert_eq!(
        SynthesisRepository::lock_live(&mut stage, rows.running)
            .await
            .unwrap(),
        RowLiveness::Live
    );
    let v1 = viewer_of(&pool, h1.agent).await;
    let mut user = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL lock_timeout = '300ms'")
        .execute(&mut *user)
        .await
        .unwrap();
    let blocked = SynthesisRepository::update_status_as(
        &mut *user,
        rows.running,
        SynthesisStatus::Deleted,
        &v1,
    )
    .await;
    let code = match blocked {
        Err(DbError::Sqlx(sqlx::Error::Database(e))) => e.code().map(|c| c.to_string()),
        other => panic!("the delete must wait on the locked row, got {other:?}"),
    };
    assert_eq!(code.as_deref(), Some("55P03"), "lock_not_available");
    drop(user);
    stage.rollback().await.unwrap();
    SynthesisRepository::update_status_as(&pool, rows.running, SynthesisStatus::Deleted, &v1)
        .await
        .expect("the delete lands once the stage ends");
}

/// `save_narrative` never completes a row the user deleted, nor re-completes
/// a complete one, nor completes one the verifier rejected: each is
/// `NotFound` and the row is left as it was. Kills: the guard dropped (the
/// deleted row would be brought back as `complete`) or narrowed to some of
/// the three statuses.
#[tokio::test]
async fn save_narrative_never_completes_a_deleted_or_complete_row() {
    let db = TestDb::fresh().await;
    let pool = db.admin.clone();
    let h1 = principal(&pool, "h1").await;
    let rows = status_rows(&pool, &h1).await;
    for (what, id) in [
        ("deleted", rows.deleted),
        ("complete", rows.complete),
        ("rejected", rows.rejected),
    ] {
        let before = row_state(&pool, id).await;
        assert!(
            matches!(
                SynthesisRepository::save_narrative(&pool, id, "late", &[9u8; 32]).await,
                Err(DbError::NotFound { .. })
            ),
            "{what}"
        );
        assert_eq!(row_state(&pool, id).await, before, "{what}: row untouched");
    }
}
