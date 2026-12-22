//! Protocol content integrity and confidentiality (backlog 7eb24631).
//!
//! - The `content_hash` of a protocol covers every content field, not only
//!   its steps, and REST `POST /api/v1/eln/protocols` and MCP
//!   `propose_protocol` give the same hash for the same input; MCP takes
//!   `sections` like REST.
//! - A protocol may be `group`: invisible to non-members of its owner group,
//!   on both surfaces, and so is every later version of it.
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
        record_signer: None,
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

/// The hash core computes for `body` (the REST/MCP argument shape) as a
/// version of `supersedes`, over the values as stored: `properties` omitted
/// or null is `{}`, `sections` parsed as both surfaces parse them.
fn core_hash(body: &Value, supersedes: Uuid) -> String {
    use episcience_core::protocol::{ProtocolContent, ProtocolSections, ProtocolStep};
    let steps: Vec<ProtocolStep> = serde_json::from_value(body["steps"].clone()).unwrap();
    let equipment: Vec<String> = serde_json::from_value(body["equipment"].clone()).unwrap();
    let labels: Vec<String> = serde_json::from_value(body["labels"].clone()).unwrap();
    let properties = match &body["properties"] {
        Value::Null => json!({}),
        v => v.clone(),
    };
    let (sections, _) = ProtocolSections::from_value(&body["sections"]);
    hex::encode(
        ProtocolContent {
            title: body["title"].as_str().unwrap(),
            steps: &steps,
            equipment: &equipment,
            safety_notes: body["safety_notes"].as_str(),
            supersedes: Some(supersedes),
            labels: &labels,
            properties: &properties,
            sections: &sections,
        }
        .content_hash(),
    )
}

/// A new version's hash covers the protocol it supersedes, identically on
/// both surfaces: REST and MCP each supersede an equivalent predecessor
/// (a version has one successor, so they cannot share one) and each stored
/// hash equals core's hash of the same content naming that predecessor.
/// Kills a surface that hashes without `supersedes` (an MCP handler passing
/// `supersedes: None` to the hash left the parity test above green).
#[tokio::test]
async fn rest_and_mcp_hash_the_superseded_protocol_identically() {
    let pool = connect().await;
    let blobs = tempfile::TempDir::new().unwrap();
    let server = rest_server(pool.clone(), blobs.path()).await;
    let addr = start_mcp(
        pool.clone(),
        blobs.path().to_path_buf(),
        bearer_auth(&jwt_secret_bytes()),
    )
    .await;
    let h1 = testdb::principal(&pool, "parity-supersede-author")
        .await
        .agent;
    let title = format!("hash-parity-supersede-{}", Uuid::now_v7());

    let pred_rest = rest_create(&server, h1, &base_body(&title)).await;
    let pred_mcp = rest_create(&server, h1, &base_body(&title)).await;
    let id = |v: &Value| Uuid::parse_str(v["id"].as_str().unwrap()).unwrap();

    let mut rest_body = base_body(&format!("{title}-v2"));
    rest_body.as_object_mut().unwrap().remove("properties");
    rest_body["supersedes"] = pred_rest["id"].clone();
    let rest = rest_create(&server, h1, &rest_body).await;
    assert_eq!(
        rest_hash(&rest),
        core_hash(&rest_body, id(&pred_rest)),
        "the REST hash of a new version covers the protocol it supersedes"
    );

    let mut mcp_args = rest_body.clone();
    mcp_args["properties"] = Value::Null;
    mcp_args["supersedes"] = pred_mcp["id"].clone();
    let mut c = McpClient::new(addr, Some(mcp_jwt(h1)));
    assert_eq!(c.initialize().await, reqwest::StatusCode::OK);
    let mcp = tool_json(c.call_tool("propose_protocol", mcp_args).await.result());
    assert_eq!(
        mcp["content_hash"].as_str().unwrap(),
        core_hash(&rest_body, id(&pred_mcp)),
        "the MCP hash of a new version covers the protocol it supersedes"
    );
    assert_ne!(
        rest_hash(&rest),
        mcp["content_hash"].as_str().unwrap(),
        "the same content naming another predecessor is other content"
    );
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

// ---- Group-private protocols -------------------------------------------
//
// Cast: A administers team T, R reads T, O belongs to no group of A's. A
// group protocol in T is readable by A and R and invisible (404) to O.

struct Cast {
    a: Uuid,
    r: Uuid,
    o: Uuid,
    team: Uuid,
}

async fn cast(pool: &PgPool) -> Cast {
    let a = testdb::principal(pool, "proto-team-admin").await;
    let r = testdb::principal(pool, "proto-team-reader").await;
    let o = testdb::principal(pool, "proto-outsider").await;
    let team = testdb::team_group(pool, &a, &[(r.agent, "reader")]).await;
    Cast {
        a: a.agent,
        r: r.agent,
        o: o.agent,
        team,
    }
}

/// POST a protocol as `who`; returns (status, body or Null).
async fn rest_post(server: &TestServer, who: Uuid, body: &Value) -> (StatusCode, Value) {
    let (n, v) = bearer(&mint_test_jwt(who));
    let resp = server
        .post("/api/v1/eln/protocols")
        .add_header(n, v)
        .json(body)
        .await;
    let status = resp.status_code();
    let body = if status == StatusCode::OK {
        resp.json()
    } else {
        Value::Null
    };
    (status, body)
}

/// A REST protocol created `group` in a team is stored `group` in that team,
/// readable by a member and 404 to a non-member. Kills the pre-fix
/// protocol_ownership, which stored every protocol `public`.
#[tokio::test]
async fn rest_group_protocol_is_invisible_to_a_non_member() {
    let pool = connect().await;
    let blobs = tempfile::TempDir::new().unwrap();
    let server = rest_server(pool.clone(), blobs.path()).await;
    let c = cast(&pool).await;

    let mut body = base_body(&format!("group-proto-{}", Uuid::now_v7()));
    body["owner_group_id"] = json!(c.team);
    body["visibility"] = json!("group");
    let p = rest_create(&server, c.a, &body).await;
    assert_eq!(p["visibility"], json!("group"));
    assert_eq!(p["owner_group_id"], json!(c.team));
    let id = p["id"].as_str().unwrap();

    assert_eq!(rest_get(&server, c.a, id).await.0, StatusCode::OK);
    assert_eq!(rest_get(&server, c.r, id).await.0, StatusCode::OK);
    assert_eq!(
        rest_get(&server, c.o, id).await.0,
        StatusCode::NOT_FOUND,
        "a group protocol must be invisible to a non-member"
    );

    // Without a visibility the protocol is public, as before.
    let mut public = base_body(&format!("public-proto-{}", Uuid::now_v7()));
    public["owner_group_id"] = json!(c.team);
    let p = rest_create(&server, c.a, &public).await;
    assert_eq!(p["visibility"], json!("public"));
    assert_eq!(
        rest_get(&server, c.o, p["id"].as_str().unwrap()).await.0,
        StatusCode::OK
    );

    // The retired `shared` spelling is refused, as on every other surface.
    let mut shared = base_body("shared-proto");
    shared["visibility"] = json!("shared");
    assert_eq!(rest_post(&server, c.a, &shared).await.0, StatusCode::GONE);
}

/// The same through MCP `propose_protocol` (`visibility`, `owner_group_id`).
#[tokio::test]
async fn mcp_group_protocol_is_invisible_to_a_non_member() {
    let pool = connect().await;
    let blobs = tempfile::TempDir::new().unwrap();
    let server = rest_server(pool.clone(), blobs.path()).await;
    let addr = start_mcp(
        pool.clone(),
        blobs.path().to_path_buf(),
        bearer_auth(&jwt_secret_bytes()),
    )
    .await;
    let c = cast(&pool).await;

    let mut args = base_body(&format!("mcp-group-proto-{}", Uuid::now_v7()));
    args["owner_group_id"] = json!(c.team);
    args["visibility"] = json!("private");
    let mut mcp = McpClient::new(addr, Some(mcp_jwt(c.a)));
    assert_eq!(mcp.initialize().await, reqwest::StatusCode::OK);
    let out = tool_json(
        mcp.call_tool("propose_protocol", args.clone())
            .await
            .result(),
    );
    let id = out["id"].as_str().unwrap();

    let (status, stored) = rest_get(&server, c.a, id).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(stored["visibility"], json!("group"));
    assert_eq!(stored["owner_group_id"], json!(c.team));
    assert_eq!(rest_get(&server, c.r, id).await.0, StatusCode::OK);
    assert_eq!(
        rest_get(&server, c.o, id).await.0,
        StatusCode::NOT_FOUND,
        "a group protocol must be invisible to a non-member"
    );

    // A group the caller may not write is refused (the 403 of
    // root_ownership) before anything is written: the title still has
    // exactly the one row created above.
    let mut foreign = args.clone();
    foreign["owner_group_id"] = json!(Uuid::now_v7());
    let reply = mcp.call_tool("propose_protocol", foreign).await;
    assert!(
        reply
            .error_message()
            .contains("owner_group_id is not a group the caller may write"),
        "{}",
        reply.error_message()
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM protocols WHERE title = $1")
        .bind(args["title"].as_str().unwrap())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 1, "a refused propose_protocol writes no row");

    // An unknown visibility is an invalid-params error, not a silent public.
    let mut bad = args;
    bad["visibility"] = json!("everyone");
    let reply = mcp.call_tool("propose_protocol", bad).await;
    assert!(
        reply.error_message().contains("visibility"),
        "{}",
        reply.error_message()
    );
}

/// A new version of a group protocol stays in the predecessor's group and
/// stays `group`: asking for `public` or naming no group does not publish
/// it, and naming another group is 403. Kills a supersede that took the
/// requested (or default) pair and so leaked a private protocol's next
/// version to everyone.
#[tokio::test]
async fn superseding_a_group_protocol_keeps_it_in_its_group() {
    let pool = connect().await;
    let blobs = tempfile::TempDir::new().unwrap();
    let server = rest_server(pool.clone(), blobs.path()).await;
    let c = cast(&pool).await;

    let mut v1 = base_body(&format!("group-supersede-{}", Uuid::now_v7()));
    v1["owner_group_id"] = json!(c.team);
    v1["visibility"] = json!("group");
    let v1 = rest_create(&server, c.a, &v1).await;
    assert_eq!(v1["visibility"], json!("group"));

    // v1 -> v2 (no visibility named) -> v3 (asks `public`): a chain, since
    // a protocol has at most one successor per version.
    let mut prev = v1.clone();
    for ask in [json!(null), json!("public")] {
        let mut next = base_body("group-supersede-next");
        next["supersedes"] = prev["id"].clone();
        if !ask.is_null() {
            next["visibility"] = ask.clone();
        }
        let next = rest_create(&server, c.a, &next).await;
        assert_eq!(next["visibility"], json!("group"), "asked {ask}");
        assert_eq!(next["owner_group_id"], json!(c.team), "asked {ask}");
        assert_eq!(
            rest_get(&server, c.o, next["id"].as_str().unwrap()).await.0,
            StatusCode::NOT_FOUND,
            "the next version of a group protocol must stay invisible to a non-member (asked {ask})"
        );
        prev = next;
    }

    // Naming another group (here A's own personal group) is refused.
    let personal: Uuid = sqlx::query_scalar("SELECT public.epigraph_ensure_personal_group($1)")
        .bind(c.a)
        .fetch_one(&pool)
        .await
        .unwrap();
    let mut moved = base_body("group-supersede-moved");
    moved["supersedes"] = prev["id"].clone();
    moved["owner_group_id"] = json!(personal);
    assert_eq!(
        rest_post(&server, c.a, &moved).await.0,
        StatusCode::FORBIDDEN
    );
}

/// Every new version stays in its predecessor's group, public predecessors
/// included. Cast: A administers teams G and H; W writes G only. Before the
/// pin, A could supersede G's public protocol with a `group` version in H:
/// W could not see it (404), and W's own supersede of the protocol then
/// failed on the one-successor-per-version index while the same supersede of
/// an untouched protocol succeeded, so W learnt that a hidden version exists
/// and G could not version its own protocol. Now A's move to H is 403, W's
/// supersede answers the same with and without A's attempt, and a version
/// that names no group lands in G (the owning team), not the writer's
/// default group.
#[tokio::test]
async fn a_new_version_of_a_public_protocol_stays_in_its_group() {
    let pool = connect().await;
    let blobs = tempfile::TempDir::new().unwrap();
    let server = rest_server(pool.clone(), blobs.path()).await;
    let a = testdb::principal(&pool, "proto-two-team-admin").await;
    let w = testdb::principal(&pool, "proto-g-writer").await.agent;
    let g = testdb::team_group(&pool, &a, &[(w, "writer")]).await;
    let h = testdb::team_group(&pool, &a, &[]).await;
    let a = a.agent;

    let public_in_g = |title: &str| {
        let mut b = base_body(&format!("{title}-{}", Uuid::now_v7()));
        b["owner_group_id"] = json!(g);
        b
    };
    let v1 = rest_create(&server, a, &public_in_g("squat-target")).await;
    let control = rest_create(&server, a, &public_in_g("squat-control")).await;
    assert_eq!(v1["visibility"], json!("public"));

    // A tries to place v1's next version in H, group and public: 403 both.
    for vis in ["group", "public"] {
        let mut moved = base_body("squat-attempt");
        moved["supersedes"] = v1["id"].clone();
        moved["owner_group_id"] = json!(h);
        moved["visibility"] = json!(vis);
        assert_eq!(
            rest_post(&server, a, &moved).await.0,
            StatusCode::FORBIDDEN,
            "a new version of G's protocol may not be placed in H ({vis})"
        );
    }

    // W's supersede answers the same with and without A's attempt.
    let mut statuses = Vec::new();
    for pred in [&control, &v1] {
        let mut next = base_body("w-next");
        next["supersedes"] = pred["id"].clone();
        let (status, body) = rest_post(&server, w, &next).await;
        if status == StatusCode::OK {
            assert_eq!(body["owner_group_id"], json!(g));
            assert_eq!(body["visibility"], json!("public"));
        }
        statuses.push(status);
    }
    assert_eq!(
        statuses,
        vec![StatusCode::OK, StatusCode::OK],
        "W's supersede of v1 must answer as W's supersede of an untouched protocol"
    );

    // A `group` version naming no group lands in G, readable by W.
    let p3 = rest_create(&server, a, &public_in_g("no-group-named")).await;
    let mut next = base_body("no-group-named-next");
    next["supersedes"] = p3["id"].clone();
    next["visibility"] = json!("group");
    let next = rest_create(&server, a, &next).await;
    assert_eq!(
        next["owner_group_id"],
        json!(g),
        "the owning team, not A's default group"
    );
    assert_eq!(next["visibility"], json!("group"));
    assert_eq!(
        rest_get(&server, w, next["id"].as_str().unwrap()).await.0,
        StatusCode::OK
    );
}
