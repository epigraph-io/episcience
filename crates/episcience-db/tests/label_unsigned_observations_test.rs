//! `docs/runbooks/label-unsigned-observations.sql` and its undo: which claims
//! the census counts, that nothing is written without the apply flag and the
//! dry run's census, and what an apply writes and the undo takes back.
//!
//! Run through `scripts/e1-test-db.sh <batch> -- cargo test --test label_unsigned_observations_test`.

mod support;

use std::collections::BTreeMap;

use epigraph_core::TenancyDecl;
use episcience_db::repos::sample::SampleRepository;
use sqlx::postgres::PgConnectOptions;
use sqlx::{Connection, PgConnection, PgPool, Row};
use support::{principal, Principal, TestDb, APP_LOGIN, MAINT_LOGIN};
use uuid::Uuid;

const LABEL: &str = include_str!("../../../docs/runbooks/label-unsigned-observations.sql");
const UNDO: &str = include_str!("../../../docs/runbooks/label-unsigned-observations-undo.sql");

type Report = BTreeMap<String, String>;

/// Runs a runbook on a connection of its own, as `psql` with `PGOPTIONS` would.
async fn run(
    opts: PgConnectOptions,
    sql: &'static str,
    settings: &[(&str, &str)],
) -> Result<Report, String> {
    let mut c = PgConnection::connect_with(&opts.options(settings.iter().copied()))
        .await
        .expect("connect");
    let rows = sqlx::raw_sql(sql)
        .fetch_all(&mut c)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(d) => d.message().to_string(),
            e => e.to_string(),
        })?;
    Ok(rows
        .iter()
        .map(|r| {
            (
                r.get::<String, _>("measure").trim().to_string(),
                r.get("value"),
            )
        })
        .collect())
}

async fn dry_run(db: &TestDb) -> Report {
    run(db.admin_options(), LABEL, &[]).await.expect("dry run")
}

async fn apply(db: &TestDb, census: &str) -> Result<Report, String> {
    let settings = [
        ("observation_label.apply", "on"),
        ("observation_label.census", census),
    ];
    run(db.admin_options(), LABEL, &settings).await
}

fn count(r: &Report, measure: &str) -> i64 {
    r.get(measure)
        .unwrap_or_else(|| panic!("no {measure:?} in {r:?}"))
        .parse()
        .expect("a count")
}

async fn sample(pool: &PgPool, by: &Principal, visibility: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO samples (id, name, sample_type, prepared_by, content_hash, owner_group_id, \
                              visibility) \
         VALUES ($1, 's', 'chemical', $2, decode(md5($1::text) || md5($1::text), 'hex'), $3, $4)",
    )
    .bind(id)
    .bind(by.agent)
    .bind(by.personal_group)
    .bind(visibility)
    .execute(pool)
    .await
    .expect("sample");
    id
}

fn decl(by: &Principal, visibility: &str) -> TenancyDecl {
    match visibility {
        "public" => TenancyDecl::public(by.personal_group),
        _ => TenancyDecl::group(by.personal_group),
    }
}

/// An observation as it was stored before they were signed: an unsigned claim
/// and its link, no evidence.
async fn old_observation(
    pool: &PgPool,
    by: &Principal,
    sample: Uuid,
    visibility: &str,
    text: &str,
) -> Uuid {
    let claim = support::claim(pool, by.agent, text, 0.5, decl(by, visibility)).await;
    SampleRepository::link_claim(pool, sample, claim, "measurement")
        .await
        .expect("link");
    claim
}

/// Every claim whole, but for the two columns a label change moves.
async fn claims_but_labels(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT (to_jsonb(c) - 'labels' - 'updated_at')::text FROM claims c ORDER BY c.id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn labels(pool: &PgPool) -> BTreeMap<Uuid, Vec<String>> {
    sqlx::query_as::<_, (Uuid, Vec<String>)>("SELECT id, labels FROM claims")
        .fetch_all(pool)
        .await
        .unwrap()
        .into_iter()
        .collect()
}

async fn events(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM security_events WHERE event_type LIKE 'episcience.maint.%'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

struct Fixture {
    public: Uuid,
    group: Uuid,
    retired: Uuid,
    already: Uuid,
    signed: Uuid,
    reused: Uuid,
    unlinked: Uuid,
}

async fn fixture(db: &TestDb) -> Fixture {
    let pool = &db.admin;
    let (a, b) = (principal(pool, "a").await, principal(pool, "b").await);
    let open = sample(pool, &a, "public").await;
    let closed = sample(pool, &b, "group").await;

    let public = old_observation(pool, &a, open, "public", "old public").await;
    sqlx::query("UPDATE claims SET labels = '{zeta,alpha}' WHERE id = $1")
        .bind(public)
        .execute(pool)
        .await
        .unwrap();
    // Linked to a second sample too: still one claim.
    let second = sample(pool, &a, "public").await;
    SampleRepository::link_claim(pool, second, public, "observation")
        .await
        .unwrap();
    let group = old_observation(pool, &b, closed, "group", "old group").await;
    let retired = old_observation(pool, &a, open, "public", "old retired").await;
    sqlx::query("UPDATE claims SET is_current = false WHERE id = $1")
        .bind(retired)
        .execute(pool)
        .await
        .unwrap();
    let already = old_observation(pool, &a, open, "public", "old labelled").await;
    sqlx::query("UPDATE claims SET labels = '{legacy-unsigned}' WHERE id = $1")
        .bind(already)
        .execute(pool)
        .await
        .unwrap();

    let signer = support::record_signer(&support::app_db_for(pool).await)
        .await
        .unwrap();
    let mut c = pool.acquire().await.unwrap();
    let signed = SampleRepository::add_observation(
        &mut c,
        open,
        a.agent,
        "new",
        "measurement",
        decl(&a, "public"),
        &signer,
    )
    .await
    .expect("signed observation")
    .claim_id;
    // A signed repeat of an old observation: the claim stays unsigned.
    let again = SampleRepository::add_observation(
        &mut c,
        open,
        a.agent,
        "old public",
        "measurement",
        decl(&a, "public"),
        &signer,
    )
    .await
    .expect("repeat")
    .claim_id;
    assert_eq!(again, public);

    let reused = support::claim(pool, a.agent, "from a paper", 0.5, decl(&a, "public")).await;
    sqlx::query("UPDATE claims SET created_at = created_at - interval '1 day' WHERE id = $1")
        .bind(reused)
        .execute(pool)
        .await
        .unwrap();
    SampleRepository::link_claim(pool, open, reused, "observation")
        .await
        .unwrap();
    let unlinked = support::claim(pool, a.agent, "no sample", 0.5, decl(&a, "public")).await;
    Fixture {
        public,
        group,
        retired,
        already,
        signed,
        reused,
        unlinked,
    }
}

/// Kills: a dry run that writes, a group row left out of the count, a claim
/// counted once per link, a signed, reused or unlinked claim labelled, a label
/// set overwritten, an apply that touches another column, an undo that strips
/// a label the apply did not write or that runs twice.
#[tokio::test]
async fn the_census_the_apply_and_the_undo() {
    let db = TestDb::fresh().await;
    let f = fixture(&db).await;
    let (before, rows) = (labels(&db.admin).await, claims_but_labels(&db.admin).await);

    let dry = dry_run(&db).await;
    assert_eq!(dry["mode"], "dry run");
    for (measure, want) in [
        ("observation links", 7),
        ("claims signed", 1),
        ("claims unsigned", 5),
        ("unsigned, reused (left alone)", 1),
        ("unsigned, written by an observation", 4),
        ("public", 3),
        ("group", 1),
        ("retired", 1),
        ("with signed evidence added since", 1),
        ("authors", 2),
        ("labelled before this run", 1),
        ("to label", 3),
    ] {
        assert_eq!(count(&dry, measure), want, "{measure}");
    }
    assert_eq!(labels(&db.admin).await, before, "a dry run writes nothing");
    assert_eq!(events(&db.admin).await, 0);

    let done = apply(&db, &dry["census"]).await.expect("apply");
    assert_eq!(done["mode"], "applied");
    assert_eq!(count(&done, "labelled by this run"), 3);
    let mut want = before.clone();
    want.insert(
        f.public,
        ["alpha", "legacy-unsigned", "zeta"]
            .map(String::from)
            .to_vec(),
    );
    want.insert(f.group, vec!["legacy-unsigned".into()]);
    want.insert(f.retired, vec!["legacy-unsigned".into()]);
    let after = labels(&db.admin).await;
    assert_eq!(after, want);
    for untouched in [f.signed, f.reused, f.unlinked] {
        assert!(!after[&untouched].contains(&"legacy-unsigned".to_string()));
    }
    assert_eq!(claims_but_labels(&db.admin).await, rows);
    assert_eq!(events(&db.admin).await, 1, "one audit row");

    let again = dry_run(&db).await;
    assert_eq!(count(&again, "labelled before this run"), 4);
    assert_eq!(count(&again, "to label"), 0);
    apply(&db, &again["census"]).await.expect("nothing left");
    assert_eq!(events(&db.admin).await, 1, "an empty apply writes nothing");

    run(db.admin_options(), UNDO, &[]).await.expect("undo");
    let mut want = before.clone();
    want.insert(f.public, ["alpha", "zeta"].map(String::from).to_vec());
    let undone = labels(&db.admin).await;
    assert_eq!(undone, want);
    assert_eq!(undone[&f.already], ["legacy-unsigned"]);
    assert_eq!(events(&db.admin).await, 2);
    // A label someone adds after the undo is theirs.
    sqlx::query("UPDATE claims SET labels = '{legacy-unsigned}' WHERE id = $1")
        .bind(f.group)
        .execute(&db.admin)
        .await
        .unwrap();
    run(db.admin_options(), UNDO, &[])
        .await
        .expect("second undo");
    assert_eq!(labels(&db.admin).await[&f.group], ["legacy-unsigned"]);
    assert_eq!(events(&db.admin).await, 2);
}

/// Kills: an apply without a dry run, with a census the set has outgrown, or
/// on a mistyped flag; and a census taken by a session row security filters,
/// which would report too few and look complete.
#[tokio::test]
async fn refusals_write_nothing() {
    let db = TestDb::fresh().await;
    let f = fixture(&db).await;
    let census = dry_run(&db).await["census"].clone();

    let e = apply(&db, "").await.expect_err("no census");
    assert!(e.contains("nothing written"), "{e}");
    let by = principal(&db.admin, "late").await;
    let s = sample(&db.admin, &by, "public").await;
    old_observation(&db.admin, &by, s, "public", "one more").await;
    let before = labels(&db.admin).await;
    let e = apply(&db, &census).await.expect_err("stale census");
    assert!(e.contains("nothing written"), "{e}");
    let e = run(
        db.admin_options(),
        LABEL,
        &[("observation_label.apply", "yes")],
    )
    .await
    .expect_err("mistyped flag");
    assert!(e.contains("must be on or off"), "{e}");
    for login in [APP_LOGIN, MAINT_LOGIN] {
        for sql in [LABEL, UNDO] {
            let e = run(db.login_options(login), sql, &[])
                .await
                .expect_err("a filtered session");
            assert!(e.contains("cannot see every claim"), "{e}");
        }
    }
    assert_eq!(labels(&db.admin).await, before);
    assert!(before[&f.group].is_empty());
    assert_eq!(events(&db.admin).await, 0);
}
