//! Protocol content integrity and confidentiality (backlog 7eb24631).
//!
//! - The `content_hash` of a protocol covers every content field, not only
//!   its steps, and REST `POST /api/v1/eln/protocols` and MCP
//!   `propose_protocol` give the same hash for the same input.
//!
//! Run with `DATABASE_URL` pointing at a migrated throwaway `*_test` database
//! (scripts/e1-test-db.sh).
#[path = "../../episcience-db/tests/support/mod.rs"]
mod testdb;

use axum::http::header::{HeaderName, HeaderValue, AUTHORIZATION};
use axum::http::StatusCode;
use axum_test::TestServer;
use epigraph_embeddings::{EmbeddingConfig, EmbeddingService, MockProvider};
use episcience_api::middleware::JwtConfig;
use episcience_api::state::ElnState;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

#[path = "support/token.rs"]
mod token;
use token::{jwt_secret_bytes, mcp_jwt, mint_test_jwt};

#[path = "support/mcp_http.rs"]
mod mcp_http;
use mcp_http::{bearer_auth, start_mcp, tool_json, McpClient};

async fn connect() -> PgPool {
    testdb::shared_pool("DATABASE_URL").await
}

async fn rest_server(pool: PgPool, blob_dir: &std::path::Path) -> TestServer {
    let embedder: Arc<dyn EmbeddingService> =
        Arc::new(MockProvider::new(EmbeddingConfig::openai(1536)));
    let state = ElnState {
        db: testdb::app_db_for(&pool).await,
        blob_dir: blob_dir.to_path_buf(),
        jwt_config: Arc::new(JwtConfig::from_secret(&jwt_secret_bytes())),
        max_upload_bytes: 1024 * 1024,
        embedder,
    };
    TestServer::new(episcience_api::create_router(state)).expect("build TestServer")
}

fn bearer(token: &str) -> (HeaderName, HeaderValue) {
    (
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
    )
}

/// POST a protocol as `who`; panics unless 200. Returns the response body.
async fn rest_create(server: &TestServer, who: Uuid, body: &Value) -> Value {
    let (n, v) = bearer(&mint_test_jwt(who));
    let resp = server
        .post("/api/v1/eln/protocols")
        .add_header(n, v)
        .json(body)
        .await;
    assert_eq!(resp.status_code(), StatusCode::OK, "{}", resp.text());
    resp.json()
}

/// The stored hash of a REST response (`content_hash` is a byte array).
fn rest_hash(body: &Value) -> String {
    let bytes: Vec<u8> =
        serde_json::from_value(body["content_hash"].clone()).expect("content_hash is a byte array");
    hex::encode(bytes)
}

fn base_body(title: &str) -> Value {
    json!({
        "title": title,
        "steps": [
            {"order": 1, "instruction": "heat to 95C", "duration_minutes": 5, "temperature_c": 95},
            {"order": 2, "instruction": "cool to 25C", "notes": "ramp 0.1C/min"}
        ],
        "equipment": ["thermocycler"],
        "safety_notes": "hot block",
        "labels": ["origami"],
        "properties": {"buffer": "TAE-Mg"},
        "sections": {"overview": "anneal staples", "validation": "gel shift"}
    })
}

/// Two REST protocols with the same steps that differ in any one other field
/// get different content hashes. Kills the pre-fix hash over the steps alone
/// (every variant below collided with the base).
#[tokio::test]
async fn rest_content_hash_covers_every_field() {
    let pool = connect().await;
    let blobs = tempfile::TempDir::new().unwrap();
    let server = rest_server(pool.clone(), blobs.path()).await;
    let h1 = testdb::principal(&pool, "hash-author").await.agent;
    let title = format!("hash-every-field-{}", Uuid::now_v7());

    let base = base_body(&title);
    let h0 = rest_hash(&rest_create(&server, h1, &base).await);

    let variants: Vec<(&str, Value)> = vec![
        ("title", json!({"title": format!("{title}-b")})),
        (
            "equipment",
            json!({"equipment": ["thermocycler", "pipette"]}),
        ),
        ("safety_notes", json!({"safety_notes": "hot block; gloves"})),
        ("labels", json!({"labels": ["origami", "v2"]})),
        ("properties", json!({"properties": {"buffer": "TBE"}})),
        (
            "sections",
            json!({"sections": {"overview": "anneal staples", "validation": "AFM"}}),
        ),
    ];
    for (field, patch) in variants {
        let mut body = base.clone();
        for (k, v) in patch.as_object().unwrap() {
            body[k] = v.clone();
        }
        let h = rest_hash(&rest_create(&server, h1, &body).await);
        assert_ne!(h, h0, "changing only {field} must change the content hash");
    }

    // Same content again: the same hash (the hash is a function of content).
    let again = rest_hash(&rest_create(&server, h1, &base).await);
    assert_eq!(again, h0);
}

/// REST and MCP hash identical input identically: REST omits `properties`,
/// MCP passes `null`; both store `{}` and give one hash.
#[tokio::test]
async fn rest_and_mcp_give_the_same_hash_for_the_same_input() {
    let pool = connect().await;
    let blobs = tempfile::TempDir::new().unwrap();
    let server = rest_server(pool.clone(), blobs.path()).await;
    let addr = start_mcp(
        pool.clone(),
        blobs.path().to_path_buf(),
        bearer_auth(&jwt_secret_bytes()),
    )
    .await;
    let h1 = testdb::principal(&pool, "parity-author").await.agent;
    let title = format!("hash-parity-{}", Uuid::now_v7());

    let mut rest_body = base_body(&title);
    rest_body.as_object_mut().unwrap().remove("properties");
    rest_body.as_object_mut().unwrap().remove("sections");
    let rest = rest_create(&server, h1, &rest_body).await;

    let mut mcp_args = rest_body.clone();
    mcp_args["properties"] = Value::Null;
    let mut c = McpClient::new(addr, Some(mcp_jwt(h1)));
    assert_eq!(c.initialize().await, reqwest::StatusCode::OK);
    let mcp = tool_json(c.call_tool("propose_protocol", mcp_args).await.result());

    assert_eq!(
        mcp["content_hash"].as_str().unwrap(),
        rest_hash(&rest),
        "REST and MCP must hash identical input identically"
    );
    let stored: Vec<Value> =
        sqlx::query_scalar("SELECT properties FROM protocols WHERE title = $1 ORDER BY created_at")
            .bind(&title)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(stored, vec![json!({}), json!({})], "both store {{}}");
}

/// GET a protocol over REST as `who`; returns (status, body).
async fn rest_get(server: &TestServer, who: Uuid, id: &str) -> (StatusCode, Value) {
    let (n, v) = bearer(&mint_test_jwt(who));
    let resp = server
        .get(&format!("/api/v1/eln/protocols/{id}"))
        .add_header(n, v)
        .await;
    let status = resp.status_code();
    let body = if status == StatusCode::OK {
        resp.json()
    } else {
        Value::Null
    };
    (status, body)
}

/// MCP `propose_protocol` takes `sections` like REST does: the row stores
/// them, off-vocabulary keys are kept under `extras` and reported, and the
/// hash equals REST's for the same input. Kills the pre-fix tool, which had
/// no `sections` argument and stored every MCP protocol with empty sections.
#[tokio::test]
async fn mcp_propose_protocol_stores_sections_like_rest() {
    let pool = connect().await;
    let blobs = tempfile::TempDir::new().unwrap();
    let server = rest_server(pool.clone(), blobs.path()).await;
    let addr = start_mcp(
        pool.clone(),
        blobs.path().to_path_buf(),
        bearer_auth(&jwt_secret_bytes()),
    )
    .await;
    let h1 = testdb::principal(&pool, "sections-author").await.agent;

    let mut body = base_body(&format!("mcp-sections-{}", Uuid::now_v7()));
    body["sections"] = json!({
        "overview": "anneal staples",
        "validation": "gel shift",
        "x-lab-note": "bench 3"
    });
    let rest = rest_create(&server, h1, &body).await;

    let mut c = McpClient::new(addr, Some(mcp_jwt(h1)));
    assert_eq!(c.initialize().await, reqwest::StatusCode::OK);
    let mcp = tool_json(c.call_tool("propose_protocol", body.clone()).await.result());

    let (status, stored) = rest_get(&server, h1, mcp["id"].as_str().unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        stored["sections"],
        json!({
            "overview": "anneal staples",
            "validation": "gel shift",
            "extras": {"x-lab-note": "bench 3"}
        }),
        "the MCP row stores the sections it was given"
    );
    assert_eq!(stored["sections"], rest["sections"]);
    assert_eq!(mcp["off_vocab_sections"], json!(["x-lab-note"]));
    assert_eq!(
        mcp["content_hash"].as_str().unwrap(),
        rest_hash(&rest),
        "REST and MCP must hash identical input, sections included, identically"
    );
}
