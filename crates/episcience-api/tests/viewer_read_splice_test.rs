//! T-R4s: EpiScience's own reads of kernel `claims` apply the kernel's viewer
//! predicate (the `/* {VISIBILITY:c} */` splice), at the splice level: the
//! process still reads on a row-level-security-bypassing role, so the splice is
//! the only thing that hides another owner's group-owned claim.
//!
//! Cast (fresh template clone per test): H1 and H2, each with its personal
//! group. H1 authors a PUBLIC claim and a GROUP claim owned by H1's personal
//! group; H2 authors a PUBLIC claim. All three carry the same unique search
//! word and label. Kernel semantics: H1 reads all three; H2 reads the two
//! public ones and never H1's group claim.
//!
//! This replaces batch E1a's interim own-authored-only filter (T-R0), which
//! also hid PUBLIC claims by other authors.
#[path = "../../episcience-db/tests/support/mod.rs"]
mod testdb;

use axum::http::header::{HeaderName, HeaderValue, AUTHORIZATION};
use axum::http::StatusCode;
use axum_test::{TestResponse, TestServer};
use chrono::{DateTime, Utc};
use epigraph_core::TenancyDecl;
use epigraph_crypto::ContentHasher;
use epigraph_embeddings::{EmbeddingConfig, EmbeddingService, MockProvider};
use episcience_api::mcp::countersigns::CountersignArgs;
use episcience_api::mcp::list_countersignatures::ListCountersignaturesArgs;
use episcience_api::mcp::EpiscienceServer;
use episcience_api::middleware::{AuthContext, JwtConfig};
use episcience_api::state::ElnState;
use episcience_db::NotebookRepository;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::Extensions;
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use testdb::{Principal, TestDb};
use uuid::Uuid;

#[path = "support/token.rs"]
mod token;
use token::{jwt_secret_bytes, mint_test_jwt};

fn bearer(token: &str) -> (HeaderName, HeaderValue) {
    (
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}")).expect("bearer header"),
    )
}

async fn rest_server(pool: PgPool) -> TestServer {
    let embedder: Arc<dyn EmbeddingService> =
        Arc::new(MockProvider::new(EmbeddingConfig::openai(1536)));
    let state = ElnState {
        db: testdb::app_db_for(&pool).await,
        record_signer: None,
        blob_dir: std::env::temp_dir().join("episcience-viewer-splice-blobs"),
        jwt_config: Arc::new(JwtConfig::from_secret(&jwt_secret_bytes())),
        max_upload_bytes: 1024,
        embedder,
    };
    TestServer::new(episcience_api::create_router(state)).expect("build TestServer")
}

/// A letters-only word no English stemmer rewrites and no other test uses.
fn unique_word() -> String {
    Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .map(|c| match c.to_digit(16) {
            Some(d) => (b'k' + d as u8) as char,
            None => c,
        })
        .collect()
}

struct Seeded {
    id: Uuid,
    content: String,
    truth_value: f64,
    created_at: DateTime<Utc>,
}

/// A declared claim (kernel repository) carrying `label`, read back for the
/// export hash.
async fn seed(
    pool: &PgPool,
    author: Uuid,
    word: &str,
    label: &str,
    decl: TenancyDecl,
    tag: &str,
) -> Seeded {
    let content = format!("viewer splice observation {word} {tag}");
    let id = testdb::claim(pool, author, &content, 0.7, decl).await;
    let (truth_value, created_at): (f64, DateTime<Utc>) = sqlx::query_as(
        "UPDATE claims SET labels = ARRAY[$2] WHERE id = $1 RETURNING truth_value, created_at",
    )
    .bind(id)
    .bind(label)
    .fetch_one(pool)
    .await
    .expect("label the fixture claim");
    Seeded {
        id,
        content,
        truth_value,
        created_at,
    }
}

/// The export route's integrity hash for exactly `entries`, in export order
/// (`created_at` ascending).
fn export_hash(entries: &mut [&Seeded]) -> String {
    entries.sort_by_key(|e| e.created_at);
    let mut input = String::new();
    for e in entries.iter() {
        input.push_str(&e.id.to_string());
        input.push_str(&e.content);
        input.push_str(&e.truth_value.to_string());
        input.push_str(&e.created_at.to_rfc3339());
    }
    hex::encode(ContentHasher::hash(input.as_bytes()))
}

struct Cast {
    h1: Principal,
    h2: Principal,
    word: String,
    label: String,
    h1_public: Seeded,
    h1_group: Seeded,
    h2_public: Seeded,
}

async fn cast(pool: &PgPool) -> Cast {
    let h1 = testdb::principal(pool, "h1").await;
    let h2 = testdb::principal(pool, "h2").await;
    let word = unique_word();
    let label = format!("t-r4s-{word}");
    let h1_public = seed(
        pool,
        h1.agent,
        &word,
        &label,
        TenancyDecl::public(h1.personal_group),
        "h1-public",
    )
    .await;
    let h1_group = seed(
        pool,
        h1.agent,
        &word,
        &label,
        TenancyDecl::group(h1.personal_group),
        "h1-group",
    )
    .await;
    let h2_public = seed(
        pool,
        h2.agent,
        &word,
        &label,
        TenancyDecl::public(h2.personal_group),
        "h2-public",
    )
    .await;
    assert_eq!(
        testdb::claim_pair(pool, h1_group.id).await,
        ("group".to_string(), h1.personal_group),
        "the private fixture must really be group-owned, or every exclusion below is vacuous"
    );
    Cast {
        h1,
        h2,
        word,
        label,
        h1_public,
        h1_group,
        h2_public,
    }
}

async fn search_ids(server: &TestServer, agent: Uuid, word: &str) -> Vec<Uuid> {
    let (n, v) = bearer(&mint_test_jwt(agent));
    let resp = server
        .get("/api/v1/eln/search/fulltext")
        .add_query_param("q", word)
        .add_header(n, v)
        .await;
    assert_eq!(resp.status_code(), StatusCode::OK);
    let mut ids: Vec<Uuid> = resp
        .json::<serde_json::Value>()
        .as_array()
        .expect("array")
        .iter()
        .map(|h| h["claim_id"].as_str().unwrap().parse().unwrap())
        .collect();
    ids.sort();
    ids
}

async fn export_hash_for(server: &TestServer, agent: Uuid, label: &str) -> String {
    let today = Utc::now().date_naive();
    let (n, v) = bearer(&mint_test_jwt(agent));
    let resp = server
        .get("/api/v1/eln/export/notebook.pdf")
        .add_query_param("from", today.pred_opt().unwrap().to_string())
        .add_query_param("to", today.succ_opt().unwrap().to_string())
        .add_query_param("label", label)
        .add_header(n, v)
        .await;
    assert_eq!(resp.status_code(), StatusCode::OK);
    resp.headers()
        .get("x-content-hash")
        .expect("x-content-hash header")
        .to_str()
        .unwrap()
        .to_string()
}

// T-R4s (search). Kills: dropping the splice (or its group bind) from
// `NotebookRepository::fulltext_search` (H2 would see H1's group claim), and
// restoring E1a's own-authored filter (H1 would lose H2's public claim).
#[tokio::test]
async fn fulltext_search_returns_what_the_kernel_would_show_the_caller() {
    let db = TestDb::fresh().await;
    let c = cast(&db.admin).await;
    let server = rest_server(db.admin.clone()).await;

    let mut all = vec![c.h1_public.id, c.h1_group.id, c.h2_public.id];
    all.sort();
    assert_eq!(search_ids(&server, c.h1.agent, &c.word).await, all);

    let mut public = vec![c.h1_public.id, c.h2_public.id];
    public.sort();
    let h2_hits = search_ids(&server, c.h2.agent, &c.word).await;
    assert_eq!(h2_hits, public);
    assert!(!h2_hits.contains(&c.h1_group.id));
}

async fn search(server: &TestServer, agent: Uuid, params: &[(&str, &str)]) -> TestResponse {
    let (n, v) = bearer(&mint_test_jwt(agent));
    let mut req = server.get("/api/v1/eln/search/fulltext").add_header(n, v);
    for (k, val) in params {
        req = req.add_query_param(k, val);
    }
    req.await
}

/// A claim that is no longer current is left out of a search unless the caller
/// asks for it, and is then marked; its replacement is neither. Kills: the
/// `is_current` condition dropped, the flag inverted, and the opt-in ignored.
#[tokio::test]
async fn fulltext_search_leaves_out_retired_claims_unless_asked() {
    let db = TestDb::fresh().await;
    let c = cast(&db.admin).await;
    let server = rest_server(db.admin.clone()).await;
    // As a supersede leaves the pair: the newer claim points at the older one,
    // which stops being current.
    sqlx::query("UPDATE claims SET is_current = false WHERE id = $1")
        .bind(c.h1_public.id)
        .execute(&db.admin)
        .await
        .unwrap();
    sqlx::query("UPDATE claims SET supersedes = $1 WHERE id = $2")
        .bind(c.h1_public.id)
        .bind(c.h1_group.id)
        .execute(&db.admin)
        .await
        .unwrap();

    let marks = |resp: TestResponse| {
        assert_eq!(resp.status_code(), StatusCode::OK);
        let mut out: Vec<(Uuid, bool)> = resp
            .json::<Vec<serde_json::Value>>()
            .iter()
            .map(|h| {
                (
                    h["claim_id"].as_str().unwrap().parse().unwrap(),
                    h["retired"].as_bool().expect("retired is a boolean"),
                )
            })
            .collect();
        out.sort();
        out
    };
    let mut current = vec![(c.h1_group.id, false), (c.h2_public.id, false)];
    current.sort();
    assert_eq!(
        marks(search(&server, c.h1.agent, &[("q", &c.word)]).await),
        current
    );
    let mut all = current;
    all.push((c.h1_public.id, true));
    all.sort();
    assert_eq!(
        marks(
            search(
                &server,
                c.h1.agent,
                &[("q", &c.word), ("include_retired", "true")]
            )
            .await
        ),
        all
    );
}

/// A limit below 1 answers one hit and one above the maximum answers the
/// maximum. Kills: a negative LIMIT reaching Postgres (500), and no maximum.
#[tokio::test]
async fn fulltext_search_clamps_its_limit() {
    let db = TestDb::fresh().await;
    let c = cast(&db.admin).await;
    let server = rest_server(db.admin.clone()).await;
    copy_claim(&db.admin, c.h1_public.id, "clamp", 101, "now()").await;
    for (limit, want) in [("-1", 1), ("0", 1), ("100000", 100)] {
        let resp = search(&server, c.h1.agent, &[("q", "copy"), ("limit", limit)]).await;
        assert_eq!(resp.status_code(), StatusCode::OK, "limit {limit}");
        assert_eq!(
            resp.json::<Vec<serde_json::Value>>().len(),
            want,
            "limit {limit}"
        );
    }
}

/// A search that cannot finish is stopped at its own time limit and answered
/// 503, and the limit does not stay on the connection. Kills: no time limit
/// (the request hangs until the lock goes), a limit set outside a transaction
/// (it does nothing), and one left on the pooled session.
#[tokio::test]
async fn a_fulltext_search_is_stopped_at_its_time_limit() {
    let db = TestDb::fresh().await;
    let c = cast(&db.admin).await;
    let server = rest_server(db.admin.clone()).await;

    let mut lock = db.admin.begin().await.unwrap();
    sqlx::query("LOCK TABLE claims IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let limit = Duration::from_millis(NotebookRepository::SEARCH_TIMEOUT_MS.into());
    let resp = tokio::time::timeout(limit * 3, search(&server, c.h1.agent, &[("q", &c.word)]))
        .await
        .expect("the search ends by itself while the table is locked");
    assert_eq!(resp.status_code(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(resp.text().contains("took too long"), "{}", resp.text());
    lock.rollback().await.unwrap();

    let app = testdb::app_db_for(&db.admin).await;
    let viewer = testdb::viewer_of(&db.admin, c.h1.agent).await;
    let mut conn = app.read_as(&viewer).await.unwrap();
    let setting = "SELECT current_setting('statement_timeout')";
    let before: String = sqlx::query_scalar(setting)
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    let hits = NotebookRepository::fulltext_search(&mut conn, &viewer, &c.word, false, 10)
        .await
        .unwrap();
    assert_eq!(hits.len(), 3, "the search runs once the lock is gone");
    let after: String = sqlx::query_scalar(setting)
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    assert_eq!(after, before);
}

/// The export keeps a retired claim, and its hash covers the mark: retiring
/// one changes the hash of the export, and nothing else about it does. Kills:
/// the export dropping retired claims, and the route never reading the flag.
#[tokio::test]
async fn notebook_export_keeps_and_marks_a_retired_claim() {
    let db = TestDb::fresh().await;
    let c = cast(&db.admin).await;
    let server = rest_server(db.admin.clone()).await;
    sqlx::query("UPDATE claims SET is_current = false WHERE id = $1")
        .bind(c.h1_public.id)
        .execute(&db.admin)
        .await
        .unwrap();
    let mut entries = [&c.h1_public, &c.h2_public];
    entries.sort_by_key(|e| e.created_at);
    let mut input = String::new();
    for e in entries {
        input.push_str(&e.id.to_string());
        input.push_str(&e.content);
        input.push_str(&e.truth_value.to_string());
        input.push_str(&e.created_at.to_rfc3339());
        if e.id == c.h1_public.id {
            input.push_str("RETIRED: superseded, retracted or a duplicate; not the current record");
        }
    }
    assert_eq!(
        export_hash_for(&server, c.h2.agent, &c.label).await,
        hex::encode(ContentHasher::hash(input.as_bytes()))
    );
}

/// `n` public claims copied from claim `like` (author, owner), each with its
/// own text, labelled `label` and created at the SQL expression `created_at`.
async fn copy_claim(pool: &PgPool, like: Uuid, label: &str, n: i32, created_at: &str) {
    let sql = format!(
        "INSERT INTO claims (id, content, content_hash, truth_value, agent_id, labels, created_at, \
                             visibility, owner_group_id) \
         SELECT x.id, 'copy ' || x.id, sha256(x.id::text::bytea), c.truth_value, c.agent_id, \
                ARRAY[$2], {created_at}, c.visibility, c.owner_group_id \
           FROM claims c, (SELECT gen_random_uuid() AS id FROM generate_series(1, $3)) x \
          WHERE c.id = $1"
    );
    let r = sqlx::query(&sql)
        .bind(like)
        .bind(label)
        .bind(n)
        .execute(pool)
        .await
        .expect("copy claims");
    assert_eq!(r.rows_affected(), u64::try_from(n).unwrap());
}

/// An export of more claims than one holds is refused with what to do, never
/// cut short; exactly the maximum is served. Kills: a silent LIMIT, and a cap
/// off by one.
#[tokio::test]
async fn notebook_export_refuses_more_claims_than_it_holds() {
    let db = TestDb::fresh().await;
    let c = cast(&db.admin).await;
    let server = rest_server(db.admin.clone()).await;
    copy_claim(&db.admin, c.h1_public.id, "bulk", 1001, "now()").await;
    let today = Utc::now().date_naive();
    let export = || async {
        let (n, v) = bearer(&mint_test_jwt(c.h1.agent));
        server
            .get("/api/v1/eln/export/notebook.pdf")
            .add_query_param("from", today.pred_opt().unwrap().to_string())
            .add_query_param("to", today.succ_opt().unwrap().to_string())
            .add_query_param("label", "bulk")
            .add_header(n, v)
            .await
    };
    let resp = export().await;
    assert_eq!(resp.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        resp.text().contains("more than 1000 claims"),
        "{}",
        resp.text()
    );
    sqlx::query("UPDATE claims SET labels = '{}' WHERE id = (SELECT id FROM claims WHERE 'bulk' = ANY(labels) LIMIT 1)")
        .execute(&db.admin)
        .await
        .unwrap();
    assert_eq!(export().await.status_code(), StatusCode::OK);
}

/// A claim from the last second of a day is in that day's export and not in
/// the next day's. Kills: an end of 23:59:59, and an inclusive end.
#[tokio::test]
async fn notebook_export_covers_the_whole_last_day() {
    let db = TestDb::fresh().await;
    let c = cast(&db.admin).await;
    let server = rest_server(db.admin.clone()).await;
    copy_claim(
        &db.admin,
        c.h1_public.id,
        "late",
        1,
        "'2026-03-01 23:59:59.5+00'",
    )
    .await;
    copy_claim(
        &db.admin,
        c.h1_public.id,
        "late",
        1,
        "'2026-03-03 00:00:00+00'",
    )
    .await;
    let empty = hex::encode(ContentHasher::hash(b""));
    for (day, has_claim) in [("2026-03-01", true), ("2026-03-02", false)] {
        let (n, v) = bearer(&mint_test_jwt(c.h1.agent));
        let resp = server
            .get("/api/v1/eln/export/notebook.pdf")
            .add_query_param("from", day)
            .add_query_param("to", day)
            .add_query_param("label", "late")
            .add_header(n, v)
            .await;
        assert_eq!(resp.status_code(), StatusCode::OK);
        let hash = resp
            .headers()
            .get("x-content-hash")
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(hash != empty, has_claim, "{day}");
    }
}

// T-R4s (export). Kills: dropping the splice from the notebook export, or
// restoring E1a's own-authored filter.
#[tokio::test]
async fn notebook_export_covers_what_the_kernel_would_show_the_caller() {
    let db = TestDb::fresh().await;
    let c = cast(&db.admin).await;
    let server = rest_server(db.admin.clone()).await;

    assert_eq!(
        export_hash_for(&server, c.h1.agent, &c.label).await,
        export_hash(&mut [&c.h1_public, &c.h1_group, &c.h2_public]),
        "H1's export covers its own claims and H2's public one"
    );
    let h2 = export_hash_for(&server, c.h2.agent, &c.label).await;
    assert_eq!(
        h2,
        export_hash(&mut [&c.h1_public, &c.h2_public]),
        "H2's export covers the two public claims only"
    );
    assert_ne!(
        h2,
        export_hash(&mut [&c.h1_public, &c.h1_group, &c.h2_public])
    );
}

// T-R4s (REST countersign reads). A claim the caller cannot read is 404 on
// the countersign create, list and verify routes, exactly like an absent
// claim; the owner gets past the claim read. Kills: reverting any of the
// three routes to an unspliced `SELECT content FROM claims`.
#[tokio::test]
async fn countersign_routes_treat_an_invisible_claim_as_absent() {
    let db = TestDb::fresh().await;
    let c = cast(&db.admin).await;
    let server = rest_server(db.admin.clone()).await;
    let path = |id: Uuid| format!("/api/v1/eln/claims/{id}/countersignatures");

    for (agent, want) in [
        (c.h2.agent, StatusCode::NOT_FOUND),
        (c.h1.agent, StatusCode::OK),
    ] {
        for suffix in ["", "/verify"] {
            let (n, v) = bearer(&mint_test_jwt(agent));
            let resp = server
                .get(&format!("{}{suffix}", path(c.h1_group.id)))
                .add_header(n, v)
                .await;
            assert_eq!(resp.status_code(), want, "GET countersignatures{suffix}");
        }
    }

    // Create: H2 signing H1's group claim is refused at the claim read (404)
    // before any signature check; an absent claim answers the same.
    for claim in [c.h1_group.id, Uuid::now_v7()] {
        let (n, v) = bearer(&mint_test_jwt(c.h2.agent));
        let resp = server
            .post("/api/v1/eln/countersign")
            .add_header(n, v)
            .json(&serde_json::json!({
                "claim_id": claim,
                "signer_id": c.h2.agent,
                "signature_meaning": "witnessed",
                "signature_hex": "00".repeat(64),
                "public_key_hex": "00".repeat(32),
            }))
            .await;
        assert_eq!(resp.status_code(), StatusCode::NOT_FOUND);
    }
    // The owner passes the claim read (whatever the dummy signature then
    // does): proof the 404 above is the viewer's doing.
    let (n, v) = bearer(&mint_test_jwt(c.h1.agent));
    let resp = server
        .post("/api/v1/eln/countersign")
        .add_header(n, v)
        .json(&serde_json::json!({
            "claim_id": c.h1_group.id,
            "signer_id": c.h1.agent,
            "signature_meaning": "witnessed",
            "signature_hex": "00".repeat(64),
            "public_key_hex": "00".repeat(32),
        }))
        .await;
    assert_ne!(resp.status_code(), StatusCode::NOT_FOUND);
}

async fn as_caller(server: &EpiscienceServer, agent: Uuid) -> Extensions {
    let mut ext = Extensions::new();
    server
        .attach_caller(
            &mut ext,
            AuthContext {
                agent_id: agent,
                client_id: Uuid::new_v4(),
                owner_id: None,
                client_type: "human".to_string(),
                scopes: vec!["claims:read".to_string(), "claims:write".to_string()],
                token_jti: None,
                token_exp: None,
            },
        )
        .await
        .expect("the caller resolves (call_tool's own step)");
    ext
}

// T-R4s (MCP countersign reads). `list_countersignatures` and `countersign`
// report an invisible claim as not found, and serve the owner. Kills:
// reverting either MCP claim read to an unspliced lookup (or dropping it).
#[tokio::test]
async fn mcp_list_countersignatures_treats_an_invisible_claim_as_absent() {
    let db = TestDb::fresh().await;
    let c = cast(&db.admin).await;
    let embedder: Arc<dyn EmbeddingService> =
        Arc::new(MockProvider::new(EmbeddingConfig::openai(1536)));
    let server = EpiscienceServer::new(
        testdb::app_db_for(&db.admin).await,
        embedder,
        std::env::temp_dir().join(format!("episcience-splice-{}", Uuid::now_v7())),
        1024,
    );
    let args = || {
        Parameters(ListCountersignaturesArgs {
            claim_id: c.h1_group.id,
        })
    };
    let refused = server
        .list_countersignatures(args(), as_caller(&server, c.h2.agent).await)
        .await
        .expect_err("H2 cannot read H1's group claim");
    assert!(refused.message.contains("not found"), "{}", refused.message);
    server
        .list_countersignatures(args(), as_caller(&server, c.h1.agent).await)
        .await
        .expect("the owner lists the countersignatures of its own claim");

    // `countersign`: the claim read is refused as "not found" for H2 before
    // any signature check.
    let sign = || {
        Parameters(CountersignArgs {
            claim_id: c.h1_group.id,
            signature_meaning: "witnessed".to_string(),
            signature_hex: "00".repeat(64),
            public_key_hex: Some("00".repeat(32)),
            signer_id: None,
        })
    };
    let refused = server
        .countersign(sign(), as_caller(&server, c.h2.agent).await)
        .await
        .expect_err("H2 cannot countersign a claim it cannot read");
    assert!(refused.message.contains("not found"), "{}", refused.message);
    // The owner gets past the claim read. The all-zero key is a small-order
    // point, so the dummy signature may verify or fail depending on the
    // message: either outcome proves the claim read did not refuse.
    if let Err(owner) = server
        .countersign(sign(), as_caller(&server, c.h1.agent).await)
        .await
    {
        assert!(!owner.message.contains("not found"), "{}", owner.message);
    }
}
