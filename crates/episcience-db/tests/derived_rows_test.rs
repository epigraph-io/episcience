//! Migration 5050: a derived row ends with its parent's ownership pair when the
//! two change at the same time, the maintenance sweep narrows a derived row
//! left public under a group parent, and `verify` names every derived row whose
//! pair is not its parent's. Migration 5051: the same order holds when the
//! writer can read the parent but not write it. Migration 5052: the same for a
//! protocol and the version it supersedes.
//!
//! The concurrent cases run two transactions on the APPLICATION login, in both
//! orders, and state the outcome of each.
mod support;

use epigraph_core::TenancyDecl;
use episcience_core::{Ownership, ProtocolSections, Visibility};
use episcience_db::errors::DbError;
use episcience_db::ledger;
use episcience_db::tenancy::EpiscienceDb;
use episcience_db::{ProtocolRepository, SynthesisMembershipRepository};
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

// ─── 5051: a parent the writer can read but not write ───────────────────────

/// A row `w.who` attaches to a PUBLIC row of another group: its label, the
/// parent's table and id, the INSERT, and a query counting what it stored.
struct Attach {
    what: &'static str,
    parent: &'static str,
    id: Uuid,
    insert: String,
    count: String,
}

impl Attach {
    fn narrow(&self) -> String {
        format!(
            "UPDATE {} SET visibility = 'group' WHERE id = '{}'",
            self.parent, self.id
        )
    }
}

/// One attach of every kind to `owner`'s public rows, each to a parent of its
/// own and from a public row of `w.who`'s: `(the attach, the row of w.who's
/// that cites the claim: its table and id)`.
async fn attaches(w: &World, owner: &Principal) -> Vec<(Attach, Option<(&'static str, Uuid)>)> {
    let (a, who) = (&w.db.admin, &w.who);
    let (agent, group) = (who.agent, who.personal_group);
    let y = pending_synthesis(a, owner, Visibility::Public).await;
    let s = sample(a, owner, "public").await;
    let mut all = vec![
        (
            Attach {
                what: "a refinement",
                parent: "syntheses",
                id: y,
                insert: format!(
                    "INSERT INTO syntheses (id, query, agent_id, status, subgraph_snapshot, \
                         clustering_method, llm_provider, llm_model, content_hash, \
                         parent_synthesis_id, owner_group_id, visibility) \
                     VALUES (gen_random_uuid(), 'q', '{agent}', 'pending', '{{}}'::jsonb, \
                             'signed_louvain', 'p', 'm', decode(repeat('00', 32), 'hex'), '{y}', \
                             '{group}', 'public')"
                ),
                count: format!("SELECT count(*) FROM syntheses WHERE parent_synthesis_id = '{y}'"),
            },
            None,
        ),
        (
            Attach {
                what: "a child sample",
                parent: "samples",
                id: s,
                insert: format!(
                    "INSERT INTO samples (name, sample_type, prepared_by, content_hash, \
                         parent_sample_id, owner_group_id, visibility) \
                     VALUES ('child', 'chemical', '{agent}', decode(repeat('02', 32), 'hex'), \
                             '{s}', '{group}', 'public')"
                ),
                count: format!("SELECT count(*) FROM samples WHERE parent_sample_id = '{s}'"),
            },
            None,
        ),
    ];
    let mine = sample(a, who, "public").await;
    let synthesis = pending_synthesis(a, who, Visibility::Public).await;
    let blob: Uuid = sqlx::query_scalar(
        "INSERT INTO blobs (filename, mime_type, size_bytes, content_hash, uploader_id, \
                            owner_group_id, visibility) \
         VALUES ('f', 'image/png', 1, decode(repeat('05', 32), 'hex'), $1, $2, 'public') RETURNING id",
    )
    .bind(agent)
    .bind(group)
    .fetch_one(a)
    .await
    .expect("blob");
    for (what, table, cites, columns, values) in [
        (
            "a sample's claim",
            "sample_claims",
            Some(("samples", mine)),
            "sample_id",
            format!("'{mine}'"),
        ),
        (
            "a synthesis member",
            "synthesis_claim_membership",
            Some(("syntheses", synthesis)),
            "synthesis_id",
            format!("'{synthesis}'"),
        ),
        (
            "a file's link",
            "blob_claims",
            None,
            "blob_id, relation, attached_by",
            format!("'{blob}', 'illustrates', '{agent}'"),
        ),
        (
            "a countersignature",
            "countersignatures",
            None,
            "signer_id, countersigned_by, signature_meaning, content_hash, signature, \
             signature_hash, owner_group_id, visibility",
            format!(
                "'{agent}', '{agent}', 'witnessed', decode(repeat('01', 32), 'hex'), \
                 decode(repeat('09', 64), 'hex'), decode(repeat('03', 32), 'hex'), '{group}', 'public'"
            ),
        ),
    ] {
        let id = public_claim(a, owner).await;
        all.push((
            Attach {
                what,
                parent: "claims",
                id,
                insert: format!("INSERT INTO {table} (claim_id, {columns}) VALUES ('{id}', {values})"),
                count: format!("SELECT count(*) FROM {table} WHERE claim_id = '{id}'"),
            },
            cites,
        ));
    }
    all
}

fn sqlstate(r: &Result<(), sqlx::Error>) -> Option<String> {
    let e = r.as_ref().err()?;
    Some(
        e.as_database_error()
            .and_then(|d| d.code())
            .unwrap_or_else(|| panic!("not a database error: {e}"))
            .into_owned(),
    )
}

/// `sql` in a transaction of `w.who`'s on the application login.
async fn as_who(w: &World, sql: &str) -> Result<(), sqlx::Error> {
    let v = viewer_of(&w.db.admin, w.who.agent).await;
    let mut tx = w.app.write_as(&v).await.expect("write_as");
    sqlx::query(sql).execute(&mut *tx).await?;
    tx.commit().await.expect("commit");
    Ok(())
}

async fn count(a: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(a).await.expect("count")
}

/// The other group's row is being narrowed when the attach starts: the attach
/// waits, no longer sees the row, and is refused with nothing stored. Kills: a
/// guard that reads such a parent without the lock (the attach is stored
/// against a parent that is `group` once both commit), for each kind.
#[tokio::test]
async fn an_attach_waits_for_a_narrowing_by_another_group_and_is_then_refused() {
    let w = world().await;
    let a = &w.db.admin;
    let owner = principal(a, "derived-owner").await;
    for (at, _) in attaches(&w, &owner).await {
        let what = at.what;
        let mut held = a.begin().await.unwrap();
        sqlx::query(&at.narrow())
            .execute(&mut *held)
            .await
            .unwrap_or_else(|e| panic!("{what}: {e}"));
        let attach = as_who(&w, &at.insert);
        tokio::pin!(attach);
        let early = tokio::time::timeout(Duration::from_secs(2), &mut attach).await;
        held.commit().await.unwrap();
        assert!(early.is_err(), "{what} did not wait: {early:?}");
        let r = attach.await;
        assert_eq!(sqlstate(&r).as_deref(), Some("23503"), "{what}: {r:?}");
        assert_eq!(count(a, &at.count).await, 0, "{what}");
    }
}

/// The other order: the attach is open when the other group narrows its row.
/// The narrowing waits, then meets the attached row: it is refused over a child
/// sample of another group, and otherwise succeeds, after which the attached
/// link is hidden from the writer and one sweep narrows the refinement and the
/// rows that cite the claim. Kills: the same missing lock (the narrowing does
/// not wait, and a public child is left under a `group` sample).
#[tokio::test]
async fn a_narrowing_waits_for_an_attach_by_another_group_and_then_meets_it() {
    let w = world().await;
    let a = &w.db.admin;
    let owner = principal(a, "derived-owner").await;
    let v = viewer_of(a, w.who.agent).await;
    let mut to_narrow = Vec::new();
    for (at, cites) in attaches(&w, &owner).await {
        let what = at.what;
        let mut held = w.app.write_as(&v).await.expect("write_as");
        sqlx::query(&at.insert)
            .execute(&mut *held)
            .await
            .unwrap_or_else(|e| panic!("{what}: {e}"));
        let sql = at.narrow();
        let narrowing = sqlx::query(&sql).execute(a);
        tokio::pin!(narrowing);
        let early = tokio::time::timeout(Duration::from_secs(2), &mut narrowing).await;
        held.commit().await.expect("the attach commits");
        assert!(
            early.is_err(),
            "{what}: the narrowing did not wait: {early:?}"
        );
        let r = narrowing.await.map(|_| ());
        assert_eq!(count(a, &at.count).await, 1, "{what}");
        if at.parent == "samples" {
            assert_eq!(sqlstate(&r).as_deref(), Some("42501"), "{what}: {r:?}");
            continue;
        }
        r.unwrap_or_else(|e| panic!("{what}: {e}"));
        if at.parent == "claims" {
            let mut tx = w.app.write_as(&v).await.expect("write_as");
            let seen: i64 = sqlx::query_scalar(&at.count)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
            assert_eq!(seen, 0, "{what} is hidden with its claim");
        } else {
            let refinement =
                sqlx::query_scalar("SELECT id FROM syntheses WHERE parent_synthesis_id = $1")
                    .bind(at.id)
                    .fetch_one(a)
                    .await
                    .unwrap();
            to_narrow.push(("syntheses", refinement));
        }
        to_narrow.extend(cites);
    }
    assert_eq!(to_narrow.len(), 3);
    assert_eq!(sweep(&w.db).await, 3);
    for (table, id) in to_narrow {
        let vis: String =
            sqlx::query_scalar(&format!("SELECT visibility FROM {table} WHERE id = $1"))
                .bind(id)
                .fetch_one(a)
                .await
                .unwrap();
        assert_eq!(vis, "group", "{table}");
    }
}

/// Two attaches to one claim of another group do not wait for each other.
/// Kills: a lock that excludes other attaches.
#[tokio::test]
async fn two_attaches_to_one_claim_do_not_wait_for_each_other() {
    let w = world().await;
    let a = &w.db.admin;
    let owner = principal(a, "derived-owner").await;
    let c = public_claim(a, &owner).await;
    let (s1, s2) = (
        sample(a, &w.who, "public").await,
        sample(a, &w.who, "public").await,
    );
    assert!(!overlap(&w, &claim_of(s1, c).insert, &claim_of(s2, c).insert).await);
}

/// A synthesis' members are stored while another transaction writes two of its
/// claims in claim id order: given in the other order, the members still take
/// the lower claim first, and both finish. Kills: members inserted in the
/// caller's order.
#[tokio::test]
async fn members_are_inserted_in_claim_id_order() {
    let w = world().await;
    let a = &w.db.admin;
    let y = pending_synthesis(a, &w.who, Visibility::Public).await;
    let mut claims = [public_claim(a, &w.who).await, public_claim(a, &w.who).await];
    claims.sort_unstable();
    let [low, high] = claims;
    const WRITE: &str = "UPDATE claims SET visibility = 'group' WHERE id = $1";

    let mut other = a.begin().await.unwrap();
    sqlx::query(WRITE)
        .bind(low)
        .execute(&mut *other)
        .await
        .expect("the first claim");
    let v = viewer_of(a, w.who.agent).await;
    let store = async {
        let mut tx = w.app.write_as(&v).await.expect("write_as");
        SynthesisMembershipRepository::replace_for_synthesis(&mut tx, y, &[high, low]).await?;
        tx.commit().await.expect("commit");
        Ok::<(), DbError>(())
    };
    tokio::pin!(store);
    // Longer than `deadlock_timeout` (1 s), so another order fails every time.
    let early = tokio::time::timeout(Duration::from_secs(3), &mut store).await;
    assert!(early.is_err(), "the members did not wait: {early:?}");
    sqlx::query(WRITE)
        .bind(high)
        .execute(&mut *other)
        .await
        .expect("the other writer takes the second claim");
    other.commit().await.expect("the other writer commits");
    store.await.expect("the members are stored");

    let members: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT claim_id, visibility FROM synthesis_claim_membership \
          WHERE synthesis_id = $1 ORDER BY claim_id",
    )
    .bind(y)
    .fetch_all(a)
    .await
    .unwrap();
    assert_eq!(members, claims.map(|c| (c, "group".to_string())));
}

/// `episcience_lock_readable` answers the same for a row the caller cannot read
/// and for no row at all, and takes no lock on the former; on a row the caller
/// can read it does. Kills: the caller's own check left out of any arm, or made
/// on the definer's rights.
#[tokio::test]
async fn the_lock_helper_locks_only_rows_the_caller_can_read() {
    let w = world().await;
    let a = &w.db.admin;
    let owner = principal(a, "derived-owner").await;
    let v = viewer_of(a, w.who.agent).await;
    for (vis, locked) in [("group", false), ("public", true)] {
        let y = pending_synthesis(a, &owner, vis.parse().unwrap()).await;
        let s = sample(a, &owner, vis).await;
        let c = public_claim(a, &owner).await;
        sqlx::query("UPDATE claims SET visibility = $2 WHERE id = $1")
            .bind(c)
            .bind(vis)
            .execute(a)
            .await
            .unwrap();
        for (kind, table, id) in [
            ("synthesis", "syntheses", y),
            ("sample", "samples", s),
            ("claim", "claims", c),
        ] {
            let mut tx = w.app.write_as(&v).await.expect("write_as");
            for id in [id, Uuid::new_v4()] {
                sqlx::query("SELECT public.episcience_lock_readable($1, $2)")
                    .bind(kind)
                    .bind(id)
                    .execute(&mut *tx)
                    .await
                    .unwrap_or_else(|e| panic!("{vis} {kind}: {e}"));
            }
            let free: Option<Uuid> = sqlx::query_scalar(&format!(
                "SELECT id FROM {table} WHERE id = $1 FOR NO KEY UPDATE SKIP LOCKED"
            ))
            .bind(id)
            .fetch_optional(a)
            .await
            .unwrap();
            assert_eq!(free.is_none(), locked, "{vis} {kind}");
        }
    }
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
/// change is carried to them. The widening guard, which would refuse a public blob
/// of a group sample, is off meanwhile.
async fn force(a: &PgPool, ids: &[Uuid; 3], vis: &str) {
    let guard = |how: &str| format!("ALTER TABLE blobs {how} TRIGGER tenancy_40_widening_guard");
    sqlx::query(&guard("DISABLE")).execute(a).await.unwrap();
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
    sqlx::query(&guard("ENABLE")).execute(a).await.unwrap();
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

// ─── 5052: a protocol version and the version it supersedes ─────────────────

/// A public or group protocol of `w.who`'s own group.
async fn protocol(w: &World, vis: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO protocols (id, title, authored_by, content_hash, owner_group_id, visibility) \
         VALUES ($1, 'p', $2, decode(repeat('01', 32), 'hex'), $3, $4)",
    )
    .bind(id)
    .bind(w.who.agent)
    .bind(w.who.personal_group)
    .bind(vis)
    .execute(&w.db.admin)
    .await
    .expect("protocol");
    id
}

/// The INSERT of a version of `prev`, declaring `pair` (its owner and
/// visibility) or nothing.
fn version_of(prev: Uuid, who: &Principal, pair: Option<(Uuid, &str)>) -> Child {
    let (owner, vis) = pair.map_or(("NULL".into(), "NULL".into()), |(o, v)| {
        (format!("'{o}'"), format!("'{v}'"))
    });
    Child {
        table: "protocols",
        parent: "protocols",
        column: "supersedes",
        insert: format!(
            "INSERT INTO protocols (title, version, authored_by, content_hash, supersedes, \
                 owner_group_id, visibility) \
             VALUES ('next', 2, '{}', decode(repeat('02', 32), 'hex'), '{prev}', {owner}, {vis})",
            who.agent
        ),
    }
}

/// `ProtocolRepository::create`, committed: the visibility it answers with.
async fn create_version(w: &World, prev: Uuid, asked: Visibility) -> Option<Visibility> {
    let v = viewer_of(&w.db.admin, w.who.agent).await;
    let mut tx = w.app.write_as(&v).await.expect("write_as");
    let made = ProtocolRepository::create(
        &mut tx,
        "next",
        w.who.agent,
        &[],
        &[],
        None,
        Some(prev),
        &[],
        &serde_json::json!({}),
        &[2; 32],
        &ProtocolSections::default(),
        Ownership::new(w.who.personal_group, asked),
    )
    .await
    .expect("the version is stored");
    tx.commit().await.expect("commit");
    made.visibility
}

/// The predecessor is being narrowed when its next version is inserted, asking
/// for `public` or for nothing: the insert waits and is stored as `group`, and
/// the application's own write answers with what was stored. Kills: a guard that
/// reads the predecessor without the lock, and one that keeps a declared
/// `public` after a group version.
#[tokio::test]
async fn a_version_inserted_while_its_predecessor_narrows_is_group() {
    let w = world().await;
    let a = &w.db.admin;
    for pair in [None, Some((w.who.personal_group, "public"))] {
        let prev = protocol(&w, "public").await;
        let next = version_of(prev, &w.who, pair);
        let waited = overlap(&w, &narrow(&next, prev), &next.insert).await;
        assert_eq!(child_visibility(a, &next, prev).await, "group", "{pair:?}");
        assert!(waited, "{pair:?}: the insert waits for the narrowing");
    }

    let prev = protocol(&w, "public").await;
    let next = version_of(prev, &w.who, None);
    let mut held = a.begin().await.unwrap();
    sqlx::query(&narrow(&next, prev))
        .execute(&mut *held)
        .await
        .unwrap();
    let create = create_version(&w, prev, Visibility::Public);
    tokio::pin!(create);
    let early = tokio::time::timeout(Duration::from_secs(2), &mut create).await;
    held.commit().await.unwrap();
    assert!(early.is_err(), "the write did not wait: {early:?}");
    assert_eq!(create.await, Some(Visibility::Group));
    assert_eq!(child_visibility(a, &next, prev).await, "group");
    verify(&w.db).await.expect("nothing to report");
}

/// The other order: a public version is open when its predecessor is narrowed.
/// The narrowing waits and then succeeds; `verify` names the predecessor, one
/// sweep narrows the version and the version after it, each with an audit row,
/// and `verify` passes. Public and group versions of public protocols are
/// neither reported nor changed. Kills: a sweep or a check without the
/// versions, a sweep that stops after one link of the chain, and one that
/// touches a version of a public protocol.
#[tokio::test]
async fn a_narrowed_protocols_later_versions_are_named_and_swept() {
    let w = world().await;
    let a = &w.db.admin;
    let own = w.who.personal_group;
    let (open, closed) = (protocol(&w, "public").await, protocol(&w, "public").await);
    assert_eq!(
        create_version(&w, open, Visibility::Public).await,
        Some(Visibility::Public)
    );
    assert_eq!(
        create_version(&w, closed, Visibility::Group).await,
        Some(Visibility::Group)
    );

    let first = protocol(&w, "public").await;
    let next = version_of(first, &w.who, Some((own, "public")));
    assert!(
        overlap(&w, &next.insert, &narrow(&next, first)).await,
        "the narrowing waits for the insert"
    );
    let second: Uuid = sqlx::query_scalar("SELECT id FROM protocols WHERE supersedes = $1")
        .bind(first)
        .fetch_one(a)
        .await
        .unwrap();
    assert_eq!(
        create_version(&w, second, Visibility::Public).await,
        Some(Visibility::Public)
    );
    let e = verify(&w.db).await.expect_err("a public version is left");
    let named = |id| {
        e.contains(&format!(
            "1 protocols rows (1 public) differ from the pair of their group parent protocols {id}"
        ))
    };
    assert!(named(first), "{e}");
    for id in [open, closed, second] {
        assert!(!named(id), "{e}");
    }

    assert_eq!(sweep(&w.db).await, 2);
    let third = version_of(second, &w.who, None);
    assert_eq!(child_visibility(a, &next, first).await, "group");
    assert_eq!(child_visibility(a, &third, second).await, "group");
    assert_eq!(child_visibility(a, &next, open).await, "public");
    let audited = "SELECT count(*) FROM security_events \
        WHERE event_type = 'episcience.maint.sweep_narrowed' AND success \
          AND details->>'protocol_id' IN (SELECT id::text FROM protocols WHERE visibility = 'group')";
    assert_eq!(count(a, audited).await, 2);
    verify(&w.db).await.expect("repaired");
    assert_eq!(sweep(&w.db).await, 0, "idempotent");
}

/// A version of a group protocol stays in the protocol's group, whatever the
/// writer declares: another of its groups is refused, and `public` is stored as
/// `group`. Kills: either arm of the guard removed.
#[tokio::test]
async fn a_version_of_a_group_protocol_stays_in_its_group() {
    let w = world().await;
    let a = &w.db.admin;
    let own = w.who.personal_group;
    let team = support::team_group(a, &w.who, &[]).await;
    let prev = protocol(&w, "group").await;
    for vis in ["group", "public"] {
        let r = as_who(&w, &version_of(prev, &w.who, Some((team, vis))).insert).await;
        assert_eq!(sqlstate(&r).as_deref(), Some("42501"), "{vis}: {r:?}");
        let e = r.unwrap_err().to_string();
        assert!(e.contains("predecessor's group"), "{vis}: {e}");
    }
    let next = version_of(prev, &w.who, Some((own, "public")));
    run(&w, &next.insert).await;
    assert_eq!(child_visibility(a, &next, prev).await, "group");
    // The same team takes a version of a public protocol: the row above was
    // refused for the predecessor's visibility.
    let prev = protocol(&w, "public").await;
    run(&w, &version_of(prev, &w.who, Some((team, "public"))).insert).await;
}

/// Two versions of one protocol do not wait for each other. Kills: a guard that
/// locks the predecessor exclusively.
#[tokio::test]
async fn two_versions_of_one_protocol_do_not_wait_for_each_other() {
    let w = world().await;
    let prev = protocol(&w, "public").await;
    let second = version_of(prev, &w.who, None).insert;
    let third = second.replace("'next', 2,", "'next', 3,");
    assert_ne!(second, third);
    assert!(!overlap(&w, &second, &third).await);
}

/// A chain of versions `first <- second <- third`, all public, each of the
/// group given for it.
async fn chain(w: &World, owners: [Uuid; 3]) -> [Uuid; 3] {
    let ids = [Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7()];
    for (i, owner) in owners.into_iter().enumerate() {
        sqlx::query(
            "INSERT INTO protocols (id, title, version, authored_by, content_hash, supersedes, \
                                    owner_group_id, visibility) \
             VALUES ($1, 'p', $2, $3, decode(repeat('01', 32), 'hex'), $4, $5, 'public')",
        )
        .bind(ids[i])
        .bind(i as i32 + 1)
        .bind(w.who.agent)
        .bind(i.checked_sub(1).map(|prev| ids[prev]))
        .bind(owner)
        .execute(&w.db.admin)
        .await
        .expect("version");
    }
    ids
}

async fn pairs(a: &PgPool, ids: &[Uuid]) -> Vec<(Uuid, String)> {
    let mut pairs = Vec::new();
    for id in ids {
        pairs.push(
            sqlx::query_as("SELECT owner_group_id, visibility FROM protocols WHERE id = $1")
                .bind(id)
                .fetch_one(a)
                .await
                .expect("protocol"),
        );
    }
    pairs
}

const CLOSE: &str = "UPDATE protocols SET visibility = 'group' WHERE id = $1";

/// The versions of one chain belong to three groups: the sweep makes each
/// `group` in its own group, which its audit row names. Kills: a sweep that
/// gives a version its predecessor's owner.
#[tokio::test]
async fn the_sweep_keeps_each_versions_own_group() {
    let w = world().await;
    let a = &w.db.admin;
    let team = support::team_group(a, &w.who, &[]).await;
    let other = principal(a, "other").await.personal_group;
    let owners = [w.who.personal_group, team, other];
    let ids = chain(&w, owners).await;
    sqlx::query(CLOSE).bind(ids[0]).execute(a).await.unwrap();

    assert_eq!(sweep(&w.db).await, 2);
    assert_eq!(pairs(a, &ids).await, owners.map(|o| (o, "group".into())));
    for i in [1, 2] {
        let named: Vec<String> = sqlx::query_scalar(
            "SELECT details->>'owner_group_id' FROM security_events \
              WHERE event_type = 'episcience.maint.sweep_narrowed' AND details->>'protocol_id' = $1",
        )
        .bind(ids[i].to_string())
        .fetch_all(a)
        .await
        .unwrap();
        assert_eq!(named, [owners[i].to_string()]);
    }
    verify(&w.db).await.expect("nothing to report");
}

/// Versions that supersede each other in a circle (only a privileged session
/// can write one) do not keep the sweep running: it changes nothing while all
/// are public, and narrows the other two once one is `group`. Kills: a walk
/// along the chain that does not stop at a `group` version.
#[tokio::test]
async fn the_sweep_ends_on_a_circle_of_versions() {
    let w = world().await;
    let a = &w.db.admin;
    let ids = chain(&w, [w.who.personal_group; 3]).await;
    sqlx::query("UPDATE protocols SET supersedes = $2 WHERE id = $1")
        .bind(ids[0])
        .bind(ids[2])
        .execute(a)
        .await
        .expect("a circle");
    let limit = Duration::from_secs(20);
    let swept = tokio::time::timeout(limit, sweep(&w.db)).await;
    assert_eq!(swept, Ok(0));
    sqlx::query(CLOSE).bind(ids[1]).execute(a).await.unwrap();
    let swept = tokio::time::timeout(limit, sweep(&w.db)).await;
    assert_eq!(swept, Ok(2));
    let all_group = ids.map(|_| (w.who.personal_group, "group".to_string()));
    assert_eq!(pairs(a, &ids).await, all_group);
}
