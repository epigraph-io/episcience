//! Integration tests for the Phase 3 episcience MCP server (Tasks 3.6–3.8).
//!
//! Strategy: invoke the `EpiscienceServer` tool methods directly (they're
//! plain `async fn`s) rather than spinning up the stdio binary. This keeps
//! the tests fast and lets us seed/inspect the database without an MCP
//! transport round-trip. The visibility predicate, the readable-by gate,
//! and the synthesis_id+job tx are exercised end-to-end.
//!
//! The reference precedent is `epigraph-mcp` — its tests bypass the
//! `serve(stdio)` layer too. Tool methods are public on `EpiscienceServer`
//! by virtue of the `#[tool]` macro expanding them as ordinary methods.
//!
//! Run with:
//!   DATABASE_URL=postgres://epigraph:epigraph@localhost:5432/epigraph_dev_synthesis \
//!     cargo test -p episcience-api --test mcp_tools_test
//!
//! Test inventory (mirrors the spec's items 1, 3, 4, 5, 6 — item 2 is
//! intentionally skipped because it would require a live worker; the
//! no-wait case in test 1 verifies the contract).
#[path = "../../episcience-db/tests/support/mod.rs"]
mod testdb;

use std::sync::Arc;

use epigraph_embeddings::{EmbeddingConfig, EmbeddingService, MockProvider};
use episcience_api::mcp::queries::{GetSynthesisArgs, ListSynthesesArgs, RecallSynthesisArgs};
use episcience_api::mcp::synthesize::SynthesizeArgs;
use episcience_api::mcp::EpiscienceServer;
use episcience_api::middleware::AuthContext;
use episcience_core::synthesis::Visibility;
use episcience_db::{SynthesisEmbeddingsRepository, SynthesisRepository};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Extensions};
use sqlx::PgPool;
use uuid::Uuid;

/// The run's shared clone of the E1 template (scripts/e1-test-db.sh). Refuses
/// port 5432 and any database name not ending in `_test`; no default DSN.
async fn connect() -> PgPool {
    testdb::shared_pool("DATABASE_URL").await
}

/// Build an `(EpiscienceServer, MockProvider Arc)` pair so tests can use the
/// same embedder the server does to pre-seed deterministic embeddings.
///
/// Phase 8 added `blob_dir` + `max_upload_bytes` to the constructor; the
/// synth/recall/list tests never exercise blob storage, so we point at a
/// per-test temp dir. Real blob tests use `tempfile::TempDir` for cleanup.
async fn build_server(pool: PgPool) -> (EpiscienceServer, Arc<MockProvider>) {
    let mock = Arc::new(MockProvider::new(EmbeddingConfig::openai(1536)));
    let embedder: Arc<dyn EmbeddingService> = mock.clone();
    // Synth-only tests don't touch the blob dir; a process-wide temp path is
    // fine and matches what `bin/server.rs` does on a fresh install.
    let blob_dir = std::env::temp_dir().join(format!("episcience-mcp-test-{}", Uuid::now_v7()));
    let server = EpiscienceServer::new(
        testdb::app_db_for(&pool).await,
        embedder,
        blob_dir,
        25 * 1024 * 1024,
    );
    (server, mock)
}

/// The `Extensions` rmcp hands a tool after `call_tool` authorized `agent`
/// with read + write scope (the production path inserts exactly this).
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

/// Hard-delete a synthesis and its dependents. Idempotent.
async fn cleanup_synthesis(pool: &PgPool, id: Uuid) {
    sqlx::query("DELETE FROM synthesis_shares WHERE synthesis_id = $1")
        .bind(id)
        .execute(pool)
        .await
        .ok();
    sqlx::query("DELETE FROM synthesis_embeddings WHERE synthesis_id = $1")
        .bind(id)
        .execute(pool)
        .await
        .ok();
    sqlx::query("DELETE FROM synthesis_jobs WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await
        .ok();
    sqlx::query("DELETE FROM syntheses WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await
        .ok();
}

/// Pull the JSON text payload out of a `CallToolResult::success(...)` return.
///
/// Our tools always emit `vec![ContentBlock::text(json_string)]`, so the test
/// helper can be terse about the variant.
fn body_json(result: &CallToolResult) -> serde_json::Value {
    let content = result
        .content
        .first()
        .expect("tool result has at least one content item");
    match content {
        ContentBlock::Text(t) => serde_json::from_str(&t.text).expect("body is JSON"),
        other => panic!("unexpected content variant: {other:?}"),
    }
}

/// Seed a synthesis row + an embedding row using the given mock provider so
/// that calling `recall` with the same `text` produces a cosine = 1.0 hit.
async fn seed_synthesis_with_embedding(
    pool: &PgPool,
    mock: &MockProvider,
    id: Uuid,
    owner: Uuid,
    visibility: Visibility,
    text: &str,
) {
    SynthesisRepository::create_pending(
        pool,
        id,
        text,
        owner,
        None,
        &[],
        "anthropic",
        "claude-sonnet-4-6",
        episcience_core::Ownership::new(testdb::personal_group_of(pool, owner).await, visibility),
    )
    .await
    .expect("seed synthesis");

    let embedding = mock.generate(text).await.expect("mock embed text");
    SynthesisEmbeddingsRepository::upsert(
        pool,
        id,
        &embedding,
        "text-embedding-3-small",
        "narrative_head",
    )
    .await
    .expect("upsert embedding");
}

/// Seed a synthesis row without an embedding (for list/get tests).
async fn seed_synthesis(pool: &PgPool, id: Uuid, owner: Uuid, visibility: Visibility, query: &str) {
    SynthesisRepository::create_pending(
        pool,
        id,
        query,
        owner,
        None,
        &[],
        "anthropic",
        "claude-sonnet-4-6",
        episcience_core::Ownership::new(testdb::personal_group_of(pool, owner).await, visibility),
    )
    .await
    .expect("seed synthesis");
}

// ─── Test 1: synthesize returns queued when not waiting ──────────────────────

#[tokio::test]
async fn synthesize_returns_queued_when_no_wait() {
    let pool = connect().await;
    let agent_p = testdb::principal(&pool, "agent").await;
    let agent = agent_p.agent;
    let (server, _) = build_server(pool.clone()).await;
    let caller = as_caller(&server, agent).await;

    let result = server
        .synthesize(
            Parameters(SynthesizeArgs {
                query: "DNA origami thermal stability".to_string(),
                traversal_config: None,
                parent_synthesis_id: None,
                prereq_synthesis_ids: vec![],
                wait_for_completion: false,
                timeout_seconds: 0,
                visibility: "private".to_string(),
                owner_group_id: None,
            }),
            caller.clone(),
        )
        .await
        .expect("synthesize tool call");

    let body = body_json(&result);
    let id_str = body
        .get("synthesis_id")
        .and_then(|v| v.as_str())
        .expect("body has synthesis_id");
    let id: Uuid = id_str.parse().expect("synthesis_id parses as UUID");
    assert_eq!(
        body.get("status").and_then(|v| v.as_str()),
        Some("queued"),
        "status should be 'queued' without wait_for_completion"
    );
    // Body should NOT include narrative when not waiting.
    assert!(
        body.get("narrative").is_none() || body["narrative"].is_null(),
        "narrative should be absent when not waiting"
    );

    // Both rows should exist after a successful tx commit.
    let synth_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM syntheses WHERE id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .expect("count syntheses");
    assert_eq!(synth_count, 1, "exactly 1 row in syntheses");

    let job_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM synthesis_jobs WHERE id = $1 AND state = 'queued'",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .expect("count synthesis_jobs");
    assert_eq!(job_count, 1, "exactly 1 queued row in synthesis_jobs");

    // T-W17 at the MCP enqueue site: the job acts as the authenticated
    // caller (explicit principal on this privileged runtime; the payload
    // follows it), and the row is authored by the caller.
    let (principal, payload_agent, author): (Uuid, String, Uuid) = sqlx::query_as(
        "SELECT j.principal_id, j.payload->>'agent_id', s.agent_id \
           FROM synthesis_jobs j JOIN syntheses s ON s.id = j.id WHERE j.id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .expect("job principal");
    assert_eq!(
        (principal, payload_agent, author),
        (agent, agent.to_string(), agent)
    );

    // No model has run for a queued synthesis: the row claims none.
    let llm: (String, String, i32) = sqlx::query_as(
        "SELECT llm_provider, llm_model, llm_call_count FROM syntheses WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .expect("llm columns");
    assert_eq!(
        llm,
        (
            episcience_db::SynthesisRepository::LLM_UNRECORDED.to_string(),
            episcience_db::SynthesisRepository::LLM_UNRECORDED.to_string(),
            0
        )
    );

    cleanup_synthesis(&pool, id).await;
}

/// A wait that expires returns the synthesis id and the status the row has at
/// that moment, on time. Nothing runs the job here; the row is set to
/// `running` while the call waits. Kills: reporting `queued` whatever the row
/// says, reporting the first status seen, and a wait past its timeout.
#[tokio::test]
async fn an_expired_wait_returns_the_id_and_the_real_status() {
    let pool = connect().await;
    let me = testdb::principal(&pool, "agent").await;
    let (server, _) = build_server(pool.clone()).await;
    let caller = as_caller(&server, me.agent).await;
    let args = Parameters(SynthesizeArgs {
        query: "q".into(),
        traversal_config: None,
        parent_synthesis_id: None,
        prereq_synthesis_ids: vec![],
        wait_for_completion: true,
        timeout_seconds: 3,
        visibility: "group".to_string(),
        owner_group_id: None,
    });
    let set_running = async {
        tokio::time::sleep(std::time::Duration::from_millis(1_000)).await;
        sqlx::query("UPDATE syntheses SET status = 'running' WHERE agent_id = $1")
            .bind(me.agent)
            .execute(&pool)
            .await
            .unwrap()
            .rows_affected()
    };
    let started = std::time::Instant::now();
    let (result, updated) = tokio::join!(server.synthesize(args, caller), set_running);
    let waited = started.elapsed();
    assert_eq!(updated, 1, "the row was there before the wait ended");
    let body = body_json(&result.expect("an expired wait is not an error"));
    assert_eq!(body["status"], "running", "{body}");
    let id: Uuid = body["synthesis_id"].as_str().unwrap().parse().unwrap();
    let mine: Uuid = sqlx::query_scalar("SELECT id FROM syntheses WHERE agent_id = $1")
        .bind(me.agent)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(id, mine);
    assert!((3..10).contains(&waited.as_secs()), "{waited:?}");
    cleanup_synthesis(&pool, id).await;
}

/// `synthesize` refuses input the pipeline cannot use as invalid params, with
/// nothing written: a query over the limit, an unknown `traversal_config`
/// field, an out-of-range value. A partial config is accepted and queued as
/// sent. Kills: the MCP path skipping the checks the REST route makes.
#[tokio::test]
async fn synthesize_refuses_unusable_input_and_writes_nothing() {
    let pool = connect().await;
    let me = testdb::principal(&pool, "agent").await;
    let (server, _) = build_server(pool.clone()).await;
    let caller = as_caller(&server, me.agent).await;
    let args = |query: String, traversal_config: Option<serde_json::Value>| {
        Parameters(SynthesizeArgs {
            query,
            traversal_config,
            parent_synthesis_id: None,
            prereq_synthesis_ids: vec![],
            wait_for_completion: false,
            timeout_seconds: 0,
            visibility: "group".to_string(),
            owner_group_id: None,
        })
    };
    let oversize = "q".repeat(episcience_core::synthesis::MAX_QUERY_BYTES + 1);
    for (a, says) in [
        (args(oversize, None), "the limit is"),
        (
            args("q".into(), Some(serde_json::json!({"max_hop": 1}))),
            "max_hop",
        ),
        (
            args("q".into(), Some(serde_json::json!({"max_hops": 200}))),
            "max_hops",
        ),
    ] {
        let e = server
            .synthesize(a, caller.clone())
            .await
            .expect_err("refused");
        assert_eq!(e.code, rmcp::model::ErrorCode::INVALID_PARAMS, "{e:?}");
        assert!(e.message.contains(says), "{e:?}");
    }
    let mine: i64 = sqlx::query_scalar("SELECT count(*) FROM syntheses WHERE agent_id = $1")
        .bind(me.agent)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(mine, 0, "a refusal writes nothing");

    let partial = serde_json::json!({"max_hops": 1});
    let ok = server
        .synthesize(args("q".into(), Some(partial.clone())), caller)
        .await
        .expect("a partial config is accepted");
    let id: Uuid = body_json(&ok)["synthesis_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let queued: serde_json::Value =
        sqlx::query_scalar("SELECT payload->'traversal_config' FROM synthesis_jobs WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(queued, partial);
    cleanup_synthesis(&pool, id).await;
}

// ─── Test 2 (skipped per spec) ───────────────────────────────────────────────
//
// `synthesize_with_wait_returns_complete_after_poll` would require either a
// running worker or a way to inject a synthesis_id externally. The synthesize
// tool mints its own id internally, so a unit test can't cheaply pre-seed
// the row to `complete`. The contract that the tool blocks on a poll loop is
// covered by code review; the no-wait path covers the success contract.

// ─── Test 3: recall returns visible hits ─────────────────────────────────────

#[tokio::test]
async fn recall_synthesis_returns_visible_hits() {
    let pool = connect().await;
    let agent_p = testdb::principal(&pool, "agent").await;
    let agent = agent_p.agent;
    let (server, mock) = build_server(pool.clone()).await;
    let caller = as_caller(&server, agent).await;

    let id_a = Uuid::now_v7();
    let id_b = Uuid::now_v7();
    let query = format!("mcp recall test {}", Uuid::now_v7());

    // Both syntheses are owned by the auth agent and produced by the same
    // mock embedder seed text → cosine = 1.0 against the recall query.
    seed_synthesis_with_embedding(&pool, &mock, id_a, agent, Visibility::Group, &query).await;
    seed_synthesis_with_embedding(&pool, &mock, id_b, agent, Visibility::Public, &query).await;

    let result = server
        .recall_synthesis(
            Parameters(RecallSynthesisArgs {
                query: query.clone(),
                limit: Some(50),
                min_score: Some(0.99),
                include_stale: Some(false),
            }),
            caller.clone(),
        )
        .await
        .expect("recall tool call");

    let body = body_json(&result);
    let arr = body.as_array().expect("recall body is an array");
    let ids: Vec<Uuid> = arr
        .iter()
        .map(|v| v["synthesis_id"].as_str().unwrap().parse().unwrap())
        .collect();
    assert!(
        ids.contains(&id_a) && ids.contains(&id_b),
        "expected both seeded ids in hits, got {ids:?}"
    );

    cleanup_synthesis(&pool, id_a).await;
    cleanup_synthesis(&pool, id_b).await;
}

// ─── Test 4: get_synthesis owner reads ───────────────────────────────────────

#[tokio::test]
async fn get_synthesis_owner_reads() {
    let pool = connect().await;
    let agent_p = testdb::principal(&pool, "agent").await;
    let agent = agent_p.agent;
    let (server, _) = build_server(pool.clone()).await;
    let caller = as_caller(&server, agent).await;

    let id = Uuid::now_v7();
    seed_synthesis(&pool, id, agent, Visibility::Group, "owner read test").await;

    let result = server
        .get_synthesis(
            Parameters(GetSynthesisArgs { synthesis_id: id }),
            caller.clone(),
        )
        .await
        .expect("get_synthesis tool call");

    let body = body_json(&result);
    assert_eq!(body["id"].as_str().unwrap().parse::<Uuid>().unwrap(), id);
    assert_eq!(body["query"].as_str().unwrap(), "owner read test");

    cleanup_synthesis(&pool, id).await;
}

// ─── Test 5: get_synthesis stranger gets invalid_request ─────────────────────

#[tokio::test]
async fn get_synthesis_stranger_returns_invalid_request() {
    let pool = connect().await;
    let owner_p = testdb::principal(&pool, "owner").await;
    let owner = owner_p.agent;
    let stranger_p = testdb::principal(&pool, "stranger").await;
    let stranger = stranger_p.agent;
    let (server, _) = build_server(pool.clone()).await;
    let caller = as_caller(&server, stranger).await;

    let id = Uuid::now_v7();
    // Seed as `owner`, ask as `stranger` with no share — should look identical
    // to "not found" from the outside.
    seed_synthesis(&pool, id, owner, Visibility::Group, "stranger probe").await;

    let result = server
        .get_synthesis(
            Parameters(GetSynthesisArgs { synthesis_id: id }),
            caller.clone(),
        )
        .await;
    assert!(
        result.is_err(),
        "stranger must not be able to read a private synthesis"
    );
    let err = result.unwrap_err();
    assert!(
        err.message.to_lowercase().contains("not found"),
        "error should look like 'not found' to avoid existence leak; got: {}",
        err.message
    );

    cleanup_synthesis(&pool, id).await;
}

// ─── Test 6: list_syntheses returns readable rows ────────────────────────────

#[tokio::test]
async fn list_syntheses_returns_readable() {
    let pool = connect().await;
    let agent_p = testdb::principal(&pool, "agent").await;
    let agent = agent_p.agent;
    let stranger_p = testdb::principal(&pool, "stranger").await;
    let stranger = stranger_p.agent;
    let (server, _) = build_server(pool.clone()).await;

    let id_owned = Uuid::now_v7();
    let id_public = Uuid::now_v7();
    let id_shared = Uuid::now_v7();
    let id_unrelated = Uuid::now_v7();

    seed_synthesis(&pool, id_owned, agent, Visibility::Group, "list owned").await;
    seed_synthesis(
        &pool,
        id_public,
        stranger,
        Visibility::Public,
        "list public",
    )
    .await;
    seed_synthesis(&pool, id_shared, stranger, Visibility::Group, "list shared").await;
    seed_synthesis(
        &pool,
        id_unrelated,
        stranger,
        Visibility::Group,
        "list unrelated",
    )
    .await;
    testdb::reown_to_team_with_reader(&pool, id_shared, &stranger_p, agent).await;

    // A fresh call resolves the caller's memberships (the team was granted
    // after `caller` above was resolved), as every `tools/call` does.
    let result = server
        .list_syntheses(
            Parameters(ListSynthesesArgs {
                limit: Some(500),
                offset: Some(0),
                include_stale: Some(false),
                skill_name: None,
            }),
            as_caller(&server, agent).await,
        )
        .await
        .expect("list_syntheses tool call");

    let body = body_json(&result);
    let ids: Vec<Uuid> = body
        .as_array()
        .expect("list body is array")
        .iter()
        .map(|v| v["id"].as_str().unwrap().parse().unwrap())
        .collect();

    assert!(ids.contains(&id_owned), "owner row missing");
    assert!(ids.contains(&id_public), "public row missing");
    assert!(ids.contains(&id_shared), "shared row missing");
    assert!(
        !ids.contains(&id_unrelated),
        "unrelated private row leaked: {ids:?}"
    );

    cleanup_synthesis(&pool, id_owned).await;
    cleanup_synthesis(&pool, id_public).await;
    cleanup_synthesis(&pool, id_shared).await;
    cleanup_synthesis(&pool, id_unrelated).await;
}

// ─── Test 7 (Phase 8 review-bot): list_syntheses filters by skill_name ───────

#[tokio::test]
async fn list_syntheses_filters_by_skill_name() {
    let pool = connect().await;
    let agent_p = testdb::principal(&pool, "agent").await;
    let agent = agent_p.agent;
    let (server, _) = build_server(pool.clone()).await;
    let caller = as_caller(&server, agent).await;

    let id_cr = Uuid::now_v7();
    let id_baseline = Uuid::now_v7();

    // Seed both rows as `baseline` (the create_pending default), then patch
    // one to `code_review` (allowed by the `syntheses_skill_name_known`
    // CHECK constraint, which accepts every registered skill).
    seed_synthesis(&pool, id_cr, agent, Visibility::Group, "mcp cr").await;
    seed_synthesis(&pool, id_baseline, agent, Visibility::Group, "mcp baseline").await;
    sqlx::query("UPDATE syntheses SET skill_name = 'code_review' WHERE id = $1")
        .bind(id_cr)
        .execute(&pool)
        .await
        .expect("patch skill_name to code_review");

    let result = server
        .list_syntheses(
            Parameters(ListSynthesesArgs {
                limit: Some(500),
                offset: Some(0),
                include_stale: Some(false),
                skill_name: Some("code_review".to_string()),
            }),
            caller.clone(),
        )
        .await
        .expect("list_syntheses tool call");
    let body = body_json(&result);
    let ids: Vec<Uuid> = body
        .as_array()
        .expect("list body is array")
        .iter()
        .map(|v| v["id"].as_str().unwrap().parse().unwrap())
        .collect();
    assert!(
        ids.contains(&id_cr),
        "code_review row missing under skill_name filter: {ids:?}"
    );
    assert!(
        !ids.contains(&id_baseline),
        "baseline row leaked into skill_name=code_review filter: {ids:?}"
    );

    cleanup_synthesis(&pool, id_cr).await;
    cleanup_synthesis(&pool, id_baseline).await;
}

/// The MCP list and search are bounded like the REST ones, and the list
/// carries no narrative or snapshot. Kills: a limit or offset passed on as
/// given on this surface.
#[tokio::test]
async fn mcp_lists_are_bounded_and_return_summaries() {
    let db = testdb::TestDb::fresh().await;
    let pool = db.admin.clone();
    let agent = testdb::principal(&pool, "agent").await.agent;
    let (server, mock) = build_server(pool.clone()).await;
    let query = "bounded mcp list";
    for _ in 0..2 {
        let id = Uuid::now_v7();
        seed_synthesis_with_embedding(&pool, &mock, id, agent, Visibility::Group, query).await;
    }
    let listed = server
        .list_syntheses(
            Parameters(ListSynthesesArgs {
                limit: Some(-1),
                offset: Some(-1),
                include_stale: None,
                skill_name: None,
            }),
            as_caller(&server, agent).await,
        )
        .await
        .expect("a negative limit and offset are clamped");
    let listed = body_json(&listed);
    let rows = listed.as_array().expect("array");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["query"], query);
    for absent in ["narrative", "subgraph_snapshot"] {
        assert!(rows[0].get(absent).is_none(), "{absent} is not in a list");
    }

    for (limit, want) in [(0, 1), (usize::MAX, 2)] {
        let hits = server
            .recall_synthesis(
                Parameters(RecallSynthesisArgs {
                    query: query.into(),
                    limit: Some(limit),
                    min_score: None,
                    include_stale: None,
                }),
                as_caller(&server, agent).await,
            )
            .await
            .expect("an out-of-range limit is clamped");
        assert_eq!(
            body_json(&hits).as_array().expect("array").len(),
            want,
            "{limit}"
        );
    }
}
