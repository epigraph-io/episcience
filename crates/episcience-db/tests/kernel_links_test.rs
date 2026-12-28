//! Migrations 5056 and 5057: `protocols.workflow_id` (contract item C16) and `run_samples`
//! (C18). A kernel delete of a referenced workflow or run succeeds for every
//! login the kernel lets do it, and EpiScience's rows go with it; a protocol is
//! never visible beyond its workflow, nor a run's sample beyond the run.

mod support;

use epigraph_core::TenancyDecl;
use episcience_db::{ledger, tenancy::EpiscienceDb};
use sqlx::{Connection, PgConnection, PgPool, Row};
use support::{claim, principal, team_group, viewer_of, Principal, TestDb, APP_LOGIN, MAINT_LOGIN};
use uuid::Uuid;

const PREDECESSOR_KEPT: &str = "23503|a superseded protocol is deleted only with its workflow";
const GROUP_PROTOCOL: &str = "42501|a group workflow takes only a group protocol";
const OWN_WORKFLOW: &str = "42501|a protocol names only a workflow of its own group";
const GROUP_SAMPLE: &str =
    "42501|a run of a group hypothesis takes only a group sample of the hypothesis's own group";
const SAMPLE_NOT_PUBLIC: &str =
    "42501|a sample linked to a run whose hypothesis is not public cannot be made public";

struct World {
    db: TestDb,
    app: EpiscienceDb,
    /// Admin of `team`; also has a personal group.
    owner: Principal,
    /// Reader of `team`.
    reader: Principal,
    /// Member of nothing but its own personal group.
    stranger: Principal,
    team: Uuid,
}

async fn world() -> World {
    let db = TestDb::fresh().await;
    let owner = principal(&db.admin, "kl-owner").await;
    let reader = principal(&db.admin, "kl-reader").await;
    let stranger = principal(&db.admin, "kl-stranger").await;
    let team = team_group(&db.admin, &owner, &[(reader.agent, "reader")]).await;
    let app = support::app_db_for(&db.admin).await;
    World {
        db,
        app,
        owner,
        reader,
        stranger,
        team,
    }
}

/// `""`, or the refusal's `SQLSTATE|message`.
fn outcome<T>(r: Result<T, sqlx::Error>) -> String {
    match r {
        Ok(_) => String::new(),
        Err(sqlx::Error::Database(d)) => {
            format!("{}|{}", d.code().unwrap_or_default(), d.message())
        }
        Err(e) => panic!("unexpected error: {e}"),
    }
}

/// One statement as `who` on the application login, committed when it succeeds:
/// the rows it changed, or the refusal.
async fn run_as(w: &World, who: &Principal, sql: &str) -> Result<u64, String> {
    let v = viewer_of(&w.db.admin, who.agent).await;
    let mut tx = w.app.write_as(&v).await.expect("write_as");
    // The interlock a sample needs before it is made public.
    sqlx::query("SELECT set_config('episcience.allow_widen', 'yes', true)")
        .execute(&mut *tx)
        .await
        .expect("interlock");
    match sqlx::query(sql).execute(&mut *tx).await {
        Ok(d) => {
            tx.commit().await.expect("commit");
            Ok(d.rows_affected())
        }
        Err(e) => Err(outcome::<()>(Err(e))),
    }
}

async fn admin(w: &World, sql: &str) -> String {
    outcome(sqlx::query(sql).execute(&w.db.admin).await)
}

/// How many rows `who` sees through row security alone.
async fn seen(w: &World, who: &Principal, from: &str) -> i64 {
    let v = viewer_of(&w.db.admin, who.agent).await;
    let mut c = w.app.read_as(&v).await.expect("read_as");
    count(&mut c, from).await
}

async fn count(c: &mut PgConnection, from: &str) -> i64 {
    sqlx::query_scalar(&format!("SELECT count(*) FROM {from}"))
        .fetch_one(c)
        .await
        .unwrap_or_else(|e| panic!("count {from}: {e}"))
}

async fn all(w: &World, from: &str) -> i64 {
    let mut c = w.db.admin.acquire().await.expect("acquire");
    count(&mut c, from).await
}

/// The kernel has no permissive DELETE policy on `workflows`, so row security
/// lets no login delete one. With this one its own owner rule decides, and the
/// cascade is tested below the superuser too.
async fn let_owners_delete_workflows(a: &PgPool) {
    sqlx::query("CREATE POLICY kl_delete ON workflows FOR DELETE TO PUBLIC USING (true)")
        .execute(a)
        .await
        .expect("policy");
}

async fn workflow(a: &PgPool, vis: &str, owner: Uuid) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO workflows (id, canonical_name, goal, owner_group_id, visibility) \
         VALUES ($1, 'wf-' || $1::text, 'goal', $2, $3)",
    )
    .bind(id)
    .bind(owner)
    .bind(vis)
    .execute(a)
    .await
    .expect("workflow");
    let pair: (String, Uuid) =
        sqlx::query_as("SELECT visibility::text, owner_group_id FROM workflows WHERE id = $1")
            .bind(id)
            .fetch_one(a)
            .await
            .expect("workflow pair");
    assert_eq!(pair, (vis.to_string(), owner));
    id
}

fn protocol_sql(
    id: Uuid,
    author: &Principal,
    pair: (&str, Uuid),
    workflow: Option<Uuid>,
    supersedes: Option<Uuid>,
) -> String {
    let lit = |u: Option<Uuid>| u.map_or("NULL".to_string(), |u| format!("'{u}'"));
    format!(
        "INSERT INTO protocols (id, title, version, authored_by, content_hash, workflow_id, \
                                supersedes, visibility, owner_group_id) \
         VALUES ('{id}', 'p', {}, '{}', decode(repeat('02', 32), 'hex'), {}, {}, '{}', '{}')",
        if supersedes.is_some() { 2 } else { 1 },
        author.agent,
        lit(workflow),
        lit(supersedes),
        pair.0,
        pair.1,
    )
}

async fn protocol(
    w: &World,
    author: &Principal,
    pair: (&str, Uuid),
    workflow: Option<Uuid>,
    supersedes: Option<Uuid>,
) -> Uuid {
    let id = Uuid::new_v4();
    let sql = protocol_sql(id, author, pair, workflow, supersedes);
    assert_eq!(admin(w, &sql).await, "", "{sql}");
    id
}

/// `sql` as it went before 5057: without the guard on a protocol's workflow.
async fn unguarded(w: &World, sql: &str) {
    let mut tx = w.db.admin.begin().await.expect("begin");
    for step in [
        "ALTER TABLE protocols DISABLE TRIGGER tenancy_20_workflow_guard",
        sql,
        "ALTER TABLE protocols ENABLE TRIGGER tenancy_20_workflow_guard",
    ] {
        sqlx::query(step).execute(&mut *tx).await.expect(step);
    }
    tx.commit().await.expect("commit");
}

async fn sample(a: &PgPool, author: &Principal, vis: &str, owner: Uuid) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO samples (id, name, sample_type, prepared_by, content_hash, owner_group_id, visibility) \
         VALUES ($1, 's', 'chemical', $2, decode(repeat('01', 32), 'hex'), $3, $4)",
    )
    .bind(id)
    .bind(author.agent)
    .bind(owner)
    .bind(vis)
    .execute(a)
    .await
    .expect("sample");
    id
}

/// A run and the hypothesis claim it tests.
async fn run(a: &PgPool, author: &Principal, pair: TenancyDecl) -> (Uuid, Uuid) {
    let text = format!("hypothesis {}", Uuid::new_v4());
    let hypothesis = claim(a, author.agent, &text, 0.5, pair).await;
    let id = sqlx::query_scalar(
        "INSERT INTO experiments (hypothesis_id, created_by) VALUES ($1, $2) RETURNING id",
    )
    .bind(hypothesis)
    .bind(author.agent)
    .fetch_one(a)
    .await
    .expect("run");
    (id, hypothesis)
}

fn link_sql(run: Uuid, sample: Uuid, role: &str) -> String {
    format!(
        "INSERT INTO run_samples (run_id, sample_id, role) VALUES ('{run}', '{sample}', '{role}')"
    )
}

async fn link(w: &World, run: Uuid, sample: Uuid, role: &str) {
    assert_eq!(admin(w, &link_sql(run, sample, role)).await, "");
}

/// A bare connection as one of the runtime logins, with no session principal.
async fn bare(w: &World, login: (&str, &str)) -> PgConnection {
    PgConnection::connect_with(&w.db.login_options(login))
        .await
        .expect("login")
}

// ─── Kernel deletes ─────────────────────────────────────────────────────────

/// Every foreign key from an EpiScience table to a kernel table that 5056 adds
/// cascades. Kills: either key left on the default, or on RESTRICT.
#[tokio::test]
async fn the_new_kernel_keys_cascade() {
    let w = world().await;
    let keys: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT conrelid::regclass::text, confrelid::regclass::text, confdeltype::text \
           FROM pg_constraint \
          WHERE contype = 'f' AND (conrelid = 'run_samples'::regclass \
                OR (conrelid = 'protocols'::regclass AND confrelid = 'workflows'::regclass)) \
          ORDER BY 1, 2",
    )
    .fetch_all(&w.db.admin)
    .await
    .unwrap();
    let c = |t: &str, r: &str| (t.to_string(), r.to_string(), "c".to_string());
    assert_eq!(
        keys,
        vec![
            c("protocols", "workflows"),
            c("run_samples", "experiments"),
            c("run_samples", "groups"),
            c("run_samples", "samples"),
        ]
    );
}

/// The workflow's owner deletes it on the application login. Its protocols go,
/// including one of a group the caller does not read; a later version in
/// another workflow, and one in none, stay as they were. Kills: the foreign key
/// not cascading, `supersedes` still a foreign key, the predecessor rule
/// refusing a delete that came from the workflow, `supersedes` set to NULL
/// (which the content hash covers).
#[tokio::test]
async fn deleting_a_workflow_takes_its_protocols_and_leaves_later_versions() {
    let w = world().await;
    let a = &w.db.admin;
    let mine = w.owner.personal_group;
    let theirs = w.stranger.personal_group;
    let wf = workflow(a, "public", mine).await;
    let other_wf = workflow(a, "public", mine).await;
    let p1 = protocol(&w, &w.owner, ("public", mine), Some(wf), None).await;
    // Another group's protocol, which only a row older than 5057 can be.
    let hidden = Uuid::new_v4();
    let old = protocol_sql(hidden, &w.stranger, ("group", theirs), Some(wf), None);
    unguarded(&w, &old).await;
    let hidden_v2 = protocol(&w, &w.stranger, ("group", theirs), None, Some(hidden)).await;
    let v2 = protocol(&w, &w.owner, ("public", mine), Some(other_wf), Some(p1)).await;
    let row = format!("(SELECT md5(p::text) FROM protocols p WHERE id = '{v2}')");
    let before: String = sqlx::query_scalar(&format!("SELECT {row}"))
        .fetch_one(a)
        .await
        .unwrap();
    assert_eq!(
        seen(&w, &w.owner, &format!("protocols WHERE id = '{hidden}'")).await,
        0
    );

    let_owners_delete_workflows(a).await;
    let delete = format!("DELETE FROM workflows WHERE id = '{wf}'");
    assert_eq!(run_as(&w, &w.owner, &delete).await, Ok(1));

    assert_eq!(all(&w, &format!("workflows WHERE id = '{wf}'")).await, 0);
    assert_eq!(
        all(&w, &format!("protocols WHERE id IN ('{p1}', '{hidden}')")).await,
        0
    );
    assert_eq!(
        all(
            &w,
            &format!("protocols WHERE id = '{hidden_v2}' AND supersedes = '{hidden}'")
        )
        .await,
        1
    );
    let after: String = sqlx::query_scalar(&format!("SELECT {row}"))
        .fetch_one(a)
        .await
        .unwrap();
    assert_eq!(after, before);
}

/// The run's delete takes its links, a hidden one too, and leaves the samples.
/// Kills: the run key not cascading, a trigger on `run_samples` refusing the
/// cascade.
#[tokio::test]
async fn deleting_a_run_takes_its_links_and_leaves_the_samples() {
    let w = world().await;
    let a = &w.db.admin;
    let (r, _) = run(a, &w.owner, TenancyDecl::public(w.owner.personal_group)).await;
    let (kept, _) = run(a, &w.owner, TenancyDecl::public(w.owner.personal_group)).await;
    let s1 = sample(a, &w.owner, "public", w.owner.personal_group).await;
    let s2 = sample(a, &w.stranger, "group", w.stranger.personal_group).await;
    link(&w, r, s1, "consumed").await;
    link(&w, r, s1, "measured").await;
    link(&w, r, s2, "produced").await;
    link(&w, kept, s1, "consumed").await;

    let delete = format!("DELETE FROM experiments WHERE id = '{r}'");
    let done = run_as(&w, &w.owner, &delete).await;
    if done == Err("42501|permission denied for table experiments".into()) {
        // A kernel may keep run deletes to its maintenance role.
        assert_eq!(admin(&w, &delete).await, "");
    } else {
        assert_eq!(done, Ok(1));
    }
    assert_eq!(
        all(&w, &format!("run_samples WHERE run_id = '{r}'")).await,
        0
    );
    assert_eq!(all(&w, "run_samples").await, 1);
    assert_eq!(
        all(&w, &format!("samples WHERE id IN ('{s1}', '{s2}')")).await,
        2
    );
}

/// EpiScience adds no refusal of its own, whichever login deletes: for each one
/// a referenced row and an unreferenced row get the same answer from the kernel.
/// Kills: a statement trigger that refuses the cascade of a session without a
/// principal, a cascade the maintenance login may not run.
#[tokio::test]
async fn a_reference_never_changes_what_the_kernel_answers() {
    let w = world().await;
    let a = &w.db.admin;
    let mine = w.owner.personal_group;
    let_owners_delete_workflows(a).await;
    let mut deleted = 0;
    for login in [Some(APP_LOGIN), Some(MAINT_LOGIN), None] {
        for table in ["workflows", "experiments"] {
            let mut answers = Vec::new();
            for referenced in [false, true] {
                let id = if table == "workflows" {
                    let wf = workflow(a, "public", mine).await;
                    if referenced {
                        protocol(&w, &w.owner, ("public", mine), Some(wf), None).await;
                    }
                    wf
                } else {
                    let (r, _) = run(a, &w.owner, TenancyDecl::public(mine)).await;
                    if referenced {
                        let s = sample(a, &w.owner, "public", mine).await;
                        link(&w, r, s, "consumed").await;
                    }
                    r
                };
                let sql = format!("DELETE FROM {table} WHERE id = '{id}'");
                let done = match login {
                    Some(l) => sqlx::query(&sql).execute(&mut bare(&w, l).await).await,
                    None => sqlx::query(&sql).execute(a).await,
                };
                let rows = done.as_ref().map(|d| d.rows_affected()).unwrap_or(0);
                deleted += rows;
                answers.push((rows, outcome(done).replace(&id.to_string(), "ID")));
            }
            assert_eq!(
                answers[0],
                answers[1],
                "{table} as {:?}",
                login.map(|l| l.0)
            );
        }
    }
    assert!(
        deleted >= 4,
        "the superuser's four deletes at least: {deleted}"
    );
    let orphans =
        "run_samples x WHERE NOT EXISTS (SELECT 1 FROM experiments e WHERE e.id = x.run_id)";
    assert_eq!(all(&w, orphans).await, 0);
}

// ─── Version chains without the foreign key ─────────────────────────────────

/// A superseded protocol is not deleted by itself, also when the caller cannot
/// see the later version; a whole chain goes in one statement, and so does an
/// unsuperseded protocol. Kills: the predecessor rule dropped, or reading as the
/// caller, or refusing a statement that takes both versions.
#[tokio::test]
async fn a_superseded_protocol_is_deleted_only_with_its_workflow() {
    let w = world().await;
    let a = &w.db.admin;
    let mine = ("public", w.owner.personal_group);
    let wf = workflow(a, "public", mine.1).await;
    for workflow_id in [None, Some(wf)] {
        let p1 = protocol(&w, &w.owner, mine, workflow_id, None).await;
        let v2 = protocol(&w, &w.owner, mine, workflow_id, Some(p1)).await;
        let delete = format!("DELETE FROM protocols WHERE id = '{p1}'");
        assert_eq!(
            run_as(&w, &w.owner, &delete).await,
            Err(PREDECESSOR_KEPT.into())
        );
        assert_eq!(admin(&w, &delete).await, PREDECESSOR_KEPT);

        // Hidden from the caller: the same answer.
        let hide = format!(
            "UPDATE protocols SET visibility = 'group', owner_group_id = '{}', workflow_id = NULL \
              WHERE id = '{v2}'",
            w.stranger.personal_group
        );
        assert_eq!(admin(&w, &hide).await, "");
        assert_eq!(
            seen(&w, &w.owner, &format!("protocols WHERE id = '{v2}'")).await,
            0
        );
        assert_eq!(
            run_as(&w, &w.owner, &delete).await,
            Err(PREDECESSOR_KEPT.into())
        );

        let chain = format!("DELETE FROM protocols WHERE id IN ('{p1}', '{v2}')");
        assert_eq!(admin(&w, &chain).await, "");
        assert_eq!(
            all(&w, &format!("protocols WHERE id IN ('{p1}', '{v2}')")).await,
            0
        );
    }
}

/// `supersedes` still names a real protocol whenever it is written. Kills: the
/// existence trigger dropped (the foreign key held this before).
#[tokio::test]
async fn supersedes_names_a_protocol_that_exists() {
    let w = world().await;
    let mine = ("public", w.owner.personal_group);
    let p = protocol(&w, &w.owner, mine, None, None).await;
    let ghost = Uuid::new_v4();
    let set = format!("UPDATE protocols SET supersedes = '{ghost}' WHERE id = '{p}'");
    assert_eq!(
        admin(&w, &set).await,
        "23503|the superseded protocol does not exist"
    );
    let insert = protocol_sql(Uuid::new_v4(), &w.owner, mine, None, Some(ghost));
    let refused = run_as(&w, &w.owner, &insert)
        .await
        .expect_err("no predecessor");
    assert!(refused.starts_with("23503|"), "{refused}");
    assert!(admin(&w, &insert).await.starts_with("23503|"));
}

const ISOLATED: [&str; 2] = ["REPEATABLE READ", "SERIALIZABLE"];

/// `sql` in a transaction of this isolation whose snapshot was taken before
/// `meanwhile` committed. Committed when it succeeds.
async fn after_snapshot(w: &World, isolation: &str, meanwhile: &[String], sql: &str) -> String {
    let mut c = PgConnection::connect_with(&w.db.admin_options())
        .await
        .expect("connect");
    sqlx::raw_sql(&format!(
        "BEGIN ISOLATION LEVEL {isolation}; SELECT count(*) FROM protocols"
    ))
    .execute(&mut c)
    .await
    .expect("snapshot");
    for step in meanwhile {
        assert_eq!(admin(w, step).await, "", "{step}");
    }
    let done = outcome(sqlx::raw_sql(sql).execute(&mut c).await);
    if done.is_empty() {
        return outcome(sqlx::raw_sql("COMMIT").execute(&mut c).await);
    }
    done
}

/// A protocol's id never changes, superseded or not, for a session or the
/// migration owner; writing the same id is no change. Kills: the id trigger
/// dropped (a changed id would free the predecessor for its delete).
#[tokio::test]
async fn the_id_of_a_protocol_does_not_change() {
    let w = world().await;
    let mine = ("public", w.owner.personal_group);
    let p1 = protocol(&w, &w.owner, mine, None, None).await;
    let v2 = protocol(&w, &w.owner, mine, None, Some(p1)).await;
    const FIXED: &str = "23503|the id of a protocol does not change";
    for id in [p1, v2] {
        let change = format!("UPDATE protocols SET id = gen_random_uuid() WHERE id = '{id}'");
        assert_eq!(run_as(&w, &w.owner, &change).await, Err(FIXED.into()));
        assert_eq!(admin(&w, &change).await, FIXED);
        let same = format!("UPDATE protocols SET id = id, title = 'q' WHERE id = '{id}'");
        assert_eq!(run_as(&w, &w.owner, &same).await, Ok(1));
    }
}

/// The id of a protocol that went with its workflow stays unused while a version
/// names it: another team cannot write a protocol under it, nor its own team,
/// nor the migration owner, so the next sweep leaves the version as it is. The
/// version may be hidden from the writer. An id no version names is free, and
/// one statement may write a protocol with its next version. Kills: the id rule
/// dropped, reading as the caller, or refusing a chain written at once.
#[tokio::test]
async fn an_id_a_version_names_is_not_given_to_another_protocol() {
    const USED: &str = "23505|this protocol id was used before";
    let w = world().await;
    let a = &w.db.admin;
    let theirs = ("group", w.stranger.personal_group);
    for visibility in ["public", "group"] {
        let pair = (visibility, w.team);
        let wf = workflow(a, visibility, w.team).await;
        let p1 = protocol(&w, &w.owner, pair, Some(wf), None).await;
        let v2 = protocol(&w, &w.owner, pair, None, Some(p1)).await;
        let gone = format!("DELETE FROM workflows WHERE id = '{wf}'");
        assert_eq!(admin(&w, &gone).await, "");

        let take = protocol_sql(p1, &w.stranger, theirs, None, None);
        assert_eq!(run_as(&w, &w.stranger, &take).await, Err(USED.into()));
        assert_eq!(admin(&w, &take).await, USED);
        let again = protocol_sql(p1, &w.owner, pair, None, None);
        assert_eq!(run_as(&w, &w.owner, &again).await, Err(USED.into()));
        assert_eq!(all(&w, &format!("protocols WHERE id = '{p1}'")).await, 0);

        assert_eq!(
            admin(&w, "SELECT public.episcience_maint_sweep_narrowed()").await,
            ""
        );
        let kept: (String, Uuid) =
            sqlx::query_as("SELECT visibility::text, owner_group_id FROM protocols WHERE id = $1")
                .bind(v2)
                .fetch_one(a)
                .await
                .expect("the version");
        assert_eq!(kept, (visibility.to_string(), w.team));

        // With the version gone nothing names the id.
        let drop = format!("DELETE FROM protocols WHERE id = '{v2}'");
        assert_eq!(admin(&w, &drop).await, "");
        assert_eq!(run_as(&w, &w.stranger, &take).await, Ok(1));
    }

    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    let one = protocol_sql(first, &w.stranger, theirs, None, None);
    let two = protocol_sql(second, &w.stranger, theirs, None, Some(first));
    let (_, row) = two.split_once("VALUES ").expect("one row");
    assert_eq!(
        run_as(&w, &w.stranger, &format!("{one}, {row}")).await,
        Ok(2)
    );
}

/// A transaction that reads an older snapshot can miss a version committed
/// since, so there neither rule lets a protocol through: the predecessor is not
/// deleted and the id is not taken. READ COMMITTED sees the version. A
/// workflow's delete works in every isolation. Kills: the isolation rule of
/// either trigger dropped for either level, or extended to a workflow's delete.
#[tokio::test]
async fn an_older_snapshot_does_not_get_past_the_predecessor_rules() {
    let w = world().await;
    let a = &w.db.admin;
    let mine = ("public", w.owner.personal_group);
    for isolation in ["READ COMMITTED", ISOLATED[0], ISOLATED[1]] {
        let stale = ISOLATED.contains(&isolation);
        let p1 = protocol(&w, &w.owner, mine, None, None).await;
        let version = protocol_sql(Uuid::new_v4(), &w.owner, mine, None, Some(p1));
        let delete = format!("DELETE FROM protocols WHERE id = '{p1}'");
        let refused = after_snapshot(&w, isolation, &[version], &delete).await;
        let want = if stale {
            "0A000|a protocol is deleted by itself only in a READ COMMITTED transaction"
        } else {
            PREDECESSOR_KEPT
        };
        assert_eq!(refused, want, "{isolation}");
        assert_eq!(all(&w, &format!("protocols WHERE id = '{p1}'")).await, 1);

        // The version and the workflow's delete both come after the snapshot.
        let wf = workflow(a, "public", mine.1).await;
        let p1 = protocol(&w, &w.owner, mine, Some(wf), None).await;
        let meanwhile = [
            protocol_sql(Uuid::new_v4(), &w.owner, mine, None, Some(p1)),
            format!("DELETE FROM workflows WHERE id = '{wf}'"),
        ];
        let theirs = ("group", w.stranger.personal_group);
        let take = protocol_sql(p1, &w.stranger, theirs, None, None);
        let refused = after_snapshot(&w, isolation, &meanwhile, &take).await;
        let want = if stale {
            "0A000|a protocol is written only in a READ COMMITTED transaction"
        } else {
            "23505|this protocol id was used before"
        };
        assert_eq!(refused, want, "{isolation}");
        assert_eq!(all(&w, &format!("protocols WHERE id = '{p1}'")).await, 0);

        let wf = workflow(a, "public", mine.1).await;
        let p1 = protocol(&w, &w.owner, mine, Some(wf), None).await;
        let v2 = protocol(&w, &w.owner, mine, None, Some(p1)).await;
        let gone = format!("DELETE FROM workflows WHERE id = '{wf}'");
        assert_eq!(after_snapshot(&w, isolation, &[], &gone).await, "");
        let left = format!("protocols WHERE id IN ('{p1}', '{v2}')");
        assert_eq!(all(&w, &left).await, 1, "{isolation}");
    }
}

/// `verify` names a guard that is disabled, and each key that is gone or no longer
/// cascades. Kills: the guards or a key left out of the check.
#[tokio::test]
async fn verify_names_a_disabled_guard_and_a_missing_key() {
    use episcience_db::catalog::KERNEL_LINK_KEYS;
    let w = world().await;
    let mut conn = ledger::connect_with(w.db.admin_options()).await.unwrap();
    ledger::verify(&mut conn).await.expect("all in place");
    let set = |how: &str| format!("ALTER TABLE blobs {how} TRIGGER tenancy_40_widening_guard");
    assert_eq!(admin(&w, &set("DISABLE")).await, "");
    let e = ledger::verify(&mut conn).await.expect_err("disabled");
    let want = "blobs lacks the enabled tenancy_40_widening_guard";
    assert!(e.to_string().contains(want), "{e}");
    assert_eq!(admin(&w, &set("ENABLE")).await, "");
    ledger::verify(&mut conn).await.expect("enabled again");
    for (table, column, parent) in KERNEL_LINK_KEYS {
        let name = format!("{table}_{column}_fkey");
        for with in ["", " ON DELETE CASCADE NOT VALID"] {
            let sql = format!(
                "ALTER TABLE {table} DROP CONSTRAINT {name}, ADD CONSTRAINT {name} \
                 FOREIGN KEY ({column}) REFERENCES {parent}(id){with}"
            );
            assert_eq!(admin(&w, &sql).await, "", "{sql}");
            let e = ledger::verify(&mut conn).await.expect_err(&name);
            let want = format!("{table}.{column} lacks its cascading foreign key to {parent}");
            assert!(e.to_string().contains(&want), "{e}");
        }
        let sql = format!("ALTER TABLE {table} VALIDATE CONSTRAINT {name}");
        assert_eq!(admin(&w, &sql).await, "");
    }
    ledger::verify(&mut conn).await.expect("the keys are back");
}

// ─── C16: a protocol is never wider than its workflow ───────────────────────

/// A protocol names only a workflow of its own group, public or not, whoever
/// writes it, a new version like a first one; a group workflow takes only a
/// group protocol. Kills: the workflow guard dropped or judging one half of the
/// pair, a public workflow let through whoever owns it, new versions let
/// through, the update guard dropped.
#[tokio::test]
async fn a_protocol_names_only_a_workflow_of_its_own_group() {
    let w = world().await;
    let a = &w.db.admin;
    let mine = w.owner.personal_group;
    let theirs = w.stranger.personal_group;
    let group_wf = workflow(a, "group", w.team).await;
    let public_wf = workflow(a, "public", w.team).await;
    let cases = [
        (&w.owner, group_wf, ("group", w.team), Ok(1)),
        (&w.owner, public_wf, ("group", w.team), Ok(1)),
        (&w.owner, public_wf, ("public", w.team), Ok(1)),
        (&w.owner, group_wf, ("public", w.team), Err(GROUP_PROTOCOL)),
        // Another of the writer's own groups, and a stranger's.
        (&w.owner, group_wf, ("group", mine), Err(OWN_WORKFLOW)),
        (&w.owner, public_wf, ("group", mine), Err(OWN_WORKFLOW)),
        (&w.owner, public_wf, ("public", mine), Err(OWN_WORKFLOW)),
        (&w.stranger, public_wf, ("group", theirs), Err(OWN_WORKFLOW)),
        (
            &w.stranger,
            public_wf,
            ("public", theirs),
            Err(OWN_WORKFLOW),
        ),
    ];
    for (who, wf, pair, want) in cases {
        let sql = protocol_sql(Uuid::new_v4(), who, pair, Some(wf), None);
        let want = want.map_err(String::from);
        assert_eq!(run_as(&w, who, &sql).await, want, "{sql}");
        // No session is above the rule.
        let sql = protocol_sql(Uuid::new_v4(), who, pair, Some(wf), None);
        assert_eq!(admin(&w, &sql).await, want.err().unwrap_or_default());
    }

    // A new version takes its predecessor's pair and is judged by it.
    for visibility in ["group", "public"] {
        let pair = (visibility, theirs);
        let first = protocol(&w, &w.stranger, pair, None, None).await;
        let version = |wf| protocol_sql(Uuid::new_v4(), &w.stranger, pair, Some(wf), Some(first));
        assert_eq!(
            run_as(&w, &w.stranger, &version(public_wf)).await,
            Err(OWN_WORKFLOW.into())
        );
        assert_eq!(admin(&w, &version(public_wf)).await, OWN_WORKFLOW);
        let own_wf = workflow(a, "public", theirs).await;
        assert_eq!(run_as(&w, &w.stranger, &version(own_wf)).await, Ok(1));
    }

    // Publishing a group protocol of the group workflow, and re-owning one.
    let p = protocol(&w, &w.owner, ("group", w.team), Some(group_wf), None).await;
    let publish = format!("UPDATE protocols SET visibility = 'public' WHERE id = '{p}'");
    assert_eq!(
        run_as(&w, &w.owner, &publish).await,
        Err(GROUP_PROTOCOL.into())
    );
    assert_eq!(admin(&w, &publish).await, GROUP_PROTOCOL);
    let q = protocol(&w, &w.owner, ("public", w.team), Some(public_wf), None).await;
    for id in [p, q] {
        let reown = format!("UPDATE protocols SET owner_group_id = '{mine}' WHERE id = '{id}'");
        assert_eq!(admin(&w, &reown).await, OWN_WORKFLOW);
    }
}

/// A group protocol becomes public under the rule samples and syntheses have: with
/// the interlock, and only when what it is a version of is public. A predecessor
/// that is `group`, that the session cannot read, or that went with its workflow is
/// refused in the same words. No session is above the rule, and narrowing needs
/// neither. Kills: the guard left off `protocols`, the interlock or the
/// predecessor not looked at, a missing predecessor taken for a public one.
#[tokio::test]
async fn a_protocol_is_made_public_only_with_the_interlock_and_a_public_predecessor() {
    let w = world().await;
    let a = &w.db.admin;
    let pair = |visibility| (visibility, w.team);
    let publish = |p| format!("UPDATE protocols SET visibility = 'public' WHERE id = '{p}'");
    let force = "SELECT set_config('episcience.allow_widen', 'yes', true)";

    let first = protocol(&w, &w.owner, pair("group"), None, None).await;
    let second = protocol(&w, &w.owner, pair("group"), None, Some(first)).await;
    let wf = workflow(a, "group", w.team).await;
    let gone = protocol(&w, &w.owner, pair("group"), Some(wf), None).await;
    let orphan = protocol(&w, &w.owner, pair("group"), None, Some(gone)).await;
    let delete = format!("DELETE FROM workflows WHERE id = '{wf}'");
    assert_eq!(admin(&w, &delete).await, "");
    assert_eq!(all(&w, &format!("protocols WHERE id = '{gone}'")).await, 0);

    let interlock = "42501|widening a protocols row to public needs the widening interlock";
    let v = viewer_of(a, w.owner.agent).await;
    let mut tx = w.app.write_as(&v).await.expect("write_as");
    let refused = outcome(sqlx::query(&publish(first)).execute(&mut *tx).await);
    assert_eq!(refused, interlock);
    tx.rollback().await.expect("rollback");
    assert_eq!(admin(&w, &publish(first)).await, interlock);

    for id in [second, orphan] {
        let want = format!(
            "42501|protocol {id} cannot be public: the protocol it supersedes is not public"
        );
        assert_eq!(run_as(&w, &w.owner, &publish(id)).await, Err(want.clone()));
        let mut tx = a.begin().await.unwrap();
        sqlx::query(force).execute(&mut *tx).await.unwrap();
        let refused = outcome(sqlx::query(&publish(id)).execute(&mut *tx).await);
        assert_eq!(refused, want, "no session is above the rule");
    }
    assert_eq!(all(&w, "protocols WHERE visibility = 'public'").await, 0);

    assert_eq!(run_as(&w, &w.owner, &publish(first)).await, Ok(1));
    assert_eq!(run_as(&w, &w.owner, &publish(second)).await, Ok(1));
    assert_eq!(all(&w, "protocols WHERE visibility = 'public'").await, 2);
    let narrow = publish(second).replace("'public'", "'group'");
    let mut tx = w.app.write_as(&v).await.expect("write_as");
    assert_eq!(
        outcome(sqlx::query(&narrow).execute(&mut *tx).await),
        "",
        "narrowing needs no interlock"
    );
}

/// The other ways to a public protocol, on the application login and with no
/// interlock. Allowed: a new protocol that is public from the start, one deleted
/// and written again included, since its writer declares it. Not allowed: a public
/// version of a `group` protocol (it is stored as `group`), a new row in the place
/// of a superseded one, a change of owner in the same statement, an upsert. Kills:
/// the insert's narrowing of a version, the owner rule or the widening guard
/// dropped, and a guard that also refuses a new public protocol.
#[tokio::test]
async fn no_other_statement_makes_a_group_protocol_public() {
    let w = world().await;
    let a = &w.db.admin;
    let v = viewer_of(a, w.owner.agent).await;
    let public = ("public", w.team);
    let insert = |id, supersedes| protocol_sql(id, &w.owner, public, None, supersedes);
    let delete = |id| format!("DELETE FROM protocols WHERE id = '{id}'");
    let as_owner = |sql: String| {
        let (w, v) = (&w, &v);
        async move {
            let mut tx = w.app.write_as(v).await.expect("write_as");
            let out = outcome(sqlx::query(&sql).execute(&mut *tx).await);
            if out.is_empty() {
                tx.commit().await.expect("commit");
            }
            out
        }
    };
    let visibility = |id: Uuid| async move {
        sqlx::query_scalar::<_, String>("SELECT visibility::text FROM protocols WHERE id = $1")
            .bind(id)
            .fetch_one(a)
            .await
            .expect("the protocol")
    };

    let fresh = Uuid::new_v4();
    assert_eq!(as_owner(insert(fresh, None)).await, "");
    assert_eq!(visibility(fresh).await, "public");

    let first = protocol(&w, &w.owner, ("group", w.team), None, None).await;
    let second = Uuid::new_v4();
    assert_eq!(as_owner(insert(second, Some(first))).await, "");
    assert_eq!(visibility(second).await, "group", "as its predecessor");

    let kept = as_owner(delete(first)).await;
    assert!(
        kept.contains("a superseded protocol is deleted only with its workflow"),
        "{kept}"
    );
    let single = protocol(&w, &w.owner, ("group", w.team), None, None).await;
    assert_eq!(as_owner(delete(single)).await, "");
    assert_eq!(as_owner(insert(single, None)).await, "");
    assert_eq!(visibility(single).await, "public", "written anew");

    let interlock = "42501|widening a protocols row to public needs the widening interlock";
    let upsert = format!(
        "{} ON CONFLICT (id) DO UPDATE SET visibility = excluded.visibility",
        insert(first, None)
    );
    assert_eq!(as_owner(upsert).await, interlock);
    let give = format!(
        "UPDATE protocols SET visibility = 'public', owner_group_id = '{}' WHERE id = '{first}'",
        w.owner.personal_group
    );
    let fixed = "42501|the owner of protocols rows is immutable";
    assert_eq!(as_owner(give.clone()).await, fixed);
    assert_eq!(run_as(&w, &w.owner, &give).await, Err(fixed.to_string()));
    // A privileged session may change the owner, and still needs the interlock.
    assert_eq!(admin(&w, &give).await, interlock);
    assert_eq!(visibility(first).await, "group");
}

/// `5058-undo.sql` refuses a second run, puts back the bodies of 5035 and 5047 and
/// takes the guard off `protocols`; `run` re-applies 5058 to the same functions and
/// trigger, and no row changes. Kills: a body not restored, a trigger left behind
/// (the re-apply fails on "already exists"), an owner or a grant lost.
#[tokio::test]
async fn the_5058_undo_restores_the_two_functions_and_run_reapplies_it() {
    const UNDO_5059: &str = include_str!("../../../docs/runbooks/5059-undo.sql");
    const UNDO: &str = include_str!("../../../docs/runbooks/5058-undo.sql");
    const SOURCES: [(&str, &str); 2] = [
        (
            "episcience_block_widening",
            include_str!("../../../migrations/5035_tenancy_columns_contract.sql"),
        ),
        (
            "episcience_queue_claim",
            include_str!("../../../migrations/5047_queue_leases.sql"),
        ),
    ];
    type Shape = (String, String, String, Option<String>, Option<Vec<String>>);
    async fn shape(w: &World, name: &str) -> Shape {
        sqlx::query_as(
            "SELECT prosrc, pg_get_function_identity_arguments(oid), proowner::regrole::text, \
                    proacl::text, proconfig FROM pg_proc WHERE proname = $1",
        )
        .bind(name)
        .fetch_one(&w.db.admin)
        .await
        .expect("one function")
    }
    async fn guarded(w: &World) -> i64 {
        let on = "pg_trigger WHERE tgname = 'tenancy_40_widening_guard' \
                  AND tgrelid = 'public.protocols'::regclass";
        all(w, on).await
    }
    let w = world().await;
    let a = &w.db.admin;
    let first = protocol(&w, &w.owner, ("group", w.team), None, None).await;
    let rows = "SELECT jsonb_agg(to_jsonb(p))::text FROM protocols p";
    let stored: String = sqlx::query_scalar(rows).fetch_one(a).await.unwrap();
    let mut applied = vec![];
    for (name, source) in SOURCES {
        let f = shape(&w, name).await;
        assert!(!source.contains(&f.0), "{name}: 5058's");
        applied.push(f);
    }
    assert_eq!(guarded(&w).await, 1);

    assert_eq!(outcome(sqlx::raw_sql(UNDO_5059).execute(a).await), "");
    assert_eq!(outcome(sqlx::raw_sql(UNDO).execute(a).await), "");
    for ((name, source), f) in SOURCES.iter().zip(&applied) {
        let back = shape(&w, name).await;
        assert!(source.contains(&back.0), "{name}: restored");
        assert_eq!(
            (&back.1, &back.2, &back.3, &back.4),
            (&f.1, &f.2, &f.3, &f.4)
        );
    }
    assert_eq!(guarded(&w).await, 0);
    let again = outcome(sqlx::raw_sql(UNDO).execute(a).await);
    assert!(again.contains("5058 is not recorded"), "{again}");

    let mut conn = ledger::connect_with(w.db.admin_options()).await.unwrap();
    let e = ledger::verify(&mut conn)
        .await
        .expect_err("5058 is pending");
    let pending = "version 5058 is embedded but not recorded (pending)";
    assert!(e.to_string().contains(pending), "{e}");
    ledger::run(&mut conn)
        .await
        .expect("5058 and 5059 re-apply");
    ledger::verify(&mut conn).await.expect("verify passes");
    for ((name, _), f) in SOURCES.iter().zip(&applied) {
        assert_eq!(&shape(&w, name).await, f, "{name}: as first applied");
    }
    assert_eq!(guarded(&w).await, 1);
    let after: String = sqlx::query_scalar(rows).fetch_one(a).await.unwrap();
    assert_eq!(after, stored, "{first}");
}

// ─── 5059: the widening guard on blobs, and the lock on what a widening reads ──

/// Ends a statement that waits for a row after ten seconds, with 57014 and not the
/// 55P03 of a refused lock: a guard that waits fails its test and does not hang it.
async fn no_waiting(tx: &mut sqlx::PgConnection) {
    sqlx::query("SET LOCAL statement_timeout = '10s'")
        .execute(tx)
        .await
        .expect("statement_timeout");
}

/// One statement as an administrator with the interlock set, committed when it
/// succeeds.
async fn admin_widens(w: &World, sql: &str) -> String {
    let mut tx = w.db.admin.begin().await.expect("begin");
    no_waiting(&mut tx).await;
    sqlx::query("SELECT set_config('episcience.allow_widen', 'yes', true)")
        .execute(&mut *tx)
        .await
        .expect("interlock");
    let out = outcome(sqlx::query(sql).execute(&mut *tx).await);
    if out.is_empty() {
        tx.commit().await.expect("commit");
    }
    out
}

async fn blob(w: &World, vis: &str, sample: Option<Uuid>) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO blobs (id, filename, mime_type, size_bytes, content_hash, uploader_id, \
                            sample_id, owner_group_id, visibility) \
         VALUES ($1, 'f', 'image/png', 1, decode(repeat('04', 32), 'hex'), $2, $3, $4, $5)",
    )
    .bind(id)
    .bind(w.owner.agent)
    .bind(sample)
    .bind(w.team)
    .bind(vis)
    .execute(&w.db.admin)
    .await
    .expect("blob");
    id
}

async fn synthesis(w: &World, vis: &str, owner: Uuid, inputs: (Option<Uuid>, &[Uuid])) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO syntheses (id, query, agent_id, status, subgraph_snapshot, clustering_method, \
                                llm_provider, llm_model, content_hash, visibility, owner_group_id, \
                                parent_synthesis_id, prereq_synthesis_ids) \
         VALUES ($1, 'q', $2, 'pending', '{}'::jsonb, 'signed_louvain', 'p', 'm', \
                 decode(repeat('00', 32), 'hex'), $3, $4, $5, $6)",
    )
    .bind(id)
    .bind(w.owner.agent)
    .bind(vis)
    .bind(owner)
    .bind(inputs.0)
    .bind(inputs.1)
    .execute(&w.db.admin)
    .await
    .expect("synthesis");
    id
}

async fn child_sample(w: &World, parent: Uuid) -> Uuid {
    let id = Uuid::new_v4();
    let sql = format!(
        "INSERT INTO samples (id, name, sample_type, prepared_by, content_hash, owner_group_id, \
                              visibility, parent_sample_id) \
         VALUES ('{id}', 's', 'chemical', '{}', decode(repeat('01', 32), 'hex'), '{}', 'group', \
                 '{parent}')",
        w.owner.agent, w.team
    );
    assert_eq!(admin(w, &sql).await, "");
    id
}

async fn visibility_of(w: &World, table: &str, id: Uuid) -> String {
    sqlx::query_scalar(&format!(
        "SELECT visibility::text FROM {table} WHERE id = '{id}'"
    ))
    .fetch_one(&w.db.admin)
    .await
    .expect("the row")
}

fn publish(table: &str, id: Uuid) -> String {
    format!("UPDATE {table} SET visibility = 'public' WHERE id = '{id}'")
}

/// A group blob becomes public only with the interlock, whoever asks, and a blob of
/// a sample only with the sample; publishing the sample still carries its blobs.
/// Kills: the guard left off `blobs`, the interlock or the sample not looked at, a
/// guard that stops the sample's own propagation.
#[tokio::test]
async fn a_blob_is_made_public_only_with_the_interlock_and_its_sample() {
    let w = world().await;
    let interlock = "42501|widening a blobs row to public needs the widening interlock";
    let lone = blob(&w, "group", None).await;
    let v = viewer_of(&w.db.admin, w.owner.agent).await;
    let mut tx = w.app.write_as(&v).await.expect("write_as");
    let refused = outcome(sqlx::query(&publish("blobs", lone)).execute(&mut *tx).await);
    assert_eq!(refused, interlock);
    tx.rollback().await.expect("rollback");
    assert_eq!(admin(&w, &publish("blobs", lone)).await, interlock);
    assert_eq!(visibility_of(&w, "blobs", lone).await, "group");
    let mut tx = w.app.write_as(&v).await.expect("write_as");
    let rename = format!("UPDATE blobs SET filename = 'g' WHERE id = '{lone}'");
    let renamed = outcome(sqlx::query(&rename).execute(&mut *tx).await);
    assert_eq!(renamed, "", "other columns need no interlock");
    tx.rollback().await.expect("rollback");
    assert_eq!(
        run_as(&w, &w.owner, &publish("blobs", lone)).await,
        Ok(1),
        "with the interlock"
    );
    let mut tx = w.app.write_as(&v).await.expect("write_as");
    let narrow = publish("blobs", lone).replace("'public'", "'group'");
    let narrowed = outcome(sqlx::query(&narrow).execute(&mut *tx).await);
    assert_eq!(narrowed, "", "narrowing needs no interlock");
    tx.rollback().await.expect("rollback");

    let s = sample(&w.db.admin, &w.owner, "group", w.team).await;
    let of_sample = blob(&w, "group", Some(s)).await;
    assert_eq!(
        admin_widens(&w, &publish("blobs", of_sample)).await,
        format!("42501|blob {of_sample} cannot be public: its sample is not public")
    );
    let alone = run_as(&w, &w.owner, &publish("blobs", of_sample)).await;
    assert!(
        alone.is_err(),
        "a blob of a sample is not edited by itself: {alone:?}"
    );
    assert_eq!(visibility_of(&w, "blobs", of_sample).await, "group");
    assert_eq!(run_as(&w, &w.owner, &publish("samples", s)).await, Ok(1));
    assert_eq!(visibility_of(&w, "blobs", of_sample).await, "public");
}

/// Every table with a `visibility` has the widening guard, or takes its pair from a
/// parent and cannot be edited by itself, or is not updated by the application at
/// all. Kills: a guard dropped, a pin with a condition counted as a full one; fails
/// when a new table has none of the three.
#[tokio::test]
async fn every_table_with_a_visibility_is_guarded_against_a_direct_widening() {
    let w = world().await;
    let rows: Vec<(String, bool, bool, bool)> = sqlx::query_as(
        "SELECT c.relname::text, \
                EXISTS (SELECT 1 FROM pg_trigger t WHERE t.tgrelid = c.oid AND t.tgenabled = 'O' \
                          AND t.tgfoid = 'episcience_block_widening()'::regprocedure), \
                EXISTS (SELECT 1 FROM pg_trigger t WHERE t.tgrelid = c.oid AND t.tgenabled = 'O' \
                          AND t.tgfoid = 'episcience_derived_pinned()'::regprocedure \
                          AND t.tgqual IS NULL), \
                has_any_column_privilege('episcience_rw', c.oid, 'UPDATE') \
           FROM pg_class c JOIN pg_attribute a ON a.attrelid = c.oid AND a.attname = 'visibility' \
          WHERE c.relnamespace = 'public'::regnamespace AND c.relkind = 'r' AND NOT a.attisdropped \
            AND c.relname = ANY ($1) ORDER BY 1",
    )
    .bind(&ledger::EPISCIENCE_TABLES[..])
    .fetch_all(&w.db.admin)
    .await
    .unwrap();
    let named = |pick: fn(&(String, bool, bool, bool)) -> bool| -> Vec<&str> {
        rows.iter()
            .filter(|r| pick(r))
            .map(|r| r.0.as_str())
            .collect()
    };
    assert_eq!(
        named(|r| r.1),
        ["blobs", "protocols", "samples", "syntheses"]
    );
    assert_eq!(named(|r| r.2).len(), 9, "{rows:?}");
    assert_eq!(named(|r| !r.1 && !r.2), ["countersignatures"]);
    assert!(
        named(|r| !r.3).contains(&"countersignatures"),
        "insert only"
    );
}

/// While a row that a widening is judged by is being narrowed, the widening is
/// refused at once with 55P03, whoever owns that row; when the narrowing is through
/// it is refused for good, and when it is given up it succeeds. Kills: the lock left
/// out for a protocol, a sample, a parent, a prerequisite or a blob; a lock under
/// the caller's own row security, which misses another group's row; one that waits;
/// one too weak to meet an UPDATE.
#[tokio::test]
async fn a_widening_is_refused_while_its_input_is_being_narrowed() {
    let w = world().await;
    let a = &w.db.admin;
    let theirs = w.stranger.personal_group;
    let mut cases = Vec::new();
    for _ in ["committed", "given up"] {
        let first = protocol(&w, &w.owner, ("public", w.team), None, None).await;
        let next = protocol(&w, &w.owner, ("group", w.team), None, Some(first)).await;
        let s = sample(a, &w.owner, "public", w.team).await;
        let child = child_sample(&w, s).await;
        let y = synthesis(&w, "public", theirs, (None, &[])).await;
        let refined = synthesis(&w, "group", w.team, (Some(y), &[])).await;
        let still = synthesis(&w, "public", w.team, (None, &[])).await;
        let pre = synthesis(&w, "public", theirs, (None, &[])).await;
        let based = synthesis(&w, "group", w.team, (Some(still), &[still, pre])).await;
        cases.push([
            ("protocols", first, next),
            ("samples", s, child),
            ("syntheses", y, refined),
            ("syntheses", pre, based),
        ]);
    }
    for (through, cases) in [true, false].into_iter().zip(cases) {
        for (table, input, id) in cases {
            let mut narrowing = a.begin().await.expect("begin");
            let narrow = publish(table, input).replace("'public'", "'group'");
            sqlx::query(&narrow)
                .execute(&mut *narrowing)
                .await
                .expect("narrow");
            let widen = publish(table, id);
            let tried = tokio::time::timeout(
                std::time::Duration::from_secs(20),
                run_as(&w, &w.owner, &widen),
            )
            .await
            .expect("a widening never waits for its input");
            let refused = tried.expect_err("the input is being changed");
            assert!(refused.starts_with("55P03|"), "{table}: {refused}");
            if through {
                narrowing.commit().await.expect("commit");
                let refused = run_as(&w, &w.owner, &widen).await.expect_err(table);
                assert!(refused.starts_with("42501|"), "{table}: {refused}");
                assert_eq!(visibility_of(&w, table, id).await, "group");
            } else {
                narrowing.rollback().await.expect("rollback");
                assert_eq!(run_as(&w, &w.owner, &widen).await, Ok(1), "{table}");
            }
        }
    }

    // Another group's sample is not narrowed over this child; any change of it counts.
    let s = sample(a, &w.stranger, "public", theirs).await;
    let child = child_sample(&w, s).await;
    let mut changing = a.begin().await.expect("begin");
    let touch = format!("UPDATE samples SET name = 't' WHERE id = '{s}'");
    sqlx::query(&touch)
        .execute(&mut *changing)
        .await
        .expect("touch");
    let refused = run_as(&w, &w.owner, &publish("samples", child)).await;
    assert!(
        refused
            .as_ref()
            .is_err_and(|refused| refused.starts_with("55P03|")),
        "{refused:?}"
    );
    changing.rollback().await.expect("rollback");
    assert_eq!(
        run_as(&w, &w.owner, &publish("samples", child)).await,
        Ok(1)
    );

    // A blob left `group` under a public sample.
    let s = sample(a, &w.owner, "public", w.team).await;
    let b = blob(&w, "public", Some(s)).await;
    let stray = publish("blobs", b).replace("'public'", "'group'");
    assert_eq!(admin(&w, &stray).await, "");
    let mut narrowing = a.begin().await.expect("begin");
    let touch = format!("UPDATE samples SET name = 't' WHERE id = '{s}'");
    sqlx::query(&touch)
        .execute(&mut *narrowing)
        .await
        .expect("touch");
    let refused = admin_widens(&w, &publish("blobs", b)).await;
    assert!(refused.starts_with("55P03|"), "{refused}");
    narrowing.rollback().await.expect("rollback");
    assert_eq!(admin_widens(&w, &publish("blobs", b)).await, "");
}

/// Every branch of the guard locks its input before it looks at it. The lock is
/// replaced by one that narrows the row, as a change that ends just before the lock is
/// taken does. Kills: a check moved before its lock, in any branch.
#[tokio::test]
async fn an_input_narrowed_until_the_lock_is_taken_refuses_the_widening() {
    let w = world().await;
    let a = &w.db.admin;
    let first = protocol(&w, &w.owner, ("public", w.team), None, None).await;
    let next = protocol(&w, &w.owner, ("group", w.team), None, Some(first)).await;
    let s = sample(a, &w.owner, "public", w.team).await;
    let child = child_sample(&w, s).await;
    let b = blob(&w, "public", Some(s)).await;
    let stray = publish("blobs", b).replace("'public'", "'group'");
    assert_eq!(admin(&w, &stray).await, "");
    let y = synthesis(&w, "public", w.team, (None, &[])).await;
    let refined = synthesis(&w, "group", w.team, (Some(y), &[])).await;
    // Without triggers: the guards and the propagation are not what is tested here.
    sqlx::raw_sql(
        "CREATE OR REPLACE FUNCTION public.episcience_lock_widening_inputs(p_kind text, p_ids uuid[]) \
         RETURNS void LANGUAGE plpgsql SECURITY DEFINER \
         SET search_path = public, pg_temp SET session_replication_role = 'replica' AS $f$ BEGIN \
           UPDATE syntheses SET visibility = 'group' WHERE id = ANY (p_ids); \
           UPDATE samples SET visibility = 'group' WHERE id = ANY (p_ids); \
           UPDATE protocols SET visibility = 'group' WHERE id = ANY (p_ids); \
         END $f$; \
         ALTER FUNCTION public.episcience_lock_widening_inputs(text, uuid[]) OWNER TO CURRENT_USER",
    )
    .execute(a)
    .await
    .expect("the narrowing lock");
    for (table, id, reason) in [
        (
            "protocols",
            next,
            "the protocol it supersedes is not public",
        ),
        (
            "samples",
            child,
            "an attached claim or its parent is not public",
        ),
        ("blobs", b, "its sample is not public"),
        (
            "syntheses",
            refined,
            "a member claim, its parent or a prerequisite is not public",
        ),
    ] {
        let refused = admin_widens(&w, &publish(table, id)).await;
        assert!(refused.starts_with("42501|"), "{table}: {refused}");
        assert!(refused.ends_with(reason), "{table}: {refused}");
    }
}

/// A narrowing of an input waits for a widening that is under way. Kills: the lock
/// left out, or released before the widening's transaction ends.
#[tokio::test]
async fn a_narrowing_waits_for_an_open_widening() {
    let w = world().await;
    let a = &w.db.admin;
    let first = protocol(&w, &w.owner, ("public", w.team), None, None).await;
    let next = protocol(&w, &w.owner, ("group", w.team), None, Some(first)).await;
    let v = viewer_of(a, w.owner.agent).await;
    let mut widening = w.app.write_as(&v).await.expect("write_as");
    for sql in [
        "SELECT set_config('episcience.allow_widen', 'yes', true)".to_string(),
        publish("protocols", next),
    ] {
        sqlx::query(&sql)
            .execute(&mut *widening)
            .await
            .expect("widen");
    }
    let narrow = publish("protocols", first).replace("'public'", "'group'");
    let mut other = a.begin().await.expect("begin");
    sqlx::query("SET LOCAL lock_timeout = '1s'")
        .execute(&mut *other)
        .await
        .unwrap();
    let waited = outcome(sqlx::query(&narrow).execute(&mut *other).await);
    assert!(waited.starts_with("55P03|"), "{waited}");
    other.rollback().await.expect("rollback");
    widening.commit().await.expect("commit");
    assert_eq!(admin(&w, &narrow).await, "");
}

/// `episcience_lock_widening_inputs` answers the same for a row the caller cannot
/// read, locked by someone else or not, and for no row, and takes no lock on it; on
/// a row the caller can read it takes one. Kills: the caller's own check left out of
/// any arm, or made on the definer's rights.
#[tokio::test]
async fn the_widening_lock_takes_only_rows_the_caller_can_read() {
    let w = world().await;
    let a = &w.db.admin;
    let mine = w.owner.personal_group;
    let v = viewer_of(a, w.stranger.agent).await;
    for (vis, readable) in [("group", false), ("public", true)] {
        for (kind, table, id) in [
            (
                "synthesis",
                "syntheses",
                synthesis(&w, vis, mine, (None, &[])).await,
            ),
            ("sample", "samples", sample(a, &w.owner, vis, mine).await),
            (
                "protocol",
                "protocols",
                protocol(&w, &w.owner, (vis, mine), None, None).await,
            ),
        ] {
            let call = format!(
                "SELECT public.episcience_lock_widening_inputs('{kind}', ARRAY['{}', '{id}', NULL]::uuid[])",
                Uuid::new_v4()
            );
            let held = format!("SELECT 1 FROM {table} WHERE id = '{id}' FOR NO KEY UPDATE NOWAIT");
            let mut tx = w.app.write_as(&v).await.expect("write_as");
            assert_eq!(outcome(sqlx::query(&call).execute(&mut *tx).await), "");
            let free = admin(&w, &held).await.is_empty();
            assert_eq!(free, !readable, "{vis} {kind}");
            tx.rollback().await.expect("rollback");

            let mut busy = a.begin().await.expect("begin");
            sqlx::query(&held).execute(&mut *busy).await.expect("held");
            let mut tx = w.app.write_as(&v).await.expect("write_as");
            no_waiting(&mut tx).await;
            let told = outcome(sqlx::query(&call).execute(&mut *tx).await);
            assert_eq!(told.starts_with("55P03|"), readable, "{vis} {kind}: {told}");
            assert_eq!(told.is_empty(), !readable, "{vis} {kind}: {told}");
        }
    }
    let unknown = "SELECT public.episcience_lock_widening_inputs('claim', ARRAY[]::uuid[])";
    assert_eq!(
        admin(&w, unknown).await,
        "22023|episcience lock: unknown kind claim"
    );
}

/// `5059-undo.sql` refuses a second run, puts back 5058's body and takes the guard
/// off `blobs` and the lock away; `run` re-applies 5059 to the same function and
/// trigger, and no row changes. Kills: a body not restored, a trigger or the lock
/// left behind (the re-apply fails on "already exists"), an owner or a grant lost.
#[tokio::test]
async fn the_5059_undo_restores_the_guard_of_5058_and_run_reapplies_it() {
    const UNDO: &str = include_str!("../../../docs/runbooks/5059-undo.sql");
    const BEFORE: &str = include_str!("../../../migrations/5058_protocol_widening_guard.sql");
    /// Every EpiScience function (body, owner, grants, settings) and trigger.
    async fn shape(w: &World) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT oid::regprocedure::text, \
                    concat_ws('|', pg_get_functiondef(oid), proowner::regrole, proacl) \
               FROM pg_proc WHERE pronamespace = 'public'::regnamespace \
                AND proname LIKE 'episcience\\_%' \
             UNION ALL \
             SELECT tgrelid::regclass || '.' || tgname, pg_get_triggerdef(oid) || tgenabled::text \
               FROM pg_trigger WHERE NOT tgisinternal AND tgname LIKE 'tenancy\\_%' ORDER BY 1",
        )
        .fetch_all(&w.db.admin)
        .await
        .expect("shape")
    }
    async fn body(w: &World) -> String {
        sqlx::query_scalar("SELECT prosrc FROM pg_proc WHERE proname = 'episcience_block_widening'")
            .fetch_one(&w.db.admin)
            .await
            .expect("one function")
    }
    let w = world().await;
    let a = &w.db.admin;
    blob(&w, "group", None).await;
    let rows = "SELECT jsonb_agg(to_jsonb(b))::text FROM blobs b";
    let stored: String = sqlx::query_scalar(rows).fetch_one(a).await.unwrap();
    let applied = shape(&w).await;
    assert!(!BEFORE.contains(&body(&w).await), "5059's");

    assert_eq!(outcome(sqlx::raw_sql(UNDO).execute(a).await), "");
    assert!(BEFORE.contains(&body(&w).await), "restored");
    let undone = shape(&w).await;
    let gone: Vec<&str> = applied
        .iter()
        .filter(|x| undone.iter().all(|y| x.0 != y.0))
        .map(|x| x.0.as_str())
        .collect();
    assert_eq!(
        gone,
        [
            "blobs.tenancy_40_widening_guard",
            "episcience_lock_widening_inputs(text,uuid[])"
        ]
    );
    assert_eq!(undone.len() + 2, applied.len());
    let again = outcome(sqlx::raw_sql(UNDO).execute(a).await);
    assert!(again.contains("5059 is not recorded"), "{again}");

    let mut conn = ledger::connect_with(w.db.admin_options()).await.unwrap();
    let e = ledger::verify(&mut conn)
        .await
        .expect_err("5059 is pending");
    let pending = "version 5059 is embedded but not recorded (pending)";
    assert!(e.to_string().contains(pending), "{e}");
    ledger::run(&mut conn).await.expect("5059 re-applies");
    ledger::verify(&mut conn).await.expect("verify passes");
    assert_eq!(shape(&w).await, applied, "as first applied");
    let after: String = sqlx::query_scalar(rows).fetch_one(a).await.unwrap();
    assert_eq!(after, stored);
}

/// A workflow the writer cannot read is refused as one that does not exist.
/// Kills: a refusal that compares the owner first, or names the difference.
#[tokio::test]
async fn a_hidden_workflow_is_refused_as_one_that_does_not_exist() {
    let w = world().await;
    let hidden = workflow(&w.db.admin, "group", w.team).await;
    let absent = Uuid::new_v4();
    for visibility in ["group", "public"] {
        let pair = (visibility, w.stranger.personal_group);
        for wf in [hidden, absent] {
            let sql = protocol_sql(Uuid::new_v4(), &w.stranger, pair, Some(wf), None);
            let want = format!("23503|workflow {wf} is not visible");
            assert_eq!(run_as(&w, &w.stranger, &sql).await, Err(want));
        }
    }
}

/// A protocol stored before 5057 that names another group's workflow does not
/// stop the migration, stays as it is, can be edited and narrowed while its
/// group reads the workflow, and is listed by the read-only script; it cannot
/// be published again. The undo of
/// 5057 gives the older rule back. Kills: a migration that checks or changes
/// stored rows, an undo that keeps the rule, a script that misses the row or
/// lists another.
#[tokio::test]
async fn an_older_protocol_of_another_groups_workflow_is_left_and_listed() {
    const UNDO_5057: &str = include_str!("../../../docs/runbooks/5057-undo.sql");
    const UNDO_5059: &str = include_str!("../../../docs/runbooks/5059-undo.sql");
    const UNDO_5058: &str = include_str!("../../../docs/runbooks/5058-undo.sql");
    const UNDO_5056: &str = include_str!("../../../docs/runbooks/5056-undo.sql");
    const LIST: &str = include_str!("../../../docs/runbooks/5057-protocol-owners.sql");
    async fn listed<'e, E: sqlx::PgExecutor<'e>>(e: E) -> Vec<(String, Option<Uuid>)> {
        let rows = sqlx::query(LIST).fetch_all(e).await.expect("the list runs");
        rows.iter().map(|r| (r.get(0), r.get(1))).collect()
    }
    let w = world().await;
    let a = &w.db.admin;
    let theirs = w.stranger.personal_group;
    let wf = workflow(a, "public", w.team).await;
    let own = protocol(&w, &w.owner, ("public", w.team), Some(wf), None).await;
    protocol(&w, &w.stranger, ("public", theirs), None, None).await;
    assert_eq!(listed(a).await, vec![]);

    assert_eq!(outcome(sqlx::raw_sql(UNDO_5059).execute(a).await), "");
    assert_eq!(outcome(sqlx::raw_sql(UNDO_5058).execute(a).await), "");
    assert_eq!(outcome(sqlx::raw_sql(UNDO_5057).execute(a).await), "");
    let old = Uuid::new_v4();
    let sql = protocol_sql(old, &w.stranger, ("public", theirs), Some(wf), None);
    assert_eq!(run_as(&w, &w.stranger, &sql).await, Ok(1), "undone");
    let row = format!("SELECT to_jsonb(p)::text FROM protocols p WHERE id = '{old}'");
    let before: String = sqlx::query_scalar(&row).fetch_one(a).await.unwrap();
    let found = vec![("names a workflow of another group".to_string(), Some(old))];
    assert_eq!(listed(a).await, found, "at 5056");

    let mut conn = ledger::connect_with(w.db.admin_options()).await.unwrap();
    ledger::run(&mut conn).await.expect("5057 applies");
    ledger::verify(&mut conn).await.expect("verify passes");
    let after: String = sqlx::query_scalar(&row).fetch_one(a).await.unwrap();
    assert_eq!(after, before);
    assert_eq!(listed(a).await, found, "at 5057");
    // A session under row security is told that it may not see every row.
    let blind = "row security hides rows from this session".to_string();
    let mut app = bare(&w, APP_LOGIN).await;
    assert_eq!(
        listed(&mut app).await,
        [found.clone(), vec![(blind, None)]].concat()
    );

    let sql = protocol_sql(
        Uuid::new_v4(),
        &w.stranger,
        ("public", theirs),
        Some(wf),
        None,
    );
    assert_eq!(
        run_as(&w, &w.stranger, &sql).await,
        Err(OWN_WORKFLOW.into())
    );
    let set = |to: &str| format!("UPDATE protocols SET {to} WHERE id = '{old}'");
    assert_eq!(run_as(&w, &w.stranger, &set("title = 'q'")).await, Ok(1));
    let narrow = set("visibility = 'group'");
    assert_eq!(run_as(&w, &w.stranger, &narrow).await, Ok(1));
    let publish = set("visibility = 'public'");
    assert_eq!(
        run_as(&w, &w.stranger, &publish).await,
        Err(OWN_WORKFLOW.into())
    );

    // The workflow's delete takes its own group's protocol and the older one.
    let gone = format!("DELETE FROM workflows WHERE id = '{wf}'");
    assert_eq!(admin(&w, &gone).await, "");
    let left = format!("protocols WHERE id IN ('{own}', '{old}')");
    assert_eq!(all(&w, &left).await, 0);

    // Before 5056 there is no such column, and the script still runs.
    assert_eq!(outcome(sqlx::raw_sql(UNDO_5059).execute(a).await), "");
    assert_eq!(outcome(sqlx::raw_sql(UNDO_5058).execute(a).await), "");
    assert_eq!(outcome(sqlx::raw_sql(UNDO_5057).execute(a).await), "");
    assert_eq!(outcome(sqlx::raw_sql(UNDO_5056).execute(a).await), "");
    assert_eq!(listed(a).await, vec![]);
}

/// After a workflow is given to another group the read-only script lists its
/// protocols, and the statement of docs/deploy.md detaches one: it is no longer
/// listed, its group reads and edits it, and it stays when the workflow is
/// deleted. The one left as it was goes with the workflow. Kills: a documented
/// statement the guards refuse, a cascade that spares the older protocol.
#[tokio::test]
async fn the_documented_statement_detaches_a_listed_protocol() {
    const LIST: &str = include_str!("../../../docs/runbooks/5057-protocol-owners.sql");
    const DEPLOY: &str = include_str!("../../../docs/deploy.md");
    let detach = DEPLOY
        .lines()
        .find(|l| l.starts_with("UPDATE protocols SET visibility = 'group', workflow_id = NULL"))
        .expect("docs/deploy.md has the statement");
    let w = world().await;
    let a = &w.db.admin;
    let listed = || async {
        let rows = sqlx::query(LIST).fetch_all(a).await.expect("the list runs");
        let mut ids: Vec<Uuid> = rows.iter().map(|r| r.get("protocol_id")).collect();
        ids.sort();
        ids
    };
    for (protocols, given) in [
        ("public", "public"),
        ("public", "group"),
        ("group", "group"),
    ] {
        let wf = workflow(a, "public", w.team).await;
        let pair = (protocols, w.team);
        let kept = protocol(&w, &w.owner, pair, Some(wf), None).await;
        let left = protocol(&w, &w.owner, pair, Some(wf), None).await;
        assert_eq!(listed().await, Vec::<Uuid>::new());
        let theirs = w.stranger.personal_group;
        let reown = format!(
            "UPDATE workflows SET owner_group_id = '{theirs}', visibility = '{given}' \
             WHERE id = '{wf}'"
        );
        assert_eq!(admin(&w, &reown).await, "");
        let mut both = vec![kept, left];
        both.sort();
        assert_eq!(listed().await, both);

        let sql = detach.replace("<protocol_id>", &kept.to_string());
        assert_eq!(admin(&w, &sql).await, "", "{sql}");
        assert_eq!(listed().await, vec![left]);
        let row = format!("protocols WHERE id = '{kept}'");
        assert_eq!(seen(&w, &w.reader, &row).await, 1);
        assert_eq!(seen(&w, &w.stranger, &row).await, 0);
        let edit = format!("UPDATE protocols SET title = 'q' WHERE id = '{kept}'");
        assert_eq!(run_as(&w, &w.owner, &edit).await, Ok(1));

        let gone = format!("DELETE FROM workflows WHERE id = '{wf}'");
        assert_eq!(admin(&w, &gone).await, "");
        assert_eq!(all(&w, &row).await, 1);
        assert_eq!(all(&w, &format!("protocols WHERE id = '{left}'")).await, 0);
    }
}

/// A session cannot move a protocol to another workflow, nor add or remove one;
/// a privileged session can, under the same guard. Kills: the pin dropped, the
/// guard not running on a change of `workflow_id`.
#[tokio::test]
async fn the_workflow_of_a_protocol_is_fixed_for_a_session() {
    let w = world().await;
    let a = &w.db.admin;
    let mine = ("public", w.team);
    let wf = workflow(a, "public", mine.1).await;
    let group_wf = workflow(a, "group", w.team).await;
    let linked = protocol(&w, &w.owner, mine, Some(wf), None).await;
    let bare = protocol(&w, &w.owner, mine, None, None).await;
    let set =
        |to: String, p: Uuid| format!("UPDATE protocols SET workflow_id = {to} WHERE id = '{p}'");
    for sql in [set("NULL".into(), linked), set(format!("'{wf}'"), bare)] {
        let refused = run_as(&w, &w.owner, &sql).await.expect_err("pinned");
        assert!(refused.starts_with("42501|"), "{sql}: {refused}");
    }
    assert_eq!(
        admin(&w, &set(format!("'{group_wf}'"), bare)).await,
        GROUP_PROTOCOL
    );
    assert_eq!(admin(&w, &set(format!("'{wf}'"), bare)).await, "");
}

/// A workflow narrowed after the fact hides its protocols from everyone who no
/// longer reads it, and the protocols can still be narrowed after it. Kills: the
/// visibility policy dropped, a guard that also refuses narrowing.
#[tokio::test]
async fn a_narrowed_workflow_hides_its_protocols() {
    let w = world().await;
    let a = &w.db.admin;
    let wf = workflow(a, "public", w.team).await;
    let p = protocol(&w, &w.owner, ("public", w.team), Some(wf), None).await;
    let row = format!("protocols WHERE id = '{p}'");
    assert_eq!(seen(&w, &w.stranger, &row).await, 1);
    let narrow_wf = format!("UPDATE workflows SET visibility = 'group' WHERE id = '{wf}'");
    assert_eq!(admin(&w, &narrow_wf).await, "");
    assert_eq!(seen(&w, &w.stranger, &row).await, 0);
    assert_eq!(seen(&w, &w.reader, &row).await, 1);
    assert_eq!(seen(&w, &w.owner, &row).await, 1);
    let narrow = format!("UPDATE protocols SET visibility = 'group' WHERE id = '{p}'");
    assert_eq!(run_as(&w, &w.owner, &narrow).await, Ok(1));
}

/// `write` as the owner while `narrow` is under way in another transaction,
/// which commits once the write waits: whether it waited, and its outcome.
async fn write_during(w: &World, narrow: &str, write: &str) -> (bool, Result<u64, String>) {
    let a = &w.db.admin;
    let mut narrowing = a.begin().await.expect("begin");
    sqlx::query(narrow)
        .execute(&mut *narrowing)
        .await
        .expect("narrow");
    let release = async {
        let blocked =
            "SELECT EXISTS (SELECT 1 FROM pg_locks l JOIN pg_stat_activity s USING (pid) \
                        WHERE NOT l.granted AND s.datname = current_database())";
        let mut waited = false;
        for _ in 0..100 {
            waited = sqlx::query_scalar(blocked).fetch_one(a).await.unwrap();
            if waited {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        narrowing.commit().await.expect("commit");
        waited
    };
    let (done, waited) = tokio::join!(run_as(w, &w.owner, write), release);
    (waited, done)
}

/// A protocol or a link written while its workflow, or the run's hypothesis, is
/// being changed waits, and is then judged by what the change left: narrowed, or
/// given to another group. Kills: either guard reading without the lock, the
/// owner read before it.
#[tokio::test]
async fn a_write_waits_for_a_change_of_what_it_names() {
    let w = world().await;
    let a = &w.db.admin;
    let wf = workflow(a, "public", w.team).await;
    let narrow = format!("UPDATE workflows SET visibility = 'group' WHERE id = '{wf}'");
    let write = protocol_sql(Uuid::new_v4(), &w.owner, ("public", w.team), Some(wf), None);
    assert_eq!(
        write_during(&w, &narrow, &write).await,
        (true, Err(GROUP_PROTOCOL.into()))
    );
    let wf = workflow(a, "public", w.team).await;
    let theirs = w.stranger.personal_group;
    let reown = format!("UPDATE workflows SET owner_group_id = '{theirs}' WHERE id = '{wf}'");
    let write = protocol_sql(Uuid::new_v4(), &w.owner, ("public", w.team), Some(wf), None);
    assert_eq!(
        write_during(&w, &reown, &write).await,
        (true, Err(OWN_WORKFLOW.into()))
    );

    let (r, hypothesis) = run(a, &w.owner, TenancyDecl::public(w.team)).await;
    let s = sample(a, &w.owner, "public", w.team).await;
    let narrow = format!("UPDATE claims SET visibility = 'group' WHERE id = '{hypothesis}'");
    assert_eq!(
        write_during(&w, &narrow, &link_sql(r, s, "consumed")).await,
        (true, Err(GROUP_SAMPLE.into()))
    );
}

// ─── C18: a run's samples ───────────────────────────────────────────────────

/// Kills: the run guard dropped or judging one half of the pair, the inherit
/// trigger dropped, the role check dropped, a second role refused.
#[tokio::test]
async fn a_link_takes_its_samples_pair_and_a_readable_run() {
    let w = world().await;
    let a = &w.db.admin;
    let mine = w.owner.personal_group;
    let (public_run, _) = run(a, &w.owner, TenancyDecl::public(mine)).await;
    let (group_run, _) = run(a, &w.owner, TenancyDecl::group(w.team)).await;
    let team_s = sample(a, &w.owner, "group", w.team).await;
    let own_s = sample(a, &w.owner, "group", mine).await;
    let public_s = sample(a, &w.owner, "public", w.team).await;
    let strangers = sample(a, &w.stranger, "group", w.stranger.personal_group).await;
    let not_visible = |r: Uuid| Err(format!("23503|run {r} is not visible"));
    let ghost = Uuid::new_v4();
    let cases = [
        (&w.owner, public_run, team_s, "consumed", Ok(1)),
        (&w.owner, public_run, team_s, "produced", Ok(1)),
        (&w.owner, group_run, team_s, "measured", Ok(1)),
        (
            &w.owner,
            group_run,
            public_s,
            "measured",
            Err(GROUP_SAMPLE.to_string()),
        ),
        (
            &w.owner,
            group_run,
            own_s,
            "measured",
            Err(GROUP_SAMPLE.to_string()),
        ),
        (
            &w.stranger,
            group_run,
            strangers,
            "consumed",
            not_visible(group_run),
        ),
        (
            &w.stranger,
            ghost,
            strangers,
            "consumed",
            not_visible(ghost),
        ),
    ];
    for (who, r, s, role, want) in cases {
        let sql = link_sql(r, s, role);
        assert_eq!(run_as(&w, who, &sql).await, want, "{sql}");
    }
    let unknown_role = run_as(&w, &w.owner, &link_sql(public_run, team_s, "seen")).await;
    assert!(unknown_role.expect_err("role").starts_with("23514|"));
    let twice = run_as(&w, &w.owner, &link_sql(public_run, team_s, "consumed")).await;
    assert!(twice.expect_err("duplicate").starts_with("23505|"));

    // A declared pair is replaced by the sample's.
    let declared = format!(
        "INSERT INTO run_samples (run_id, sample_id, role, visibility, owner_group_id) \
         VALUES ('{public_run}', '{team_s}', 'measured', 'public', '{mine}')"
    );
    assert_eq!(run_as(&w, &w.owner, &declared).await, Ok(1));
    let inherited = format!(
        "run_samples WHERE visibility = 'group' AND owner_group_id = '{}'",
        w.team
    );
    assert_eq!(all(&w, &inherited).await, 4);
    assert_eq!(all(&w, "run_samples").await, 4);
}

/// Kills: the parent pin or the pair pin dropped.
#[tokio::test]
async fn a_link_is_fixed_for_a_session() {
    let w = world().await;
    let a = &w.db.admin;
    let mine = w.owner.personal_group;
    let (r, _) = run(a, &w.owner, TenancyDecl::public(mine)).await;
    let (r2, _) = run(a, &w.owner, TenancyDecl::public(mine)).await;
    let s = sample(a, &w.owner, "group", mine).await;
    let s2 = sample(a, &w.owner, "group", mine).await;
    link(&w, r, s, "consumed").await;
    for set in [
        format!("run_id = '{r2}'"),
        format!("sample_id = '{s2}'"),
        "visibility = 'public'".to_string(),
        format!("owner_group_id = '{}'", w.team),
    ] {
        let sql = format!("UPDATE run_samples SET {set}");
        let refused = run_as(&w, &w.owner, &sql).await.expect_err("pinned");
        assert!(refused.starts_with("42501|"), "{sql}: {refused}");
    }
    assert_eq!(run_as(&w, &w.owner, "DELETE FROM run_samples").await, Ok(1));
}

/// The links follow their sample, and a sample on a run of a group hypothesis
/// is not made public. Kills: the propagation dropped, or its refusal, or the
/// refusal extended to runs of a public hypothesis.
#[tokio::test]
async fn links_follow_their_sample() {
    let w = world().await;
    let a = &w.db.admin;
    let (public_run, _) = run(a, &w.owner, TenancyDecl::public(w.team)).await;
    let (group_run, _) = run(a, &w.owner, TenancyDecl::group(w.team)).await;
    let s = sample(a, &w.owner, "group", w.team).await;
    link(&w, public_run, s, "consumed").await;
    let publish = format!("UPDATE samples SET visibility = 'public' WHERE id = '{s}'");
    let public_links = "run_samples WHERE visibility = 'public'";
    assert_eq!(run_as(&w, &w.owner, &publish).await, Ok(1));
    assert_eq!(all(&w, public_links).await, 1);
    assert_eq!(seen(&w, &w.stranger, "run_samples").await, 1);

    let narrow = publish.replace("'public'", "'group'");
    assert_eq!(run_as(&w, &w.owner, &narrow).await, Ok(1));
    assert_eq!(all(&w, public_links).await, 0);
    assert_eq!(seen(&w, &w.stranger, "run_samples").await, 0);

    link(&w, group_run, s, "consumed").await;
    assert_eq!(
        run_as(&w, &w.owner, &publish).await,
        Err(SAMPLE_NOT_PUBLIC.into())
    );
    let forced = format!("SELECT set_config('episcience.allow_widen', 'yes', true); {publish}");
    let refused = outcome(sqlx::raw_sql(&forced).execute(a).await);
    assert_eq!(refused, SAMPLE_NOT_PUBLIC);
}

/// `verify` names a link whose pair is not its sample's. Kills: the run links
/// left out of the pair check.
#[tokio::test]
async fn verify_names_a_link_that_differs_from_its_sample() {
    let w = world().await;
    let a = &w.db.admin;
    let (r, _) = run(a, &w.owner, TenancyDecl::public(w.team)).await;
    let s = sample(a, &w.owner, "group", w.team).await;
    link(&w, r, s, "consumed").await;
    let mut conn = ledger::connect_with(w.db.admin_options()).await.unwrap();
    ledger::verify(&mut conn).await.expect("the pairs agree");
    let mut tx = a.begin().await.unwrap();
    for sql in [
        "SET LOCAL session_replication_role = replica",
        "UPDATE run_samples SET visibility = 'public'",
    ] {
        sqlx::query(sql).execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();
    let e = ledger::verify(&mut conn).await.expect_err("one differs");
    let want = format!(
        "1 run_samples rows (1 public) differ from the pair of their group parent samples {s}"
    );
    assert!(e.to_string().contains(&want), "{e}");
}

/// A hypothesis narrowed after the fact hides the run's links from everyone who
/// no longer reads it. Kills: the run visibility policy dropped.
#[tokio::test]
async fn a_narrowed_hypothesis_hides_the_runs_samples() {
    let w = world().await;
    let a = &w.db.admin;
    let (r, hypothesis) = run(a, &w.owner, TenancyDecl::public(w.team)).await;
    let s = sample(a, &w.owner, "public", w.team).await;
    link(&w, r, s, "measured").await;
    assert_eq!(seen(&w, &w.stranger, "run_samples").await, 1);
    let narrow = format!("UPDATE claims SET visibility = 'group' WHERE id = '{hypothesis}'");
    assert_eq!(admin(&w, &narrow).await, "");
    assert_eq!(seen(&w, &w.stranger, "run_samples").await, 0);
    assert_eq!(seen(&w, &w.reader, "run_samples").await, 1);
}

// ─── The undo ───────────────────────────────────────────────────────────────

/// `5056-undo.sql` refuses, changing nothing, while a run names a sample, a
/// protocol names a workflow or a predecessor is gone; then it puts back the two
/// earlier function bodies and the key on `supersedes`, and `run` re-applies
/// 5056. Kills: each refusal removed, a body or the key not restored, an object
/// left behind (the re-apply fails on "already exists").
#[tokio::test]
async fn the_5056_undo_refuses_links_and_run_reapplies_it() {
    const UNDO_5057: &str = include_str!("../../../docs/runbooks/5057-undo.sql");
    const UNDO_5059: &str = include_str!("../../../docs/runbooks/5059-undo.sql");
    const UNDO_5058: &str = include_str!("../../../docs/runbooks/5058-undo.sql");
    const UNDO: &str = include_str!("../../../docs/runbooks/5056-undo.sql");
    const BEFORE: [(&str, &str); 2] = [
        (
            "episcience_lock_readable",
            include_str!("../../../migrations/5051_attach_waits_for_its_parent.sql"),
        ),
        (
            "episcience_assert_kernel_contract",
            include_str!("../../../migrations/5054_worklist_live_memberships.sql"),
        ),
    ];
    async fn undo(w: &World) -> String {
        let mut tx = w.db.admin.begin().await.expect("begin");
        let done = outcome(sqlx::raw_sql(UNDO).execute(&mut *tx).await);
        if done.is_empty() {
            tx.commit().await.expect("commit");
        }
        done
    }
    async fn body(w: &World, name: &str) -> String {
        sqlx::query_scalar("SELECT prosrc FROM pg_proc WHERE proname = $1")
            .bind(name)
            .fetch_one(&w.db.admin)
            .await
            .expect("one function")
    }
    let w = world().await;
    let a = &w.db.admin;
    let mine = w.owner.personal_group;
    let (r, _) = run(a, &w.owner, TenancyDecl::public(mine)).await;
    let s = sample(a, &w.owner, "public", mine).await;
    link(&w, r, s, "consumed").await;
    assert!(undo(&w).await.contains("a later EpiScience migration"));
    assert_eq!(outcome(sqlx::raw_sql(UNDO_5059).execute(a).await), "");
    assert_eq!(outcome(sqlx::raw_sql(UNDO_5058).execute(a).await), "");
    assert_eq!(outcome(sqlx::raw_sql(UNDO_5057).execute(a).await), "");
    assert!(undo(&w).await.contains("runs name samples"));
    assert_eq!(admin(&w, "DELETE FROM run_samples").await, "");

    let wf = workflow(a, "public", mine).await;
    let p = protocol(&w, &w.owner, ("public", mine), Some(wf), None).await;
    let v2 = protocol(&w, &w.owner, ("public", mine), None, Some(p)).await;
    assert!(undo(&w).await.contains("protocols name workflows"));
    assert_eq!(admin(&w, "DELETE FROM workflows").await, "");
    assert!(undo(&w)
        .await
        .contains("predecessor went with its workflow"));
    let clear = format!("DELETE FROM protocols WHERE id = '{v2}'");
    assert_eq!(admin(&w, &clear).await, "");

    for (name, source) in BEFORE {
        assert!(!source.contains(&body(&w, name).await), "{name}: 5056's");
    }
    assert_eq!(undo(&w).await, "");
    for (name, source) in BEFORE {
        assert!(source.contains(&body(&w, name).await), "{name}: restored");
    }
    let key: String = sqlx::query_scalar(
        "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conname = 'protocols_supersedes_fkey'",
    )
    .fetch_one(a)
    .await
    .expect("the key is back");
    assert_eq!(key, "FOREIGN KEY (supersedes) REFERENCES protocols(id)");

    let mut conn = ledger::connect_with(w.db.admin_options()).await.unwrap();
    ledger::run(&mut conn).await.expect("5056 to 5059 re-apply");
    ledger::verify(&mut conn).await.expect("verify passes");
}

/// A database at contract v2 (every migration before 5056) refuses this build's
/// `verify`, upgrades to v4 with its rows untouched, and the undos of 5057 and
/// 5056 take it back to exactly v3 (a database where 5056 is the last one) and
/// v2, C20 included; from v3 it upgrades alone too. Then 5054 can be undone,
/// and not before. Kills: a 5056 that opens on a version v2 does not know, or a
/// 5057 on one v3 does not, a v3 or v4 that loses C20, an undo that restores
/// too little or leaves its version behind, and the undos run in the wrong
/// order.
#[tokio::test]
async fn a_v2_or_v3_database_upgrades_to_v4_and_goes_back() {
    const MIGRATION_5056: &str = include_str!("../../../migrations/5056_kernel_contract_v3.sql");
    const UNDO_5057: &str = include_str!("../../../docs/runbooks/5057-undo.sql");
    const UNDO_5059: &str = include_str!("../../../docs/runbooks/5059-undo.sql");
    const UNDO_5058: &str = include_str!("../../../docs/runbooks/5058-undo.sql");
    const UNDO_5056: &str = include_str!("../../../docs/runbooks/5056-undo.sql");
    const UNDO_5054: &str = include_str!("../../../docs/runbooks/5054-undo.sql");
    /// What kernel migration 426 brings. Only it may be missing before 5056: all
    /// of it, on a pinned kernel that is older, or nothing.
    const FROM_426: [&str; 3] = [
        "experiments row guard (kernel 426)",
        "read policy: experiments",
        "row security on and forced: experiments",
    ];
    /// What the check lists once 5056 is applied (docs/deploy.md).
    const DONE_BY_5056: [&str; 2] = [
        "key protocols_supersedes_fkey under that name",
        "no workflow_id or run_samples yet",
    ];
    async fn knows(w: &World) -> Vec<bool> {
        let mut known = Vec::new();
        for version in 1..=4 {
            let call = format!("SELECT public.episcience_assert_kernel_contract({version})");
            let e = admin(w, &call).await;
            assert!(
                e.is_empty() || e.contains("unknown contract version"),
                "v{version}: {e}"
            );
            known.push(e.is_empty());
        }
        known
    }
    async fn head(w: &World) -> i64 {
        sqlx::query_scalar("SELECT max(version) FROM episcience_meta._sqlx_migrations")
            .fetch_one(&w.db.admin)
            .await
            .expect("the ledger")
    }
    async fn rows(w: &World) -> (String, String) {
        sqlx::query_as(
            "SELECT (SELECT string_agg((to_jsonb(p) - 'workflow_id')::text, ',' ORDER BY p.id) FROM protocols p), \
                    (SELECT string_agg(s::text, ',' ORDER BY s.id) FROM samples s)",
        )
        .fetch_one(&w.db.admin)
        .await
        .expect("both tables hold a row")
    }
    /// What the pre-deploy check lists.
    async fn missing(w: &World) -> Vec<String> {
        sqlx::query_scalar(include_str!("../../../docs/runbooks/5056-check.sql"))
            .fetch_all(&w.db.admin)
            .await
            .expect("the check runs")
    }
    /// Functions, triggers, policies, constraints, columns and grants.
    async fn shape(w: &World) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT concat_ws('|', pg_get_functiondef(p.oid), p.proowner::regrole, p.proacl) \
               FROM pg_proc p WHERE p.pronamespace = 'public'::regnamespace AND p.proname LIKE 'episcience%' \
             UNION ALL SELECT concat_ws('|', pg_get_triggerdef(t.oid), t.tgenabled) FROM pg_trigger t \
              WHERE NOT t.tgisinternal AND t.tgrelid::regclass::text IN ('protocols', 'samples', 'run_samples') \
             UNION ALL SELECT concat_ws('|', tablename, policyname, permissive, cmd, qual, with_check) \
               FROM pg_policies WHERE tablename IN ('protocols', 'samples', 'run_samples') \
             UNION ALL SELECT concat_ws('|', k.conrelid::regclass, k.conname, pg_get_constraintdef(k.oid)) FROM pg_constraint k \
              WHERE k.conrelid::regclass::text IN ('protocols', 'samples', 'run_samples') \
             UNION ALL SELECT indexdef FROM pg_indexes WHERE tablename IN ('protocols', 'samples', 'run_samples') \
             UNION ALL SELECT concat_ws('|', a.attrelid::regclass, a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull, a.attacl) \
               FROM pg_attribute a WHERE a.attnum > 0 AND NOT a.attisdropped \
                AND a.attrelid::regclass::text IN ('protocols', 'samples', 'run_samples') \
             UNION ALL SELECT concat_ws('|', c.relname, c.relacl, c.relrowsecurity, c.relforcerowsecurity) \
               FROM pg_class c WHERE c.relnamespace = 'public'::regnamespace \
                AND c.relname IN ('protocols', 'samples', 'run_samples') ORDER BY 1",
        )
        .fetch_all(&w.db.admin)
        .await
        .expect("shape")
    }
    let w = world().await;
    let a = &w.db.admin;
    let at_v4 = shape(&w).await;
    let mut at_v3: Option<Vec<String>> = None;
    let mut at_v2: Option<Vec<String>> = None;
    let mine = w.owner.personal_group;
    let first = protocol(&w, &w.owner, ("public", mine), None, None).await;
    protocol(&w, &w.owner, ("public", mine), None, Some(first)).await;
    sample(a, &w.owner, "group", mine).await;
    let before = rows(&w).await;
    assert_eq!(knows(&w).await, [true, true, true, true]);
    let early = outcome(sqlx::raw_sql(UNDO_5054).execute(a).await);
    assert!(early.contains("a later EpiScience migration"), "{early}");

    for round in ["first", "again"] {
        // One step back, to a database that has 5056 and not 5057, and forward.
        for step in ["alone", "with 5056"] {
            assert_eq!(outcome(sqlx::raw_sql(UNDO_5059).execute(a).await), "");
            assert_eq!(outcome(sqlx::raw_sql(UNDO_5058).execute(a).await), "");
            assert_eq!(outcome(sqlx::raw_sql(UNDO_5057).execute(a).await), "");
            let again = outcome(sqlx::raw_sql(UNDO_5057).execute(a).await);
            assert!(again.contains("5057 is not recorded"), "{again}");
            assert_eq!(
                knows(&w).await,
                [true, true, true, false],
                "{round}, {step}"
            );
            assert_eq!(head(&w).await, 5056, "{round}, {step}");
            assert_eq!(rows(&w).await, before, "{round}, {step}: undone");
            let undone = shape(&w).await;
            assert_ne!(undone, at_v4, "{round}, {step}");
            // The three functions 5057 replaced have 5056's bodies again.
            let bodies: Vec<String> = sqlx::query_scalar(
                "SELECT prosrc FROM pg_proc WHERE proname IN \
                 ('episcience_protocol_predecessor_kept', 'episcience_assert_kernel_contract', \
                  'episcience_protocol_workflow_guard')",
            )
            .fetch_all(a)
            .await
            .expect("bodies");
            assert_eq!(bodies.len(), 3);
            for body in &bodies {
                assert!(MIGRATION_5056.contains(body.as_str()), "{body}");
            }
            assert_eq!(*at_v3.get_or_insert_with(|| undone.clone()), undone);
            let mut lacks = missing(&w).await;
            lacks.retain(|item| !FROM_426.contains(&item.as_str()));
            assert_eq!(lacks, DONE_BY_5056, "{round}, {step}");
            if step == "alone" {
                let mut conn = ledger::connect_with(w.db.admin_options()).await.unwrap();
                let e = ledger::verify(&mut conn).await.expect_err("needs v4");
                assert!(e.to_string().contains("5057"), "{e}");
                ledger::run(&mut conn).await.expect("v3 to v4");
                ledger::verify(&mut conn).await.expect("verify passes");
                assert_eq!(rows(&w).await, before, "{round}, {step}: upgraded");
                assert_eq!(shape(&w).await, at_v4, "{round}, {step}: as first applied");
            }
        }
        assert_eq!(outcome(sqlx::raw_sql(UNDO_5056).execute(a).await), "");
        assert_eq!(
            knows(&w).await,
            [true, true, false, false],
            "{round}: at v2"
        );
        assert_eq!(head(&w).await, 5054, "{round}");
        assert_eq!(rows(&w).await, before, "{round}: undone");
        let undone = shape(&w).await;
        assert_eq!(*at_v2.get_or_insert_with(|| undone.clone()), undone);
        let lacks = missing(&w).await;
        assert!(lacks.is_empty() || lacks == FROM_426, "{round}: {lacks:?}");
        let mut conn = ledger::connect_with(w.db.admin_options()).await.unwrap();
        assert!(
            ledger::verify(&mut conn).await.is_err(),
            "{round}: this build needs v4"
        );
        ledger::run(&mut conn).await.expect("v2 to v4");
        ledger::verify(&mut conn).await.expect("verify passes");
        assert_eq!(knows(&w).await, [true, true, true, true], "{round}: at v4");
        assert_eq!(head(&w).await, 5059, "{round}");
        assert_eq!(rows(&w).await, before, "{round}: upgraded");
        assert_eq!(shape(&w).await, at_v4, "{round}: as first applied");
    }

    // v2 still means C20 after the undos, and 5054's own undo comes next.
    assert_eq!(outcome(sqlx::raw_sql(UNDO_5059).execute(a).await), "");
    assert_eq!(outcome(sqlx::raw_sql(UNDO_5058).execute(a).await), "");
    assert_eq!(outcome(sqlx::raw_sql(UNDO_5057).execute(a).await), "");
    assert_eq!(outcome(sqlx::raw_sql(UNDO_5056).execute(a).await), "");
    assert_eq!(outcome(sqlx::raw_sql(UNDO_5054).execute(a).await), "");
    assert_eq!(knows(&w).await, [true, false, false, false], "at v1");
}
