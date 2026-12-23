//! What one caller may ask of the synthesis queue (REST and MCP): how many
//! jobs it may have open, and how many prerequisites one synthesis may name.
//! Every refusal is paired with the same request accepted.
//!
//! Run with `DATABASE_URL` pointing at a migrated throwaway `*_test` database.
#[path = "../../episcience-db/tests/support/mod.rs"]
mod testdb;

use axum::http::header::{HeaderValue, AUTHORIZATION};
use axum::http::StatusCode;
use axum_test::{TestResponse, TestServer};
use epigraph_embeddings::{EmbeddingConfig, EmbeddingService, MockProvider};
use episcience_api::middleware::JwtConfig;
use episcience_api::state::ElnState;
use episcience_core::Visibility;
use episcience_db::errors::DbError;
use episcience_db::{SynthesisJobsRepository, SynthesisRepository, MAX_OPEN_JOBS_PER_PRINCIPAL};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use testdb::Principal;
use uuid::Uuid;

#[path = "support/token.rs"]
mod token;
use token::{jwt_secret_bytes, mcp_jwt, mint_test_jwt};

#[path = "support/mcp_http.rs"]
mod mcp_http;
use mcp_http::{bearer_auth, start_mcp, McpClient};

async fn rest_server(pool: &PgPool, blob_dir: &std::path::Path) -> TestServer {
    let embedder: Arc<dyn EmbeddingService> =
        Arc::new(MockProvider::new(EmbeddingConfig::openai(1536)));
    let db = testdb::app_db_for(pool).await;
    let state = ElnState {
        record_signer: testdb::record_signer(&db).await,
        db,
        blob_dir: blob_dir.to_path_buf(),
        jwt_config: Arc::new(JwtConfig::from_secret(&jwt_secret_bytes())),
        max_upload_bytes: 1024 * 1024,
        embedder,
    };
    TestServer::new(episcience_api::create_router(state)).expect("build TestServer")
}

async fn mcp_client(pool: &PgPool, blob_dir: &std::path::Path, who: Uuid) -> McpClient {
    let addr = start_mcp(
        pool.clone(),
        blob_dir.to_path_buf(),
        bearer_auth(&jwt_secret_bytes()),
    )
    .await;
    let mut client = McpClient::new(addr, Some(mcp_jwt(who)));
    assert_eq!(client.initialize().await, reqwest::StatusCode::OK);
    client
}

async fn create(server: &TestServer, who: Uuid, body: Value) -> TestResponse {
    server
        .post("/api/v1/eln/syntheses")
        .add_header(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", mint_test_jwt(who))).expect("header"),
        )
        .json(&body)
        .await
}

/// A synthesis of `who` with a job in `state`, written on the fixture pool.
async fn open_job(pool: &PgPool, who: &Principal, visibility: Visibility, state: &str) -> Uuid {
    let id = testdb::pending_synthesis(pool, who, visibility).await;
    sqlx::query(
        "INSERT INTO synthesis_jobs (id, payload, state, principal_id, scheduled_at) \
         VALUES ($1, '{}'::jsonb, $2, $3, now() + interval '1 day')",
    )
    .bind(id)
    .bind(state)
    .bind(who.agent)
    .execute(pool)
    .await
    .expect("job");
    id
}

async fn with_query(pool: &PgPool, query: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM syntheses WHERE query = $1")
        .bind(query)
        .fetch_one(pool)
        .await
        .expect("count")
}

/// A caller with the limit of open jobs (queued, running and waiting for a
/// retry, public and private alike) is refused on REST and MCP with a message
/// that names the limit, and nothing is written; another caller is not, and
/// neither is this one once a job has ended. Kills: the limit removed from
/// either surface, one that leaves out a state or a visibility, one that
/// counts ended jobs or everybody's.
#[tokio::test]
async fn a_caller_with_the_limit_of_open_jobs_is_refused() {
    let pool = testdb::shared_pool("DATABASE_URL").await;
    let blobs = tempfile::TempDir::new().expect("blob dir");
    let rest = rest_server(&pool, blobs.path()).await;
    let full = testdb::principal(&pool, "full").await;
    let other = testdb::principal(&pool, "other").await;
    let mut last = Uuid::nil();
    for i in 0..MAX_OPEN_JOBS_PER_PRINCIPAL {
        let state = ["queued", "running", "retry"][(i % 3) as usize];
        let visibility = [Visibility::Group, Visibility::Public][(i % 2) as usize];
        last = open_job(&pool, &full, visibility, state).await;
    }
    for state in ["complete", "failed"] {
        open_job(&pool, &full, Visibility::Group, state).await;
    }

    let marker = format!("open-jobs-{}", Uuid::now_v7());
    let resp = create(&rest, full.agent, json!({"query": marker})).await;
    assert_eq!(resp.status_code(), StatusCode::CONFLICT, "{}", resp.text());
    let clear = format!("the limit is {MAX_OPEN_JOBS_PER_PRINCIPAL}");
    assert!(resp.text().contains(&clear), "{}", resp.text());
    let mut mcp = mcp_client(&pool, blobs.path(), full.agent).await;
    let reply = mcp.call_tool("synthesize", json!({"query": marker})).await;
    assert!(
        reply.error_message().contains(&clear),
        "{}",
        reply.error_message()
    );
    assert_eq!(with_query(&pool, &marker).await, 0, "nothing written");

    let resp = create(&rest, other.agent, json!({"query": marker})).await;
    assert_eq!(resp.status_code(), StatusCode::ACCEPTED, "another caller");
    sqlx::query("UPDATE synthesis_jobs SET state = 'complete' WHERE id = $1")
        .bind(last)
        .execute(&pool)
        .await
        .unwrap();
    let resp = create(&rest, full.agent, json!({"query": marker})).await;
    assert_eq!(resp.status_code(), StatusCode::ACCEPTED, "one has ended");
    assert_eq!(with_query(&pool, &marker).await, 2);
}

/// Two enqueues of one principal at once cannot both take its last place: the
/// second waits for the first to commit and then counts it. Kills: the
/// per-principal lock removed (the second would not see the first's row).
#[tokio::test]
async fn two_enqueues_at_once_cannot_pass_the_limit_together() {
    let pool = testdb::shared_pool("DATABASE_URL").await;
    let p = testdb::principal(&pool, "racer").await;
    for _ in 1..MAX_OPEN_JOBS_PER_PRINCIPAL {
        open_job(&pool, &p, Visibility::Group, "queued").await;
    }
    let one = testdb::pending_synthesis(&pool, &p, Visibility::Group).await;
    let two = testdb::pending_synthesis(&pool, &p, Visibility::Group).await;
    let mut first = pool.begin().await.unwrap();
    SynthesisJobsRepository::enqueue_tx(&mut first, one, p.agent, &json!({}))
        .await
        .expect("the last place");
    let second = tokio::spawn({
        let pool = pool.clone();
        async move {
            let mut tx = pool.begin().await.unwrap();
            let r = SynthesisJobsRepository::enqueue_tx(&mut tx, two, p.agent, &json!({})).await;
            tx.commit().await.unwrap();
            r
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(!second.is_finished(), "the second waits for the first");
    first.commit().await.unwrap();
    match second.await.unwrap() {
        Err(DbError::Conflict(m)) => assert!(m.contains("too many open"), "{m}"),
        other => panic!("expected the limit, got {other:?}"),
    }
}

/// A synthesis may name at most `MAX_PREREQUISITES` prerequisites, on REST and
/// MCP. Kills: the check removed from either surface.
#[tokio::test]
async fn the_number_of_prerequisites_is_limited() {
    let pool = testdb::shared_pool("DATABASE_URL").await;
    let blobs = tempfile::TempDir::new().expect("blob dir");
    let rest = rest_server(&pool, blobs.path()).await;
    let p = testdb::principal(&pool, "chain").await;
    let mut pre = vec![];
    for _ in 0..=SynthesisRepository::MAX_PREREQUISITES {
        pre.push(testdb::pending_synthesis(&pool, &p, Visibility::Group).await);
    }
    let marker = format!("prerequisites-{}", Uuid::now_v7());
    let too_many = json!({"query": marker, "prereq_synthesis_ids": pre});
    let clear = format!("the limit is {}", SynthesisRepository::MAX_PREREQUISITES);
    let resp = create(&rest, p.agent, too_many.clone()).await;
    assert_eq!(
        resp.status_code(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        resp.text()
    );
    assert!(resp.text().contains(&clear), "{}", resp.text());
    let mut mcp = mcp_client(&pool, blobs.path(), p.agent).await;
    let reply = mcp.call_tool("synthesize", too_many).await;
    assert!(
        reply.error_message().contains(&clear),
        "{}",
        reply.error_message()
    );
    assert_eq!(with_query(&pool, &marker).await, 0, "nothing written");

    pre.pop();
    let at_limit = json!({"query": marker, "prereq_synthesis_ids": pre});
    let resp = create(&rest, p.agent, at_limit.clone()).await;
    assert_eq!(resp.status_code(), StatusCode::ACCEPTED, "{}", resp.text());
    let _ = mcp.call_tool("synthesize", at_limit).await.result();
    assert_eq!(with_query(&pool, &marker).await, 2);
}
