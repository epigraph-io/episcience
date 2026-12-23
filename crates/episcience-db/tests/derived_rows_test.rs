//! Migration 5050: a derived row ends with its parent's ownership pair when the
//! two change at the same time, the maintenance sweep narrows a derived row
//! left public under a group parent, and `verify` names every derived row whose
//! pair is not its parent's.
//!
//! The concurrent cases run two transactions on the APPLICATION login, in both
//! orders, and state the outcome of each.
mod support;

use epigraph_core::TenancyDecl;
use episcience_core::Visibility;
use episcience_db::ledger;
use episcience_db::tenancy::EpiscienceDb;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use std::future::Future;
use std::time::Duration;
use support::{
    claim, pending_synthesis, principal, viewer_of, Principal, TestDb, APP_LOGIN, MAINT_LOGIN,
};
use uuid::Uuid;

struct World {
    db: TestDb,
    app: EpiscienceDb,
    who: Principal,
}

async fn world() -> World {
    let db = TestDb::fresh().await;
    let who = principal(&db.admin, "derived").await;
    let app = support::app_db_for(&db.admin).await;
    World { db, app, who }
}

async fn sample(a: &PgPool, who: &Principal, vis: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO samples (name, sample_type, prepared_by, content_hash, owner_group_id, visibility) \
         VALUES ('s', 'chemical', $1, decode(repeat('01', 32), 'hex'), $2, $3) RETURNING id",
    )
    .bind(who.agent)
    .bind(who.personal_group)
    .bind(vis)
    .fetch_one(a)
    .await
    .expect("sample")
}

async fn public_claim(a: &PgPool, who: &Principal) -> Uuid {
    claim(
        a,
        who.agent,
        &format!("claim {}", Uuid::new_v4()),
        0.8,
        TenancyDecl::public(who.personal_group),
    )
    .await
}

/// A row that takes its pair from a parent: its table, the parent's table, the
/// column naming the parent, and an INSERT of one such row.
struct Child {
    table: &'static str,
    parent: &'static str,
    column: &'static str,
    insert: String,
}

fn blob_of(sample: Uuid, who: &Principal) -> Child {
    Child {
        table: "blobs",
        parent: "samples",
        column: "sample_id",
        insert: format!(
            "INSERT INTO blobs (filename, mime_type, size_bytes, content_hash, uploader_id, sample_id) \
             VALUES ('f', 'image/png', 1, decode(repeat('04', 32), 'hex'), '{}', '{sample}')",
            who.agent
        ),
    }
}

fn claim_of(sample: Uuid, claim: Uuid) -> Child {
    Child {
        table: "sample_claims",
        parent: "samples",
        column: "sample_id",
        insert: format!(
            "INSERT INTO sample_claims (sample_id, claim_id) VALUES ('{sample}', '{claim}')"
        ),
    }
}

fn cluster_of(synthesis: Uuid) -> Child {
    Child {
        table: "synthesis_clusters",
        parent: "syntheses",
        column: "synthesis_id",
        insert: format!(
            "INSERT INTO synthesis_clusters (id, synthesis_id, cluster_index, title, summary, \
                 member_claim_ids, support_count, contradict_count) \
             VALUES (gen_random_uuid(), '{synthesis}', 0, 't', 's', ARRAY[gen_random_uuid()], 0, 0)"
        ),
    }
}

fn child_sample_of(sample: Uuid, who: &Principal) -> Child {
    Child {
        table: "samples",
        parent: "samples",
        column: "parent_sample_id",
        insert: format!(
            "INSERT INTO samples (name, sample_type, prepared_by, content_hash, parent_sample_id) \
             VALUES ('child', 'chemical', '{}', decode(repeat('02', 32), 'hex'), '{sample}')",
            who.agent
        ),
    }
}

/// The visibility of the one row `c` inserted under `parent`.
async fn child_visibility(a: &PgPool, c: &Child, parent: Uuid) -> String {
    sqlx::query_scalar(&format!(
        "SELECT visibility FROM {} WHERE {} = $1",
        c.table, c.column
    ))
    .bind(parent)
    .fetch_one(a)
    .await
    .expect("one child row")
}

async fn run(w: &World, sql: &str) {
    let v = viewer_of(&w.db.admin, w.who.agent).await;
    let mut tx = w.app.write_as(&v).await.expect("write_as");
    sqlx::query(sql)
        .execute(&mut *tx)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    tx.commit().await.expect("commit");
}

/// Run `first` and hold its transaction open while `second` starts, commit it,
/// then let `second` finish. Whether `second` waited for `first`.
async fn overlap(w: &World, first: &str, second: &str) -> bool {
    let v = viewer_of(&w.db.admin, w.who.agent).await;
    let mut held = w.app.write_as(&v).await.expect("write_as");
    sqlx::query(first)
        .execute(&mut *held)
        .await
        .unwrap_or_else(|e| panic!("{first}: {e}"));
    let other = run(w, second);
    tokio::pin!(other);
    let waited = still_running(&mut other).await;
    held.commit().await.expect("commit");
    if waited {
        other.await;
    }
    waited
}

async fn still_running<F: Future<Output = ()> + Unpin>(f: &mut F) -> bool {
    tokio::time::timeout(Duration::from_secs(2), f)
        .await
        .is_err()
}

/// Every child kind whose insert guard copies the pair and whose parent's
/// change is carried to it.
async fn children(w: &World) -> Vec<(Uuid, Child)> {
    let (a, who) = (&w.db.admin, &w.who);
    let (s1, s2, s3) = (
        sample(a, who, "public").await,
        sample(a, who, "public").await,
        sample(a, who, "public").await,
    );
    let c = public_claim(a, who).await;
    let y = pending_synthesis(a, who, Visibility::Public).await;
    vec![
        (s1, blob_of(s1, who)),
        (s2, claim_of(s2, c)),
        (s3, child_sample_of(s3, who)),
        (y, cluster_of(y)),
    ]
}

fn narrow(c: &Child, parent: Uuid) -> String {
    format!(
        "UPDATE {} SET visibility = 'group' WHERE id = '{parent}'",
        c.parent
    )
}

/// The insert is held open, its parent is narrowed, the insert commits: the
/// narrowing waited and then carried the new pair to the row. Kills: a guard
/// that reads the parent without the lock (the narrowing commits without seeing
/// the row, which stays public). A refinement is left out: it is a root, which
/// the maintenance sweep narrows, not its parent's change.
#[tokio::test]
async fn a_row_whose_insert_is_open_while_its_parent_narrows_ends_group() {
    let w = world().await;
    for (parent, c) in children(&w).await {
        let waited = overlap(&w, &c.insert, &narrow(&c, parent)).await;
        assert_eq!(
            child_visibility(&w.db.admin, &c, parent).await,
            "group",
            "{}",
            c.table
        );
        assert!(waited, "{}: the narrowing waits for the insert", c.table);
    }
}

/// The other order: the narrowing is held open and the insert starts. It waits
/// and copies the pair the parent ends with. Kills: the same unlocked read (the
/// insert copies the pair from before the narrowing). A refinement copies its
/// parent's pair the same way.
#[tokio::test]
async fn a_row_inserted_while_its_parents_narrowing_is_open_ends_group() {
    let w = world().await;
    let mut all = children(&w).await;
    let y = pending_synthesis(&w.db.admin, &w.who, Visibility::Public).await;
    all.push((
        y,
        Child {
            table: "syntheses",
            parent: "syntheses",
            column: "parent_synthesis_id",
            insert: format!(
                "INSERT INTO syntheses (id, query, agent_id, status, subgraph_snapshot, \
                     clustering_method, llm_provider, llm_model, content_hash, parent_synthesis_id) \
                 VALUES (gen_random_uuid(), 'q', '{}', 'pending', '{{}}'::jsonb, 'signed_louvain', \
                         'p', 'm', decode(repeat('00', 32), 'hex'), '{y}')",
                w.who.agent
            ),
        },
    ));
    for (parent, c) in all {
        let waited = overlap(&w, &narrow(&c, parent), &c.insert).await;
        assert_eq!(
            child_visibility(&w.db.admin, &c, parent).await,
            "group",
            "{}",
            c.table
        );
        assert!(waited, "{}: the insert waits for the narrowing", c.table);
    }
}

/// Two inserts under one parent do not wait for each other. Kills: a guard
/// that takes an exclusive lock.
#[tokio::test]
async fn two_uploads_to_one_sample_do_not_wait_for_each_other() {
    let w = world().await;
    let s = sample(&w.db.admin, &w.who, "public").await;
    let c = blob_of(s, &w.who);
    assert!(!overlap(&w, &c.insert, &c.insert).await);
}

/// A principal who can read a public sample but not write it still hangs its
/// own child sample under it. Kills: a guard without the unlocked read (the
/// locking read does not find a parent the session cannot write).
#[tokio::test]
async fn a_child_of_another_groups_public_sample_is_still_accepted() {
    let w = world().await;
    let a = &w.db.admin;
    let owner = principal(a, "derived-owner").await;
    let parent = sample(a, &owner, "public").await;
    run(
        &w,
        &format!(
            "INSERT INTO samples (name, sample_type, prepared_by, content_hash, parent_sample_id, \
                                  owner_group_id, visibility) \
             VALUES ('child', 'chemical', '{}', decode(repeat('02', 32), 'hex'), '{parent}', '{}', 'public')",
            w.who.agent, w.who.personal_group
        ),
    )
    .await;
    let owner_of: Uuid =
        sqlx::query_scalar("SELECT owner_group_id FROM samples WHERE parent_sample_id = $1")
            .bind(parent)
            .fetch_one(a)
            .await
            .unwrap();
    assert_eq!(owner_of, w.who.personal_group);
}

/// The nine derived tables: `(table, parent table, column naming the parent)`.
const DERIVED: [(&str, &str, &str); 9] = [
    ("synthesis_clusters", "syntheses", "synthesis_id"),
    ("synthesis_embeddings", "syntheses", "synthesis_id"),
    ("synthesis_staleness_events", "syntheses", "synthesis_id"),
    ("synthesis_provo_edges", "syntheses", "synthesis_id"),
    ("synthesis_claim_membership", "syntheses", "synthesis_id"),
    ("synthesis_jobs", "syntheses", "id"),
    ("sample_claims", "samples", "sample_id"),
    ("blobs", "samples", "sample_id"),
    ("blob_claims", "blobs", "blob_id"),
];

/// One row in each derived table, under a synthesis, a sample and that
/// sample's blob, all `vis`: `[synthesis, sample, blob]`.
async fn one_row_in_each(w: &World, vis: Visibility) -> [Uuid; 3] {
    let (a, who) = (&w.db.admin, &w.who);
    let y = pending_synthesis(a, who, vis).await;
    let s = sample(a, who, vis.as_str()).await;
    let c = public_claim(a, who).await;
    let agent = who.agent;
    for sql in [
        cluster_of(y).insert,
        format!(
            "INSERT INTO synthesis_embeddings (synthesis_id, embedding, embedding_model, embedding_input) \
             VALUES ('{y}', array_fill(0.1, ARRAY[1536])::vector, 'm', 'narrative_head')"
        ),
        format!(
            "INSERT INTO synthesis_staleness_events (id, synthesis_id, trigger, affected_claim_ids) \
             VALUES (gen_random_uuid(), '{y}', 'belief_drift', ARRAY[]::uuid[])"
        ),
        format!(
            "INSERT INTO synthesis_provo_edges (synthesis_id, predicate, target_kind, target_id) \
             VALUES ('{y}', 'ATTRIBUTED_TO', 'agent', '{agent}')"
        ),
        format!("INSERT INTO synthesis_claim_membership (synthesis_id, claim_id) VALUES ('{y}', '{c}')"),
        format!("INSERT INTO synthesis_jobs (id, payload, principal_id) VALUES ('{y}', '{{}}'::jsonb, '{agent}')"),
        claim_of(s, c).insert,
        blob_of(s, who).insert,
    ] {
        sqlx::query(&sql)
            .execute(a)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let b: Uuid = sqlx::query_scalar("SELECT id FROM blobs WHERE sample_id = $1")
        .bind(s)
        .fetch_one(a)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO blob_claims (blob_id, claim_id, relation, attached_by) \
         VALUES ($1, $2, 'illustrates', $3)",
    )
    .bind(b)
    .bind(c)
    .bind(agent)
    .execute(a)
    .await
    .expect("blob link");
    [y, s, b]
}

/// Set every derived row under `ids` to `vis` on the admin pool, as a write
/// that missed its parent's change leaves it. The links go last: a blob's
/// change is carried to them.
async fn force(a: &PgPool, ids: &[Uuid; 3], vis: &str) {
    for (t, _, col) in DERIVED {
        let r = sqlx::query(&format!(
            "UPDATE {t} SET visibility = $1 WHERE {col} = ANY($2)"
        ))
        .bind(vis)
        .bind(&ids[..])
        .execute(a)
        .await
        .unwrap_or_else(|e| panic!("{t}: {e}"));
        assert_eq!(r.rows_affected(), 1, "{t}");
    }
}

async fn visibilities(a: &PgPool, ids: &[Uuid; 3]) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    for (t, _, col) in DERIVED {
        let v: String =
            sqlx::query_scalar(&format!("SELECT visibility FROM {t} WHERE {col} = ANY($1)"))
                .bind(&ids[..])
                .fetch_one(a)
                .await
                .unwrap();
        out.push((t, v));
    }
    out
}

async fn verify(db: &TestDb) -> Result<(), String> {
    let mut conn = ledger::connect_with(db.admin_options()).await.unwrap();
    ledger::verify(&mut conn).await.map_err(|e| e.to_string())
}

/// The sweep, on the maintenance login.
async fn sweep(db: &TestDb) -> i32 {
    let maint = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(db.login_options(MAINT_LOGIN))
        .await
        .unwrap();
    sqlx::query_scalar("SELECT public.episcience_maint_sweep_narrowed()")
        .fetch_one(&maint)
        .await
        .expect("sweep")
}

/// A row of each derived table is public under a group parent: `verify` refuses
/// and names each table with its parent; the sweep narrows all nine and audits
/// each; `verify` then passes and a second sweep changes nothing. The same
/// rows under PUBLIC parents are left alone. Kills: a table missing from the
/// helper or from the sweep, a sweep that narrows rows under a public parent.
#[tokio::test]
async fn the_sweep_narrows_public_rows_of_group_parents_and_verify_names_them() {
    let w = world().await;
    let a = &w.db.admin;
    let hidden = one_row_in_each(&w, Visibility::Group).await;
    let open = one_row_in_each(&w, Visibility::Public).await;
    verify(&w.db)
        .await
        .expect("every row carries its parent's pair");
    force(a, &hidden, "public").await;

    let e = verify(&w.db).await.expect_err("nine tables differ");
    for (t, parent, _) in DERIVED {
        let id = hidden[["syntheses", "samples", "blobs"]
            .iter()
            .position(|p| *p == parent)
            .unwrap()];
        // The blob is public itself here, so its link carries its pair.
        let named = e.contains(&format!(
            "1 {t} rows (1 public) differ from the pair of their group parent {parent} {id}"
        ));
        assert_eq!(named, t != "blob_claims", "{t}: {e}");
    }

    assert_eq!(sweep(&w.db).await, 8, "the link follows its blob");
    for (t, v) in visibilities(a, &hidden).await {
        assert_eq!(v, "group", "{t}");
    }
    for (t, v) in visibilities(a, &open).await {
        assert_eq!(v, "public", "{t}");
    }
    let audited: Vec<String> = sqlx::query_scalar(
        "SELECT details->>'derived_table' FROM security_events \
          WHERE event_type = 'episcience.maint.sweep_narrowed' AND success \
            AND details->>'rows' = '1' ORDER BY 1",
    )
    .fetch_all(a)
    .await
    .unwrap();
    assert_eq!(audited.len(), 8, "{audited:?}");
    verify(&w.db).await.expect("repaired");
    assert_eq!(sweep(&w.db).await, 0, "idempotent");

    // The link alone out of step with a group blob.
    sqlx::query("UPDATE blob_claims SET visibility = 'public' WHERE blob_id = $1")
        .bind(hidden[2])
        .execute(a)
        .await
        .unwrap();
    let e = verify(&w.db).await.expect_err("the link differs");
    assert!(e.contains("1 blob_claims rows (1 public)"), "{e}");
    assert_eq!(sweep(&w.db).await, 1);
    verify(&w.db).await.expect("repaired");
}

/// A group row under a public parent is named by `verify` and left as it is by
/// the sweep. Kills: a sweep that publishes a row, a check that looks only at
/// the public rows.
#[tokio::test]
async fn the_sweep_never_widens_a_derived_row_and_verify_names_it() {
    let w = world().await;
    let open = one_row_in_each(&w, Visibility::Public).await;
    force(&w.db.admin, &open, "group").await;
    assert_eq!(sweep(&w.db).await, 0);
    for (t, v) in visibilities(&w.db.admin, &open).await {
        assert_eq!(v, "group", "{t}");
    }
    let e = verify(&w.db).await.expect_err("the rows differ");
    assert!(
        e.contains(&format!(
            "1 blobs rows (0 public) differ from the pair of their public parent samples {}",
            open[1]
        )),
        "{e}"
    );
}

/// The check counts what its session sees, so on the application login, which
/// cannot see the group parents, it reports that instead of nothing. Kills: the
/// check run without the test of the session.
#[tokio::test]
async fn the_derived_row_check_refuses_a_session_that_does_not_see_every_row() {
    let w = world().await;
    let open = one_row_in_each(&w, Visibility::Group).await;
    force(&w.db.admin, &open, "public").await;
    let app = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(w.db.login_options(APP_LOGIN))
        .await
        .unwrap();
    let mut conn = app.acquire().await.unwrap();
    let findings = episcience_db::catalog::derived_pair_findings(&mut conn)
        .await
        .unwrap();
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert!(
        findings[0].contains("does not see every row"),
        "{findings:?}"
    );
}
