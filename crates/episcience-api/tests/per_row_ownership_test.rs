//! Per-row ownership on writes that name an existing row or an author
//! (batch E1a: T-A8, T-W14a, T-W14b; REST and MCP).
//!
//! Cast: H1 and H2 are two agents, each with its own valid read+write token.
//! H1 prepared the sample. Every refusal is paired with H1 doing the same
//! thing successfully, so a refusal cannot come from a bad body or route.
//!
//! Run with `DATABASE_URL` pointing at a migrated throwaway `*_test` database.
#[path = "../../episcience-db/tests/support/mod.rs"]
mod testdb;

use axum::http::header::{HeaderName, HeaderValue, AUTHORIZATION};
use axum::http::StatusCode;
use axum_test::multipart::{MultipartForm, Part};
use axum_test::{TestResponse, TestServer};
use epigraph_crypto::ContentHasher;
use epigraph_embeddings::{EmbeddingConfig, EmbeddingService, MockProvider};
use episcience_api::middleware::JwtConfig;
use episcience_api::state::ElnState;
use serde_json::json;
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

#[path = "support/token.rs"]
mod token;
use token::{jwt_secret_bytes, mcp_jwt, mint_test_jwt};

#[path = "support/mcp_http.rs"]
mod mcp_http;
use mcp_http::{bearer_auth, start_mcp, McpClient};

fn bearer(token: &str) -> (HeaderName, HeaderValue) {
    (
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}")).expect("bearer header"),
    )
}

/// The run's shared clone of the E1 template (scripts/e1-test-db.sh). Refuses
/// port 5432 and any database name not ending in `_test`; no default DSN.
async fn connect() -> PgPool {
    testdb::shared_pool("DATABASE_URL").await
}

const REST_UPLOAD_CAP: usize = 3 * 1024 * 1024;

async fn rest_server(pool: PgPool, blob_dir: &std::path::Path) -> TestServer {
    let embedder: Arc<dyn EmbeddingService> =
        Arc::new(MockProvider::new(EmbeddingConfig::openai(1536)));
    let db = testdb::app_db_for(&pool).await;
    let state = ElnState {
        record_signer: testdb::record_signer(&db).await,
        db,
        blob_dir: blob_dir.to_path_buf(),
        jwt_config: Arc::new(JwtConfig::from_secret(&jwt_secret_bytes())),
        // Above axum's 2 MB default body limit, so the upload tests prove the
        // route's own limit is wired into `create_router`.
        max_upload_bytes: REST_UPLOAD_CAP,
        embedder,
    };
    TestServer::new(episcience_api::create_router(state)).expect("build TestServer")
}

async fn seed_agent(pool: &PgPool) -> Uuid {
    let id = Uuid::now_v7();
    let pk: Vec<u8> = (0..32u8)
        .map(|i| (id.as_u128() >> (i % 16)) as u8 ^ i)
        .collect();
    sqlx::query(
        r#"INSERT INTO agents (id, public_key, display_name, agent_type, role, state)
           VALUES ($1, $2, $3, 'service', 'custom', 'active')"#,
    )
    .bind(id)
    .bind(&pk)
    .bind(format!("per-row-{id}"))
    .execute(pool)
    .await
    .expect("seed agent");
    // As the kernel's OAuth mint path does for every token's agent: a live
    // personal group (admin). Without one the caller may write no group, and
    // the request path refuses every write before it begins (E1g).
    sqlx::query("SELECT public.epigraph_ensure_personal_group($1)")
        .bind(id)
        .execute(pool)
        .await
        .expect("provision the agent's personal group");
    id
}

async fn seed_sample(pool: &PgPool, prepared_by: Uuid) -> Uuid {
    let id = Uuid::now_v7();
    let name = format!("per-row-sample-{id}");
    let hash = ContentHasher::hash(name.as_bytes());
    sqlx::query(
        // Declared: public, in the preparer's personal group (provisioned
        // here exactly as the OAuth mint would).
        r#"INSERT INTO samples (id, name, sample_type, prepared_by, content_hash,
                                owner_group_id, visibility)
           VALUES ($1, $2, 'biological', $3, $4,
                   public.epigraph_ensure_personal_group($3), 'public')"#,
    )
    .bind(id)
    .bind(&name)
    .bind(prepared_by)
    .bind(&hash[..])
    .execute(pool)
    .await
    .expect("seed sample");
    id
}

async fn sample_status(pool: &PgPool, id: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM samples WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("sample status")
}

async fn observation_count(pool: &PgPool, sample: Uuid, content: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM sample_claims sc JOIN claims c ON c.id = sc.claim_id
          WHERE sc.sample_id = $1 AND c.content = $2",
    )
    .bind(sample)
    .bind(content)
    .fetch_one(pool)
    .await
    .expect("count observations")
}

async fn blob_count(pool: &PgPool, sample: Uuid, uploader: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM blobs WHERE sample_id = $1 AND uploader_id = $2")
        .bind(sample)
        .bind(uploader)
        .fetch_one(pool)
        .await
        .expect("count blobs")
}

async fn upload(server: &TestServer, token: &str, uploader: Uuid, sample: Uuid) -> TestResponse {
    let (n, v) = bearer(token);
    let form = MultipartForm::new()
        .add_part(
            "file",
            Part::bytes(format!("per-row payload {}", Uuid::now_v7()).into_bytes())
                .file_name("per-row.txt")
                .mime_type("text/plain"),
        )
        .add_text("uploader_id", uploader.to_string())
        .add_text("sample_id", sample.to_string());
    server
        .post("/api/v1/eln/blobs")
        .add_header(n, v)
        .multipart(form)
        .await
}

// T-A8. Kills: trusting the body's `authored_by` (B4).
#[tokio::test]
async fn protocol_author_is_the_caller_never_the_body() {
    let pool = connect().await;
    let blobs = tempfile::TempDir::new().unwrap();
    let server = rest_server(pool.clone(), blobs.path()).await;
    let h1 = seed_agent(&pool).await;
    let h2 = seed_agent(&pool).await;
    let marker = format!("t-a8-{}", Uuid::now_v7());

    let (n, v) = bearer(&mint_test_jwt(h1));
    let resp = server
        .post("/api/v1/eln/protocols")
        .add_header(n, v)
        .json(&json!({"title": marker, "authored_by": h2, "steps": [{"order": 1, "instruction": "x"}]}))
        .await;
    assert_eq!(resp.status_code(), StatusCode::FORBIDDEN);
    let n_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM protocols WHERE title = $1")
        .bind(&marker)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n_rows, 0, "a refused protocol must not be written");

    // Absent author: stored as the caller.
    let (n, v) = bearer(&mint_test_jwt(h1));
    let resp = server
        .post("/api/v1/eln/protocols")
        .add_header(n, v)
        .json(&json!({"title": marker, "steps": [{"order": 1, "instruction": "x"}]}))
        .await;
    assert_eq!(resp.status_code(), StatusCode::OK);
    let stored: Uuid = sqlx::query_scalar("SELECT authored_by FROM protocols WHERE title = $1")
        .bind(&marker)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, h1);
}

// T-W14a. Kills: removing the owner check from `update_status` (B4).
#[tokio::test]
async fn only_the_preparer_changes_a_sample_status() {
    let pool = connect().await;
    let blobs = tempfile::TempDir::new().unwrap();
    let server = rest_server(pool.clone(), blobs.path()).await;
    let h1 = seed_agent(&pool).await;
    let h2 = seed_agent(&pool).await;
    let sample = seed_sample(&pool, h1).await;
    let path = format!("/api/v1/eln/samples/{sample}/status");

    let (n, v) = bearer(&mint_test_jwt(h2));
    let resp = server
        .patch(&path)
        .add_header(n, v)
        .json(&json!({"status": "in_use"}))
        .await;
    assert_eq!(resp.status_code(), StatusCode::NOT_FOUND);
    assert_eq!(
        sample_status(&pool, sample).await,
        "prepared",
        "row unchanged"
    );

    let (n, v) = bearer(&mint_test_jwt(h1));
    let resp = server
        .patch(&path)
        .add_header(n, v)
        .json(&json!({"status": "in_use"}))
        .await;
    assert_eq!(
        resp.status_code(),
        StatusCode::OK,
        "control: the preparer may"
    );
    assert_eq!(sample_status(&pool, sample).await, "in_use");
}

// T-W14b (REST). Kills: removing the sample-ownership check from the REST
// observation or blob routes (B4).
#[tokio::test]
async fn rest_observation_and_blob_need_an_owned_sample() {
    let pool = connect().await;
    let blobs = tempfile::TempDir::new().unwrap();
    let server = rest_server(pool.clone(), blobs.path()).await;
    let h1 = seed_agent(&pool).await;
    let h2 = seed_agent(&pool).await;
    let sample = seed_sample(&pool, h1).await;
    let content = format!("t-w14b-{}", Uuid::now_v7());
    let obs_path = format!("/api/v1/eln/samples/{sample}/observations");

    // H2 writes as H2 onto H1's sample.
    let (n, v) = bearer(&mint_test_jwt(h2));
    let resp = server
        .post(&obs_path)
        .add_header(n, v)
        .json(&json!({"content": content, "agent_id": h2}))
        .await;
    assert_eq!(resp.status_code(), StatusCode::NOT_FOUND);
    assert_eq!(observation_count(&pool, sample, &content).await, 0);

    let resp = upload(&server, &mint_test_jwt(h2), h2, sample).await;
    assert_eq!(resp.status_code(), StatusCode::NOT_FOUND);
    assert_eq!(blob_count(&pool, sample, h2).await, 0);

    // Control: H1 does both.
    let (n, v) = bearer(&mint_test_jwt(h1));
    let resp = server
        .post(&obs_path)
        .add_header(n, v)
        .json(&json!({"content": content, "agent_id": h1}))
        .await;
    assert_eq!(resp.status_code(), StatusCode::OK);
    assert_eq!(observation_count(&pool, sample, &content).await, 1);
    let resp = upload(&server, &mint_test_jwt(h1), h1, sample).await;
    assert_eq!(resp.status_code(), StatusCode::OK);
    assert_eq!(blob_count(&pool, sample, h1).await, 1);
}

// T-W14b (MCP), over real HTTP. Kills: removing the sample-ownership check
// from the MCP `add_observation` or `attach_blob` tools (B4).
#[tokio::test]
async fn mcp_observation_and_blob_need_an_owned_sample() {
    let pool = connect().await;
    let blob_dir = tempfile::TempDir::new().unwrap();
    let addr = start_mcp(
        pool.clone(),
        blob_dir.path().to_path_buf(),
        bearer_auth(&jwt_secret_bytes()),
    )
    .await;
    let h1 = seed_agent(&pool).await;
    let h2 = seed_agent(&pool).await;
    let sample = seed_sample(&pool, h1).await;
    let content = format!("t-w14b-mcp-{}", Uuid::now_v7());
    let blob_args = |tag: &str| {
        json!({
            "file_bytes_base64": base64_of(&format!("mcp per-row {tag} {}", Uuid::now_v7())),
            "sample_id": sample,
        })
    };

    let mut h2c = McpClient::new(addr, Some(mcp_jwt(h2)));
    assert_eq!(h2c.initialize().await, reqwest::StatusCode::OK);
    let reply = h2c
        .call_tool(
            "add_observation",
            json!({"sample_id": sample, "content": content}),
        )
        .await;
    assert!(
        reply.error_message().contains("not found"),
        "{}",
        reply.error_message()
    );
    assert_eq!(observation_count(&pool, sample, &content).await, 0);
    let reply = h2c.call_tool("attach_blob", blob_args("h2")).await;
    assert!(
        reply.error_message().contains("not found"),
        "{}",
        reply.error_message()
    );
    assert_eq!(blob_count(&pool, sample, h2).await, 0);

    // Control: H1 does both through the same server.
    let mut h1c = McpClient::new(addr, Some(mcp_jwt(h1)));
    assert_eq!(h1c.initialize().await, reqwest::StatusCode::OK);
    h1c.call_tool(
        "add_observation",
        json!({"sample_id": sample, "content": content}),
    )
    .await
    .result();
    assert_eq!(observation_count(&pool, sample, &content).await, 1);
    h1c.call_tool("attach_blob", blob_args("h1")).await.result();
    assert_eq!(blob_count(&pool, sample, h1).await, 1);
}

fn base64_of(s: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(s.as_bytes())
}

async fn rest_create(server: &TestServer, token: &str, body: serde_json::Value) -> TestResponse {
    let (n, v) = bearer(token);
    server
        .post("/api/v1/eln/syntheses")
        .add_header(n, v)
        .json(&body)
        .await
}

async fn rest_create_id(server: &TestServer, token: &str, body: serde_json::Value) -> Uuid {
    let resp = rest_create(server, token, body).await;
    assert_eq!(resp.status_code(), StatusCode::ACCEPTED, "fixture create");
    resp.json::<serde_json::Value>()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap()
}

async fn syntheses_with_query(pool: &PgPool, query: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM syntheses WHERE query = $1")
        .bind(query)
        .fetch_one(pool)
        .await
        .expect("count syntheses")
}

// A new synthesis may reference (as parent or prerequisite) only syntheses
// the caller can read. H1's PRIVATE synthesis referenced by H2 is refused with
// the same 404 as a nonexistent id (no existence oracle), and nothing is
// written; H1's PUBLIC synthesis and H2's own private one are accepted.
// Kills: dropping the readability check on the parent or on the prereqs of
// `routes/syntheses.rs::create_synthesis`.
#[tokio::test]
async fn rest_synthesis_references_must_be_readable() {
    let pool = connect().await;
    let blob_dir = tempfile::TempDir::new().expect("blob dir");
    let server = rest_server(pool.clone(), blob_dir.path()).await;
    let (h1, h2) = (seed_agent(&pool).await, seed_agent(&pool).await);
    let (t1, t2) = (mint_test_jwt(h1), mint_test_jwt(h2));

    let h1_private = rest_create_id(&server, &t1, json!({"query": "h1 private ref"})).await;
    let h1_public = rest_create_id(
        &server,
        &t1,
        json!({"query": "h1 public ref", "visibility": "public"}),
    )
    .await;
    let h2_private = rest_create_id(&server, &t2, json!({"query": "h2 private ref"})).await;

    let marker = format!("e1a-ref-{}", Uuid::now_v7());
    let missing = Uuid::now_v7();
    let mut refusals = Vec::new();
    for (label, body, named) in [
        (
            "parent = H1 private",
            json!({"query": marker, "parent_synthesis_id": h1_private}),
            h1_private,
        ),
        (
            "prereq = H1 private",
            json!({"query": marker, "prereq_synthesis_ids": [h2_private, h1_private]}),
            h1_private,
        ),
        (
            "parent = nonexistent",
            json!({"query": marker, "parent_synthesis_id": missing}),
            missing,
        ),
    ] {
        let resp = rest_create(&server, &t2, body).await;
        assert_eq!(resp.status_code(), StatusCode::NOT_FOUND, "{label}");
        let text = resp.text().replace(&named.to_string(), "<id>");
        refusals.push(text);
    }
    assert!(
        refusals.windows(2).all(|w| w[0] == w[1]),
        "unreadable and missing references must be indistinguishable: {refusals:?}"
    );
    assert_eq!(
        syntheses_with_query(&pool, &marker).await,
        0,
        "nothing written"
    );

    // Controls: a public parent, the caller's own prereq, and the owner
    // referencing its own private synthesis are all accepted.
    for (token, body) in [
        (
            &t2,
            json!({"query": marker, "parent_synthesis_id": h1_public}),
        ),
        (
            &t2,
            json!({"query": marker, "prereq_synthesis_ids": [h2_private]}),
        ),
        (
            &t1,
            json!({"query": marker, "parent_synthesis_id": h1_private}),
        ),
    ] {
        let resp = rest_create(&server, token, body.clone()).await;
        assert_eq!(resp.status_code(), StatusCode::ACCEPTED, "control {body}");
    }
    assert_eq!(syntheses_with_query(&pool, &marker).await, 3);
}

// The MCP `synthesize` tool applies the same rule. Kills: dropping the
// readability check from `mcp/synthesize.rs::handle`.
#[tokio::test]
async fn mcp_synthesis_references_must_be_readable() {
    let pool = connect().await;
    let blob_dir = tempfile::TempDir::new().expect("blob dir");
    let rest = rest_server(pool.clone(), blob_dir.path()).await;
    let addr = start_mcp(
        pool.clone(),
        blob_dir.path().to_path_buf(),
        bearer_auth(&jwt_secret_bytes()),
    )
    .await;
    let (h1, h2) = (seed_agent(&pool).await, seed_agent(&pool).await);
    let h1_private =
        rest_create_id(&rest, &mint_test_jwt(h1), json!({"query": "h1 mcp ref"})).await;
    let h2_private =
        rest_create_id(&rest, &mint_test_jwt(h2), json!({"query": "h2 mcp ref"})).await;

    let mut client = McpClient::new(addr, Some(mcp_jwt(h2)));
    assert_eq!(client.initialize().await, reqwest::StatusCode::OK);
    let marker = format!("e1a-mcp-ref-{}", Uuid::now_v7());
    for args in [
        json!({"query": marker, "parent_synthesis_id": h1_private}),
        json!({"query": marker, "prereq_synthesis_ids": [h1_private]}),
        json!({"query": marker, "parent_synthesis_id": Uuid::now_v7()}),
    ] {
        let reply = client.call_tool("synthesize", args.clone()).await;
        assert!(
            reply.error_message().contains("not found"),
            "{args}: got {}",
            reply.error_message()
        );
    }
    assert_eq!(
        syntheses_with_query(&pool, &marker).await,
        0,
        "nothing written"
    );

    // Control: the caller's own private synthesis as a prerequisite.
    let reply = client
        .call_tool(
            "synthesize",
            json!({"query": marker, "prereq_synthesis_ids": [h2_private]}),
        )
        .await;
    let _ = reply.result();
    assert_eq!(syntheses_with_query(&pool, &marker).await, 1);
}

// ─── E1d: group ownership of samples and observations ───────────────────────

/// T-W15: an observation on a `group(T)` sample is a kernel claim owned
/// `('group', T)`; on a PUBLIC sample it is `public`, owned by the author's
/// default (personal) group; never the world or seed group. A team WRITER may
/// observe on the team's sample; a team READER may not (404, like a missing
/// sample). Kills: the observation declared public for a group sample (it
/// would leak the observation), an undeclared claim insert (the kernel would
/// stamp a sentinel owner), or the sample write check keyed on the preparer.
#[tokio::test]
async fn observations_are_owned_like_their_sample() {
    let pool = connect().await;
    let blobs = tempfile::TempDir::new().unwrap();
    let server = rest_server(pool.clone(), blobs.path()).await;
    let h1 = testdb::principal(&pool, "h1").await;
    let h2 = testdb::principal(&pool, "h2").await;
    let r = testdb::principal(&pool, "reader").await;
    let t = testdb::team_group(&pool, &h1, &[(h2.agent, "writer"), (r.agent, "reader")]).await;
    let t1 = mint_test_jwt(h1.agent);

    let create = |body: serde_json::Value| {
        let (hn, hv) = bearer(&t1);
        server
            .post("/api/v1/eln/samples")
            .add_header(hn, hv)
            .json(&body)
    };
    let team_sample = create(json!({
        "name": "team sample", "sample_type": "chemical", "prepared_by": h1.agent,
        "owner_group_id": t, "visibility": "group"
    }))
    .await;
    assert_eq!(
        team_sample.status_code(),
        StatusCode::OK,
        "{}",
        team_sample.text()
    );
    let team_sample: Uuid = team_sample.json::<serde_json::Value>()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let public_sample = create(json!({
        "name": "public sample", "sample_type": "chemical", "prepared_by": h1.agent
    }))
    .await;
    assert_eq!(
        public_sample.status_code(),
        StatusCode::OK,
        "{}",
        public_sample.text()
    );
    let public_sample: Uuid = public_sample.json::<serde_json::Value>()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let observe = |who: Uuid, sample: Uuid, content: String| {
        let tok = mint_test_jwt(who);
        let (hn, hv) = bearer(&tok);
        server
            .post(&format!("/api/v1/eln/samples/{sample}/observations"))
            .add_header(hn, hv)
            .json(&json!({"content": content, "agent_id": who}))
    };
    let pair = |claim: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_as::<_, (String, Uuid)>(
                "SELECT visibility::text, owner_group_id FROM claims WHERE id = $1",
            )
            .bind(claim)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };

    let resp = observe(
        h2.agent,
        team_sample,
        format!("team obs {}", Uuid::new_v4()),
    )
    .await;
    assert_eq!(resp.status_code(), StatusCode::OK, "{}", resp.text());
    let claim: Uuid = resp.json::<serde_json::Value>()["claim_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(pair(claim).await, ("group".to_string(), t));

    let resp = observe(
        h1.agent,
        public_sample,
        format!("public obs {}", Uuid::new_v4()),
    )
    .await;
    assert_eq!(resp.status_code(), StatusCode::OK, "{}", resp.text());
    let claim: Uuid = resp.json::<serde_json::Value>()["claim_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(pair(claim).await, ("public".to_string(), h1.personal_group));

    let marker = format!("reader obs {}", Uuid::new_v4());
    let resp = observe(r.agent, team_sample, marker.clone()).await;
    assert_eq!(
        resp.status_code(),
        StatusCode::NOT_FOUND,
        "a team reader may not observe"
    );
    let written: i64 = sqlx::query_scalar("SELECT count(*) FROM claims WHERE content = $1")
        .bind(&marker)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(written, 0);

    // The team sample is invisible to an outsider (404), visible to the reader.
    let outsider = testdb::principal(&pool, "outsider").await;
    for (who, want) in [
        (outsider.agent, StatusCode::NOT_FOUND),
        (r.agent, StatusCode::OK),
    ] {
        let tok = mint_test_jwt(who);
        let (hn, hv) = bearer(&tok);
        let resp = server
            .get(&format!("/api/v1/eln/samples/{team_sample}"))
            .add_header(hn, hv)
            .await;
        assert_eq!(resp.status_code(), want);
    }
}

/// An agent with a REAL Ed25519 key (registered in `agents.public_key`) and
/// its personal group.
async fn signing_agent(pool: &PgPool) -> (Uuid, epigraph_crypto::AgentSigner) {
    let signer = epigraph_crypto::AgentSigner::generate();
    let id = Uuid::now_v7();
    sqlx::query(
        r#"INSERT INTO agents (id, public_key, display_name, agent_type, role, state)
           VALUES ($1, $2, $3, 'service', 'custom', 'active')"#,
    )
    .bind(id)
    .bind(&signer.public_key()[..])
    .bind(format!("signer-{id}"))
    .execute(pool)
    .await
    .expect("seed signing agent");
    sqlx::query("SELECT public.epigraph_ensure_personal_group($1)")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    (id, signer)
}

/// The countersignature author/signer split (D-S8): H1 may record an
/// attestation H2's key signed (`countersigned_by` = H1, `signer_id` = H2);
/// a signature by H1's key presented as H2's is refused, and so is a supplied
/// key that is not the signer's registered one. Kills: verifying against the
/// request's key (H1 could attribute an attestation to H2), or recording the
/// signer as the author.
#[tokio::test]
async fn a_countersignature_records_its_author_and_proves_its_signer() {
    let pool = connect().await;
    let blobs = tempfile::TempDir::new().unwrap();
    let server = rest_server(pool.clone(), blobs.path()).await;
    let (h1, h1_key) = signing_agent(&pool).await;
    let (h2, h2_key) = signing_agent(&pool).await;
    let content = format!("countersign split {}", Uuid::new_v4());
    let claim = testdb::claim(
        &pool,
        h1,
        &content,
        0.8,
        epigraph_core::TenancyDecl::public(testdb::personal_group_of(&pool, h1).await),
    )
    .await;
    let msg = format!("{claim}|{h2}|witnessed|{content}");
    let post = |sig: [u8; 64], key: Option<[u8; 32]>| {
        let tok = mint_test_jwt(h1);
        let (hn, hv) = bearer(&tok);
        let mut body = json!({
            "claim_id": claim, "signer_id": h2, "signature_meaning": "witnessed",
            "signature_hex": hex::encode(sig),
        });
        if let Some(k) = key {
            body["public_key_hex"] = json!(hex::encode(k));
        }
        server
            .post("/api/v1/eln/countersign")
            .add_header(hn, hv)
            .json(&body)
    };

    // H1's key presented as H2's signature: refused, with or without H1's key.
    let forged = h1_key.sign(msg.as_bytes());
    assert_eq!(
        post(forged, None).await.status_code(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        post(forged, Some(h1_key.public_key())).await.status_code(),
        StatusCode::UNPROCESSABLE_ENTITY
    );

    let genuine = h2_key.sign(msg.as_bytes());
    let resp = post(genuine, Some(h2_key.public_key())).await;
    assert_eq!(resp.status_code(), StatusCode::OK, "{}", resp.text());
    let body: serde_json::Value = resp.json();
    assert_eq!(body["signer_id"].as_str().unwrap(), h2.to_string());
    assert_eq!(body["countersigned_by"].as_str().unwrap(), h1.to_string());
    assert_eq!(body["visibility"].as_str(), Some("public"));
    assert_eq!(
        body["owner_group_id"].as_str().unwrap(),
        testdb::personal_group_of(&pool, h1).await.to_string(),
        "a public claim's attestation belongs to the writer's group"
    );
}

/// `(owner_group_id, visibility, countersigned_by, signer_id)` of the claim's
/// countersignature with this meaning.
async fn countersignature_row(
    pool: &PgPool,
    claim: Uuid,
    meaning: &str,
) -> (Uuid, String, Uuid, Uuid) {
    sqlx::query_as(
        "SELECT owner_group_id, visibility::text, countersigned_by, signer_id \
           FROM countersignatures WHERE claim_id = $1 AND signature_meaning = $2",
    )
    .bind(claim)
    .bind(meaning)
    .fetch_one(pool)
    .await
    .expect("one countersignature")
}

/// `caller` records `signer`'s signature of `claim` over REST (`approved`)
/// and over MCP (`reviewed`); both rows are public, credit the caller as
/// recorder and the signer as signer, and belong to `owner`.
async fn assert_countersignatures_owned_by(
    pool: &PgPool,
    (server, mcp): (&TestServer, std::net::SocketAddr),
    caller: Uuid,
    (signer, key): (Uuid, &epigraph_crypto::AgentSigner),
    (claim, content): (Uuid, &str),
    owner: Uuid,
) {
    let body = |meaning: &str| {
        let sig = key.sign(format!("{claim}|{signer}|{meaning}|{content}").as_bytes());
        json!({
            "claim_id": claim, "signer_id": signer, "signature_meaning": meaning,
            "signature_hex": hex::encode(sig),
        })
    };
    let (n, v) = bearer(&mint_test_jwt(caller));
    let resp = server
        .post("/api/v1/eln/countersign")
        .add_header(n, v)
        .json(&body("approved"))
        .await;
    assert_eq!(resp.status_code(), StatusCode::OK, "{}", resp.text());
    let mut client = McpClient::new(mcp, Some(mcp_jwt(caller)));
    assert_eq!(client.initialize().await, reqwest::StatusCode::OK);
    client
        .call_tool("countersign", body("reviewed"))
        .await
        .result();
    for meaning in ["approved", "reviewed"] {
        assert_eq!(
            countersignature_row(pool, claim, meaning).await,
            (owner, "public".to_string(), caller, signer),
            "{meaning}"
        );
    }
}

/// A countersignature of a team's public claim belongs to the team when the
/// caller may write in it; the caller stays its recorder, and the signer (who
/// is not a member) its signer. A reader of the team, a principal outside it,
/// and a writer in the PERSONAL group that owns a public claim keep the
/// attestation in their own default group. REST and MCP.
///
/// Kills: the caller's default group for a team's writer; the team for a
/// caller who may not write in it; somebody's personal group treated as a
/// team; write access judged on the signer.
#[tokio::test]
async fn a_countersignature_of_a_teams_public_claim_belongs_to_the_team() {
    let pool = connect().await;
    let blobs = tempfile::TempDir::new().unwrap();
    let server = rest_server(pool.clone(), blobs.path()).await;
    let mcp = start_mcp(
        pool.clone(),
        blobs.path().to_path_buf(),
        bearer_auth(&jwt_secret_bytes()),
    )
    .await;
    let lead = testdb::principal(&pool, "cs-lead").await;
    let writer = seed_agent(&pool).await;
    let reader = seed_agent(&pool).await;
    let outsider = seed_agent(&pool).await;
    let (signer, key) = signing_agent(&pool).await;
    let team = testdb::team_group(&pool, &lead, &[(writer, "writer"), (reader, "reader")]).await;
    sqlx::query(
        "INSERT INTO public.group_memberships (group_id, agent_id, wrapped_key_share, epoch, role) \
         VALUES ($1, $2, '\\x00'::bytea, 0, 'writer')",
    )
    .bind(lead.personal_group)
    .bind(writer)
    .execute(&pool)
    .await
    .expect("the writer also writes in the lead's personal group");

    let own = |agent| testdb::personal_group_of(&pool, agent);
    for (who, caller, claim_owner, owner) in [
        ("a team writer", writer, team, team),
        ("a team reader", reader, team, own(reader).await),
        ("an outsider", outsider, team, own(outsider).await),
        (
            "a writer in the owner's personal group",
            writer,
            lead.personal_group,
            own(writer).await,
        ),
    ] {
        let content = format!("countersigned by {who} {}", Uuid::new_v4());
        let claim = testdb::claim(
            &pool,
            lead.agent,
            &content,
            0.8,
            epigraph_core::TenancyDecl::public(claim_owner),
        )
        .await;
        println!("case: {who}");
        assert_countersignatures_owned_by(
            &pool,
            (&server, mcp),
            caller,
            (signer, &key),
            (claim, &content),
            owner,
        )
        .await;
    }
}

/// The reviewer's countersignature forgery (E1d review, HIGH): once the
/// caller may name ANY signer, a signer whose registered key is a
/// small-order point is forgeable by anyone: with `A` = the identity
/// encoding and a signature `R` = identity, `s` = 0, the cofactorless check
/// holds for EVERY message. Pinned here: that forgery really verifies under
/// the non-strict check (so the test targets the real attack), and the
/// create path refuses it (422, no row); a signer whose key is `derived` (a
/// placeholder no one holds) is refused even with a signature that verifies
/// against it; `/verify` reports a forged row (written behind the API's
/// back) as invalid and a genuine one as valid. Kills: the non-strict
/// verifier on either path, the weak-key refusal removed, or the
/// `key_kind = 'ed25519'` filter removed from the signer-key lookup.
#[tokio::test]
async fn a_countersignature_cannot_be_forged_for_a_weak_or_derived_signer_key() {
    let pool = connect().await;
    let blobs = tempfile::TempDir::new().unwrap();
    let server = rest_server(pool.clone(), blobs.path()).await;
    let caller = testdb::principal(&pool, "cs-caller").await;
    let content = format!("forgery target {}", Uuid::new_v4());
    let claim = testdb::claim(
        &pool,
        caller.agent,
        &content,
        0.8,
        epigraph_core::TenancyDecl::public(caller.personal_group),
    )
    .await;

    // A registered signer whose key is the identity point (order 1).
    let mut weak_key = [0u8; 32];
    weak_key[0] = 1;
    sqlx::query(
        r#"INSERT INTO agents (id, public_key, display_name, agent_type, role, state)
           VALUES (gen_random_uuid(), $1, 'weak-key-signer', 'service', 'custom', 'active')
           ON CONFLICT DO NOTHING"#,
    )
    .bind(&weak_key[..])
    .execute(&pool)
    .await
    .unwrap();
    let weak: Uuid = sqlx::query_scalar("SELECT id FROM agents WHERE public_key = $1")
        .bind(&weak_key[..])
        .fetch_one(&pool)
        .await
        .unwrap();
    let mut forged = [0u8; 64];
    forged[0] = 1; // R = identity, s = 0
    let msg = format!("{claim}|{weak}|witnessed|{content}");
    assert!(
        epigraph_crypto::SignatureVerifier::verify(&weak_key, msg.as_bytes(), &forged)
            .unwrap_or(false),
        "precondition: the forgery passes the cofactorless (non-strict) check"
    );

    // A signer whose REAL key is registered as `derived` (no holder by rule).
    let derived_key = epigraph_crypto::AgentSigner::generate();
    let derived = Uuid::now_v7();
    sqlx::query(
        r#"INSERT INTO agents (id, public_key, display_name, agent_type, role, state, key_kind)
           VALUES ($1, $2, $3, 'service', 'custom', 'active', 'derived')"#,
    )
    .bind(derived)
    .bind(&derived_key.public_key()[..])
    .bind(format!("derived-{derived}"))
    .execute(&pool)
    .await
    .unwrap();
    let derived_sig = derived_key.sign(format!("{claim}|{derived}|witnessed|{content}").as_bytes());

    let tok = mint_test_jwt(caller.agent);
    for (signer, sig) in [(weak, forged), (derived, derived_sig)] {
        let (hn, hv) = bearer(&tok);
        let resp = server
            .post("/api/v1/eln/countersign")
            .add_header(hn, hv)
            .json(&json!({
                "claim_id": claim, "signer_id": signer, "signature_meaning": "witnessed",
                "signature_hex": hex::encode(sig),
            }))
            .await;
        assert_eq!(
            resp.status_code(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "signer {signer}: {}",
            resp.text()
        );
    }
    let written: i64 =
        sqlx::query_scalar("SELECT count(*) FROM countersignatures WHERE claim_id = $1")
            .bind(claim)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(written, 0, "no refused attestation was recorded");

    // /verify: a forged row written behind the API's back is invalid; a
    // genuine one is valid.
    let (genuine, genuine_key) = signing_agent(&pool).await;
    let genuine_sig = genuine_key.sign(format!("{claim}|{genuine}|witnessed|{content}").as_bytes());
    let (hn, hv) = bearer(&tok);
    let resp = server
        .post("/api/v1/eln/countersign")
        .add_header(hn, hv)
        .json(&json!({
            "claim_id": claim, "signer_id": genuine, "signature_meaning": "witnessed",
            "signature_hex": hex::encode(genuine_sig),
        }))
        .await;
    assert_eq!(resp.status_code(), StatusCode::OK, "{}", resp.text());
    sqlx::query(
        "INSERT INTO countersignatures (claim_id, signer_id, signature_meaning, content_hash, signature, \
             signature_version, countersigned_by, owner_group_id, visibility) \
         VALUES ($1, $2, 'witnessed', $3, $4, 2, $5, $6, 'public')",
    )
    .bind(claim)
    .bind(weak)
    .bind(&epigraph_crypto::ContentHasher::hash(msg.as_bytes())[..])
    .bind(&forged[..])
    .bind(caller.agent)
    .bind(caller.personal_group)
    .execute(&pool)
    .await
    .expect("a forged row written on the admin pool");
    let (hn, hv) = bearer(&tok);
    let report: Vec<serde_json::Value> = server
        .get(&format!(
            "/api/v1/eln/claims/{claim}/countersignatures/verify"
        ))
        .add_header(hn, hv)
        .await
        .json();
    let valid = |who: Uuid| {
        report
            .iter()
            .find(|r| r["signer_id"].as_str() == Some(&who.to_string()))
            .map(|r| {
                (
                    r["content_hash_valid"].as_bool(),
                    r["signature_valid"].as_bool(),
                )
            })
    };
    assert_eq!(valid(genuine), Some((Some(true), Some(true))));
    assert_eq!(
        valid(weak),
        Some((Some(true), Some(false))),
        "the forged signature must not verify"
    );
}

fn blob_dir_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    fn walk(d: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, out);
            } else {
                out.push(p);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, &mut out);
    out
}

// Streamed upload (backlog 50936136). Kills: dropping the declared-hash check,
// leaving the staging file behind on a refusal, a cap checked only after the
// whole file was read (the over-cap upload must store nothing), an uncapped
// text field, and `create_router` losing the upload route's body limit (the
// control upload is past axum's 2 MB default).
#[tokio::test]
async fn rest_upload_declared_hash_and_cap_refuse_without_residue() {
    let pool = connect().await;
    let blobs = tempfile::TempDir::new().unwrap();
    let server = rest_server(pool.clone(), blobs.path()).await;
    let h1 = seed_agent(&pool).await;
    let sample = seed_sample(&pool, h1).await;
    let token = mint_test_jwt(h1);
    let mut payload = format!("declared {}", Uuid::now_v7()).into_bytes();
    payload.resize(2 * 1024 * 1024 + 512 * 1024, 0x5a);
    let post = |declared: String, bytes: Vec<u8>| {
        let (n, v) = bearer(&token);
        let form = MultipartForm::new()
            .add_text("content_hash", declared)
            .add_part("file", Part::bytes(bytes).file_name("d.bin"))
            .add_text("sample_id", sample.to_string());
        server
            .post("/api/v1/eln/blobs")
            .add_header(n, v)
            .multipart(form)
    };

    // A wrong declared hash: 409, no row, no file.
    let wrong = hex::encode(ContentHasher::hash(b"not the payload"));
    let resp = post(wrong, payload.clone()).await;
    assert_eq!(resp.status_code(), StatusCode::CONFLICT, "{}", resp.text());
    assert_eq!(blob_count(&pool, sample, h1).await, 0);
    assert!(blob_dir_files(blobs.path()).is_empty());

    // Past the cap: refused, no row, no file.
    let resp = post(
        hex::encode(ContentHasher::hash(b"x")),
        vec![0u8; REST_UPLOAD_CAP + 1],
    )
    .await;
    assert_eq!(resp.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(resp.text().contains("file too large"), "{}", resp.text());
    assert_eq!(blob_count(&pool, sample, h1).await, 0);
    assert!(blob_dir_files(blobs.path()).is_empty());

    // A text field past its cap, after a valid file: refused, and the staged
    // file is removed with no row.
    let (n, v) = bearer(&token);
    let form = MultipartForm::new()
        .add_part("file", Part::bytes(payload.clone()).file_name("d.bin"))
        .add_text("sample_id", sample.to_string())
        .add_text("labels", "a,".repeat(64 * 1024));
    let resp = server
        .post("/api/v1/eln/blobs")
        .add_header(n, v)
        .multipart(form)
        .await;
    assert_eq!(resp.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(resp.text().contains("labels too large"), "{}", resp.text());
    assert_eq!(blob_count(&pool, sample, h1).await, 0);
    assert!(blob_dir_files(blobs.path()).is_empty());

    // Control: the true hash is accepted and the bytes land at their
    // content-addressed path, and nowhere else.
    let hash = ContentHasher::hash(&payload);
    let resp = post(hex::encode(hash), payload.clone()).await;
    assert_eq!(resp.status_code(), StatusCode::OK, "{}", resp.text());
    assert_eq!(blob_count(&pool, sample, h1).await, 1);
    let h = hex::encode(hash);
    let expect = blobs
        .path()
        .join(&h[0..2])
        .join(&h[2..4])
        .join(format!("{h}.blob"));
    assert_eq!(blob_dir_files(blobs.path()), vec![expect.clone()]);
    assert_eq!(std::fs::read(expect).unwrap(), payload);
}

/// A public child of a team's public sample belongs to the team when the
/// request names no group and the caller may write in the team; the caller
/// stays its preparer. A named group is kept, a `group` child stays in the
/// caller's default group (the team must not gain a row its author kept from
/// it), and a reader, an outsider, and a writer in the PERSONAL group that
/// owns the parent keep their own default group.
///
/// Kills: the caller's default group for a team's writer; the team put over a
/// named group; a `group` child shown to the team; the team for a caller who
/// may not write in it; somebody's personal group treated as a team.
#[tokio::test]
async fn a_public_child_of_a_teams_public_sample_belongs_to_the_team() {
    let pool = connect().await;
    let blobs = tempfile::TempDir::new().unwrap();
    let server = rest_server(pool.clone(), blobs.path()).await;
    let lead = testdb::principal(&pool, "child-lead").await;
    let writer = seed_agent(&pool).await;
    let reader = seed_agent(&pool).await;
    let outsider = seed_agent(&pool).await;
    let team = testdb::team_group(&pool, &lead, &[(writer, "writer"), (reader, "reader")]).await;
    sqlx::query(
        "INSERT INTO public.group_memberships (group_id, agent_id, wrapped_key_share, epoch, role) \
         VALUES ($1, $2, '\\x00'::bytea, 0, 'writer')",
    )
    .bind(lead.personal_group)
    .bind(writer)
    .execute(&pool)
    .await
    .expect("the writer also writes in the lead's personal group");
    let personal_parent = seed_sample(&pool, lead.agent).await;

    // The parent itself goes through the route, which takes a named group.
    let create = |caller: Uuid, extra: serde_json::Value| {
        let (n, v) = bearer(&mint_test_jwt(caller));
        let mut body = json!({
            "name": format!("child-{}", Uuid::now_v7()), "sample_type": "biological",
        });
        for (k, val) in extra.as_object().expect("an object") {
            body[k] = val.clone();
        }
        let req = server
            .post("/api/v1/eln/samples")
            .add_header(n, v)
            .json(&body);
        async move {
            let resp = req.await;
            assert_eq!(resp.status_code(), StatusCode::OK, "{}", resp.text());
            let body: serde_json::Value = resp.json();
            body["id"].as_str().unwrap().parse::<Uuid>().unwrap()
        }
    };
    let team_parent = create(lead.agent, json!({"owner_group_id": team})).await;

    let own = |agent| testdb::personal_group_of(&pool, agent);
    let writers = own(writer).await;
    for (who, caller, body, owner, visibility) in [
        (
            "a team writer",
            writer,
            json!({"parent_sample_id": team_parent}),
            team,
            "public",
        ),
        (
            "a team writer naming a group",
            writer,
            json!({"parent_sample_id": team_parent, "owner_group_id": writers}),
            writers,
            "public",
        ),
        (
            "a team writer asking for a group child",
            writer,
            json!({"parent_sample_id": team_parent, "visibility": "group"}),
            writers,
            "group",
        ),
        (
            "a team reader",
            reader,
            json!({"parent_sample_id": team_parent}),
            own(reader).await,
            "public",
        ),
        (
            "an outsider",
            outsider,
            json!({"parent_sample_id": team_parent}),
            own(outsider).await,
            "public",
        ),
        (
            "a writer in the owner's personal group",
            writer,
            json!({"parent_sample_id": personal_parent}),
            writers,
            "public",
        ),
    ] {
        let child = create(caller, body).await;
        let row: (Uuid, String, Uuid) = sqlx::query_as(
            "SELECT owner_group_id, visibility::text, prepared_by FROM samples WHERE id = $1",
        )
        .bind(child)
        .fetch_one(&pool)
        .await
        .expect("the child sample");
        assert_eq!(row, (owner, visibility.to_string(), caller), "{who}");
    }
}
