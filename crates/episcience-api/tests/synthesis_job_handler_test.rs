//! Integration test for [`SynthesisJobHandler`].
//!
//! Drives single jobs through every pipeline stage on the run's shared clone
//! of the E1 template (`scripts/e1-test-db.sh` exports `DATABASE_URL`; the
//! template is seeded with two public `origami` claims, `aaaa…` / `bbbb…`,
//! which stage 1 recalls). Every job runs the way `episcience-worker` runs it
//! ([`SynthesisJobHandler::run`] on an owner session of the
//! `episcience_worker` application login, acting as the job row's
//! principal): the only runtime the handler has since the in-process runner
//! was deleted. Fixtures are written on the clone's superuser pool.
//!
//! Run through `scripts/e1-test-db.sh <batch> -- cargo test --test synthesis_job_handler_test`.
//!
//! # What this test exercises
//!
//! - Stage 1 — `recall::recall("origami")` → 2 claim ids (text-search fallback).
//! - Stage 2 — Empty edge provider → snapshot has the 2 seed ids only.
//!   NOTE: this means BFS / relevance-prune are NOT exercised here —
//!   `EmptyEdgeProvider` returns no neighbours so the traversal loop
//!   immediately drains. Phase 4 will add a real edge provider and a
//!   companion test that exercises the BFS path.
//! - Stage 3 — `cluster_signed` with no edges → 2 singleton clusters.
//! - Stage 4 — Narrates each cluster via the mock LLM.
//! - Stage 5 — Composes the final narrative via the mock LLM.
//! - Stage 6 — Plans 4 provo edges (2 WAS_DERIVED_FROM + 1 ATTRIBUTED_TO + 0
//!   REFINES + 0 COMPOSED_OF), embeds narrative head, writes edges via
//!   kernel edges in process, marks synthesis complete.
//!
//! Asserts:
//! - `run` returns `Ok(JobResult)` with the synthesis id in the output.
//! - `syntheses.status = 'complete'` and narrative non-empty.
//! - `synthesis_provo_edges` rows are all written (`written_at IS NOT NULL`).
//! - every outbox row names the kernel edge written for it.
#[path = "../../episcience-db/tests/support/mod.rs"]
mod testdb;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use epigraph_db::{ScopedPool, ScopedPoolOptions, SessionGucMode};
use epigraph_embeddings::errors::EmbeddingError;
use epigraph_embeddings::service::{EmbeddingService, TokenUsage};
use epigraph_jobs::JobResult;
use epigraph_service::llm::MockLlmClient;
use episcience_api::jobs::synthesis_job::RunError;
use episcience_api::jobs::{
    resolve_skill_for_row, EmptyEdgeProvider, OwnerSession, StageSession, SynthesisJobHandler,
    SynthesisJobPayload,
};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use uuid::Uuid;

// ─── Test doubles ───────────────────────────────────────────────────────────

/// Embedder that:
/// - errors on `generate_query` to force `recall::recall` onto the text-search
///   fallback (deterministic against the pre-seeded `origami` claims).
/// - returns a fixed 1536-dim embedding from `generate` (used by Stage 6
///   narrative-head embedding; the column is `vector(1536)`).
/// - errors on `get` (used by Stage 2 relevance closure — but with
///   `EmptyEdgeProvider` no neighbours are visited so it's never called).
///   The production embedder (`OpenAiProvider`) errors on `get` too, so a
///   stage that ranks claims by `get` would find nothing in production.
/// - `query`: `None` (the default) makes `generate_query` error; `Some(v)`
///   makes it return `v` (the theme-seed tests, which need a query vector).
#[derive(Debug)]
struct TestEmbedder {
    embedding: Vec<f32>,
    query: Option<Vec<f32>>,
}

impl Default for TestEmbedder {
    fn default() -> Self {
        Self {
            // 1536 = primary embedding dim per epigraph migration 5013.
            embedding: (0..1536).map(|i| (i as f32) * 1e-4).collect(),
            query: None,
        }
    }
}

#[async_trait]
impl EmbeddingService for TestEmbedder {
    async fn generate(&self, _text: &str) -> Result<Vec<f32>, EmbeddingError> {
        Ok(self.embedding.clone())
    }
    async fn batch_generate(&self, _texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbeddingError> {
        Ok(vec![self.embedding.clone()])
    }
    fn dimension(&self) -> usize {
        self.embedding.len()
    }
    fn token_usage(&self) -> TokenUsage {
        TokenUsage::default()
    }
    fn reset_token_usage(&self) {}
    async fn health_check(&self) -> Result<(), EmbeddingError> {
        Ok(())
    }
    async fn generate_query(&self, _text: &str) -> Result<Vec<f32>, EmbeddingError> {
        if let Some(q) = &self.query {
            return Ok(q.clone());
        }
        // Force text-search fallback in recall::recall — same trick as
        // synthesis_pipeline_stage1_test::ErroringEmbedder.
        Err(EmbeddingError::ApiError {
            message: "test stub: generate_query disabled".to_string(),
            status_code: None,
        })
    }
}

// ─── DB helpers ─────────────────────────────────────────────────────────────

/// The run's shared clone of the E1 template (scripts/e1-test-db.sh). Refuses
/// port 5432 and any database name not ending in `_test`; no default DSN.
async fn connect() -> PgPool {
    testdb::shared_pool("DATABASE_URL").await
}

/// `ENGINE_POOL` on the database `pool` is connected to: an unstamped pool
/// of the `episcience_worker` application login, exactly what
/// `episcience-worker` hands the handler for the engine's reads
/// (`V1-engine-takes-pool`: public claims only until KE-1).
async fn engine_pool(pool: &PgPool) -> PgPool {
    let opts = testdb::check_test_url(&testdb::login_url_for(pool, testdb::WORKER_LOGIN))
        .unwrap_or_else(|e| panic!("{e}"));
    let engine = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(opts)
        .await
        .expect("ENGINE_POOL on the worker login");
    // Not vacuous: every run below is an UNPRIVILEGED session's.
    episcience_db::tenancy_contract::refuse_privileged_session(&engine)
        .await
        .expect("the worker login is unprivileged");
    engine
}

/// Run `handler` for the job whose payload is `payload` the way
/// `episcience-worker` runs a claimed job: acting as the job ROW's
/// `principal_id` (read here as the queue definer returns it), on an owner
/// session of the `episcience_worker` login (every stage in its own
/// transaction stamped as that principal, re-resolved and checked against
/// the synthesis' owner group first).
async fn run_owned(
    pool: &PgPool,
    handler: &SynthesisJobHandler,
    payload: &serde_json::Value,
) -> Result<JobResult, RunError> {
    let payload: SynthesisJobPayload =
        serde_json::from_value(payload.clone()).expect("a synthesis payload");
    let principal: Uuid =
        sqlx::query_scalar("SELECT principal_id FROM synthesis_jobs WHERE id = $1")
            .bind(payload.synthesis_id)
            .fetch_one(pool)
            .await
            .expect("the job row's principal");
    let url = testdb::login_url_for(pool, testdb::WORKER_LOGIN);
    let scoped = ScopedPool::connect_with_options(
        &url,
        SessionGucMode::Session,
        ScopedPoolOptions {
            max_connections: 2,
            ..ScopedPoolOptions::default()
        },
    )
    .await
    .expect("stamped pool on the worker login");
    let resolve_pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(testdb::check_test_url(&url).unwrap_or_else(|e| panic!("{e}")))
        .await
        .expect("RESOLVE_POOL on the worker login");
    let session = StageSession::Owner(OwnerSession {
        scoped: Arc::new(scoped),
        resolve_pool,
        principal,
        synthesis_id: payload.synthesis_id,
        claim: None,
    });
    handler.run(&session, payload, principal).await
}

fn test_agent_id() -> Uuid {
    "f3951e28-9356-42b6-9c80-27dd9f01b19d".parse().unwrap()
}

async fn insert_synthesis_row(pool: &PgPool, synthesis_id: Uuid, query: &str) {
    sqlx::query(
        "INSERT INTO syntheses
         (id, query, agent_id, status, subgraph_snapshot,
          clustering_method, llm_provider, llm_model,
          content_hash, visibility, owner_group_id)
         VALUES ($1, $2, $3, 'pending', '{}'::jsonb,
                 'signed_louvain', 'mock', 'mock-model',
                 $4, 'public', public.epigraph_ensure_personal_group($3))",
    )
    .bind(synthesis_id)
    .bind(query)
    .bind(test_agent_id())
    .bind(&[0u8; 32][..])
    .execute(pool)
    .await
    .expect("insert synthesis row");
}

/// Insert a minimum-viable `syntheses` row with an explicit `skill_name`.
/// Used by `resolve_skill_for_row_*` tests. The DB CHECK constraint added
/// in migration 5020 only permits `skill_name = 'baseline'`; passing any
/// other value here will fail the insert (which is the intended behaviour
/// until Task 5.1 expands the constraint).
async fn insert_test_synthesis_with_skill(pool: &PgPool, skill_name: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO syntheses
         (id, query, agent_id, status, subgraph_snapshot,
          clustering_method, llm_provider, llm_model,
          content_hash, visibility, skill_name, owner_group_id)
         VALUES ($1, $2, $3, 'pending', '{}'::jsonb,
                 'signed_louvain', 'mock', 'mock-model',
                 $4, 'group', $5, public.epigraph_ensure_personal_group($3))",
    )
    .bind(id)
    .bind("resolve-skill-test")
    .bind(test_agent_id())
    .bind(&[0u8; 32][..])
    .bind(skill_name)
    .execute(pool)
    .await
    .expect("insert synthesis row with skill_name");
    id
}

async fn insert_synthesis_job_row(pool: &PgPool, synthesis_id: Uuid, payload: &serde_json::Value) {
    sqlx::query(
        "INSERT INTO synthesis_jobs (id, job_type, payload, state, principal_id)
         VALUES ($1, 'synthesis', $2, 'queued', ($2->>'agent_id')::uuid)",
    )
    .bind(synthesis_id)
    .bind(payload)
    .execute(pool)
    .await
    .expect("insert synthesis_jobs row");
}

async fn cleanup(pool: &PgPool, synthesis_id: Uuid) {
    // Phase 7: descendants first. A rejected synthesis may have spawned a
    // refinement child (parent_synthesis_id FK has no ON DELETE CASCADE),
    // and that child carries its own provo edges + synthesis_jobs row.
    // Recursively drop them, then the row itself.
    let descendants: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM syntheses WHERE parent_synthesis_id = $1")
            .bind(synthesis_id)
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    for child in descendants {
        Box::pin(cleanup(pool, child)).await;
    }

    let _ = sqlx::query("DELETE FROM synthesis_provo_edges WHERE synthesis_id = $1")
        .bind(synthesis_id)
        .execute(pool)
        .await;
    let _ = sqlx::query("DELETE FROM synthesis_embeddings WHERE synthesis_id = $1")
        .bind(synthesis_id)
        .execute(pool)
        .await;
    let _ = sqlx::query("DELETE FROM synthesis_clusters WHERE synthesis_id = $1")
        .bind(synthesis_id)
        .execute(pool)
        .await;
    let _ = sqlx::query("DELETE FROM synthesis_claim_membership WHERE synthesis_id = $1")
        .bind(synthesis_id)
        .execute(pool)
        .await;
    let _ = sqlx::query("DELETE FROM synthesis_jobs WHERE id = $1")
        .bind(synthesis_id)
        .execute(pool)
        .await;
    let _ = sqlx::query("DELETE FROM syntheses WHERE id = $1")
        .bind(synthesis_id)
        .execute(pool)
        .await;
}

/// The row's `llm_provider`, `llm_model` and `llm_call_count` name the
/// provider that actually ran (`<prefix>-mock` / `<prefix>-model`) and the
/// number of calls the mock itself observed (never the stored defaults).
async fn assert_records_the_llm_that_ran(
    pool: &PgPool,
    synthesis_id: Uuid,
    prefix: &str,
    observed_calls: u32,
) {
    assert!(observed_calls > 0, "the mock must have been called");
    let row: (String, String, i32) = sqlx::query_as(
        "SELECT llm_provider, llm_model, llm_call_count FROM syntheses WHERE id = $1",
    )
    .bind(synthesis_id)
    .fetch_one(pool)
    .await
    .expect("llm columns");
    assert_eq!(
        row,
        (
            format!("{prefix}-mock"),
            format!("{prefix}-model"),
            i32::try_from(observed_calls).expect("call count fits i32"),
        ),
        "the row must record the provider, model and call count that ran"
    );
}

// ─── Tests ───────────────────────────────────────────────────────────────────
//
// Note on seeds: `epigraph_dev_synthesis` is pre-seeded with two `origami`
// claims (`aaaa…` and `bbbb…`) by Phase 0. Stage 1's text-search fallback
// (forced by `TestEmbedder::generate_query` erroring) returns both for query
// `origami`. Both ids are lowercase hex, satisfying the Stage 4 citation
// regex `[0-9a-f-]{36}` if any cluster summary cites them.

/// End-to-end: handler runs all 6 stages, returns Success, leaves the
/// synthesis `status='complete'` with provo edges all written.
#[tokio::test]
async fn synthesis_handler_runs_all_stages_to_completion() {
    let pool = connect().await;
    let synthesis_id = Uuid::now_v7();
    let query = "origami";

    // Pre-create the synthesis row + the synthesis_jobs row.
    insert_synthesis_row(&pool, synthesis_id, query).await;
    let payload_value = serde_json::to_value(SynthesisJobPayload {
        synthesis_id,
        query: query.into(),
        traversal_config: None,
        agent_id: test_agent_id(),
        parent_synthesis_id: None,
        prereq_synthesis_ids: vec![],
        workflow_run_id: None,
        seed_theme_id: None,
    })
    .expect("serialize payload");
    insert_synthesis_job_row(&pool, synthesis_id, &payload_value).await;

    // The pipeline produces N singleton clusters, one per seed (Stage 3 with
    // an empty edge list). Stage 4 narrates each cluster and Stage 5 composes
    // a final narrative from one `{{CLUSTER_n}}` placeholder per cluster.
    // Stage 4's summaries must cite member ids that are only known at run
    // time, so a static `MockLlmClient::with_responses` cannot script them.
    // `LiveStage5Llm` (defined below) sidesteps this by reading the
    // freshly-inserted cluster rows from the DB on each call.
    let llm = Arc::new(LiveStage5Llm::new(pool.clone(), synthesis_id));
    let handler = SynthesisJobHandler::new(
        engine_pool(&pool).await,
        Arc::new(TestEmbedder::default()),
        llm.clone(),
        Arc::new(EmptyEdgeProvider),
        20, // cost_budget — generous; handler should consume ≤ 3 calls.
        "test-embedding-model",
        false,
    );

    let result = run_owned(&pool, &handler, &payload_value).await;

    // Diagnostics if the handler errors — print the row state so the failure
    // message points at the right stage.
    if let Err(ref e) = result {
        let row: Option<(String, Option<String>)> =
            sqlx::query_as("SELECT status, narrative FROM syntheses WHERE id = $1")
                .bind(synthesis_id)
                .fetch_optional(&pool)
                .await
                .unwrap();
        eprintln!("handler.run errored: {e:?}; row state = {row:?}");
    }

    let job_result = result.expect("handler should run to completion");
    assert_eq!(
        job_result
            .output
            .get("synthesis_id")
            .and_then(|v| v.as_str()),
        Some(synthesis_id.to_string()).as_deref(),
    );

    // Synthesis row should be `complete` with non-null narrative AND the
    // Stage 6 verifier outcome persisted (Accept) with attempts = 1.
    let (status, narrative, verifier_outcome, verifier_attempts): (
        String,
        Option<String>,
        Option<serde_json::Value>,
        i16,
    ) = sqlx::query_as(
        "SELECT status, narrative, verifier_outcome, verifier_attempts \
         FROM syntheses WHERE id = $1",
    )
    .bind(synthesis_id)
    .fetch_one(&pool)
    .await
    .expect("fetch synthesis row");
    assert_eq!(status, "complete");
    assert!(
        narrative.as_deref().is_some_and(|n| !n.is_empty()),
        "narrative should be non-empty after Stage 5/6, got {narrative:?}"
    );
    let outcome_json = verifier_outcome.expect("verifier_outcome should be persisted");
    assert_eq!(
        outcome_json["kind"].as_str(),
        Some("accept"),
        "expected Accept outcome on successful run, got {outcome_json}"
    );
    assert_eq!(
        verifier_attempts, 1,
        "verifier should have run exactly once"
    );
    assert_records_the_llm_that_ran(&pool, synthesis_id, "live-stage5", llm.calls()).await;

    // synthesis_provo_edges: Stage 6 plans (cited × WAS_DERIVED_FROM) + 1
    // ATTRIBUTED_TO. With 2 singleton clusters and 1 member each = 2 cited
    // claims = 2 WAS_DERIVED_FROM + 1 ATTRIBUTED_TO = 3 edges total. All
    // should be written (`written_at IS NOT NULL`).
    let pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM synthesis_provo_edges
             WHERE synthesis_id = $1 AND written_at IS NULL",
    )
    .bind(synthesis_id)
    .fetch_one(&pool)
    .await
    .expect("count pending");
    assert_eq!(pending, 0, "all provo edges should be written");

    let total: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM synthesis_provo_edges WHERE synthesis_id = $1")
            .bind(synthesis_id)
            .fetch_one(&pool)
            .await
            .expect("count total");
    assert!(
        total >= 3,
        "expected ≥ 3 provo edges (2 cited claims + 1 agent), got {total}"
    );

    // E1f: stage 6 writes the kernel PROV edges IN PROCESS on the stage
    // transaction; every written outbox row names a real kernel edge whose
    // source is this synthesis. Kills: marking rows written without an edge.
    let kernel_edges: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM edges e
           JOIN synthesis_provo_edges p ON p.epigraph_edge_id = e.id
          WHERE p.synthesis_id = $1 AND e.source_id = $1 AND e.source_type = 'synthesis'
            AND e.relationship = p.predicate AND e.target_id = p.target_id",
    )
    .bind(synthesis_id)
    .fetch_one(&pool)
    .await
    .expect("count kernel edges");
    assert_eq!(
        kernel_edges, total,
        "every outbox row names the kernel edge written for it"
    );

    cleanup(&pool, synthesis_id).await;
}

/// An acting principal that cannot be resolved stops the job before any
/// stage runs: `run` returns an AUTHORITY refusal (terminal: the worker
/// finishes the job `failed: authority` and never retries it), the synthesis
/// row is never touched (the principal's authority to write it is unknown),
/// no stage writes and the model is never called.
///
/// Kills: running the stages with a fallback viewer when resolution fails,
/// and mapping a lasting failure to a retryable error.
#[tokio::test]
async fn handler_fails_closed_when_the_owner_cannot_be_resolved() {
    let db = testdb::TestDb::fresh().await;
    let pool = db.admin.clone();
    let synthesis_id = Uuid::now_v7();
    insert_synthesis_row(&pool, synthesis_id, "origami").await;
    let payload_value = serde_json::to_value(SynthesisJobPayload {
        synthesis_id,
        query: "origami".into(),
        traversal_config: None,
        agent_id: test_agent_id(),
        parent_synthesis_id: None,
        prereq_synthesis_ids: vec![],
        workflow_run_id: None,
        seed_theme_id: None,
    })
    .expect("serialize payload");
    insert_synthesis_job_row(&pool, synthesis_id, &payload_value).await;
    let llm = Arc::new(LiveStage5Llm::new(pool.clone(), synthesis_id));
    let handler = SynthesisJobHandler::new(
        engine_pool(&pool).await,
        Arc::new(TestEmbedder::default()),
        llm.clone(),
        Arc::new(EmptyEdgeProvider),
        20,
        "test-embedding-model",
        false,
    );
    // An unknown principal resolves to an EMPTY viewer (public only), which
    // is not a failure. A resolution failure needs the membership read itself
    // to fail, so on this throwaway clone the kernel function that makes it
    // raises an error no retry can pass. (One that may pass, a schema being
    // changed among them, is retried: `worker_test`.)
    sqlx::raw_sql(
        "ALTER FUNCTION public.epigraph_readable_teams(uuid) RENAME TO fixture_inner;
         CREATE FUNCTION public.epigraph_readable_teams(p_agent uuid)
             RETURNS TABLE (group_id uuid, via text) LANGUAGE plpgsql AS $$ BEGIN
                 RAISE EXCEPTION 'fixture' USING ERRCODE = 'XX000';
             END $$;
         GRANT EXECUTE ON FUNCTION public.epigraph_readable_teams(uuid) TO PUBLIC",
    )
    .execute(&pool)
    .await
    .expect("break membership reads on this clone");
    let result = run_owned(&pool, &handler, &payload_value).await;
    match result {
        Err(RunError::Authority(m)) => assert!(m.contains("cannot be resolved"), "{m}"),
        other => panic!("expected an authority refusal, got {other:?}"),
    }
    let status: String = sqlx::query_scalar("SELECT status FROM syntheses WHERE id = $1")
        .bind(synthesis_id)
        .fetch_one(&pool)
        .await
        .expect("row");
    assert_eq!(status, "pending", "the row is never touched");
    let members: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM synthesis_claim_membership WHERE synthesis_id = $1",
    )
    .bind(synthesis_id)
    .fetch_one(&pool)
    .await
    .expect("count");
    assert_eq!(members, 0, "no stage may run");
    assert_eq!(
        *llm.call_count.lock().unwrap(),
        0,
        "the model is never called"
    );
}

/// T-J8 end to end (brief E1f requirement 3): `run` APPLIES the seed filter
/// to what the engine recalls. A public synthesis keeps public seeds only; a
/// group synthesis keeps public seeds plus claims its own owner group owns;
/// a claim of any other group never seeds it, whoever can read it.
///
/// The engine's reads run on the handler's `pool`. Here that is the fresh
/// clone's superuser pool, standing in for the engine read the KE-1
/// follow-up puts on the owner's stamped connection: it lets recall return
/// what the acting principal can read (H1's `group(H1pg)` and `group(T2)`
/// claims), which the worker's unstamped `ENGINE_POOL` cannot (public rows
/// only, V1), so the filter is observable today. Only the engine read is
/// substituted: every stage transaction, the filter's included, runs on the
/// `episcience_worker` login stamped as H1 ([`run_owned`]). At the KE-1
/// follow-up this pool becomes the stamped connection.
///
/// Positive controls (not vacuous): each non-public claim joins the group
/// synthesis its own group owns, so recall did return it.
///
/// Kills: `run` computing the filter and seeding stage 2 with the unfiltered
/// recall (the public synthesis would take H1's group claim, which the claim
/// guard admits on a row of H1's own group; a group(T) or group(T2) synthesis
/// would fail on the claim guard instead of completing), and a filter that
/// admits every group the owner can READ rather than the synthesis' own.
#[tokio::test]
async fn t_j8_run_seeds_only_from_public_claims_and_the_synthesis_own_group() {
    let db = testdb::TestDb::fresh().await;
    let admin = db.admin.clone();
    // The stage session's login is an unprivileged application login.
    let _ = engine_pool(&admin).await;
    let h1 = testdb::principal(&admin, "h1").await;
    let team_t = testdb::team_group(&admin, &h1, &[]).await;
    let team_t2 = testdb::team_group(&admin, &h1, &[]).await;
    let in_h1pg = testdb::claim(
        &admin,
        h1.agent,
        "origami seed-filter note owned by H1 personal group",
        0.9,
        epigraph_core::TenancyDecl::group(h1.personal_group),
    )
    .await;
    let in_t2 = testdb::claim(
        &admin,
        h1.agent,
        "origami seed-filter note owned by team T2",
        0.9,
        epigraph_core::TenancyDecl::group(team_t2),
    )
    .await;
    assert_eq!(
        testdb::claim_pair(&admin, in_h1pg).await,
        ("group".to_string(), h1.personal_group)
    );
    assert_eq!(
        testdb::claim_pair(&admin, in_t2).await,
        ("group".to_string(), team_t2)
    );
    let public_seed = Uuid::from_u128(0xaaaaaaaa_aaaa_aaaa_aaaa_aaaaaaaaaaaa);

    // (visibility, owner group, takes the H1pg claim, takes the T2 claim)
    let cases = [
        ("public", h1.personal_group, false, false),
        ("group", h1.personal_group, true, false),
        ("group", team_t, false, false),
        ("group", team_t2, false, true),
    ];
    for (visibility, owner, takes_h1pg, takes_t2) in cases {
        let synthesis_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO syntheses
             (id, query, agent_id, status, subgraph_snapshot,
              clustering_method, llm_provider, llm_model,
              content_hash, visibility, owner_group_id)
             VALUES ($1, 'origami', $2, 'pending', '{}'::jsonb,
                     'signed_louvain', 'mock', 'mock-model', $3, $4, $5)",
        )
        .bind(synthesis_id)
        .bind(h1.agent)
        .bind(&[0u8; 32][..])
        .bind(visibility)
        .bind(owner)
        .execute(&admin)
        .await
        .expect("insert synthesis row");
        let payload_value = serde_json::to_value(SynthesisJobPayload {
            synthesis_id,
            query: "origami".into(),
            traversal_config: None,
            agent_id: h1.agent,
            parent_synthesis_id: None,
            prereq_synthesis_ids: vec![],
            workflow_run_id: None,
            seed_theme_id: None,
        })
        .expect("serialize payload");
        insert_synthesis_job_row(&admin, synthesis_id, &payload_value).await;
        let handler = SynthesisJobHandler::new(
            admin.clone(),
            Arc::new(TestEmbedder::default()),
            Arc::new(LiveStage5Llm::new(admin.clone(), synthesis_id)),
            Arc::new(EmptyEdgeProvider),
            20,
            "test-embedding-model",
            false,
        );
        let case = format!("{visibility} synthesis owned by {owner}");
        run_owned(&admin, &handler, &payload_value)
            .await
            .unwrap_or_else(|e| panic!("{case}: completes: {e:?}"));
        let members: Vec<Uuid> = sqlx::query_scalar(
            "SELECT claim_id FROM synthesis_claim_membership WHERE synthesis_id = $1",
        )
        .bind(synthesis_id)
        .fetch_all(&admin)
        .await
        .expect("membership");
        assert!(members.contains(&public_seed), "{case}: {members:?}");
        assert_eq!(
            members.contains(&in_h1pg),
            takes_h1pg,
            "{case}: {members:?}"
        );
        assert_eq!(members.contains(&in_t2), takes_t2, "{case}: {members:?}");
        let (status, stored): (String, String) =
            sqlx::query_as("SELECT status, visibility FROM syntheses WHERE id = $1")
                .bind(synthesis_id)
                .fetch_one(&admin)
                .await
                .expect("row");
        assert_eq!(status, "complete", "{case}");
        assert_eq!(stored, visibility, "{case}: never narrowed");
    }
}

/// Stage 6 reject path: an LLM whose composed narrative cites a claim outside
/// every cluster produces a narrative the verifier rejects
/// (`HallucinatedCitation`). The handler should persist `verifier_outcome`,
/// bump `verifier_attempts`, flip `status = 'rejected'`, and SKIP the publish
/// bundle (no provo edges, no narrative on the row, no edge writer calls).
#[tokio::test]
async fn synthesis_rejected_by_the_verifier_lands_status_rejected() {
    let pool = connect().await;
    let synthesis_id = Uuid::now_v7();
    let query = "origami";

    insert_synthesis_row(&pool, synthesis_id, query).await;
    let payload_value = serde_json::to_value(SynthesisJobPayload {
        synthesis_id,
        query: query.into(),
        traversal_config: None,
        agent_id: test_agent_id(),
        parent_synthesis_id: None,
        prereq_synthesis_ids: vec![],
        workflow_run_id: None,
        seed_theme_id: None,
    })
    .expect("serialize payload");
    insert_synthesis_job_row(&pool, synthesis_id, &payload_value).await;

    // RejectedStage6Llm is structurally identical to LiveStage5Llm but its
    // compose response cites OUTSIDE_CITATION outside the cluster blocks, so
    // the verifier rejects on HallucinatedCitation.
    let llm = Arc::new(RejectedStage6Llm::new(pool.clone(), synthesis_id));
    let handler = SynthesisJobHandler::new(
        engine_pool(&pool).await,
        Arc::new(TestEmbedder::default()),
        llm.clone(),
        Arc::new(EmptyEdgeProvider),
        20,
        "test-embedding-model",
        false,
    );

    let result = run_owned(&pool, &handler, &payload_value).await;
    let job_result =
        result.expect("handler should return Ok on Reject (rejection is not an error)");

    // Output payload carries the rejected status + rubric name so the
    // dispatcher can surface it without re-querying the row.
    assert_eq!(
        job_result.output.get("status").and_then(|v| v.as_str()),
        Some("rejected"),
        "output should advertise status=rejected, got {:?}",
        job_result.output
    );
    assert_eq!(
        job_result.output.get("rubric").and_then(|v| v.as_str()),
        Some("default_citation"),
        "output should name the default_citation rubric"
    );

    // Row state: rejected, verifier_outcome populated, verifier_attempts=1,
    // narrative is still null (publish was skipped).
    let (status, narrative, verifier_outcome, verifier_attempts): (
        String,
        Option<String>,
        Option<serde_json::Value>,
        i16,
    ) = sqlx::query_as(
        "SELECT status, narrative, verifier_outcome, verifier_attempts \
         FROM syntheses WHERE id = $1",
    )
    .bind(synthesis_id)
    .fetch_one(&pool)
    .await
    .expect("fetch synthesis row");
    assert_eq!(status, "rejected");
    assert!(
        narrative.is_none(),
        "publish bundle should be SKIPPED on Reject; narrative should remain NULL, got {narrative:?}"
    );
    let outcome_json = verifier_outcome.expect("verifier_outcome should be persisted on Reject");
    assert_eq!(outcome_json["kind"].as_str(), Some("reject"));
    assert_eq!(outcome_json["rubric"].as_str(), Some("default_citation"));
    assert_eq!(
        outcome_json["reason"]["hallucinated_citation"]["claim_id"].as_str(),
        Some(OUTSIDE_CITATION.to_string()).as_deref(),
        "the verifier must reject on the composer's out-of-cluster citation, got {outcome_json}"
    );
    assert_eq!(verifier_attempts, 1);
    // A rejected row records the model calls it spent too.
    assert_records_the_llm_that_ran(&pool, synthesis_id, "rejected-stage6", llm.calls()).await;

    // No provo edges OWNED BY the parent (Stage 6 publish was skipped) and
    // no edge-writer calls. Phase 7 may have inserted a REFINES edge with
    // synthesis_id = refinement_child, but that row's source is the child,
    // so a `WHERE synthesis_id = parent` count still returns 0.
    let edge_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM synthesis_provo_edges WHERE synthesis_id = $1")
            .bind(synthesis_id)
            .fetch_one(&pool)
            .await
            .expect("count edges");
    assert_eq!(
        edge_rows, 0,
        "Reject path must not plan any provo edges from the parent",
    );
    let kernel_edges: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM edges WHERE source_id = $1 AND source_type = 'synthesis'",
    )
    .bind(synthesis_id)
    .fetch_one(&pool)
    .await
    .expect("count kernel edges");
    assert_eq!(
        kernel_edges, 0,
        "Reject path must write no kernel edge from the parent"
    );

    cleanup(&pool, synthesis_id).await;
}

/// Phase 7 (refinement): a Reject from Stage 6 spawns a refinement child
/// via PROV-O REFINES, with the child's `refinement_temperature.depth_delta`
/// = parent's + 1 (= 1 when the parent started cold). The parent row is
/// marked `rejected` (terminal), and the child is enqueued in
/// `synthesis_jobs.state = 'queued'`. The REFINES edge is written with
/// `synthesis_id = child` (source) and `target_id = parent`.
#[tokio::test]
async fn rejected_synthesis_spawns_refinement_child() {
    let pool = connect().await;
    let synthesis_id = Uuid::now_v7();
    let query = "origami";

    insert_synthesis_row(&pool, synthesis_id, query).await;
    let payload_value = serde_json::to_value(SynthesisJobPayload {
        synthesis_id,
        query: query.into(),
        traversal_config: None,
        agent_id: test_agent_id(),
        parent_synthesis_id: None,
        prereq_synthesis_ids: vec![],
        workflow_run_id: None,
        seed_theme_id: None,
    })
    .expect("serialize payload");
    insert_synthesis_job_row(&pool, synthesis_id, &payload_value).await;
    // The parent JOB acts as a principal other than the parent row's author
    // (and the payload's agent), and the parent row names a prerequisite.
    let acting = testdb::principal(&pool, "refiner").await;
    let prereq = Uuid::now_v7();
    insert_synthesis_row(&pool, prereq, "prerequisite").await;
    sqlx::query("UPDATE syntheses SET prereq_synthesis_ids = ARRAY[$2]::uuid[] WHERE id = $1")
        .bind(synthesis_id)
        .bind(prereq)
        .execute(&pool)
        .await
        .expect("parent prerequisites");
    sqlx::query("UPDATE synthesis_jobs SET principal_id = $2 WHERE id = $1")
        .bind(synthesis_id)
        .bind(acting.agent)
        .execute(&pool)
        .await
        .expect("parent job principal");
    // The acting principal must be able to write the synthesis (the worker's
    // owner session checks it before every stage): the parent lives in the
    // refiner's own group while its row stays authored by another agent.
    sqlx::query("UPDATE syntheses SET owner_group_id = $2 WHERE id = $1")
        .bind(synthesis_id)
        .bind(acting.personal_group)
        .execute(&pool)
        .await
        .expect("the parent in the acting principal's group");

    // RejectedStage6Llm forces a Stage 6 reject (HallucinatedCitation).
    let llm = Arc::new(RejectedStage6Llm::new(pool.clone(), synthesis_id));
    let handler = SynthesisJobHandler::new(
        engine_pool(&pool).await,
        Arc::new(TestEmbedder::default()),
        llm.clone(),
        Arc::new(EmptyEdgeProvider),
        20,
        "test-embedding-model",
        false,
    );

    let result = run_owned(&pool, &handler, &payload_value).await;
    let job_result = result.expect("Reject path returns Ok");

    // Output names the refinement child + depth_delta=1.
    let child_id_str = job_result
        .output
        .get("refinement_child_id")
        .and_then(|v| v.as_str())
        .expect("output should include refinement_child_id on Reject");
    let child_id: Uuid = child_id_str.parse().expect("child_id parses as Uuid");
    assert_eq!(
        job_result
            .output
            .get("depth_delta")
            .and_then(|v| v.as_u64()),
        Some(1),
        "first refinement should anneal depth_delta 0 → 1, got {:?}",
        job_result.output,
    );

    // Parent row: status = 'rejected'.
    let parent_status: String = sqlx::query_scalar("SELECT status FROM syntheses WHERE id = $1")
        .bind(synthesis_id)
        .fetch_one(&pool)
        .await
        .expect("fetch parent status");
    assert_eq!(parent_status, "rejected");

    // Child row exists, parent_synthesis_id = parent, status = 'pending',
    // refinement_temperature.depth_delta = 1, allow_soft_verifier = true.
    let (child_status, child_parent, child_temp): (
        String,
        Option<Uuid>,
        Option<serde_json::Value>,
    ) = sqlx::query_as(
        "SELECT status, parent_synthesis_id, refinement_temperature
             FROM syntheses WHERE id = $1",
    )
    .bind(child_id)
    .fetch_one(&pool)
    .await
    .expect("fetch child row");
    assert_eq!(child_status, "pending", "child should start pending");
    assert_eq!(
        child_parent,
        Some(synthesis_id),
        "child.parent must equal original"
    );
    let temp_json = child_temp.expect("child should carry refinement_temperature");
    assert_eq!(
        temp_json["depth_delta"].as_u64(),
        Some(1),
        "child temp.depth_delta should be 1, got {temp_json}",
    );
    assert_eq!(
        temp_json["allow_soft_verifier"].as_bool(),
        Some(true),
        "child temp.allow_soft_verifier should be true, got {temp_json}",
    );

    // REFINES edge: source=child, target=parent.
    let refines_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM synthesis_provo_edges
         WHERE synthesis_id = $1 AND predicate = 'REFINES'
           AND target_kind = 'synthesis' AND target_id = $2",
    )
    .bind(child_id)
    .bind(synthesis_id)
    .fetch_one(&pool)
    .await
    .expect("count REFINES edge");
    assert_eq!(
        refines_count, 1,
        "exactly one REFINES edge child→parent should exist",
    );

    // Child is enqueued in synthesis_jobs as 'queued'.
    let child_job_state: String =
        sqlx::query_scalar("SELECT state FROM synthesis_jobs WHERE id = $1")
            .bind(child_id)
            .fetch_one(&pool)
            .await
            .expect("fetch child job state");
    assert_eq!(child_job_state, "queued", "child job must be enqueued");

    // T-W17 at the worker's refinement site: the child row is authored by,
    // and its job acts as, the parent JOB's principal (never the parent
    // row's author or the payload's agent). E1d review R10: the child row
    // carries the parent's prerequisites (publishability reads the row).
    let (child_author, child_prereqs): (Uuid, Option<Vec<Uuid>>) =
        sqlx::query_as("SELECT agent_id, prereq_synthesis_ids FROM syntheses WHERE id = $1")
            .bind(child_id)
            .fetch_one(&pool)
            .await
            .expect("child author and prerequisites");
    assert_eq!(child_author, acting.agent);
    assert_eq!(child_prereqs, Some(vec![prereq]));
    let (child_principal, child_payload_agent): (Uuid, String) = sqlx::query_as(
        "SELECT principal_id, payload->>'agent_id' FROM synthesis_jobs WHERE id = $1",
    )
    .bind(child_id)
    .fetch_one(&pool)
    .await
    .expect("child job principal");
    assert_eq!(child_principal, acting.agent);
    assert_eq!(child_payload_agent, acting.agent.to_string());

    // The pending child has run no model yet: it records none (not the
    // parent's), while the parent records the one that ran for it.
    let child_llm: (String, String, i32) = sqlx::query_as(
        "SELECT llm_provider, llm_model, llm_call_count FROM syntheses WHERE id = $1",
    )
    .bind(child_id)
    .fetch_one(&pool)
    .await
    .expect("child llm columns");
    assert_eq!(
        child_llm,
        (
            episcience_db::SynthesisRepository::LLM_UNRECORDED.to_string(),
            episcience_db::SynthesisRepository::LLM_UNRECORDED.to_string(),
            0
        )
    );
    assert_records_the_llm_that_ran(&pool, synthesis_id, "rejected-stage6", llm.calls()).await;

    cleanup(&pool, synthesis_id).await;
    cleanup(&pool, prereq).await;
}

/// A narration that never cites a cluster member now fails the job at
/// Stage 4, where its one retry is cheap, instead of running Stage 5 and
/// reaching a Stage 6 reject (and a refinement child) with every call spent.
/// `UncitedNarrationLlm` leaves every member uncited on every Stage 4 call
/// and composes a valid placeholder narrative, so without the Stage 4 check the run
/// lands `rejected` with a refinement child. Kills: `narrate_cluster`
/// accepting an uncited member; a handler that swallows the Stage 4 error.
#[tokio::test]
async fn uncited_narration_fails_the_job_at_stage_4_without_compose_or_refinement() {
    let pool = connect().await;
    let synthesis_id = Uuid::now_v7();
    let query = "origami";

    insert_synthesis_row(&pool, synthesis_id, query).await;
    let payload_value = serde_json::to_value(SynthesisJobPayload {
        synthesis_id,
        query: query.into(),
        traversal_config: None,
        agent_id: test_agent_id(),
        parent_synthesis_id: None,
        prereq_synthesis_ids: vec![],
        workflow_run_id: None,
        seed_theme_id: None,
    })
    .expect("serialize payload");
    insert_synthesis_job_row(&pool, synthesis_id, &payload_value).await;

    let llm = Arc::new(UncitedNarrationLlm::new(pool.clone(), synthesis_id));
    let handler = SynthesisJobHandler::new(
        engine_pool(&pool).await,
        Arc::new(TestEmbedder::default()),
        llm.clone(),
        Arc::new(EmptyEdgeProvider),
        20,
        "test-embedding-model",
        false,
    );

    match run_owned(&pool, &handler, &payload_value).await {
        Err(RunError::Failed(_)) => {}
        other => panic!("expected a Stage 4 failure, got {other:?}"),
    }

    // The first cluster's narration (1 attempt + 1 retry) is the last LLM
    // call: no later cluster is narrated and Stage 5 never runs.
    let prompts = llm.prompts.lock().unwrap().clone();
    assert!(
        prompts.iter().all(|p| !p.contains("{{CLUSTER_")),
        "no compose prompt may reach the LLM after a Stage 4 failure"
    );
    assert_eq!(prompts.len(), 2, "one narration attempt plus one retry");
    // A failed attempt records the LLM that ran too (B71 follow-up): the
    // two narration calls it spent, not the row's create-time values.
    assert_records_the_llm_that_ran(&pool, synthesis_id, "uncited-narration", 2).await;

    let (status, reason, verifier_outcome, verifier_attempts): (
        String,
        Option<String>,
        Option<serde_json::Value>,
        i16,
    ) = sqlx::query_as(
        "SELECT status, failure_reason, verifier_outcome, verifier_attempts \
         FROM syntheses WHERE id = $1",
    )
    .bind(synthesis_id)
    .fetch_one(&pool)
    .await
    .expect("fetch synthesis row");
    assert_eq!(status, "failed");
    let reason = reason.expect("a failure reason");
    assert!(
        reason.contains("narration left a cluster member uncited by its full id"),
        "the failure names the uncited member, got {reason}"
    );
    assert!(
        verifier_outcome.is_none(),
        "Stage 6 must not run, got {verifier_outcome:?}"
    );
    assert_eq!(verifier_attempts, 0);

    let children: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM syntheses WHERE parent_synthesis_id = $1")
            .bind(synthesis_id)
            .fetch_one(&pool)
            .await
            .expect("count refinement children");
    assert_eq!(children, 0, "a Stage 4 failure spawns no refinement child");

    cleanup(&pool, synthesis_id).await;
}

/// The LLM usage on the row covers every attempt: a first attempt that fails
/// at Stage 4 records its own provider and its 2 calls; the queue's retry (a
/// fresh run of the same row, here with another provider) records its own
/// provider and the calls of BOTH attempts, which the call budget counts.
///
/// Kills: recording usage on success only (attempt 1 would leave the
/// create-time values); a count that restarts with each attempt; a
/// failure-path provider that a later attempt does not replace.
#[tokio::test]
async fn llm_usage_covers_a_failed_attempt_and_its_retry() {
    let pool = connect().await;
    let synthesis_id = Uuid::now_v7();
    let query = "origami";

    insert_synthesis_row(&pool, synthesis_id, query).await;
    let payload_value = serde_json::to_value(SynthesisJobPayload {
        synthesis_id,
        query: query.into(),
        traversal_config: None,
        agent_id: test_agent_id(),
        parent_synthesis_id: None,
        prereq_synthesis_ids: vec![],
        workflow_run_id: None,
        seed_theme_id: None,
    })
    .expect("serialize payload");
    insert_synthesis_job_row(&pool, synthesis_id, &payload_value).await;

    // Attempt 1: Stage 4 refuses every narration and the job fails.
    let first = Arc::new(UncitedNarrationLlm::new(pool.clone(), synthesis_id));
    let handler = SynthesisJobHandler::new(
        engine_pool(&pool).await,
        Arc::new(TestEmbedder::default()),
        first.clone(),
        Arc::new(EmptyEdgeProvider),
        20,
        "test-embedding-model",
        false,
    );
    match run_owned(&pool, &handler, &payload_value).await {
        Err(RunError::Failed(_)) => {}
        other => panic!("expected attempt 1 to fail at Stage 4, got {other:?}"),
    }
    let first_calls = u32::try_from(first.prompts.lock().unwrap().len()).expect("fits");
    assert_eq!(first_calls, 2, "attempt 1: one narration plus one retry");
    assert_records_the_llm_that_ran(&pool, synthesis_id, "uncited-narration", first_calls).await;

    // Attempt 2 (the retry): a provider whose narrations cite every member.
    let second = Arc::new(LiveStage5Llm::new(pool.clone(), synthesis_id));
    let handler = SynthesisJobHandler::new(
        engine_pool(&pool).await,
        Arc::new(TestEmbedder::default()),
        second.clone(),
        Arc::new(EmptyEdgeProvider),
        20,
        "test-embedding-model",
        false,
    );
    run_owned(&pool, &handler, &payload_value)
        .await
        .expect("the retry runs to completion");
    let status: String = sqlx::query_scalar("SELECT status FROM syntheses WHERE id = $1")
        .bind(synthesis_id)
        .fetch_one(&pool)
        .await
        .expect("status");
    assert_eq!(status, "complete");
    let calls = first_calls + second.calls();
    assert_records_the_llm_that_ran(&pool, synthesis_id, "live-stage5", calls).await;

    cleanup(&pool, synthesis_id).await;
}

/// The row records the model THIS attempt's own calls ran on, through the
/// handler's real record path (`record_llm_usage` reading the attempt's
/// pipeline LLM), not the shared provider's own `model_name()`.
///
/// [`PerCallModelLlm`] is shared the way the worker's one provider is: each
/// call reports its own model (`call_model::report`), and then the provider's
/// `model_name()` moves on to another job's model, as a process-wide "last
/// model seen" would when another job's call lands in between.
///
/// Kills: recording the shared provider's `model_name()` (the row would
/// name `another-jobs-model`), and an attempt wrapper that ignores the
/// per-call report.
#[tokio::test]
async fn the_row_records_the_model_this_attempts_calls_reported() {
    let pool = connect().await;
    let synthesis_id = Uuid::now_v7();
    let query = "origami";

    insert_synthesis_row(&pool, synthesis_id, query).await;
    let payload_value = serde_json::to_value(SynthesisJobPayload {
        synthesis_id,
        query: query.into(),
        traversal_config: None,
        agent_id: test_agent_id(),
        parent_synthesis_id: None,
        prereq_synthesis_ids: vec![],
        workflow_run_id: None,
        seed_theme_id: None,
    })
    .expect("serialize payload");
    insert_synthesis_job_row(&pool, synthesis_id, &payload_value).await;

    let llm = Arc::new(PerCallModelLlm::new(LiveStage5Llm::new(
        pool.clone(),
        synthesis_id,
    )));
    let handler = SynthesisJobHandler::new(
        engine_pool(&pool).await,
        Arc::new(TestEmbedder::default()),
        llm.clone(),
        Arc::new(EmptyEdgeProvider),
        20,
        "test-embedding-model",
        false,
    );
    run_owned(&pool, &handler, &payload_value)
        .await
        .expect("the attempt runs to completion");

    // The double is live: the shared provider now names another job's model,
    // so a row naming the attempt's model can only come from the per-call
    // report.
    assert_eq!(
        epigraph_interfaces::LlmProvider::model_name(&*llm),
        "another-jobs-model"
    );
    let calls = i32::try_from(llm.inner.calls()).expect("fits");
    assert!(calls > 0, "the mock must have been called");
    assert_eq!(
        llm_usage(&pool, synthesis_id).await,
        (
            "per-call-mock".to_owned(),
            "this-attempts-model".to_owned(),
            calls
        ),
        "the row must name the model this attempt's calls reported"
    );

    cleanup(&pool, synthesis_id).await;
}

/// An LLM double over `inner` that reports, per call, the model the call ran
/// on (`this-attempts-model`) and afterwards answers `model_name()` with a
/// model another job's call resolved (`another-jobs-model`): a provider
/// shared across jobs whose own `model_name()` is process-last.
struct PerCallModelLlm {
    inner: LiveStage5Llm,
    process_last: Mutex<&'static str>,
}

impl PerCallModelLlm {
    fn new(inner: LiveStage5Llm) -> Self {
        Self {
            inner,
            process_last: Mutex::new("configured-model"),
        }
    }
}

impl std::fmt::Debug for PerCallModelLlm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PerCallModelLlm").finish()
    }
}

#[async_trait]
impl epigraph_interfaces::LlmProvider for PerCallModelLlm {
    fn name(&self) -> &str {
        "per-call-mock"
    }

    fn is_active(&self) -> bool {
        true
    }

    async fn complete_json(
        &self,
        prompt: &str,
    ) -> Result<serde_json::Value, epigraph_interfaces::LlmError> {
        let out = self.inner.complete_json(prompt).await;
        episcience_api::clients::call_model::report("this-attempts-model");
        *self.process_last.lock().unwrap() = "another-jobs-model";
        out
    }

    fn model_name(&self) -> &str {
        *self.process_last.lock().unwrap()
    }
}

/// An LLM double (`inner`) whose `on_call`-th call soft-deletes the synthesis
/// through the write `DELETE /syntheses/{id}` makes ([`delete_as_owner`]),
/// then answers as `inner` would: the user removes the row while its
/// job is in Stage 4. Its own `name()` / `model_name()` tell a recorded
/// usage apart from the create-time values.
struct DeletingLlm<I> {
    pool: PgPool,
    synthesis_id: Uuid,
    inner: I,
    /// The call it deletes the row on, counted down to 0.
    calls_left: std::sync::atomic::AtomicI32,
}

impl<I> DeletingLlm<I> {
    fn new(pool: PgPool, synthesis_id: Uuid, on_call: i32, inner: I) -> Self {
        Self {
            pool,
            synthesis_id,
            inner,
            calls_left: std::sync::atomic::AtomicI32::new(on_call),
        }
    }

    fn deleted(&self) -> bool {
        self.calls_left.load(std::sync::atomic::Ordering::SeqCst) <= 0
    }
}

impl<I> std::fmt::Debug for DeletingLlm<I> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeletingLlm").finish()
    }
}

#[async_trait]
impl<I: epigraph_interfaces::LlmProvider> epigraph_interfaces::LlmProvider for DeletingLlm<I> {
    fn name(&self) -> &str {
        "deleting-mock"
    }

    fn is_active(&self) -> bool {
        true
    }

    async fn complete_json(
        &self,
        prompt: &str,
    ) -> Result<serde_json::Value, epigraph_interfaces::LlmError> {
        if self
            .calls_left
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst)
            == 1
        {
            delete_as_owner(&self.pool, self.synthesis_id).await;
        }
        self.inner.complete_json(prompt).await
    }

    fn model_name(&self) -> &str {
        "deleting-model"
    }
}

/// The row's `(llm_provider, llm_model, llm_call_count)`.
async fn llm_usage(pool: &PgPool, synthesis_id: Uuid) -> (String, String, i32) {
    sqlx::query_as("SELECT llm_provider, llm_model, llm_call_count FROM syntheses WHERE id = $1")
        .bind(synthesis_id)
        .fetch_one(pool)
        .await
        .expect("llm columns")
}

/// The row's `(status, narrative)` and its outbox (provo edge) row count.
async fn status_narrative_and_edges(
    pool: &PgPool,
    synthesis_id: Uuid,
) -> (String, Option<String>, i64) {
    let (status, narrative): (String, Option<String>) =
        sqlx::query_as("SELECT status, narrative FROM syntheses WHERE id = $1")
            .bind(synthesis_id)
            .fetch_one(pool)
            .await
            .expect("row");
    let edges: i64 =
        sqlx::query_scalar("SELECT count(*) FROM synthesis_provo_edges WHERE synthesis_id = $1")
            .bind(synthesis_id)
            .fetch_one(pool)
            .await
            .expect("outbox count");
    (status, narrative, edges)
}

/// A synthesis the user deletes while its job runs (here during Stage 4's
/// first model call) is left as the user left it: the job stops before it
/// records the attempt's LLM usage, so the row keeps its create-time
/// `llm_*` values, stays `deleted` with no narrative, and gets no PROV
/// outbox rows. The stop is terminal (`RunError::Authority`, which the
/// worker never retries), not a retryable failure.
///
/// Kills: an unconditional `record_llm_usage` (the row would name
/// `deleting-mock`); a conditional one whose 0-row outcome the job ignores
/// (the run would go on to plan PROV edges and mark the row `complete`);
/// a retryable stop (`RunError::Failed`, whose retry restarts the row).
#[tokio::test]
async fn a_synthesis_deleted_mid_job_records_no_usage_and_stays_deleted() {
    let pool = connect().await;
    let synthesis_id = Uuid::now_v7();
    let query = "origami";

    insert_synthesis_row(&pool, synthesis_id, query).await;
    let payload_value = serde_json::to_value(SynthesisJobPayload {
        synthesis_id,
        query: query.into(),
        traversal_config: None,
        agent_id: test_agent_id(),
        parent_synthesis_id: None,
        prereq_synthesis_ids: vec![],
        workflow_run_id: None,
        seed_theme_id: None,
    })
    .expect("serialize payload");
    insert_synthesis_job_row(&pool, synthesis_id, &payload_value).await;

    let llm = Arc::new(DeletingLlm::new(
        pool.clone(),
        synthesis_id,
        3, // the compose, the last call
        LiveStage5Llm::new(pool.clone(), synthesis_id),
    ));
    let handler = SynthesisJobHandler::new(
        engine_pool(&pool).await,
        Arc::new(TestEmbedder::default()),
        llm.clone(),
        Arc::new(EmptyEdgeProvider),
        20,
        "test-embedding-model",
        false,
    );
    let result = run_owned(&pool, &handler, &payload_value).await;
    assert!(
        llm.deleted() && llm.inner.calls() > 0,
        "the row must have been deleted by a model call of this run"
    );

    assert_eq!(
        llm_usage(&pool, synthesis_id).await,
        ("mock".into(), "mock-model".into(), 3),
        "a row deleted mid-job keeps the calls made and names no LLM"
    );
    assert_eq!(
        status_narrative_and_edges(&pool, synthesis_id).await,
        ("deleted".into(), None, 0),
        "the deleted row is neither completed nor given PROV edges"
    );
    match result {
        Err(RunError::Authority(m)) => assert!(m.contains("deleted"), "{m}"),
        other => panic!("expected a terminal stop naming the deletion, got {other:?}"),
    }

    cleanup(&pool, synthesis_id).await;
}

/// A job attempt that starts on a row the user already deleted (the queue's
/// retry of an attempt that failed after the deletion: `mark_failed` leaves
/// a `deleted` row alone, and the retry is claimed all the same) does not
/// restart it: Stage 1 refuses to move a `deleted` row to `running`, so no
/// model runs and nothing is recorded, completed or given PROV edges. The
/// stop is terminal (`RunError::Authority`), so the worker does not retry
/// it again.
///
/// Kills: an unconditional Stage 1 `pending -> running` write (the attempt
/// would run every stage and mark the deleted row `complete`); a retryable
/// stop.
#[tokio::test]
async fn a_retry_of_a_deleted_synthesis_does_not_restart_it() {
    let pool = connect().await;
    let synthesis_id = Uuid::now_v7();
    let query = "origami";

    insert_synthesis_row(&pool, synthesis_id, query).await;
    let payload_value = serde_json::to_value(SynthesisJobPayload {
        synthesis_id,
        query: query.into(),
        traversal_config: None,
        agent_id: test_agent_id(),
        parent_synthesis_id: None,
        prereq_synthesis_ids: vec![],
        workflow_run_id: None,
        seed_theme_id: None,
    })
    .expect("serialize payload");
    insert_synthesis_job_row(&pool, synthesis_id, &payload_value).await;
    // The user deletes the row between attempts (the route's write).
    delete_as_owner(&pool, synthesis_id).await;

    let llm = Arc::new(LiveStage5Llm::new(pool.clone(), synthesis_id));
    let handler = SynthesisJobHandler::new(
        engine_pool(&pool).await,
        Arc::new(TestEmbedder::default()),
        llm.clone(),
        Arc::new(EmptyEdgeProvider),
        20,
        "test-embedding-model",
        false,
    );
    let result = run_owned(&pool, &handler, &payload_value).await;

    assert_eq!(
        status_narrative_and_edges(&pool, synthesis_id).await,
        ("deleted".into(), None, 0),
        "the deleted row is not restarted, completed or given PROV edges"
    );
    assert_eq!(llm.calls(), 0, "no model runs for a deleted row");
    assert_eq!(
        llm_usage(&pool, synthesis_id).await,
        ("mock".into(), "mock-model".into(), 0),
        "no LLM usage is recorded on a deleted row"
    );
    match result {
        Err(RunError::Authority(m)) => assert!(m.contains("deleted"), "{m}"),
        other => panic!("expected a terminal stop naming the deletion, got {other:?}"),
    }

    cleanup(&pool, synthesis_id).await;
}

/// A run that FAILS after the user deleted its synthesis (here Stage 4: the
/// row is deleted on the second narration, and every narration cites no
/// member) records nothing on the row either and says nothing about it: the
/// failure path's usage record is conditional too, so the row keeps its
/// create-time `llm_*` values, and finding the row no longer live there
/// stops the job terminally (`Authority`): no `mark_failed`, no
/// `synthesis.failed` event for the public row (events on), no retry.
///
/// Kills: an unconditional `record_llm_usage` on the failure path (the row
/// would name `deleting-mock`); a failure path
/// that ignores the 0-row record (a retryable `Failed`, and
/// `synthesis.failed` published for the deleted row).
#[tokio::test]
async fn a_synthesis_deleted_before_a_failed_attempt_ends_records_no_usage() {
    let pool = connect().await;
    let synthesis_id = Uuid::now_v7();
    let query = "origami";

    insert_synthesis_row(&pool, synthesis_id, query).await;
    let payload_value = serde_json::to_value(SynthesisJobPayload {
        synthesis_id,
        query: query.into(),
        traversal_config: None,
        agent_id: test_agent_id(),
        parent_synthesis_id: None,
        prereq_synthesis_ids: vec![],
        workflow_run_id: None,
        seed_theme_id: None,
    })
    .expect("serialize payload");
    insert_synthesis_job_row(&pool, synthesis_id, &payload_value).await;

    let llm = Arc::new(DeletingLlm::new(
        pool.clone(),
        synthesis_id,
        2, // the first cluster's second and last try
        UncitedNarrationLlm::new(pool.clone(), synthesis_id),
    ));
    let handler = SynthesisJobHandler::new(
        engine_pool(&pool).await,
        Arc::new(TestEmbedder::default()),
        llm.clone(),
        Arc::new(EmptyEdgeProvider),
        20,
        "test-embedding-model",
        true,
    );
    let result = run_owned(&pool, &handler, &payload_value).await;
    assert!(
        llm.deleted() && !llm.inner.prompts.lock().unwrap().is_empty(),
        "the row must have been deleted by a model call of this run"
    );

    assert_eq!(
        llm_usage(&pool, synthesis_id).await,
        ("mock".into(), "mock-model".into(), 2),
        "a row deleted mid-job keeps the calls made and names no LLM"
    );
    assert_eq!(
        status_narrative_and_edges(&pool, synthesis_id).await,
        ("deleted".into(), None, 0),
        "the deleted row is neither completed nor given PROV edges"
    );
    let reason: Option<String> =
        sqlx::query_scalar("SELECT failure_reason FROM syntheses WHERE id = $1")
            .bind(synthesis_id)
            .fetch_one(&pool)
            .await
            .expect("failure_reason");
    assert_eq!(reason, None, "mark_failed leaves a deleted row alone");
    let events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events \
          WHERE event_type::text LIKE 'synthesis.%' AND payload->>'synthesis_id' = ($1::uuid)::text",
    )
    .bind(synthesis_id)
    .fetch_one(&pool)
    .await
    .expect("events");
    assert_eq!(events, 0, "no synthesis.* event names the deleted row");
    match result {
        Err(RunError::Authority(m)) => assert!(m.contains("no longer live"), "{m}"),
        other => panic!("expected a terminal stop, got {other:?}"),
    }

    cleanup(&pool, synthesis_id).await;
}

/// Soft-delete synthesis `synthesis_id` through the write path
/// `DELETE /syntheses/{id}` uses: `SynthesisRepository::update_status_as`
/// to `deleted`, as the row's owner (`test_agent_id()`, whose personal
/// group owns every row these tests insert).
async fn delete_as_owner(pool: &PgPool, synthesis_id: Uuid) {
    let owner = testdb::viewer_of(pool, test_agent_id()).await;
    episcience_db::SynthesisRepository::update_status_as(
        pool,
        synthesis_id,
        episcience_core::synthesis::SynthesisStatus::Deleted,
        &owner,
    )
    .await
    .expect("the owner soft-deletes the synthesis");
}

/// An embedder double (a [`TestEmbedder`]) whose FIRST `generate` call (the
/// narrative-head embedding, stage 10b, the job's last remote call before
/// it publishes) soft-deletes the synthesis as its owner: the user removes
/// the row after its LLM usage was recorded and its outbox planned, while
/// the job waits on the embedding service.
#[derive(Debug)]
struct DeletingEmbedder {
    pool: PgPool,
    synthesis_id: Uuid,
    inner: TestEmbedder,
    deleted: std::sync::atomic::AtomicBool,
}

impl DeletingEmbedder {
    fn new(pool: PgPool, synthesis_id: Uuid) -> Self {
        Self {
            pool,
            synthesis_id,
            inner: TestEmbedder::default(),
            deleted: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn deleted(&self) -> bool {
        self.deleted.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait]
impl EmbeddingService for DeletingEmbedder {
    async fn generate(&self, text: &str) -> Result<Vec<f32>, EmbeddingError> {
        if !self.deleted.swap(true, std::sync::atomic::Ordering::SeqCst) {
            delete_as_owner(&self.pool, self.synthesis_id).await;
        }
        self.inner.generate(text).await
    }
    async fn batch_generate(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbeddingError> {
        self.inner.batch_generate(texts).await
    }
    fn dimension(&self) -> usize {
        self.inner.dimension()
    }
    fn token_usage(&self) -> TokenUsage {
        self.inner.token_usage()
    }
    fn reset_token_usage(&self) {
        self.inner.reset_token_usage()
    }
    async fn health_check(&self) -> Result<(), EmbeddingError> {
        self.inner.health_check().await
    }
    async fn generate_query(&self, text: &str) -> Result<Vec<f32>, EmbeddingError> {
        self.inner.generate_query(text).await
    }
}

/// What a job left for synthesis `id` after its row was deleted: the row's
/// status, narrative and verifier outcome, how many of its outbox rows name
/// a written kernel edge, its kernel edges, its stored embeddings, its
/// refinement children and its `synthesis.*` events.
#[derive(Debug, PartialEq)]
struct AfterDelete {
    status: String,
    narrative: Option<String>,
    verifier_outcome: Option<serde_json::Value>,
    written_outbox_rows: i64,
    kernel_edges: i64,
    embeddings: i64,
    children: i64,
    synthesis_events: i64,
}

impl AfterDelete {
    /// Nothing at all: the row as the user left it.
    fn untouched() -> Self {
        Self {
            status: "deleted".into(),
            narrative: None,
            verifier_outcome: None,
            written_outbox_rows: 0,
            kernel_edges: 0,
            embeddings: 0,
            children: 0,
            synthesis_events: 0,
        }
    }
}

async fn after_delete(pool: &PgPool, id: Uuid) -> AfterDelete {
    let (status, narrative, verifier_outcome): (String, Option<String>, Option<serde_json::Value>) =
        sqlx::query_as("SELECT status, narrative, verifier_outcome FROM syntheses WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("row");
    let count = |sql: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(sql)
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap_or_else(|e| panic!("{sql}: {e}"))
        }
    };
    AfterDelete {
        status,
        narrative,
        verifier_outcome,
        written_outbox_rows: count(
            "SELECT count(*) FROM synthesis_provo_edges \
              WHERE synthesis_id = $1 AND written_at IS NOT NULL",
        )
        .await,
        kernel_edges: count(
            "SELECT count(*) FROM edges WHERE source_id = $1 AND source_type = 'synthesis'",
        )
        .await,
        embeddings: count("SELECT count(*) FROM synthesis_embeddings WHERE synthesis_id = $1")
            .await,
        children: count("SELECT count(*) FROM syntheses WHERE parent_synthesis_id = $1").await,
        synthesis_events: count(
            "SELECT count(*) FROM events \
              WHERE event_type::text LIKE 'synthesis.%' AND payload->>'synthesis_id' = ($1::uuid)::text",
        )
        .await,
    }
}

fn plain_payload(synthesis_id: Uuid, query: &str) -> serde_json::Value {
    serde_json::to_value(SynthesisJobPayload {
        synthesis_id,
        query: query.into(),
        traversal_config: None,
        agent_id: test_agent_id(),
        parent_synthesis_id: None,
        prereq_synthesis_ids: vec![],
        workflow_run_id: None,
        seed_theme_id: None,
    })
    .expect("serialize payload")
}

/// A PUBLIC synthesis the user deletes while its job waits on the
/// narrative-head embedding (stage 10b: after the LLM usage is recorded,
/// the verifier outcome stored and the outbox planned) gets no provenance
/// and is not brought back: no kernel PROV edge, no written outbox row, no
/// stored embedding, no `synthesis.*` event (events on), and the row stays
/// `deleted` with no narrative. The stop is terminal (`Authority`).
///
/// Kills: an unconditional `save_narrative` (the row would end `complete`
/// with a narrative); a publish stage that does not re-check the row's
/// status under a lock (the kernel edges and `synthesis.complete` would be
/// written for the deleted row); a retryable stop.
#[tokio::test]
async fn a_synthesis_deleted_while_its_narrative_is_embedded_gets_no_provenance() {
    let pool = connect().await;
    let synthesis_id = Uuid::now_v7();
    insert_synthesis_row(&pool, synthesis_id, "origami").await;
    let payload_value = plain_payload(synthesis_id, "origami");
    insert_synthesis_job_row(&pool, synthesis_id, &payload_value).await;

    let embedder = Arc::new(DeletingEmbedder::new(pool.clone(), synthesis_id));
    let llm = Arc::new(LiveStage5Llm::new(pool.clone(), synthesis_id));
    let handler = SynthesisJobHandler::new(
        engine_pool(&pool).await,
        embedder.clone(),
        llm.clone(),
        Arc::new(EmptyEdgeProvider),
        20,
        "test-embedding-model",
        true,
    );
    let result = run_owned(&pool, &handler, &payload_value).await;
    assert!(
        embedder.deleted() && llm.calls() > 0,
        "the row must have been deleted during this run's narrative embedding"
    );

    let mut want = AfterDelete::untouched();
    // Stored before the deletion, while the row was live.
    want.verifier_outcome = after_delete(&pool, synthesis_id).await.verifier_outcome;
    assert!(
        want.verifier_outcome.is_some(),
        "the outcome predates the deletion"
    );
    assert_eq!(
        after_delete(&pool, synthesis_id).await,
        want,
        "a row deleted at 10b gets no provenance, no embedding, no event and no completion"
    );
    match result {
        Err(RunError::Authority(m)) => {
            assert!(m.contains("no longer live") && m.contains("deleted"), "{m}")
        }
        other => panic!("expected a terminal stop naming the deletion, got {other:?}"),
    }

    cleanup(&pool, synthesis_id).await;
}

/// Run a public synthesis whose row the user deletes at the moment its job
/// records the attempt's LLM usage (stage 9b: a test-only trigger on THIS
/// row's `llm_provider` write sets `status = 'deleted'` in the same
/// statement, the state a delete committed right after 9b leaves), with
/// `llm` and events on. The trigger and its function are dropped before the
/// caller asserts anything.
async fn run_deleted_at_9b(
    pool: &PgPool,
    synthesis_id: Uuid,
    llm: Arc<dyn epigraph_interfaces::LlmProvider>,
) -> Result<JobResult, RunError> {
    let tag = synthesis_id.simple().to_string();
    let func = format!("public.test_delete_at_9b_{tag}");
    sqlx::raw_sql(&format!(
        "CREATE FUNCTION {func}() RETURNS trigger LANGUAGE plpgsql AS $fn$
         BEGIN
             IF NEW.id = '{synthesis_id}'::uuid THEN NEW.status := 'deleted'; END IF;
             RETURN NEW;
         END $fn$;
         CREATE TRIGGER zz_test_delete_at_9b_{tag}
             BEFORE UPDATE OF llm_provider ON public.syntheses
             FOR EACH ROW EXECUTE FUNCTION {func}();"
    ))
    .execute(pool)
    .await
    .expect("install the delete-at-9b trigger");

    let payload_value = plain_payload(synthesis_id, "origami");
    insert_synthesis_job_row(pool, synthesis_id, &payload_value).await;
    let handler = SynthesisJobHandler::new(
        engine_pool(pool).await,
        Arc::new(TestEmbedder::default()),
        llm,
        Arc::new(EmptyEdgeProvider),
        20,
        "test-embedding-model",
        true,
    );
    let result = run_owned(pool, &handler, &payload_value).await;

    sqlx::raw_sql(&format!(
        "DROP TRIGGER IF EXISTS zz_test_delete_at_9b_{tag} ON public.syntheses;
         DROP FUNCTION IF EXISTS {func}();"
    ))
    .execute(pool)
    .await
    .expect("drop the delete-at-9b trigger");
    result
}

/// A synthesis deleted right after its job records the attempt's LLM usage
/// (stage 9b) is left as the user left it on BOTH verifier outcomes: the
/// accept path stores no verifier outcome, plans no outbox, writes no
/// kernel edge or event and does not complete the row; the reject path does
/// not overwrite `deleted` with `rejected` and spawns no refinement child
/// from the removed row. Both stops are terminal (`Authority`).
///
/// Kills: a post-9b stage that writes without re-checking the row's status
/// (accept: `verifier_outcome` stored, the row completed; reject: the row
/// marked `rejected` and a child inserted); a retryable stop.
#[tokio::test]
async fn a_synthesis_deleted_right_after_its_usage_is_recorded_is_neither_published_nor_refined() {
    let pool = connect().await;
    // Both paths run before anything is asserted, so a failure reports both.
    let mut seen = Vec::new();
    for path in ["accept", "reject"] {
        let synthesis_id = Uuid::now_v7();
        insert_synthesis_row(&pool, synthesis_id, "origami").await;
        let llm: Arc<dyn epigraph_interfaces::LlmProvider> = match path {
            "accept" => Arc::new(LiveStage5Llm::new(pool.clone(), synthesis_id)),
            _ => Arc::new(RejectedStage6Llm::new(pool.clone(), synthesis_id)),
        };
        let result = run_deleted_at_9b(&pool, synthesis_id, llm).await;
        let (provider, _, calls) = llm_usage(&pool, synthesis_id).await;
        let outbox: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM synthesis_provo_edges WHERE synthesis_id = $1",
        )
        .bind(synthesis_id)
        .fetch_one(&pool)
        .await
        .expect("outbox count");
        let stop = match result {
            Err(RunError::Authority(m)) => Some(m),
            other => {
                eprintln!("{path}: result {other:?}");
                None
            }
        };
        let after = after_delete(&pool, synthesis_id).await;
        eprintln!("{path}: {after:?}, outbox rows {outbox}, stop {stop:?}");
        seen.push((path, (provider, calls), after, outbox, stop));
        cleanup(&pool, synthesis_id).await;
    }
    for (path, (provider, calls), after, outbox, stop) in seen {
        assert!(
            provider.ends_with("-mock") && provider != "mock" && calls > 0,
            "{path}: 9b recorded this attempt's usage (the trigger fired on it): {provider} {calls}"
        );
        assert_eq!(
            (after, outbox),
            (AfterDelete::untouched(), 0),
            "{path}: nothing after 9b (no outbox either) lands on the deleted row"
        );
        let m = stop.unwrap_or_else(|| panic!("{path}: expected a terminal Authority stop"));
        assert!(
            m.contains("no longer live") && m.contains("deleted"),
            "{path}: the stop names the deletion: {m}"
        );
    }
}

/// Which write [`run_deleted_before`] deletes the synthesis before: the
/// stage-2 snapshot, the stage-3 clusters or the stage-4 narration, each in
/// its stage's own transaction.
#[derive(Debug, Clone, Copy, PartialEq)]
enum DeletedBefore {
    /// While stage 2 traverses (the edge provider's first call).
    Snapshot,
    /// In stage 2's own snapshot write (a test-only trigger sets `deleted`
    /// in the same statement), so stage 3 is the first write after it.
    Clusters,
    /// While stage 4 narrates ([`DeletingLlm`] around [`LiveStage5Llm`]).
    Narration,
}

/// An edge provider with no edges whose FIRST call soft-deletes the
/// synthesis as its owner: the user removes the row while stage 2 traverses.
struct DeletingEdgeProvider {
    pool: PgPool,
    synthesis_id: Uuid,
    deleted: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl episcience_core::synthesis::traversal::EdgeProvider for DeletingEdgeProvider {
    async fn neighbors(
        &self,
        _claim: Uuid,
        _types: &[episcience_core::synthesis::traversal::EdgeType],
    ) -> Vec<(Uuid, episcience_core::synthesis::traversal::EdgeType)> {
        if !self.deleted.swap(true, std::sync::atomic::Ordering::SeqCst) {
            delete_as_owner(&self.pool, self.synthesis_id).await;
        }
        Vec::new()
    }
}

/// What the stage-2 to 4 writes left for synthesis `id`: whether its
/// snapshot was stored, its membership rows, its cluster rows and how many
/// of those carry narrated text.
async fn stage_rows(pool: &PgPool, id: Uuid) -> (bool, i64, i64, i64) {
    sqlx::query_as(
        "SELECT s.subgraph_snapshot <> '{}'::jsonb,
                (SELECT count(*) FROM synthesis_claim_membership m WHERE m.synthesis_id = s.id),
                (SELECT count(*) FROM synthesis_clusters c WHERE c.synthesis_id = s.id),
                (SELECT count(*) FROM synthesis_clusters c
                  WHERE c.synthesis_id = s.id AND (c.title <> '' OR c.summary <> ''))
           FROM syntheses s WHERE s.id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .expect("stage rows")
}

/// Run a public synthesis whose row the user deletes at `point`, events on.
/// Returns the result and the model calls the run made.
async fn run_deleted_before(
    pool: &PgPool,
    synthesis_id: Uuid,
    point: DeletedBefore,
) -> (Result<JobResult, RunError>, u32) {
    let tag = synthesis_id.simple().to_string();
    let func = format!("public.test_delete_at_snapshot_{tag}");
    if point == DeletedBefore::Clusters {
        sqlx::raw_sql(&format!(
            "CREATE FUNCTION {func}() RETURNS trigger LANGUAGE plpgsql AS $fn$
             BEGIN
                 IF NEW.id = '{synthesis_id}'::uuid THEN NEW.status := 'deleted'; END IF;
                 RETURN NEW;
             END $fn$;
             CREATE TRIGGER zz_test_delete_at_snapshot_{tag}
                 BEFORE UPDATE OF subgraph_snapshot ON public.syntheses
                 FOR EACH ROW EXECUTE FUNCTION {func}();"
        ))
        .execute(pool)
        .await
        .expect("install the delete-at-snapshot trigger");
    }
    let payload_value = plain_payload(synthesis_id, "origami");
    insert_synthesis_job_row(pool, synthesis_id, &payload_value).await;
    // Stage 4's last narration is the run's second model call.
    let deleting = Arc::new(DeletingLlm::new(
        pool.clone(),
        synthesis_id,
        2,
        LiveStage5Llm::new(pool.clone(), synthesis_id),
    ));
    let live = Arc::new(LiveStage5Llm::new(pool.clone(), synthesis_id));
    let llm: Arc<dyn epigraph_interfaces::LlmProvider> = if point == DeletedBefore::Narration {
        deleting.clone()
    } else {
        live.clone()
    };
    let edges: Arc<dyn episcience_core::synthesis::traversal::EdgeProvider + Send + Sync> =
        if point == DeletedBefore::Snapshot {
            Arc::new(DeletingEdgeProvider {
                pool: pool.clone(),
                synthesis_id,
                deleted: std::sync::atomic::AtomicBool::new(false),
            })
        } else {
            Arc::new(EmptyEdgeProvider)
        };
    let handler = SynthesisJobHandler::new(
        engine_pool(pool).await,
        Arc::new(TestEmbedder::default()),
        llm,
        edges,
        20,
        "test-embedding-model",
        true,
    );
    let result = run_owned(pool, &handler, &payload_value).await;
    if point == DeletedBefore::Clusters {
        sqlx::raw_sql(&format!(
            "DROP TRIGGER IF EXISTS zz_test_delete_at_snapshot_{tag} ON public.syntheses;
             DROP FUNCTION IF EXISTS {func}();"
        ))
        .execute(pool)
        .await
        .expect("drop the delete-at-snapshot trigger");
    }
    (result, deleting.inner.calls() + live.calls())
}

/// A synthesis the user deletes before its stage-2, stage-3 or stage-4
/// write gets none of that stage's rows nor any later stage's: each of those
/// transactions holds the row and stops on a deleted one, like every write
/// after stage 9b. The job runs no model after the deletion it can see, ends
/// with the terminal `Authority` stop naming the deletion, and leaves the
/// row as the user left it (no outcome, provenance or event).
///
/// Kills, each on its own deletion point: the stage-2 write opened without
/// the live check (snapshot and membership stored on the deleted row, then
/// stage 3 and the narration run), the same for stage 3 (cluster rows) and
/// stage 4 (narrated titles and summaries stored).
#[tokio::test]
async fn a_synthesis_deleted_before_a_stage_2_to_4_write_gets_none_of_its_rows() {
    let pool = connect().await;
    let mut seen = Vec::new();
    for point in [
        DeletedBefore::Snapshot,
        DeletedBefore::Clusters,
        DeletedBefore::Narration,
    ] {
        let synthesis_id = Uuid::now_v7();
        insert_synthesis_row(&pool, synthesis_id, "origami").await;
        let (result, calls) = run_deleted_before(&pool, synthesis_id, point).await;
        let rows = stage_rows(&pool, synthesis_id).await;
        let after = after_delete(&pool, synthesis_id).await;
        let (provider, _, recorded) = llm_usage(&pool, synthesis_id).await;
        eprintln!("{point:?}: rows {rows:?}, calls {calls}, {after:?}, result {result:?}");
        seen.push((point, result, calls, rows, after, (provider, recorded)));
        cleanup(&pool, synthesis_id).await;
    }
    for (point, result, calls, rows, after, usage) in seen {
        // (snapshot stored, membership, clusters, narrated clusters)
        let (want_rows, want_calls) = match point {
            DeletedBefore::Snapshot => ((false, 0, 0, 0), Some(0)),
            DeletedBefore::Clusters => ((true, rows.1, 0, 0), Some(0)),
            DeletedBefore::Narration => ((true, rows.1, rows.2, 0), None),
        };
        assert_eq!(
            rows, want_rows,
            "{point:?}: no write from the stopped stage on"
        );
        if point != DeletedBefore::Snapshot {
            assert!(rows.1 > 0, "{point:?}: stage 2 ran on the live row");
        }
        if point == DeletedBefore::Narration {
            assert!(
                rows.2 > 0 && calls > 0,
                "{point:?}: stage 3 and the narration ran"
            );
        }
        if let Some(n) = want_calls {
            assert_eq!(calls, n, "{point:?}: no model call after the deletion");
        }
        assert_eq!(
            after,
            AfterDelete::untouched(),
            "{point:?}: the row as the user left it"
        );
        assert_eq!(
            usage,
            ("mock".to_string(), i32::try_from(calls).unwrap()),
            "{point:?}: only the calls made while the row was live"
        );
        match result {
            Err(RunError::Authority(m)) => assert!(
                m.contains("no longer live") && m.contains("deleted"),
                "{point:?}: the stop names the deletion: {m}"
            ),
            other => panic!("{point:?}: expected a terminal Authority stop, got {other:?}"),
        }
    }
}

/// A queue redelivery of a job whose synthesis already COMPLETED (a worker
/// that died after the completing commit but before acking the job) finishes
/// the job `Ok`, reporting it already complete, and runs nothing: no model
/// call, and the narrative, `completed_at`, kernel edges and events the first
/// run wrote are left exactly as they were.
///
/// Kills: a Stage 1 that treats a complete row like a deleted one (the job
/// ends `failed: authority` for a synthesis that succeeded); one that
/// restarts it (model calls, a second `synthesis.complete`).
#[tokio::test]
async fn a_redelivered_job_of_a_completed_synthesis_finishes_ok_without_rerunning() {
    let pool = connect().await;
    let synthesis_id = Uuid::now_v7();
    insert_synthesis_row(&pool, synthesis_id, "origami").await;
    let payload_value = plain_payload(synthesis_id, "origami");
    insert_synthesis_job_row(&pool, synthesis_id, &payload_value).await;
    let handler_with = |llm: Arc<LiveStage5Llm>| {
        let pool = pool.clone();
        async move {
            SynthesisJobHandler::new(
                engine_pool(&pool).await,
                Arc::new(TestEmbedder::default()),
                llm,
                Arc::new(EmptyEdgeProvider),
                20,
                "test-embedding-model",
                true,
            )
        }
    };
    let first = Arc::new(LiveStage5Llm::new(pool.clone(), synthesis_id));
    run_owned(&pool, &handler_with(first.clone()).await, &payload_value)
        .await
        .expect("the first delivery completes the synthesis");
    let state = |pool: PgPool| async move {
        let row: (
            String,
            Option<String>,
            Option<chrono::DateTime<chrono::Utc>>,
        ) = sqlx::query_as("SELECT status, narrative, completed_at FROM syntheses WHERE id = $1")
            .bind(synthesis_id)
            .fetch_one(&pool)
            .await
            .expect("row");
        let after = after_delete(&pool, synthesis_id).await;
        (row, after.kernel_edges, after.synthesis_events)
    };
    let before = state(pool.clone()).await;
    assert_eq!(before.0 .0, "complete");

    let again = Arc::new(LiveStage5Llm::new(pool.clone(), synthesis_id));
    let result = run_owned(&pool, &handler_with(again.clone()).await, &payload_value).await;

    assert_eq!(again.calls(), 0, "a completed synthesis runs no model");
    assert_eq!(
        state(pool.clone()).await,
        before,
        "the redelivery changes nothing the first run wrote"
    );
    match result {
        Ok(r) => assert_eq!(
            r.output.get("already_complete").and_then(|v| v.as_bool()),
            Some(true),
            "{:?}",
            r.output
        ),
        Err(e) => panic!("expected Ok(already complete), got {e:?}"),
    }

    cleanup(&pool, synthesis_id).await;
}

/// A queue redelivery of a job whose synthesis the verifier already REJECTED
/// (a worker that died after the reject-and-refine commit but before acking
/// the job) finishes the job `Ok`, reporting it already rejected, and runs
/// nothing: no model call, no second verifier attempt, no second refinement
/// child, and the row stays `rejected`.
///
/// Kills: a Stage 1 that treats a rejected row as live (it is restarted, the
/// verifier rejects it again and a second child refines the same parent);
/// one that stops it as an authority failure (the job of a synthesis that
/// reached its outcome ends `failed`).
#[tokio::test]
async fn a_redelivered_job_of_a_rejected_synthesis_finishes_ok_without_rerunning() {
    let pool = connect().await;
    let synthesis_id = Uuid::now_v7();
    insert_synthesis_row(&pool, synthesis_id, "origami").await;
    let payload_value = plain_payload(synthesis_id, "origami");
    insert_synthesis_job_row(&pool, synthesis_id, &payload_value).await;
    let handler_with = |llm: Arc<RejectedStage6Llm>| {
        let pool = pool.clone();
        async move {
            SynthesisJobHandler::new(
                engine_pool(&pool).await,
                Arc::new(TestEmbedder::default()),
                llm,
                Arc::new(EmptyEdgeProvider),
                20,
                "test-embedding-model",
                false,
            )
        }
    };
    let first = Arc::new(RejectedStage6Llm::new(pool.clone(), synthesis_id));
    let r = run_owned(&pool, &handler_with(first.clone()).await, &payload_value)
        .await
        .expect("the first delivery rejects the synthesis");
    assert!(
        r.output.get("refinement_child_id").is_some(),
        "the first delivery refines the rejected row: {:?}",
        r.output
    );
    // (status, verifier_attempts, llm_call_count, refinement children,
    // their queued jobs)
    let state = |pool: PgPool| async move {
        sqlx::query_as::<_, (String, i16, i32, i64, i64)>(
            "SELECT s.status, s.verifier_attempts, s.llm_call_count,
                    (SELECT count(*) FROM syntheses c WHERE c.parent_synthesis_id = s.id),
                    (SELECT count(*) FROM synthesis_jobs j
                       JOIN syntheses c ON c.id = j.id
                      WHERE c.parent_synthesis_id = s.id)
               FROM syntheses s WHERE s.id = $1",
        )
        .bind(synthesis_id)
        .fetch_one(&pool)
        .await
        .expect("row state")
    };
    let before = state(pool.clone()).await;
    assert_eq!(
        (before.0.as_str(), before.1, before.3, before.4),
        ("rejected", 1, 1, 1),
        "one rejection, one refinement child and its job"
    );

    let again = Arc::new(RejectedStage6Llm::new(pool.clone(), synthesis_id));
    let result = run_owned(&pool, &handler_with(again.clone()).await, &payload_value).await;

    assert_eq!(again.calls(), 0, "a rejected synthesis runs no model");
    assert_eq!(
        state(pool.clone()).await,
        before,
        "the redelivery changes nothing the first run wrote"
    );
    match result {
        Ok(r) => assert_eq!(
            r.output.get("already_rejected").and_then(|v| v.as_bool()),
            Some(true),
            "{:?}",
            r.output
        ),
        Err(e) => panic!("expected Ok(already rejected), got {e:?}"),
    }

    cleanup(&pool, synthesis_id).await;
}

/// T-J4a, the EVENT half (brief E1d requirement 10; in process since E1f):
/// with events on, a PUBLIC synthesis that completes publishes `synthesis.complete`,
/// and a GROUP synthesis that completes publishes no `synthesis.*` event at
/// all (the kernel `events` table has no row security; the payload would
/// leak the query). Kills: `emit_event_if_configured` ignoring
/// publishability.
#[tokio::test]
async fn synthesis_events_are_published_for_public_syntheses_only() {
    let pool = connect().await;
    let mut ids = Vec::new();
    for visibility in ["public", "group"] {
        let synthesis_id = Uuid::now_v7();
        insert_synthesis_row(&pool, synthesis_id, "origami").await;
        sqlx::query("UPDATE syntheses SET visibility = $2 WHERE id = $1")
            .bind(synthesis_id)
            .bind(visibility)
            .execute(&pool)
            .await
            .expect("set visibility");
        let payload_value = serde_json::to_value(SynthesisJobPayload {
            synthesis_id,
            query: "origami".into(),
            traversal_config: None,
            agent_id: test_agent_id(),
            parent_synthesis_id: None,
            prereq_synthesis_ids: vec![],
            workflow_run_id: None,
            seed_theme_id: None,
        })
        .expect("serialize payload");
        insert_synthesis_job_row(&pool, synthesis_id, &payload_value).await;
        let handler = SynthesisJobHandler::new(
            engine_pool(&pool).await,
            Arc::new(TestEmbedder::default()),
            Arc::new(LiveStage5Llm::new(pool.clone(), synthesis_id)),
            Arc::new(EmptyEdgeProvider),
            20,
            "test-embedding-model",
            true,
        );
        run_owned(&pool, &handler, &payload_value)
            .await
            .unwrap_or_else(|e| panic!("{visibility} synthesis completes: {e:?}"));
        ids.push(synthesis_id);
    }
    // E1f: the events are written IN PROCESS into the kernel `events` table
    // on the completing transaction.
    let seen = |id: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT event_type::text FROM events
                  WHERE event_type::text LIKE 'synthesis.%' AND payload->>'synthesis_id' = $1
                  ORDER BY graph_version",
            )
            .bind(id.to_string())
            .fetch_all(&pool)
            .await
            .expect("read events")
        }
    };
    assert_eq!(
        seen(ids[0]).await,
        vec!["synthesis.complete".to_string()],
        "a public synthesis publishes exactly its completion"
    );
    assert!(
        seen(ids[1]).await.is_empty(),
        "a group synthesis publishes no synthesis.* event"
    );
    for id in ids {
        cleanup(&pool, id).await;
    }
}

/// E1d review R10: stage 6 plans its prerequisite (`COMPOSED_OF`) edges from
/// the synthesis ROW, the source every publishability check reads, not from
/// the job payload: a prerequisite named only in the payload gets no edge,
/// the row's gets one, provided its text was given to the composer: one with
/// no result gets none. Kills: planning from `payload.prereq_synthesis_ids`
/// (a payload that disagrees with the row would publish an edge to an input
/// the checks never saw), planning every prerequisite of the row.
#[tokio::test]
async fn stage6_plans_prerequisite_edges_from_the_row_not_the_payload() {
    let pool = connect().await;
    let synthesis_id = Uuid::now_v7();
    insert_synthesis_row(&pool, synthesis_id, "origami").await;
    let on_row = Uuid::now_v7();
    insert_synthesis_row(&pool, on_row, "row prerequisite").await;
    sqlx::query(
        "UPDATE syntheses SET status = 'complete', narrative = 'n', completed_at = now() \
          WHERE id = $1",
    )
    .bind(on_row)
    .execute(&pool)
    .await
    .expect("the prerequisite's result");
    let without_result = Uuid::now_v7();
    insert_synthesis_row(&pool, without_result, "no result").await;
    sqlx::query("UPDATE syntheses SET prereq_synthesis_ids = ARRAY[$2, $3]::uuid[] WHERE id = $1")
        .bind(synthesis_id)
        .bind(without_result)
        .bind(on_row)
        .execute(&pool)
        .await
        .expect("row prerequisites");
    let only_in_payload = Uuid::now_v7();
    let payload_value = serde_json::to_value(SynthesisJobPayload {
        synthesis_id,
        query: "origami".into(),
        traversal_config: None,
        agent_id: test_agent_id(),
        parent_synthesis_id: None,
        prereq_synthesis_ids: vec![only_in_payload],
        workflow_run_id: None,
        seed_theme_id: None,
    })
    .expect("serialize payload");
    insert_synthesis_job_row(&pool, synthesis_id, &payload_value).await;
    let handler = SynthesisJobHandler::new(
        engine_pool(&pool).await,
        Arc::new(TestEmbedder::default()),
        Arc::new(LiveStage5Llm::new(pool.clone(), synthesis_id)),
        Arc::new(EmptyEdgeProvider),
        20,
        "test-embedding-model",
        false,
    );
    run_owned(&pool, &handler, &payload_value)
        .await
        .expect("handler runs to completion");
    let targets: Vec<Uuid> = sqlx::query_scalar(
        "SELECT target_id FROM synthesis_provo_edges \
          WHERE synthesis_id = $1 AND predicate = 'COMPOSED_OF' ORDER BY 1",
    )
    .bind(synthesis_id)
    .fetch_all(&pool)
    .await
    .expect("planned prerequisite edges");
    assert_eq!(targets, vec![on_row]);
    cleanup(&pool, synthesis_id).await;
    cleanup(&pool, on_row).await;
    cleanup(&pool, without_result).await;
}

// `UncitedNarrationLlm` answers every Stage 4 narrate prompt with a summary
// that cites no member, and every compose prompt (told apart by its
// `{{CLUSTER_` placeholders, which a narrate prompt never carries) with a
// narrative placing each cluster's placeholder once. It records every prompt.
struct UncitedNarrationLlm {
    pool: PgPool,
    synthesis_id: Uuid,
    prompts: Mutex<Vec<String>>,
}

impl UncitedNarrationLlm {
    fn new(pool: PgPool, synthesis_id: Uuid) -> Self {
        Self {
            pool,
            synthesis_id,
            prompts: Mutex::new(Vec::new()),
        }
    }
}

impl std::fmt::Debug for UncitedNarrationLlm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UncitedNarrationLlm").finish()
    }
}

#[async_trait]
impl epigraph_interfaces::LlmProvider for UncitedNarrationLlm {
    fn name(&self) -> &str {
        "uncited-narration-mock"
    }

    fn is_active(&self) -> bool {
        true
    }

    async fn complete_json(
        &self,
        prompt: &str,
    ) -> Result<serde_json::Value, epigraph_interfaces::LlmError> {
        self.prompts.lock().unwrap().push(prompt.to_string());
        if !prompt.contains("{{CLUSTER_") {
            return Ok(serde_json::json!({
                "title": "T",
                "summary": "A summary that names no member.",
            }));
        }
        let rows: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT id, summary FROM synthesis_clusters
             WHERE synthesis_id = $1 ORDER BY cluster_index ASC",
        )
        .bind(self.synthesis_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| epigraph_interfaces::LlmError::RequestFailed {
            message: format!("UncitedNarrationLlm db query: {e}"),
        })?;
        let mut narrative = String::from("# Synthesis\n\n");
        for n in 1..=rows.len() {
            narrative.push_str(&format!("{{{{CLUSTER_{n}}}}}\n"));
        }
        Ok(serde_json::json!({"narrative": narrative}))
    }

    fn model_name(&self) -> &str {
        "uncited-narration-model"
    }
}

/// A claim id in no cluster: `RejectedStage6Llm`'s composer cites it outside
/// the cluster blocks.
const OUTSIDE_CITATION: Uuid = Uuid::from_u128(0x0bad0bad_0bad_4bad_8bad_0bad0bad0bad);

// `RejectedStage6Llm` mirrors LiveStage5Llm's structure: its Stage 4
// summaries cite every member by full id, so Stage 4 accepts them, and its
// compose narrative places every cluster placeholder once. It ALSO cites
// OUTSIDE_CITATION in the free text between the placeholders on every try; Stage 5 retries once and hands the draft on, so the
// Stage 6 verifier rejects (HallucinatedCitation). Stage 4 now refuses an
// uncited member itself, so a Stage 6 reject has to come from the composer.
struct RejectedStage6Llm {
    pool: PgPool,
    synthesis_id: Uuid,
    call_count: Mutex<u32>,
}

impl RejectedStage6Llm {
    fn new(pool: PgPool, synthesis_id: Uuid) -> Self {
        Self {
            pool,
            synthesis_id,
            call_count: Mutex::new(0),
        }
    }

    /// Calls this mock has served.
    fn calls(&self) -> u32 {
        *self.call_count.lock().unwrap()
    }
}

impl std::fmt::Debug for RejectedStage6Llm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RejectedStage6Llm").finish()
    }
}

#[async_trait]
impl epigraph_interfaces::LlmProvider for RejectedStage6Llm {
    fn name(&self) -> &str {
        "rejected-stage6-mock"
    }

    fn is_active(&self) -> bool {
        true
    }

    async fn complete_json(
        &self,
        _prompt: &str,
    ) -> Result<serde_json::Value, epigraph_interfaces::LlmError> {
        let n = {
            let mut c = self.call_count.lock().unwrap();
            *c += 1;
            *c
        };
        let rows: Vec<(Uuid, i32, String, String, Vec<Uuid>)> = sqlx::query_as(
            "SELECT id, cluster_index, title, summary, member_claim_ids
             FROM synthesis_clusters
             WHERE synthesis_id = $1
             ORDER BY cluster_index ASC",
        )
        .bind(self.synthesis_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| epigraph_interfaces::LlmError::RequestFailed {
            message: format!("RejectedStage6Llm db query: {e}"),
        })?;

        let n_clusters = rows.len() as u32;
        if n_clusters == 0 {
            return Ok(serde_json::json!({"title": "", "summary": ""}));
        }
        if n <= n_clusters {
            // Stage 4: cite every member of the n-th cluster by full id.
            let (_id, _idx, _title, _summary, members) = &rows[(n - 1) as usize];
            let citations = members
                .iter()
                .map(|m| format!("[{m}]"))
                .collect::<Vec<_>>()
                .join(" ");
            return Ok(serde_json::json!({
                "title": format!("Cluster {n} title"),
                "summary": format!("Summary citing {citations}"),
            }));
        }
        // Stage 5: every cluster placeholder once (Stage 5 accepts), plus an
        // out-of-cluster citation between them (Stage 6 rejects).
        let mut narrative = format!("# Synthesis\n\nSee also [{OUTSIDE_CITATION}].\n\n");
        for n in 1..=rows.len() {
            narrative.push_str(&format!("{{{{CLUSTER_{n}}}}}\n"));
        }
        Ok(serde_json::json!({"narrative": narrative}))
    }

    fn model_name(&self) -> &str {
        "rejected-stage6-model"
    }
}

// ─── LiveStage5Llm: a mock LLM that knows the synthesis's runtime cluster IDs
//
// Stage 4 must cite each cluster's members by full id, and the clusters (and
// their member lists) are built inside Stage 3 at run time, so a static
// `MockLlmClient::with_responses` cannot know them.
//
// `LiveStage5Llm` solves this by querying `synthesis_clusters` from the live
// DB on each call:
//
// - Calls 1..=N (Stage 4 narrate, N clusters): respond with `{title, summary}`
//   for each cluster, the summary citing every member by full id (Stage 4
//   refuses an uncited or abbreviated member).
// - Call N+1 (Stage 5 compose): a narrative placing every cluster's
//   `{{CLUSTER_n}}` placeholder once; Stage 5 splices the summaries in.

struct LiveStage5Llm {
    pool: PgPool,
    synthesis_id: Uuid,
    call_count: Mutex<u32>,
}

impl LiveStage5Llm {
    fn new(pool: PgPool, synthesis_id: Uuid) -> Self {
        Self {
            pool,
            synthesis_id,
            call_count: Mutex::new(0),
        }
    }

    /// Calls this mock has served.
    fn calls(&self) -> u32 {
        *self.call_count.lock().unwrap()
    }
}

impl std::fmt::Debug for LiveStage5Llm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveStage5Llm").finish()
    }
}

#[async_trait]
impl epigraph_interfaces::LlmProvider for LiveStage5Llm {
    fn name(&self) -> &str {
        "live-stage5-mock"
    }

    fn is_active(&self) -> bool {
        true
    }

    async fn complete_json(
        &self,
        _prompt: &str,
    ) -> Result<serde_json::Value, epigraph_interfaces::LlmError> {
        // Bump call count first so we know which stage we're servicing.
        let n = {
            let mut c = self.call_count.lock().unwrap();
            *c += 1;
            *c
        };

        // Read clusters for this synthesis ordered by `cluster_index`. We
        // include `member_claim_ids` (UUID[]) so Stage 4 summaries can cite
        // each member — Phase 4's verifier rejects narratives that omit any
        // member citation, so producing a citing summary is now required for
        // the Accept path.
        let rows: Vec<(Uuid, i32, String, String, Vec<Uuid>)> = sqlx::query_as(
            "SELECT id, cluster_index, title, summary, member_claim_ids
             FROM synthesis_clusters
             WHERE synthesis_id = $1
             ORDER BY cluster_index ASC",
        )
        .bind(self.synthesis_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| epigraph_interfaces::LlmError::RequestFailed {
            message: format!("LiveStage5Llm db query: {e}"),
        })?;

        // Heuristic: Stage 4 calls happen 1..=N where N == row count.
        // Stage 5 happens at call N+1. Stage 4 responses are per-cluster
        // `{title, summary}` where the summary cites every member id;
        // Stage 5 is a compose narrative.
        let n_clusters = rows.len() as u32;
        if n_clusters == 0 {
            // No clusters yet — must be a pre-cluster call (shouldn't happen
            // in Phase 2 v1 since Stages 1-3 don't call the LLM). Return an
            // empty title/summary so any downstream parsing succeeds.
            return Ok(serde_json::json!({"title": "", "summary": ""}));
        }

        if n <= n_clusters {
            // Stage 4 narrate — return {title, summary} for the n-th cluster.
            // The summary cites every member id as `[<uuid>]` so the Stage 4
            // citation validator AND the Phase 4 verifier both accept it.
            let row_idx = (n - 1) as usize;
            let (_id, _idx, _title, _summary, members) = &rows[row_idx];
            let title = format!("Cluster {n} title");
            let citations = members
                .iter()
                .map(|m| format!("[{m}]"))
                .collect::<Vec<_>>()
                .join(" ");
            let summary = format!("Summary of lot 1a2b3c4d citing {citations}");
            return Ok(serde_json::json!({
                "title": title,
                "summary": summary,
            }));
        }

        // Stage 5 compose — one placeholder per cluster. Stage 5 splices
        // each stored summary (citing its member ids, per Stage 4 above) in
        // at its placeholder, so the verifier accepts. The lot number in
        // brackets looks like a shortened id, but the summaries have it.
        let mut narrative = String::from("# Synthesis of [1a2b3c4d]\n\n");
        for n in 1..=rows.len() {
            narrative.push_str(&format!("{{{{CLUSTER_{n}}}}}\n"));
        }
        Ok(serde_json::json!({"narrative": narrative}))
    }

    fn model_name(&self) -> &str {
        "live-stage5-model"
    }
}

// ─── Cost-budget cap test (per plan, Test #1) ───────────────────────────────
//
// "Test that cost_budget=2 → third llm call errors with CostBudgetExceeded.
//  Use SynthesisPipeline directly (not the handler) — call_llm_with_retry 3
//  times."
//
// Per the plan note, this test could live in `episcience-db/tests/` since it
// exercises the pipeline directly. Keeping it here too (alongside the
// handler test) for proximity to the cost-budget contract the handler relies
// on, and to keep all Phase-2 integration tests buildable from one entry
// point.

#[tokio::test]
async fn pipeline_respects_cost_budget_cap() {
    use episcience_core::synthesis::errors::SynthesisError;
    use episcience_core::synthesis::traversal::{EdgeProvider, EdgeType};
    use episcience_db::SynthesisPipeline;

    struct UnusedEdgeProvider;
    #[async_trait]
    impl EdgeProvider for UnusedEdgeProvider {
        async fn neighbors(&self, _claim: Uuid, _types: &[EdgeType]) -> Vec<(Uuid, EdgeType)> {
            vec![]
        }
    }

    let pool = connect().await;
    // Empty responses → MockLlmClient returns `[]` for each call. Validator
    // below always accepts, so each call counts as one budget tick.
    let llm = MockLlmClient::with_responses(vec![
        serde_json::json!([]),
        serde_json::json!([]),
        serde_json::json!([]),
    ]);
    let mut pipeline: SynthesisPipeline<MockLlmClient, UnusedEdgeProvider> = SynthesisPipeline::new(
        pool,
        Arc::new(TestEmbedder::default()),
        llm,
        UnusedEdgeProvider,
        vec![],
        // cost_budget = 2: first call (count=1) and second call (count=2)
        // succeed; the third call's pre-check (count=2 >= budget=2) trips
        // CostBudgetExceeded *before* the third LLM call is made.
        2,
    );

    let validator = |_: &serde_json::Value| Ok::<(), SynthesisError>(());

    pipeline
        .call_llm_with_retry("first", 0, validator)
        .await
        .expect("first call within budget");
    pipeline
        .call_llm_with_retry("second", 0, validator)
        .await
        .expect("second call within budget");

    let third = pipeline.call_llm_with_retry("third", 0, validator).await;
    match third {
        Err(SynthesisError::CostBudgetExceeded { limit }) => {
            assert_eq!(limit, 2);
        }
        other => panic!("expected CostBudgetExceeded, got {other:?}"),
    }
    assert_eq!(
        pipeline.llm_call_count, 2,
        "third call must not increment count"
    );
}

// ─── resolve_skill_for_row tests (Task 2.3) ─────────────────────────────────
//
// Proves the job-handler's row-to-skill resolver returns the named skill when
// it exists, and falls back to baseline when the row is missing. The third
// case (known row, unknown skill name) is exercised in Task 5.1 once the
// CHECK constraint admits a second value; the current constraint only allows
// `'baseline'`, so we cannot insert any other name into the column from a
// test today.

/// Happy path: `skill_name = 'baseline'` round-trips to a baseline skill.
#[tokio::test]
async fn resolve_skill_for_row_returns_baseline_for_known_name() {
    let pool = connect().await;
    let id = insert_test_synthesis_with_skill(&pool, "baseline").await;

    let skill = resolve_skill_for_row(&pool, id)
        .await
        .expect("resolve baseline skill");
    assert_eq!(skill.name(), "baseline");

    cleanup(&pool, id).await;
}

/// Fallback: a non-existent synthesis id returns baseline (and the resolver
/// emits a `warn!` — not asserted here, but visible in test output).
#[tokio::test]
async fn resolve_skill_for_row_falls_back_on_missing_row() {
    let pool = connect().await;
    let unknown_id = Uuid::new_v4();

    let skill = resolve_skill_for_row(&pool, unknown_id)
        .await
        .expect("resolve should not error on missing row");
    assert_eq!(skill.name(), "baseline");
}

/// Phase 5: a row with `skill_name = 'lab_notebook'` resolves to the
/// `LabNotebookSkill`. Proves migration 5022's CHECK extension is wired
/// through and the registry's new arm is reachable from the job handler.
#[tokio::test]
async fn resolve_skill_for_row_returns_lab_notebook_when_named() {
    let pool = connect().await;
    let id = insert_test_synthesis_with_skill(&pool, "lab_notebook").await;

    let skill = resolve_skill_for_row(&pool, id)
        .await
        .expect("resolve lab_notebook skill");
    assert_eq!(skill.name(), "lab_notebook");

    cleanup(&pool, id).await;
}

// ─── POST /api/v1/eln/syntheses skill_name plumbing (Task 2.4) ──────────────
//
// Prove the HTTP route accepts an optional `skill_name` in the body and
// writes it through to the `syntheses` row. The route hits the same
// `enqueue_synthesis` → `create_pending_tx` chain used in production, so
// both tests exercise the full deserialization + threading path end to end.
//
// Both tests below use `'baseline'` (explicit, then the default). That is
// still load-bearing: it proves (a) the request deserializer accepts the
// optional field, (b) the value (or its default) reaches the INSERT. Which
// names the `syntheses_skill_name_known` CHECK accepts (every registered
// skill, as of 5041) is pinned in
// `episcience-db/tests/synthesis_repo_test.rs`.

use axum::http::header::{HeaderName, HeaderValue, AUTHORIZATION};
use axum_test::{TestResponse, TestServer};
use epigraph_embeddings::{EmbeddingConfig, MockProvider};
use episcience_api::middleware::JwtConfig;
use episcience_api::state::ElnState;

#[path = "support/token.rs"]
mod token;
use token::{jwt_secret_bytes, mint_test_jwt};

fn bearer(token: &str) -> (HeaderName, HeaderValue) {
    (
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}")).expect("bearer header"),
    )
}

async fn build_test_server(pool: PgPool) -> TestServer {
    use epigraph_embeddings::EmbeddingService as EmbeddingServiceTrait;
    let embedder: Arc<dyn EmbeddingServiceTrait> =
        Arc::new(MockProvider::new(EmbeddingConfig::openai(1536)));
    let state = ElnState {
        db: testdb::app_db_for(&pool).await,
        record_signer: None,
        blob_dir: std::path::PathBuf::from("/tmp/episcience-test-blobs"),
        jwt_config: Arc::new(JwtConfig::from_secret(&jwt_secret_bytes())),
        max_upload_bytes: 1024 * 1024,
        embedder,
    };
    let _ = std::fs::create_dir_all(&state.blob_dir);
    let app = episcience_api::create_router(state);
    TestServer::new(app).expect("build TestServer")
}

/// Explicit `skill_name = "baseline"` in the POST body lands in the row.
#[tokio::test]
async fn post_syntheses_accepts_skill_name() {
    let pool = connect().await;
    let server = build_test_server(pool.clone()).await;

    let agent_id_p = testdb::principal(&pool, "agent_id").await;

    let agent_id = agent_id_p.agent;
    let token = mint_test_jwt(agent_id);
    let (hn, hv) = bearer(&token);

    let resp: TestResponse = server
        .post("/api/v1/eln/syntheses")
        .add_header(hn, hv)
        .json(&serde_json::json!({
            "query": "skill_name explicit baseline",
            "skill_name": "baseline",
        }))
        .await;

    assert_eq!(
        resp.status_code(),
        axum::http::StatusCode::ACCEPTED,
        "expected 202 ACCEPTED, body: {}",
        resp.text()
    );
    let body: serde_json::Value = resp.json();
    let id: Uuid = body["id"].as_str().unwrap().parse().unwrap();

    let stored: String = sqlx::query_scalar("SELECT skill_name FROM syntheses WHERE id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .expect("fetch skill_name");
    assert_eq!(stored, "baseline");

    cleanup(&pool, id).await;
}

/// Omitting `skill_name` in the POST body defaults the row to `"baseline"`.
#[tokio::test]
async fn post_syntheses_omitted_skill_defaults_to_baseline() {
    let pool = connect().await;
    let server = build_test_server(pool.clone()).await;

    let agent_id_p = testdb::principal(&pool, "agent_id").await;

    let agent_id = agent_id_p.agent;
    let token = mint_test_jwt(agent_id);
    let (hn, hv) = bearer(&token);

    let resp: TestResponse = server
        .post("/api/v1/eln/syntheses")
        .add_header(hn, hv)
        .json(&serde_json::json!({
            "query": "skill_name omitted",
        }))
        .await;

    assert_eq!(
        resp.status_code(),
        axum::http::StatusCode::ACCEPTED,
        "expected 202 ACCEPTED, body: {}",
        resp.text()
    );
    let body: serde_json::Value = resp.json();
    let id: Uuid = body["id"].as_str().unwrap().parse().unwrap();

    let stored: String = sqlx::query_scalar("SELECT skill_name FROM syntheses WHERE id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .expect("fetch skill_name");
    assert_eq!(stored, "baseline");

    cleanup(&pool, id).await;
}

// ─── resolve_traversal_config precedence tests (Task 3.3) ───────────────────
//
// Helper precedence: payload (if parseable) > skill.traversal_config() > default.
// A malformed payload falls through to the skill, NOT to the default — letting
// the skill have a say even when the request was buggy. Tests exercise the
// helper directly; no DB or pipeline involved.

/// `OpinionatedSkill` returns a non-default `TraversalConfig` with `max_hops =
/// 99`, used to distinguish skill-supplied from default-supplied configs. Kept
/// as a module-scope stub so all relevant tests share one definition.
#[derive(Debug)]
struct OpinionatedSkill;

#[async_trait::async_trait]
impl episcience_core::synthesis::skill::SynthesisSkill for OpinionatedSkill {
    fn name(&self) -> &'static str {
        "opinionated"
    }
    fn section(&self, _: episcience_core::synthesis::skill::SynthesisStage) -> Option<&str> {
        None
    }
    fn traversal_config(&self) -> Option<episcience_core::synthesis::traversal::TraversalConfig> {
        Some(episcience_core::synthesis::traversal::TraversalConfig {
            max_hops: 99,
            ..Default::default()
        })
    }
}

#[test]
fn resolve_traversal_config_payload_wins_over_skill() {
    // Payload supplied with parseable JSON -> wins, even when the skill has
    // an opinion. Field names match `TraversalConfig`'s real shape (max_hops,
    // edge_types as PascalCase EdgeType variants, relevance_prune,
    // follow_via_paper, max_subgraph_size).
    let payload_cfg = serde_json::json!({
        "max_hops": 5,
        "edge_types": ["Supports"],
        "follow_via_paper": false,
        "relevance_prune": 0.7,
        "max_subgraph_size": 100,
    });

    let resolved =
        episcience_api::jobs::resolve_traversal_config(Some(&payload_cfg), &OpinionatedSkill);
    assert_eq!(resolved.max_hops, 5, "payload should win over skill");
    assert_eq!(
        resolved.relevance_prune, 0.7,
        "payload's relevance_prune should be used"
    );
}

#[test]
fn resolve_traversal_config_skill_wins_when_no_payload() {
    let resolved = episcience_api::jobs::resolve_traversal_config(None, &OpinionatedSkill);
    assert_eq!(
        resolved.max_hops, 99,
        "skill's traversal_config should win when no payload supplied"
    );
}

#[test]
fn resolve_traversal_config_default_when_neither() {
    use episcience_core::synthesis::skills::baseline::BaselineSkill;
    let resolved = episcience_api::jobs::resolve_traversal_config(None, &BaselineSkill);
    let default = episcience_core::synthesis::traversal::TraversalConfig::default();
    assert_eq!(resolved.max_hops, default.max_hops);
    assert_eq!(resolved.relevance_prune, default.relevance_prune);
    assert_eq!(resolved.max_subgraph_size, default.max_subgraph_size);
    assert_eq!(resolved.follow_via_paper, default.follow_via_paper);
    assert_eq!(resolved.edge_types.len(), default.edge_types.len());
}

#[test]
fn resolve_traversal_config_malformed_payload_falls_through_to_skill() {
    // A payload that doesn't deserialize to TraversalConfig (missing required
    // fields, wrong types) should fall through to the skill's opinion, not
    // silently land on the schema default. This protects users with bad
    // requests from accidentally bypassing the skill's expertise.
    let bad_payload = serde_json::json!({
        "not_a_real_field": "garbage",
    });

    let resolved =
        episcience_api::jobs::resolve_traversal_config(Some(&bad_payload), &OpinionatedSkill);
    assert_eq!(
        resolved.max_hops, 99,
        "malformed payload should fall through to the skill (99), not to default"
    );
}

// ─── Phase 6: Stage 7 novelty ────────────────────────────────────────────────

/// Empty-priors path: a candidate with no prior to compare must score exactly
/// 1.0 (fully novel) with no neighbours, whatever its embeddings.
///
/// The candidate is synthetic (Uuid::now_v7() plus two synthetic member
/// ids); no DB rows are pre-seeded for it, so it has no job principal and is
/// compared with nothing — the early-return path runs.
#[tokio::test]
async fn novelty_is_one_when_no_priors() {
    use episcience_db::synthesis::novelty::{NoveltyBackend, NoveltyCandidate};
    use episcience_db::synthesis::novelty_backend_internal::InternalNoveltyBackend;

    let pool = connect().await;
    let reader = epigraph_db::Viewer::resolve(&pool, Uuid::now_v7())
        .await
        .expect("resolve a reader");
    let head = TestEmbedder::default()
        .generate("a novel summary")
        .await
        .expect("embed");
    let members = vec![Uuid::now_v7(), Uuid::now_v7()];
    let mut conn = pool.acquire().await.expect("connection");

    let score = InternalNoveltyBackend
        .score(
            &mut conn,
            &reader,
            &NoveltyCandidate {
                id: Uuid::now_v7(),
                member_ids: &members,
                head_embedding: &head,
                narrative_embedding: None,
            },
        )
        .await
        .expect("score should succeed");

    assert_eq!(score.score, 1.0, "no priors → fully novel");
    assert!(
        score.neighbours.is_empty(),
        "no priors → no neighbours, got {:?}",
        score.neighbours
    );
    assert_eq!(score.backend, "internal_prior_syntheses");
    assert!(
        score.rationale.contains("no prior synthesis"),
        "rationale should mention no priors, got {:?}",
        score.rationale
    );
}

// ─── Phase 9: PaperNoveltyBackend dispatch ───────────────────────────────────
//
// The handler dispatches on `pipeline.skill.name()` to choose a novelty
// backend (see `select_novelty_backend` in `synthesis_job.rs`). The DB-
// level integration test for PaperNoveltyBackend's behaviour lives in
// `episcience-db` (helper-level tests) and a follow-on full E2E would
// require seeding a `'doi'`-labeled claim with an embedding plus a
// synthesis with `skill_name='literature'` — heavy for what the dispatch
// itself proves. These tests instead exercise the dispatch function
// directly, asserting that the right backend's `name()` comes back per
// skill. Together with the `novelty_is_one_when_no_priors` test above
// (which proves InternalNoveltyBackend's no-priors path) and the
// `backend_name_is_paper_novelty` unit test in episcience-db (which
// proves PaperNoveltyBackend's identifier is stable), they form the
// Phase 9 dispatch coverage triangle.

/// `"literature"` → `PaperNoveltyBackend`. Mirror of the production
/// dispatch path so the rule "literature skill → paper_novelty backend"
/// is regression-protected without standing up the full pipeline.
#[test]
fn select_novelty_backend_literature_picks_paper_novelty() {
    use episcience_api::jobs::select_novelty_backend;

    let backend = select_novelty_backend("literature");
    assert_eq!(
        backend.name(),
        "paper_novelty",
        "literature skill must select PaperNoveltyBackend"
    );
}

/// Non-literature skills (`baseline`, `lab_notebook`, `code_review`,
/// `registry_diff`, and unknown names) MUST continue to use
/// `InternalNoveltyBackend`. This guards the spec's hard rule "zero
/// behaviour change for those skills." The five skill names below
/// cover every named skill in `episcience-core` plus an unknown name
/// to exercise the default arm of the dispatch.
#[test]
fn select_novelty_backend_other_skills_pick_internal() {
    use episcience_api::jobs::select_novelty_backend;

    for skill in [
        "baseline",
        "lab_notebook",
        "code_review",
        "registry_diff",
        "unknown_skill_xyz",
    ] {
        let backend = select_novelty_backend(skill);
        assert_eq!(
            backend.name(),
            "internal_prior_syntheses",
            "skill {skill:?} must select InternalNoveltyBackend (default arm)"
        );
    }
}

// ─── Theme-anchored Stage 1 seed (wiki articles) ────────────────────────────
//
// Each test clones its own database: the fixture adds PUBLIC claims, which a
// concurrent text-recall test on the shared clone could otherwise pick up.
// Fixture claim texts never contain "origami" (the template's text-recall
// term), so the text path can be told apart from the theme path.

/// 1536 = `claims.embedding` (kernel migration 001).
const DIM: usize = 1536;

/// Unit vector on axis `k`.
fn e(k: usize) -> Vec<f32> {
    let mut v = vec![0f32; DIM];
    v[k] = 1.0;
    v
}

fn pgvec(v: &[f32]) -> String {
    let parts: Vec<String> = v.iter().map(|x| x.to_string()).collect();
    format!("[{}]", parts.join(","))
}

/// A theme T and its claims (see [`seed_theme_fixture`]).
struct ThemeFixture {
    theme: Uuid,
    actor: testdb::Principal,
    other_group: Uuid,
    a: Uuid,
    b: Uuid,
    c: Uuid,
    d: Uuid,
    e: Uuid,
    f: Uuid,
    g: Uuid,
}

/// A claim with a stored embedding, optionally a member of `theme`.
async fn embedded_claim(
    pool: &PgPool,
    author: Uuid,
    content: &str,
    decl: epigraph_core::TenancyDecl,
    embedding: &[f32],
    theme: Option<Uuid>,
) -> Uuid {
    let id = testdb::claim(pool, author, content, 0.9, decl).await;
    sqlx::query("UPDATE public.claims SET embedding = $2::vector, theme_id = $3 WHERE id = $1")
        .bind(id)
        .bind(pgvec(embedding))
        .bind(theme)
        .execute(pool)
        .await
        .expect("store fixture embedding + theme");
    id
}

/// One theme T ("Origami folding", keyed on `properties`) and:
/// - A, B, C: public members of T on axes 1, 2, 3. A also leans 0.05 toward
///   the query axis 0, so it is the most relevant member and is picked first
///   (deterministic: without it A and D tie at relevance 0 and the kernel's
///   ORDER BY has no tiebreak).
/// - D: public member of T, A's near-duplicate (axis 1 plus 0.001 on axis 4;
///   cosine to A ≈ 0.9987 ≥ `DUP_COSINE`).
/// - E: public, NOT in T, embedding exactly the query vector `e(0)` — the
///   first thing a text/vector seed would pick.
/// - F: member of T, `group`-private to a team the actor is not in.
/// - G: member of T, `group`-private to the actor's own personal group (the
///   positive control: a readable group claim does flow through the theme seed).
async fn seed_theme_fixture(pool: &PgPool) -> ThemeFixture {
    let actor = testdb::principal(pool, "wiki-actor").await;
    let author = testdb::principal(pool, "wiki-author").await;
    let outsider = testdb::principal(pool, "wiki-outsider").await;
    let other_group = testdb::team_group(pool, &outsider, &[]).await;
    let theme: Uuid = sqlx::query_scalar(
        "INSERT INTO public.claim_themes (label, description, properties) \
         VALUES ('Origami folding', '', \
                 jsonb_build_object('cluster_run_id', gen_random_uuid(), 'cluster_id', 7)) \
         RETURNING id",
    )
    .fetch_one(pool)
    .await
    .expect("insert theme");
    let public = epigraph_core::TenancyDecl::public(author.personal_group);
    let mut a_emb = e(1);
    a_emb[0] = 0.05;
    let mut d_emb = e(1);
    d_emb[4] = 0.001;
    let t = Some(theme);
    let a = embedded_claim(pool, author.agent, "crease fact A", public, &a_emb, t).await;
    let b = embedded_claim(pool, author.agent, "crease fact B", public, &e(2), t).await;
    let c = embedded_claim(pool, author.agent, "crease fact C", public, &e(3), t).await;
    let d = embedded_claim(pool, author.agent, "crease fact A again", public, &d_emb, t).await;
    let e_off = embedded_claim(pool, author.agent, "off-theme fact E", public, &e(0), None).await;
    let f = embedded_claim(
        pool,
        outsider.agent,
        "crease fact F, private to another team",
        epigraph_core::TenancyDecl::group(other_group),
        &e(6),
        t,
    )
    .await;
    let g = embedded_claim(
        pool,
        actor.agent,
        "crease fact G, private to the actor's group",
        epigraph_core::TenancyDecl::group(actor.personal_group),
        &e(5),
        t,
    )
    .await;
    assert_eq!(
        testdb::claim_pair(pool, f).await,
        ("group".to_string(), other_group),
        "F must really be private, or every 'never F' assertion is vacuous"
    );
    ThemeFixture {
        theme,
        actor,
        other_group,
        a,
        b,
        c,
        d,
        e: e_off,
        f,
        g,
    }
}

/// A pending synthesis of `agent` (`visibility`, `owner`) plus its queued job
/// row; returns the job payload.
async fn enqueue_owned(
    pool: &PgPool,
    agent: Uuid,
    visibility: &str,
    owner: Uuid,
    query: &str,
    seed_theme_id: Option<Uuid>,
) -> serde_json::Value {
    let synthesis_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO syntheses
         (id, query, agent_id, status, subgraph_snapshot,
          clustering_method, llm_provider, llm_model,
          content_hash, visibility, owner_group_id)
         VALUES ($1, $2, $3, 'pending', '{}'::jsonb,
                 'signed_louvain', 'mock', 'mock-model', $4, $5, $6)",
    )
    .bind(synthesis_id)
    .bind(query)
    .bind(agent)
    .bind(&[0u8; 32][..])
    .bind(visibility)
    .bind(owner)
    .execute(pool)
    .await
    .expect("insert synthesis row");
    let payload = serde_json::to_value(SynthesisJobPayload {
        synthesis_id,
        query: query.into(),
        traversal_config: None,
        agent_id: agent,
        parent_synthesis_id: None,
        prereq_synthesis_ids: vec![],
        workflow_run_id: None,
        seed_theme_id,
    })
    .expect("serialize payload");
    insert_synthesis_job_row(pool, synthesis_id, &payload).await;
    payload
}

fn payload_synthesis_id(payload: &serde_json::Value) -> Uuid {
    payload["synthesis_id"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .expect("synthesis_id in payload")
}

async fn members_of(pool: &PgPool, synthesis_id: Uuid) -> std::collections::BTreeSet<Uuid> {
    sqlx::query_scalar::<_, Uuid>(
        "SELECT claim_id FROM synthesis_claim_membership WHERE synthesis_id = $1",
    )
    .bind(synthesis_id)
    .fetch_all(pool)
    .await
    .expect("membership")
    .into_iter()
    .collect()
}

fn theme_handler(
    engine: PgPool,
    pool: &PgPool,
    synthesis_id: Uuid,
    query: Option<Vec<f32>>,
) -> SynthesisJobHandler {
    SynthesisJobHandler::new(
        engine,
        Arc::new(TestEmbedder {
            query,
            ..TestEmbedder::default()
        }),
        Arc::new(LiveStage5Llm::new(pool.clone(), synthesis_id)),
        Arc::new(EmptyEdgeProvider),
        20,
        "test-embedding-model",
        false,
    )
}

/// A theme-seeded run seeds from T's members only, ranked against the query
/// embedding and de-duplicated: exactly {A, B, C}. E (the query vector
/// itself, outside T) never enters; D (A restated) is suppressed. Runs on the
/// worker's real `ENGINE_POOL` and an embedder whose `get` errors, as the
/// production `OpenAiProvider::get` does.
///
/// Kills: seeding by text/vector recall when a theme is given (E would be
/// seed one); dropping near-duplicate suppression (D joins); ranking members
/// by `EmbeddingService::get` (every candidate is skipped and the run fails
/// `EmptyResult`, as it would in production).
#[tokio::test]
async fn theme_seed_anchors_to_theme_and_drops_duplicates() {
    let db = testdb::TestDb::fresh().await;
    let admin = db.admin.clone();
    let fx = seed_theme_fixture(&admin).await;
    let payload = enqueue_owned(
        &admin,
        fx.actor.agent,
        "public",
        fx.actor.personal_group,
        "Origami folding",
        Some(fx.theme),
    )
    .await;
    let sid = payload_synthesis_id(&payload);
    let handler = theme_handler(engine_pool(&admin).await, &admin, sid, Some(e(0)));
    run_owned(&admin, &handler, &payload)
        .await
        .expect("a theme-seeded run completes");
    let members = members_of(&admin, sid).await;
    let expected: std::collections::BTreeSet<Uuid> = [fx.a, fx.b, fx.c].into_iter().collect();
    assert_eq!(members, expected, "A, B, C only (D, E absent)");
    assert!(!members.contains(&fx.e), "off-theme E never seeds");
    assert!(
        !(members.contains(&fx.a) && members.contains(&fx.d)),
        "A and its restatement D never both seed"
    );
    let status: String = sqlx::query_scalar("SELECT status FROM syntheses WHERE id = $1")
        .bind(sid)
        .fetch_one(&admin)
        .await
        .expect("row");
    assert_eq!(status, "complete");
}

/// A run with more claims than the cluster cap groups them by their stored
/// embeddings: two topics whose claims were written alternately (and whose
/// time-ordered ids therefore alternate) never share a cluster. The claims are
/// the owner group's own, so they are read as the owner.
///
/// Kills: a stage 3 that merges down to the cap without the embeddings, or
/// that reads them on a session that cannot see the owner group's claims.
#[tokio::test]
async fn a_run_above_the_cluster_cap_does_not_mix_topics() {
    let db = testdb::TestDb::fresh().await;
    let admin = db.admin.clone();
    let actor = testdb::principal(&admin, "topics-actor").await;
    let theme: Uuid = sqlx::query_scalar(
        "INSERT INTO public.claim_themes (label, description, properties) \
         VALUES ('Two topics', '', \
                 jsonb_build_object('cluster_run_id', gen_random_uuid(), 'cluster_id', 9)) \
         RETURNING id",
    )
    .fetch_one(&admin)
    .await
    .expect("insert theme");
    let mut topic_of = std::collections::HashMap::new();
    for i in 0..24 {
        // Cosine 0.64 to its own topic, 0 to the other: alike, no restatement.
        let topic = i % 2;
        let mut embedding = vec![0f32; DIM];
        (embedding[1 + topic], embedding[10 + i]) = (0.8, 0.6);
        let id = embedded_claim(
            &admin,
            actor.agent,
            &format!("topic {topic} fact {i}"),
            epigraph_core::TenancyDecl::group(actor.personal_group),
            &embedding,
            Some(theme),
        )
        .await;
        topic_of.insert(id, topic);
    }
    let payload = enqueue_owned(
        &admin,
        actor.agent,
        "group",
        actor.personal_group,
        "Two topics",
        Some(theme),
    )
    .await;
    let sid = payload_synthesis_id(&payload);
    let handler = theme_handler(admin.clone(), &admin, sid, Some(e(0)));
    run_owned(&admin, &handler, &payload)
        .await
        .expect("the run completes");
    let clusters: Vec<Vec<Uuid>> = sqlx::query_scalar(
        "SELECT member_claim_ids FROM synthesis_clusters WHERE synthesis_id = $1",
    )
    .bind(sid)
    .fetch_all(&admin)
    .await
    .expect("clusters");
    let placed: usize = clusters.iter().map(Vec::len).sum();
    assert!(placed > 12, "above the cap, or nothing merges: {placed}");
    assert!(clusters.len() <= 12, "{}", clusters.len());
    for members in &clusters {
        let topics: std::collections::BTreeSet<usize> =
            members.iter().map(|id| topic_of[id]).collect();
        assert_eq!(topics.len(), 1, "mixed topics: {clusters:?}");
    }
}

/// `agent_id` of every kernel `recall_events` row the engine's library
/// recall wrote (`tool = 'engine::recall'`); the clone is fresh per test.
async fn engine_recall_agents(pool: &PgPool) -> Vec<Option<Uuid>> {
    sqlx::query_scalar("SELECT agent_id FROM recall_events WHERE tool = 'engine::recall'")
        .fetch_all(pool)
        .await
        .expect("engine recall audit rows")
}

/// Backlog 41841f7b, the documented audit cadence: a THEME-seeded run
/// (`stage1_seed_theme`, a wiki article) never calls the kernel's library
/// recall, so it writes NO `engine::recall` audit row; a TEXT-seeded run of
/// the same actor on the same fixture, pools and login writes exactly one,
/// naming the actor (the control: without it a zero would also pass if the
/// audit write were broken everywhere). Kills: the theme path routed through
/// text recall, and an audit row written by the theme seed.
#[tokio::test]
async fn a_theme_seeded_run_writes_no_recall_audit_row_and_a_text_seeded_one_does() {
    let db = testdb::TestDb::fresh().await;
    let admin = db.admin.clone();
    let fx = seed_theme_fixture(&admin).await;
    let theme = enqueue_owned(
        &admin,
        fx.actor.agent,
        "public",
        fx.actor.personal_group,
        "Origami folding",
        Some(fx.theme),
    )
    .await;
    let theme_sid = payload_synthesis_id(&theme);
    let handler = theme_handler(engine_pool(&admin).await, &admin, theme_sid, Some(e(0)));
    run_owned(&admin, &handler, &theme)
        .await
        .expect("a theme-seeded run completes");
    assert_eq!(
        members_of(&admin, theme_sid).await.len(),
        3,
        "the theme seed really ran (A, B, C)"
    );
    assert_eq!(
        engine_recall_agents(&admin).await,
        Vec::<Option<Uuid>>::new(),
        "a theme-seeded run never recalls, so it writes no engine::recall row"
    );

    let text = enqueue_owned(
        &admin,
        fx.actor.agent,
        "public",
        fx.actor.personal_group,
        "Origami folding",
        None,
    )
    .await;
    let text_sid = payload_synthesis_id(&text);
    let handler = theme_handler(engine_pool(&admin).await, &admin, text_sid, Some(e(0)));
    let outcome = run_owned(&admin, &handler, &text).await;
    assert_eq!(
        engine_recall_agents(&admin).await,
        vec![Some(fx.actor.agent)],
        "the text-seeded control writes exactly one row, as the actor (run: {outcome:?})"
    );
}

/// A claim of a group the acting principal is not in, sitting in the theme,
/// is never seeded and never cited — while the actor's OWN group claim G in
/// the same theme is (positive control: group claims are not dropped
/// wholesale, so F's absence is the viewer filter's doing).
///
/// The engine pool here is the clone's superuser pool, as in T-J8: on the
/// worker's `ENGINE_POOL` row security hides every non-public claim
/// (`V1-engine-takes-pool`, until KE-1), which would make F's absence say
/// nothing about this code. Here F is reachable by SQL, so only the viewer
/// predicate the kernel splices into the theme-member read and the seed
/// filter (public + the synthesis' owner group) stand between F and the
/// article. This pins the end-to-end conjunction only; it is not coverage of
/// stage-2 scoping.
///
/// Kills: reading theme members without the acting viewer (or with a
/// bypass viewer) AND dropping the seed filter after the theme seed. Either
/// layer alone hides F, so this test cannot see a wrong viewer in the theme
/// read while the seed filter stands; that the viewer bounds the theme read
/// itself is pinned at pipeline level by
/// `stage1_theme_seed_reads_only_members_the_viewer_can_read` and
/// `stage1_theme_seed_member_read_spends_the_viewer`
/// (crates/episcience-db/tests/synthesis_pipeline_stage1_test.rs). That the
/// seed filter runs on the theme seed is pinned by
/// `public_theme_seed_drops_the_owner_groups_private_claims` and
/// `theme_seed_filter_drops_readable_claims_of_other_groups`.
#[tokio::test]
async fn theme_seed_excludes_other_groups_claims() {
    let db = testdb::TestDb::fresh().await;
    let admin = db.admin.clone();
    let _ = engine_pool(&admin).await; // the stage session's login is unprivileged
    let fx = seed_theme_fixture(&admin).await;
    let payload = enqueue_owned(
        &admin,
        fx.actor.agent,
        "group",
        fx.actor.personal_group,
        "Origami folding",
        Some(fx.theme),
    )
    .await;
    let sid = payload_synthesis_id(&payload);
    let handler = theme_handler(admin.clone(), &admin, sid, Some(e(0)));
    run_owned(&admin, &handler, &payload)
        .await
        .expect("a theme-seeded group run completes");
    let members = members_of(&admin, sid).await;
    assert!(
        members.contains(&fx.g),
        "positive control: G seeds: {members:?}"
    );
    assert!(
        !members.contains(&fx.f),
        "F (group {}) never seeds: {members:?}",
        fx.other_group
    );
    let expected: std::collections::BTreeSet<Uuid> = [fx.a, fx.b, fx.c, fx.g].into_iter().collect();
    assert_eq!(members, expected);
    let narrative: Option<String> =
        sqlx::query_scalar("SELECT narrative FROM syntheses WHERE id = $1")
            .bind(sid)
            .fetch_one(&admin)
            .await
            .expect("row");
    let narrative = narrative.expect("a complete run stores its narrative");
    assert!(
        narrative.contains(&fx.g.to_string()),
        "positive control: G is cited"
    );
    assert!(!narrative.contains(&fx.f.to_string()), "F is never cited");
}

/// The seed filter (public + the synthesis' owner group only) runs on the
/// THEME seed, not just on text recall. H sits in theme T, private to a team
/// the actor is a reader of, so the actor's viewer CAN read it — the
/// per-group curator case (an article owned by group:main whose agent also
/// reads its personal group and any other group it belongs to). The article
/// is owned by the actor's personal group, not by that team, so H must not
/// seed it.
///
/// Row security does not hide H here: the engine pool is the clone's
/// superuser pool (as it will not once KE-1 makes the engine read as the
/// stamped viewer). The theme-member read runs as the actor, who may read H
/// (asserted below by calling `stage1_seed_theme` directly), and
/// `EmptyEdgeProvider` means stage 2 adds nothing. G (private to the owner
/// group) is the positive control: the filter keeps owner-group claims, so
/// H's absence is the owner-group check, not group claims being dropped
/// wholesale.
///
/// Behind the seed filter sits a second, fail-closed layer: the membership
/// tenancy guard refuses to attach a group claim to a synthesis its group
/// does not own. So without the filter H does not leak — the whole article
/// FAILS ("refused by the tenancy guard"), which is what this test's
/// "completes" expectation catches. The filter is what keeps a curator whose
/// viewer spans several groups producing articles at all; the case where it
/// is the only guard against a leak is
/// `public_theme_seed_drops_the_owner_groups_private_claims`.
///
/// Kills: applying `seed_filter` only in the text-recall arm of `run_stages`
/// step 4, or skipping it for theme seeds (the run fails on the tenancy
/// guard instead of completing without H).
#[tokio::test]
async fn theme_seed_filter_drops_readable_claims_of_other_groups() {
    use episcience_db::SynthesisPipeline;

    let db = testdb::TestDb::fresh().await;
    let admin = db.admin.clone();
    let _ = engine_pool(&admin).await; // the stage session's login is unprivileged
    let fx = seed_theme_fixture(&admin).await;
    let team_admin = testdb::principal(&admin, "wiki-team-admin").await;
    let team = testdb::team_group(&admin, &team_admin, &[(fx.actor.agent, "reader")]).await;
    let h = embedded_claim(
        &admin,
        team_admin.agent,
        "crease fact H, private to a team the actor reads",
        epigraph_core::TenancyDecl::group(team),
        &e(7),
        Some(fx.theme),
    )
    .await;
    assert_eq!(
        testdb::claim_pair(&admin, h).await,
        ("group".to_string(), team),
        "H must really be private to the team, or 'never H' is vacuous"
    );
    assert_ne!(team, fx.actor.personal_group);

    // Non-vacuity: the theme read itself hands H (and G) to the actor, so
    // only the seed filter can keep H out of the article below.
    let actor_viewer = testdb::viewer_of(&admin, fx.actor.agent).await;
    let pipeline: SynthesisPipeline<MockLlmClient, EmptyEdgeProvider> = SynthesisPipeline::new(
        admin.clone(),
        Arc::new(TestEmbedder::default()),
        MockLlmClient::new(),
        EmptyEdgeProvider,
        e(0),
        20,
    );
    let raw: std::collections::BTreeSet<Uuid> = pipeline
        .stage1_seed_theme(&actor_viewer, fx.theme)
        .await
        .expect("the actor's theme read seeds")
        .into_iter()
        .collect();
    assert!(
        raw.contains(&h),
        "the actor's theme read reaches H: {raw:?}"
    );
    assert!(
        raw.contains(&fx.g),
        "the actor's theme read reaches G: {raw:?}"
    );

    let payload = enqueue_owned(
        &admin,
        fx.actor.agent,
        "group",
        fx.actor.personal_group,
        "Origami folding",
        Some(fx.theme),
    )
    .await;
    let sid = payload_synthesis_id(&payload);
    let handler = theme_handler(admin.clone(), &admin, sid, Some(e(0)));
    run_owned(&admin, &handler, &payload).await.expect(
        "a theme-seeded group run completes (without the seed filter H reaches \
             stage-2 persistence and the membership tenancy guard fails the run)",
    );
    let members = members_of(&admin, sid).await;
    assert!(
        !members.contains(&h),
        "H (team {team}, not the owner group) never seeds: {members:?}"
    );
    let expected: std::collections::BTreeSet<Uuid> = [fx.a, fx.b, fx.c, fx.g].into_iter().collect();
    assert_eq!(members, expected, "A, B, C and the owner group's G only");
    let narrative: Option<String> =
        sqlx::query_scalar("SELECT narrative FROM syntheses WHERE id = $1")
            .bind(sid)
            .fetch_one(&admin)
            .await
            .expect("row");
    let narrative = narrative.expect("a complete run stores its narrative");
    assert!(!narrative.contains(&h.to_string()), "H is never cited");
}

/// A PUBLIC theme-seeded article drops the owner group's own private claim
/// G, which the actor can read and which sits in the theme. This is the case
/// where the seed filter is the ONLY layer: the engine pool is the clone's
/// superuser pool (row security does not hide G), the theme read runs as the
/// actor (who may read G — positive control in
/// `theme_seed_excludes_other_groups_claims` and the direct read below), and
/// the membership tenancy guard admits G because G's group IS the
/// synthesis' owner group. Without the filter, a public article would seed
/// and cite a group-private claim.
///
/// Kills: applying `seed_filter` only in the text-recall arm of `run_stages`
/// step 4, or skipping it for theme seeds (G becomes a member of a public
/// article).
#[tokio::test]
async fn public_theme_seed_drops_the_owner_groups_private_claims() {
    use episcience_db::SynthesisPipeline;

    let db = testdb::TestDb::fresh().await;
    let admin = db.admin.clone();
    let _ = engine_pool(&admin).await; // the stage session's login is unprivileged
    let fx = seed_theme_fixture(&admin).await;
    assert_eq!(
        testdb::claim_pair(&admin, fx.g).await,
        ("group".to_string(), fx.actor.personal_group),
        "G must really be private, or 'never G' is vacuous"
    );

    // Non-vacuity: the actor's theme read reaches G.
    let actor_viewer = testdb::viewer_of(&admin, fx.actor.agent).await;
    let pipeline: SynthesisPipeline<MockLlmClient, EmptyEdgeProvider> = SynthesisPipeline::new(
        admin.clone(),
        Arc::new(TestEmbedder::default()),
        MockLlmClient::new(),
        EmptyEdgeProvider,
        e(0),
        20,
    );
    let raw = pipeline
        .stage1_seed_theme(&actor_viewer, fx.theme)
        .await
        .expect("the actor's theme read seeds");
    assert!(
        raw.contains(&fx.g),
        "the actor's theme read reaches G: {raw:?}"
    );

    let payload = enqueue_owned(
        &admin,
        fx.actor.agent,
        "public",
        fx.actor.personal_group,
        "Origami folding",
        Some(fx.theme),
    )
    .await;
    let sid = payload_synthesis_id(&payload);
    let handler = theme_handler(admin.clone(), &admin, sid, Some(e(0)));
    run_owned(&admin, &handler, &payload)
        .await
        .expect("a public theme-seeded run completes");
    let members = members_of(&admin, sid).await;
    assert!(
        !members.contains(&fx.g),
        "G (private to the owner group) never seeds a PUBLIC article: {members:?}"
    );
    let expected: std::collections::BTreeSet<Uuid> = [fx.a, fx.b, fx.c].into_iter().collect();
    assert_eq!(members, expected, "public members only");
    let narrative: Option<String> =
        sqlx::query_scalar("SELECT narrative FROM syntheses WHERE id = $1")
            .bind(sid)
            .fetch_one(&admin)
            .await
            .expect("row");
    let narrative = narrative.expect("a complete run stores its narrative");
    assert!(!narrative.contains(&fx.g.to_string()), "G is never cited");
}

/// With no `seed_theme_id` the run seeds by text recall exactly as before:
/// the template's two `origami` claims, and none of T's members although the
/// theme's label is the query's subject.
#[tokio::test]
async fn text_seed_path_is_unchanged_when_no_theme() {
    let db = testdb::TestDb::fresh().await;
    let admin = db.admin.clone();
    let fx = seed_theme_fixture(&admin).await;
    let payload = enqueue_owned(
        &admin,
        fx.actor.agent,
        "public",
        fx.actor.personal_group,
        "origami",
        None,
    )
    .await;
    let sid = payload_synthesis_id(&payload);
    let handler = theme_handler(engine_pool(&admin).await, &admin, sid, None);
    run_owned(&admin, &handler, &payload)
        .await
        .expect("a text-seeded run completes");
    let expected: std::collections::BTreeSet<Uuid> = [
        Uuid::from_u128(0xaaaaaaaa_aaaa_aaaa_aaaa_aaaaaaaaaaaa),
        Uuid::from_u128(0xbbbbbbbb_bbbb_bbbb_bbbb_bbbbbbbbbbbb),
    ]
    .into_iter()
    .collect();
    assert_eq!(members_of(&admin, sid).await, expected);
}

/// A theme seed without a query embedding (embedder down) fails the job with
/// a reason naming the embedding — not a misleading "no claims" — and seeds
/// nothing. Kills: silently falling back to text recall, or to an unranked
/// theme seed, when the embedder fails.
#[tokio::test]
async fn theme_seed_without_query_embedding_fails_with_reason() {
    let db = testdb::TestDb::fresh().await;
    let admin = db.admin.clone();
    let fx = seed_theme_fixture(&admin).await;
    let payload = enqueue_owned(
        &admin,
        fx.actor.agent,
        "public",
        fx.actor.personal_group,
        "Origami folding",
        Some(fx.theme),
    )
    .await;
    let sid = payload_synthesis_id(&payload);
    let handler = theme_handler(engine_pool(&admin).await, &admin, sid, None);
    match run_owned(&admin, &handler, &payload).await {
        Err(RunError::Failed(_)) => {}
        other => panic!("expected a failed run, got {other:?}"),
    }
    let (status, reason): (String, Option<String>) =
        sqlx::query_as("SELECT status, failure_reason FROM syntheses WHERE id = $1")
            .bind(sid)
            .fetch_one(&admin)
            .await
            .expect("row");
    assert_eq!(status, "failed");
    let reason = reason.expect("a failure reason");
    assert!(reason.contains("query embedding"), "{reason}");
    assert!(members_of(&admin, sid).await.is_empty(), "nothing seeded");
    // The attempt failed before any model call: the row records this
    // attempt's provider with 0 calls, not the create-time values.
    let usage: (String, String, i32) = sqlx::query_as(
        "SELECT llm_provider, llm_model, llm_call_count FROM syntheses WHERE id = $1",
    )
    .bind(sid)
    .fetch_one(&admin)
    .await
    .expect("llm columns");
    assert_eq!(
        usage,
        ("live-stage5-mock".into(), "live-stage5-model".into(), 0),
        "a 0-call failed attempt is recorded as such"
    );
}

/// On the worker's real `ENGINE_POOL`, a GROUP article whose theme's only
/// members are private to that very owner group (claims the actor can read
/// and the seed filter would keep) fails, with a reason that names the theme
/// and says no member was readable, and seeds nothing. Row security on the
/// unstamped engine pool returns public claims only (`V1-engine-takes-pool`,
/// until KE-1), so a group's private members never reach the seed today:
/// this is why `wiki_generate_article` counts public members only.
///
/// Kills: a bare `EmptyResult` from `stage1_seed_theme` ("seed recall
/// returned no claims for query" names neither the theme nor the cause), and
/// docs or a gate that assume the group's private claims are seeded before
/// KE-1 (if the engine pool read them, the run would complete).
#[tokio::test]
async fn group_theme_seed_on_engine_pool_without_public_members_fails_naming_the_theme() {
    let db = testdb::TestDb::fresh().await;
    let admin = db.admin.clone();
    let actor = testdb::principal(&admin, "wiki-private-actor").await;
    let theme: Uuid = sqlx::query_scalar(
        "INSERT INTO public.claim_themes (label, description, properties) \
         VALUES ('Private folds', '', \
                 jsonb_build_object('cluster_run_id', gen_random_uuid(), 'cluster_id', 7)) \
         RETURNING id",
    )
    .fetch_one(&admin)
    .await
    .expect("insert theme");
    let private = epigraph_core::TenancyDecl::group(actor.personal_group);
    for k in 1..=3 {
        let c = embedded_claim(
            &admin,
            actor.agent,
            &format!("private crease fact {k}"),
            private,
            &e(k),
            Some(theme),
        )
        .await;
        assert_eq!(
            testdb::claim_pair(&admin, c).await,
            ("group".to_string(), actor.personal_group),
            "members must really be private to the owner group"
        );
    }
    let payload = enqueue_owned(
        &admin,
        actor.agent,
        "group",
        actor.personal_group,
        "Private folds",
        Some(theme),
    )
    .await;
    let sid = payload_synthesis_id(&payload);
    let handler = theme_handler(engine_pool(&admin).await, &admin, sid, Some(e(0)));
    match run_owned(&admin, &handler, &payload).await {
        Err(RunError::Failed(_)) => {}
        other => panic!("expected a failed run, got {other:?}"),
    }
    let (status, reason): (String, Option<String>) =
        sqlx::query_as("SELECT status, failure_reason FROM syntheses WHERE id = $1")
            .bind(sid)
            .fetch_one(&admin)
            .await
            .expect("row");
    assert_eq!(status, "failed");
    let reason = reason.expect("a failure reason");
    assert!(
        reason.contains(&theme.to_string()),
        "names the theme: {reason}"
    );
    assert!(
        reason.contains("no member") && reason.contains("readable"),
        "says no member was readable: {reason}"
    );
    assert!(members_of(&admin, sid).await.is_empty(), "nothing seeded");
}

/// A payload enqueued before `seed_theme_id` existed still decodes (to the
/// text-recall path).
#[test]
fn old_payload_without_seed_theme_id_still_deserialises() {
    let v = serde_json::json!({"synthesis_id": Uuid::nil(), "query": "q", "traversal_config": null,
        "agent_id": Uuid::nil(), "parent_synthesis_id": null});
    let p: SynthesisJobPayload = serde_json::from_value(v).unwrap();
    assert!(p.seed_theme_id.is_none());
}

/// A rejected theme-seeded article's refinement child is enqueued with the
/// parent's `seed_theme_id`, so the retry seeds from the same theme rather
/// than drifting to text recall, and its ROW carries the parent's wiki page
/// key and seed theme (5042 columns), so a refined article that completes
/// lands on the same wiki page. Kills: building the child payload with
/// `seed_theme_id: None`; a child INSERT that does not copy `wiki_key` /
/// `seed_theme_id` (the page registry would never see the refined article).
#[tokio::test]
async fn refinement_child_keeps_the_parents_seed_theme_id() {
    let db = testdb::TestDb::fresh().await;
    let admin = db.admin.clone();
    let fx = seed_theme_fixture(&admin).await;
    let payload = enqueue_owned(
        &admin,
        fx.actor.agent,
        "public",
        fx.actor.personal_group,
        "Origami folding",
        Some(fx.theme),
    )
    .await;
    let sid = payload_synthesis_id(&payload);
    let page_key = episcience_core::wiki::WikiKey {
        run_id: Uuid::now_v7(),
        cluster_id: 7,
        split_part: Some(2),
    }
    .as_slug();
    episcience_db::SynthesisRepository::set_wiki_seed_tx(&admin, sid, fx.theme, &page_key)
        .await
        .expect("the parent is a wiki article");
    // RejectedStage6Llm forces a Stage 6 reject (HallucinatedCitation).
    let handler = SynthesisJobHandler::new(
        engine_pool(&admin).await,
        Arc::new(TestEmbedder {
            query: Some(e(0)),
            ..TestEmbedder::default()
        }),
        Arc::new(RejectedStage6Llm::new(admin.clone(), sid)),
        Arc::new(EmptyEdgeProvider),
        20,
        "test-embedding-model",
        false,
    );
    run_owned(&admin, &handler, &payload)
        .await
        .expect("the reject path returns Ok");
    let child: Uuid = sqlx::query_scalar("SELECT id FROM syntheses WHERE parent_synthesis_id = $1")
        .bind(sid)
        .fetch_one(&admin)
        .await
        .expect("a refinement child row");
    let child_theme: Option<String> =
        sqlx::query_scalar("SELECT payload->>'seed_theme_id' FROM synthesis_jobs WHERE id = $1")
            .bind(child)
            .fetch_one(&admin)
            .await
            .expect("the child's job row");
    assert_eq!(child_theme, Some(fx.theme.to_string()));
    let child_row: (Option<Uuid>, Option<String>) =
        sqlx::query_as("SELECT seed_theme_id, wiki_key FROM syntheses WHERE id = $1")
            .bind(child)
            .fetch_one(&admin)
            .await
            .expect("the child's row");
    assert_eq!(child_row, (Some(fx.theme), Some(page_key)));
}
