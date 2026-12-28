//! `episcience-worker` on its own application login (batch E1f).
//!
//! Every test runs the REAL worker loop (`jobs::worker::Worker`) on the CI
//! `episcience_worker` login against a fresh clone of the E1 template, with
//! row security, the grant matrix and the queue definers of 5036/5037 in
//! force. Fixtures are written on the clone's superuser pool; everything the
//! worker does goes through its own login. Each test first asserts that the
//! login is unprivileged, so none can pass vacuously on a bypassing session.
//!
//! Run through `scripts/e1-test-db.sh <batch> -- cargo test --test worker_test`.

#[path = "../../episcience-db/tests/support/mod.rs"]
mod support;
#[path = "support/token.rs"]
mod token;

use std::cell::RefCell;
use std::marker::PhantomData;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use async_trait::async_trait;
use epigraph_db::{ScopedPool, ScopedPoolOptions, SessionGucMode};
use epigraph_embeddings::errors::EmbeddingError;
use epigraph_embeddings::service::{EmbeddingService, TokenUsage};
use epigraph_interfaces::{LlmError, LlmProvider};
use episcience_api::clients::call_model::report_not_served;
use episcience_api::clients::claude_cli::ClaudeCliProvider;
use episcience_api::clients::time_limit::TimeLimited;
use episcience_api::jobs::worker::{JobOutcome, Refusal, Worker, REASON_EXPIRED, REASON_OPERATED};
use episcience_api::jobs::{EmptyEdgeProvider, SynthesisJobHandler};
use episcience_api::jobs::{OwnerSession, SessionError, StageSession};
use episcience_api::mcp::queries::RecallSynthesisArgs;
use episcience_api::mcp::EpiscienceServer;
use episcience_api::middleware::{AuthContext, JwtConfig};
use episcience_api::state::ElnState;
use episcience_core::Visibility;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::Extensions;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use support::{Principal, TestDb, WORKER_LOGIN};
use uuid::Uuid;

// ─── Test doubles ───────────────────────────────────────────────────────────

/// Fixed 1536-dim embedding for the narrative head; `generate_query` fails so
/// stage 1 recalls through the kernel's text-search fallback (deterministic
/// against the template's `origami` claims).
#[derive(Debug)]
struct TestEmbedder;

#[async_trait]
impl EmbeddingService for TestEmbedder {
    async fn generate(&self, _text: &str) -> Result<Vec<f32>, EmbeddingError> {
        Ok((0..1536).map(|i| (i as f32) * 1e-4).collect())
    }
    async fn batch_generate(&self, _t: &[&str]) -> Result<Vec<Vec<f32>>, EmbeddingError> {
        Ok(vec![])
    }
    fn dimension(&self) -> usize {
        1536
    }
    fn token_usage(&self) -> TokenUsage {
        TokenUsage::default()
    }
    fn reset_token_usage(&self) {}
    async fn health_check(&self) -> Result<(), EmbeddingError> {
        Ok(())
    }
    async fn generate_query(&self, _text: &str) -> Result<Vec<f32>, EmbeddingError> {
        Err(EmbeddingError::ApiError {
            message: "test stub: generate_query disabled".into(),
            status_code: None,
        })
    }
}

/// An LLM that narrates and composes validly for whatever clusters the
/// synthesis has, reading them on the fixture (superuser) pool: stage 4 gets
/// a summary citing every member, stage 5 one `{{CLUSTER_n}}` placeholder per
/// cluster (stage 5 splices the summaries in), so the verifier accepts.
struct ValidLlm {
    admin: PgPool,
    synthesis_id: Uuid,
    calls: Mutex<u32>,
}

impl std::fmt::Debug for ValidLlm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ValidLlm")
    }
}

#[async_trait]
impl LlmProvider for ValidLlm {
    fn name(&self) -> &str {
        "valid-mock"
    }
    fn is_active(&self) -> bool {
        true
    }
    fn model_name(&self) -> &str {
        "valid-mock"
    }
    async fn complete_json(&self, _prompt: &str) -> Result<serde_json::Value, LlmError> {
        let n = {
            let mut c = self.calls.lock().unwrap();
            *c += 1;
            *c
        };
        let rows: Vec<(Uuid, String, Vec<Uuid>)> = sqlx::query_as(
            "SELECT id, summary, member_claim_ids FROM synthesis_clusters
              WHERE synthesis_id = $1 ORDER BY cluster_index, id",
        )
        .bind(self.synthesis_id)
        .fetch_all(&self.admin)
        .await
        .map_err(|e| LlmError::RequestFailed {
            message: e.to_string(),
        })?;
        let k = rows.len() as u32;
        if n <= k {
            let (_, _, members) = &rows[(n - 1) as usize];
            let cites: Vec<String> = members.iter().map(|m| format!("[{m}]")).collect();
            return Ok(serde_json::json!({
                "title": format!("Cluster {n}"),
                "summary": format!("Summary citing {}", cites.join(" ")),
            }));
        }
        let body: String = (1..=rows.len())
            .map(|n| format!("{{{{CLUSTER_{n}}}}}\n\n"))
            .collect();
        Ok(serde_json::json!({ "narrative": format!("Narrative.\n\n{body}") }))
    }
}

/// A claim id in no cluster: `RejectLlm`'s composer cites it.
const OUTSIDE_CITATION: Uuid = Uuid::from_u128(0x0bad0bad_0bad_4bad_8bad_0bad0bad0bad);

/// An LLM whose cluster summaries cite every member by full id (stage 4
/// accepts them; it refuses an uncited or abbreviated member), whose compose
/// places every placeholder the prompt names once (stage 5 accepts) and ALSO
/// cites `OUTSIDE_CITATION` between them, so the verifier REJECTS the
/// narrative (a hallucinated citation), unless `accepts` leaves that one out.
#[derive(Default)]
struct RejectLlm {
    accepts: bool,
    calls: Mutex<u32>,
    /// Every compose prompt, in order.
    composes: Mutex<Vec<String>>,
}

impl std::fmt::Debug for RejectLlm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RejectLlm")
    }
}

#[async_trait]
impl LlmProvider for RejectLlm {
    fn name(&self) -> &str {
        "reject-mock"
    }
    fn is_active(&self) -> bool {
        true
    }
    fn model_name(&self) -> &str {
        "reject-mock"
    }
    async fn complete_json(&self, prompt: &str) -> Result<serde_json::Value, LlmError> {
        *self.calls.lock().unwrap() += 1;
        if !prompt.contains("{{CLUSTER_") {
            // Narrate: cite every id on the prompt's member-id line.
            let members = prompt
                .lines()
                .find(|l| l.starts_with("Member claim ids"))
                .unwrap_or("");
            let cites: Vec<String> = members
                .split('"')
                .filter_map(|t| t.parse::<Uuid>().ok())
                .map(|m| format!("[{m}]"))
                .collect();
            if cites.is_empty() {
                return Err(LlmError::RequestFailed {
                    message: "RejectLlm: no member ids in the narrate prompt".into(),
                });
            }
            return Ok(serde_json::json!({
                "title": "t",
                "summary": format!("Summary citing {}", cites.join(" ")),
            }));
        }
        self.composes.lock().unwrap().push(prompt.to_string());
        // Compose: every placeholder the prompt names, once each (the
        // guidance's literal `{{CLUSTER_N}}` is not a numbered one).
        let re = regex::Regex::new(r"\{\{CLUSTER_(\d+)\}\}").expect("static regex");
        let named: std::collections::BTreeSet<usize> = re
            .captures_iter(prompt)
            .filter_map(|c| c[1].parse().ok())
            .collect();
        if named.is_empty() {
            return Err(LlmError::RequestFailed {
                message: "RejectLlm: no placeholders in the compose prompt".into(),
            });
        }
        let mut body = String::from("Narrative.\n\n");
        if !self.accepts {
            body.push_str(&format!("See also [{OUTSIDE_CITATION}].\n\n"));
        }
        for n in named {
            body.push_str(&format!("{{{{CLUSTER_{n}}}}}\n\n"));
        }
        Ok(serde_json::json!({ "narrative": body }))
    }
}

/// An LLM whose transport always fails (a transient error).
#[derive(Debug)]
struct DownLlm;

#[async_trait]
impl LlmProvider for DownLlm {
    fn name(&self) -> &str {
        "down"
    }
    fn is_active(&self) -> bool {
        true
    }
    fn model_name(&self) -> &str {
        "down"
    }
    async fn complete_json(&self, _prompt: &str) -> Result<serde_json::Value, LlmError> {
        Err(LlmError::RequestFailed {
            message: "test: the model is down".into(),
        })
    }
}

/// An LLM that can serve no request, reporting a usage limit (`limit`) or an
/// outage, except for the next `serves` calls, which go to `inner`; it counts
/// the refused calls.
struct UnavailableLlm {
    limit: bool,
    calls: Mutex<u32>,
    serves: Mutex<u32>,
    inner: Arc<dyn LlmProvider>,
}

#[async_trait]
impl LlmProvider for UnavailableLlm {
    fn name(&self) -> &str {
        "unavailable"
    }
    fn is_active(&self) -> bool {
        true
    }
    fn model_name(&self) -> &str {
        "unavailable"
    }
    async fn complete_json(&self, prompt: &str) -> Result<serde_json::Value, LlmError> {
        let served = {
            let mut serves = self.serves.lock().unwrap();
            let served = *serves > 0;
            *serves = serves.saturating_sub(1);
            served
        };
        if served {
            return self.inner.complete_json(prompt).await;
        }
        *self.calls.lock().unwrap() += 1;
        report_not_served();
        Err(if self.limit {
            LlmError::RateLimited {
                retry_after_secs: 60,
            }
        } else {
            LlmError::NotAvailable("test: overloaded".into())
        })
    }
}

/// An LLM whose every call panics, standing in for a defect in a stage.
#[derive(Debug, Default)]
struct PanickingLlm {
    calls: Mutex<u32>,
}

#[async_trait]
impl LlmProvider for PanickingLlm {
    fn name(&self) -> &str {
        "panicking"
    }
    fn is_active(&self) -> bool {
        true
    }
    fn model_name(&self) -> &str {
        "panicking"
    }
    async fn complete_json(&self, _prompt: &str) -> Result<serde_json::Value, LlmError> {
        *self.calls.lock().unwrap() += 1;
        panic!("test: a stage defect quoting private text");
    }
}

/// An LLM that refuses every prompt (a safety-classifier stop, as the
/// `claude -p` provider reports one) and counts the calls that reached it.
#[derive(Debug, Default)]
struct RefusingLlm {
    calls: Mutex<u32>,
}

/// The refusal message [`RefusingLlm`] returns.
const REFUSAL: &str = "claude -p stopped by safety classifier: test refusal";

#[async_trait]
impl LlmProvider for RefusingLlm {
    fn name(&self) -> &str {
        "refusing"
    }
    fn is_active(&self) -> bool {
        true
    }
    fn model_name(&self) -> &str {
        "refusing"
    }
    async fn complete_json(&self, _prompt: &str) -> Result<serde_json::Value, LlmError> {
        *self.calls.lock().unwrap() += 1;
        Err(LlmError::Refusal {
            message: REFUSAL.into(),
        })
    }
}

/// Wraps an LLM: its FIRST call signals `entered` and waits for `open`, so a
/// test can act at a known point AFTER the queue claim (the job is
/// `running`) and BEFORE the worker's finish or retry call.
struct GateLlm {
    inner: Arc<dyn LlmProvider>,
    entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    open: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

impl std::fmt::Debug for GateLlm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GateLlm")
    }
}

#[async_trait]
impl LlmProvider for GateLlm {
    fn name(&self) -> &str {
        "gate"
    }
    fn is_active(&self) -> bool {
        true
    }
    fn model_name(&self) -> &str {
        "gate"
    }
    async fn complete_json(&self, prompt: &str) -> Result<serde_json::Value, LlmError> {
        self.pass_gate().await;
        self.inner.complete_json(prompt).await
    }

    // Forwards the schema explicitly (like `ArcLlm`): the trait default would
    // route through `complete_json` and drop it for the wrapped provider.
    async fn complete_json_schema(
        &self,
        prompt: &str,
        schema: &serde_json::Value,
    ) -> Result<serde_json::Value, LlmError> {
        self.pass_gate().await;
        self.inner.complete_json_schema(prompt, schema).await
    }
}

impl GateLlm {
    /// On the first call only: signal `entered`, then wait for `open`.
    async fn pass_gate(&self) {
        let first = self.entered.lock().unwrap().take();
        if let Some(tx) = first {
            let _ = tx.send(());
            let rx = self.open.lock().await.take();
            if let Some(rx) = rx {
                let _ = rx.await;
            }
        }
    }
}

/// A gate around `inner`: `(llm, entered, open)`.
fn gate(
    inner: Arc<dyn LlmProvider>,
) -> (
    Arc<dyn LlmProvider>,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (open_tx, open_rx) = tokio::sync::oneshot::channel();
    (
        Arc::new(GateLlm {
            inner,
            entered: Mutex::new(Some(entered_tx)),
            open: tokio::sync::Mutex::new(Some(open_rx)),
        }),
        entered_rx,
        open_tx,
    )
}

// ─── Fixtures ───────────────────────────────────────────────────────────────

async fn worker(db: &TestDb, llm: Arc<dyn LlmProvider>) -> Worker {
    log_to_captures();
    let url = db.login_url(WORKER_LOGIN);
    let scoped = ScopedPool::connect_with_options(
        &url,
        SessionGucMode::Session,
        ScopedPoolOptions {
            max_connections: 3,
            ..ScopedPoolOptions::default()
        },
    )
    .await
    .expect("stamped pool on the worker login");
    let plain = || {
        PgPoolOptions::new()
            .max_connections(2)
            .connect_with(db.login_options(WORKER_LOGIN))
    };
    let resolve_pool = plain().await.expect("RESOLVE_POOL");
    let engine_pool = plain().await.expect("ENGINE_POOL");
    // Not vacuous: every assertion below is about what an UNPRIVILEGED
    // session may do.
    episcience_db::tenancy_contract::refuse_privileged_session(&resolve_pool)
        .await
        .expect("the worker login is unprivileged");
    Worker::new(
        "worker-test".into(),
        Arc::new(scoped),
        resolve_pool,
        SynthesisJobHandler::new(
            engine_pool,
            Arc::new(TestEmbedder),
            llm,
            Arc::new(EmptyEdgeProvider),
            20,
            "test-embedding-model",
            true,
        ),
        Duration::ZERO,
    )
}

fn valid_llm(db: &TestDb, synthesis_id: Uuid) -> Arc<dyn LlmProvider> {
    Arc::new(ValidLlm {
        admin: db.admin.clone(),
        synthesis_id,
        calls: Mutex::new(0),
    })
}

/// A pending synthesis owned `(group, visibility)`, authored by `author`, and
/// its queued job acting as `principal` (both written on the fixture pool, a
/// privileged session, so the principal is supplied explicitly).
async fn enqueue(
    a: &PgPool,
    author: Uuid,
    principal: Uuid,
    group: Uuid,
    visibility: Visibility,
) -> Uuid {
    let id = Uuid::now_v7();
    episcience_db::SynthesisRepository::create_pending(
        a,
        id,
        "origami",
        author,
        None,
        &[],
        "mock",
        "mock-model",
        episcience_core::Ownership::new(group, visibility),
    )
    .await
    .expect("create_pending");
    let payload = serde_json::json!({
        "synthesis_id": id,
        "query": "origami",
        "traversal_config": null,
        "agent_id": principal,
        "parent_synthesis_id": null,
        "prereq_synthesis_ids": [],
        "workflow_run_id": null,
    });
    sqlx::query(
        "INSERT INTO synthesis_jobs (id, job_type, payload, state, principal_id)
         VALUES ($1, 'synthesis', $2, 'queued', $3)",
    )
    .bind(id)
    .bind(payload)
    .bind(principal)
    .execute(a)
    .await
    .expect("enqueue");
    id
}

/// `(clusters, membership, embeddings, outbox)` rows of a synthesis.
async fn derived(a: &PgPool, id: Uuid) -> (i64, i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM synthesis_clusters WHERE synthesis_id = $1),
                (SELECT count(*) FROM synthesis_claim_membership WHERE synthesis_id = $1),
                (SELECT count(*) FROM synthesis_embeddings WHERE synthesis_id = $1),
                (SELECT count(*) FROM synthesis_provo_edges WHERE synthesis_id = $1)",
    )
    .bind(id)
    .fetch_one(a)
    .await
    .expect("derived counts")
}

/// `(state, last_error, attempts, job rows for this synthesis)`.
async fn job(a: &PgPool, id: Uuid) -> (String, Option<String>, i32, i64) {
    sqlx::query_as(
        "SELECT state, last_error, attempts,
                (SELECT count(*) FROM synthesis_jobs WHERE id = $1)
           FROM synthesis_jobs WHERE id = $1",
    )
    .bind(id)
    .fetch_one(a)
    .await
    .expect("job row")
}

async fn status(a: &PgPool, id: Uuid) -> (String, String, Uuid) {
    sqlx::query_as("SELECT status, visibility, owner_group_id FROM syntheses WHERE id = $1")
        .bind(id)
        .fetch_one(a)
        .await
        .expect("synthesis row")
}

/// Kernel `recall_events` rows the engine's library recall wrote
/// (`tool = 'engine::recall'`, backlog 41841f7b). Every test runs on a fresh
/// clone, so the count is this test's alone.
async fn engine_recall_rows(a: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM recall_events WHERE tool = 'engine::recall'")
        .fetch_one(a)
        .await
        .expect("engine recall audit rows")
}

async fn kernel_edges(a: &PgPool, id: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM edges WHERE source_id = $1 AND source_type = 'synthesis'",
    )
    .bind(id)
    .fetch_one(a)
    .await
    .expect("kernel edges")
}

/// `(owner_group_id, visibility)` of every kernel edge SOURCED at synthesis
/// `id` (the query names the source, so an edge sourced elsewhere is never
/// counted).
async fn edge_pairs(a: &PgPool, id: Uuid) -> Vec<(Uuid, String)> {
    sqlx::query_as(
        "SELECT owner_group_id, visibility::text FROM edges
          WHERE source_id = $1 AND source_type = 'synthesis' ORDER BY id",
    )
    .bind(id)
    .fetch_all(a)
    .await
    .expect("kernel edge pairs")
}

/// `(target_type, owner_group_id, visibility)` of every kernel edge SOURCED at
/// synthesis `id`, in the same order as [`edge_pairs`].
async fn edge_tenancy(a: &PgPool, id: Uuid) -> Vec<(String, Uuid, String)> {
    sqlx::query_as(
        "SELECT target_type, owner_group_id, visibility::text FROM edges
          WHERE source_id = $1 AND source_type = 'synthesis' ORDER BY id",
    )
    .bind(id)
    .fetch_all(a)
    .await
    .expect("kernel edge tenancy")
}

/// Whether the kernel under test owns a public-public epistemic edge by its
/// writer's group (kernel migration 120, `writer_owned_edges`, decision D8),
/// detected by the `edges.writer_group_id` column that migration adds. False at
/// the pinned kernel (head 110), true at prod's kernel since 120.
async fn kernel_owns_edges_by_writer(a: &PgPool) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM information_schema.columns
          WHERE table_schema = 'public' AND table_name = 'edges'
            AND column_name = 'writer_group_id')",
    )
    .fetch_one(a)
    .await
    .expect("edges.writer_group_id probe")
}

/// The tenancy pair the kernel must stamp on a synthesis-sourced PROV edge to
/// `target_type`, written by a session whose group is `writer`. Before kernel
/// migration 120 every such edge is `(world, public)`. From 120 on, an edge to a
/// public claim (both endpoints public epistemic nodes, D8) is owned by its
/// writer's group and stays public; an edge to an agent (ATTRIBUTED_TO) is
/// outside D8's scope and stays `(world, public)`. Visibility is public either
/// way. Any other target type is not a PROV edge this worker writes.
fn expected_edge_pair(target_type: &str, writer_owned: bool, writer: Uuid) -> (Uuid, String) {
    match target_type {
        "claim" if writer_owned => (writer, "public".to_string()),
        "claim" | "agent" => (epigraph_core::WORLD_GROUP, "public".to_string()),
        other => panic!("unexpected PROV edge target type {other}"),
    }
}

async fn events(a: &PgPool, id: Uuid) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT event_type::text FROM events
          WHERE payload->>'synthesis_id' = $1 OR payload->>'source_id' = $1
          ORDER BY graph_version",
    )
    .bind(id.to_string())
    .fetch_all(a)
    .await
    .expect("events")
}

async fn revoke(a: &PgPool, group: Uuid, agent: Uuid) {
    let n = sqlx::query(
        "UPDATE group_memberships SET revoked_at = now()
          WHERE group_id = $1 AND agent_id = $2 AND revoked_at IS NULL",
    )
    .bind(group)
    .bind(agent)
    .execute(a)
    .await
    .expect("revoke membership")
    .rows_affected();
    assert_eq!(n, 1, "the fixture membership existed");
}

// ─── Tests ──────────────────────────────────────────────────────────────────

/// T-J1. A job enqueued by H1 runs to `complete` on the worker login; every
/// derived row it wrote carries the synthesis' pair; exactly one job row. And
/// a forged stage insert, on the same stamped connection, into H2's public
/// synthesis is refused 42501 (row security's WITH CHECK on H1's writable
/// set). Kills: stages writing on an unstamped or privileged connection, the
/// derived pair not inherited, and the worker acting as anyone but the queue
/// principal.
#[tokio::test]
async fn t_j1_a_job_runs_stamped_as_its_principal_and_writes_only_its_group() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let h2 = support::principal(a, "h2").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    let foreign = support::pending_synthesis(a, &h2, Visibility::Public).await;

    let w = worker(&db, valid_llm(&db, s)).await;
    assert_eq!(w.run_once().await.expect("run"), JobOutcome::Completed(s));

    let (st, vis, owner) = status(a, s).await;
    assert_eq!(
        (st.as_str(), vis.as_str(), owner),
        ("complete", "public", h1.personal_group)
    );
    let (clusters, members, embeddings, outbox) = derived(a, s).await;
    assert!(clusters > 0 && members > 0 && embeddings == 1 && outbox > 0);
    let off_pair: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM synthesis_clusters WHERE synthesis_id = $1 AND (owner_group_id, visibility) <> ($2, 'public'))
              + (SELECT count(*) FROM synthesis_claim_membership WHERE synthesis_id = $1 AND (owner_group_id, visibility) <> ($2, 'public'))
              + (SELECT count(*) FROM synthesis_embeddings WHERE synthesis_id = $1 AND (owner_group_id, visibility) <> ($2, 'public'))
              + (SELECT count(*) FROM synthesis_provo_edges WHERE synthesis_id = $1 AND (owner_group_id, visibility) <> ($2, 'public'))",
    )
    .bind(s)
    .bind(h1.personal_group)
    .fetch_one(a)
    .await
    .unwrap();
    assert_eq!(off_pair, 0, "every derived row carries the synthesis' pair");
    let (state, err, attempts, rows) = job(a, s).await;
    assert_eq!(
        (state.as_str(), err, attempts, rows),
        ("complete", None, 1, 1)
    );

    // The forged insert: H1's stamped transaction, a cluster under H2's
    // (visible, public) synthesis.
    let v1 = support::viewer_of(a, h1.agent).await;
    let mut tx = w.scoped.begin_as(&v1).await.expect("begin_as H1");
    let e = sqlx::query(
        "INSERT INTO synthesis_clusters
         (id, synthesis_id, cluster_index, title, summary, member_claim_ids, support_count, contradict_count)
         VALUES ($1, $2, 0, 'forged', 'forged', '{}', 0, 0)",
    )
    .bind(Uuid::now_v7())
    .bind(foreign)
    .execute(&mut *tx)
    .await
    .expect_err("a stage insert into another group is refused");
    let code = e
        .as_database_error()
        .and_then(|d| d.code())
        .map(|c| c.to_string());
    assert_eq!(code.as_deref(), Some("42501"), "{e}");
}

/// The two public seed claims (scripts/ci-seed.sql) stage 1 recalls for
/// "origami" and every worker job here therefore clusters.
const SEED_CLAIMS: [Uuid; 2] = [
    Uuid::from_u128(0xaaaaaaaa_aaaa_aaaa_aaaa_aaaaaaaaaaaa),
    Uuid::from_u128(0xbbbbbbbb_bbbb_bbbb_bbbb_bbbbbbbbbbbb),
];

/// A `complete` prior synthesis of `owner` (its personal group, with
/// `visibility`) that shares every seed claim and carries a narrative
/// embedding, so it is comparable with any job here.
async fn complete_prior(a: &PgPool, owner: &Principal, visibility: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO syntheses (id, query, agent_id, status, narrative, completed_at, \
             subgraph_snapshot, clustering_method, llm_provider, llm_model, content_hash, \
             visibility, owner_group_id) \
         VALUES ($1, 'origami prior', $2, 'complete', 'a prior narrative', now(), '{}'::jsonb, \
             'signed_louvain', 'mock', 'mock', decode(repeat('00', 32), 'hex'), $3, $4)",
    )
    .bind(id)
    .bind(owner.agent)
    .bind(visibility)
    .bind(owner.personal_group)
    .execute(a)
    .await
    .expect("prior synthesis");
    for c in SEED_CLAIMS {
        sqlx::query(
            "INSERT INTO synthesis_claim_membership (synthesis_id, claim_id) VALUES ($1, $2)",
        )
        .bind(id)
        .bind(c)
        .execute(a)
        .await
        .expect("prior membership");
    }
    let v = TestEmbedder
        .generate("a prior narrative")
        .await
        .expect("embed");
    episcience_db::SynthesisEmbeddingsRepository::upsert(a, id, &v, "m", "narrative_head")
        .await
        .expect("prior embedding");
    id
}

/// T-R5 at the handler (review E1g finding 2). The worker scores novelty on
/// its stage transaction stamped as the job principal: H1's public job,
/// whose clusters cite the seed claims, is compared with H2's PUBLIC prior on
/// the same claims (a neighbour; the score drops below 1.0), never with H2's
/// GROUP prior (H1 cannot read it), and never with H1's OWN group prior
/// (H1 CAN read it, but the candidate is public, so its audience is public
/// inputs only: only the audience bound excludes it). The score and the
/// backend are stored. Kills: novelty scored on the unstamped engine pool (no
/// prior is visible there: every synthesis scored 1.0, the reviewer's
/// finding), with a reader other than the job principal (refused: nothing
/// stored), or without the candidate's audience bound (H1's own group prior
/// would be compared: delta review D5's mutant, a public candidate given its
/// owner group as audience).
#[tokio::test]
async fn the_worker_scores_novelty_as_the_job_principal_on_its_stage_session() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let h2 = support::principal(a, "h2").await;
    let public_prior = complete_prior(a, &h2, "public").await;
    let group_prior = complete_prior(a, &h2, "group").await;
    let own_group_prior = complete_prior(a, &h1, "group").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;

    let w = worker(&db, valid_llm(&db, s)).await;
    assert_eq!(w.run_once().await.expect("run"), JobOutcome::Completed(s));
    let cited: Vec<Uuid> = sqlx::query_scalar(
        "SELECT claim_id FROM synthesis_claim_membership WHERE synthesis_id = $1",
    )
    .bind(s)
    .fetch_all(a)
    .await
    .unwrap();
    assert!(
        cited.iter().any(|c| SEED_CLAIMS.contains(c)),
        "the job cites a seed claim the priors share: {cited:?}"
    );

    let (backend, novelty): (Option<String>, Option<serde_json::Value>) =
        sqlx::query_as("SELECT novelty_backend, novelty_score FROM syntheses WHERE id = $1")
            .bind(s)
            .fetch_one(a)
            .await
            .unwrap();
    assert_eq!(backend.as_deref(), Some("internal_prior_syntheses"));
    let novelty = novelty.expect("a novelty score is stored");
    let neighbours: Vec<Uuid> = novelty["neighbours"]
        .as_array()
        .expect("neighbours")
        .iter()
        .map(|n| n["synthesis_id"].as_str().unwrap().parse().unwrap())
        .collect();
    assert!(
        neighbours.contains(&public_prior),
        "the public prior is compared: {novelty}"
    );
    assert!(
        !neighbours.contains(&group_prior),
        "another group's prior is never compared: {novelty}"
    );
    assert!(
        !neighbours.contains(&own_group_prior),
        "a public candidate is never compared with a group prior, even its owner's: {novelty}"
    );
    assert!(
        novelty["score"].as_f64().unwrap() < 1.0,
        "a shared prior lowers the score: {novelty}"
    );
}

/// T-J2. Full revocation between enqueue and run: the principal holds no
/// live membership at all. The job ends `failed: authority: …` on its first
/// attempt, its synthesis is marked failed and no derived row exists.
/// Kills: running before authorizing, and retrying an authority refusal.
#[tokio::test]
async fn t_j2_a_fully_revoked_principal_fails_closed_with_nothing_written() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Group).await;
    revoke(a, h1.personal_group, h1.agent).await;

    let w = worker(&db, valid_llm(&db, s)).await;
    match w.run_once().await.expect("run") {
        JobOutcome::Failed { job, reason } => {
            assert_eq!(job, s);
            assert!(reason.starts_with("authority: "), "{reason}");
        }
        other => panic!("expected an authority failure, got {other:?}"),
    }
    let (state, err, attempts, _) = job(a, s).await;
    assert_eq!(state, "failed");
    assert!(err.unwrap_or_default().starts_with("authority: "));
    assert_eq!(attempts, 1, "never retried");
    assert_eq!(status(a, s).await.0, "failed", "it ends with its job");
    assert_eq!(derived(a, s).await, (0, 0, 0, 0));
    assert_eq!(
        engine_recall_rows(a).await,
        0,
        "no audit row (with no live personal group the kernel would skip the row \
         anyway; t_j2b and t_j2c pin that a refusal precedes stage 1)"
    );
}

/// T-J2b (B-M1). H1 loses team T but keeps its personal group, so it still
/// resolves with a non-empty writable set: the refusal must come from the
/// PER-STAGE check (the T-owned synthesis is neither visible nor writable
/// any more). The job ends `failed: authority`, its synthesis with it, no stage
/// writes a row, and it is never `complete` nor retried. Kills: authorizing only at job start,
/// and treating a stage refusal as transient.
#[tokio::test]
async fn t_j2b_losing_the_owner_group_mid_life_stops_every_stage() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let owner = support::principal(a, "t-admin").await;
    let h1 = support::principal(a, "h1").await;
    let team = support::team_group(a, &owner, &[(h1.agent, "writer")]).await;
    let s = enqueue(a, h1.agent, h1.agent, team, Visibility::Group).await;
    revoke(a, team, h1.agent).await;

    let w = worker(&db, valid_llm(&db, s)).await;
    // Start authorization passes (the personal group is writable) ...
    w.authorize(h1.agent)
        .await
        .expect("H1 still resolves and may write its personal group");
    // ... and the stage check refuses.
    match w.run_once().await.expect("run") {
        JobOutcome::Failed { reason, .. } => {
            assert!(reason.starts_with("authority: "), "{reason}")
        }
        other => panic!("expected an authority failure, got {other:?}"),
    }
    let (state, _, attempts, rows) = job(a, s).await;
    assert_eq!((state.as_str(), attempts, rows), ("failed", 1, 1));
    assert_eq!(status(a, s).await.0, "failed");
    assert_eq!(derived(a, s).await, (0, 0, 0, 0));
    assert_eq!(
        engine_recall_rows(a).await,
        0,
        "the per-stage refusal comes before stage 1: no recall, no audit row"
    );
}

/// B-M1, the writable half: a principal that can READ the owner group but not
/// write it (a `reader` of team T, the synthesis `group(T)`) passes the start
/// authorization (its personal group is writable) and the synthesis is
/// visible to it, so only the per-stage writable check can refuse. The job
/// ends `failed: authority` with no stage row written. Kills: the owner-group
/// writable check removed from `StageSession::begin` (visibility alone would
/// let the stages run, and row security would then refuse mid-stage as a
/// transient error that is retried).
#[tokio::test]
async fn t_j2c_a_reader_of_the_owner_group_cannot_run_its_job() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let owner = support::principal(a, "t-admin").await;
    let r = support::principal(a, "reader").await;
    let team = support::team_group(a, &owner, &[(r.agent, "reader")]).await;
    let s = enqueue(a, owner.agent, r.agent, team, Visibility::Group).await;

    let w = worker(&db, valid_llm(&db, s)).await;
    let v = w
        .authorize(r.agent)
        .await
        .expect("the reader resolves and may write its own group");
    assert!(
        v.group_bind().is_some_and(|g| g.contains(&team)),
        "the reader can read T"
    );
    match w.run_once().await.expect("run") {
        JobOutcome::Failed { reason, .. } => {
            assert!(reason.contains("may not write"), "{reason}")
        }
        other => panic!("expected an authority failure, got {other:?}"),
    }
    let (state, _, attempts, _) = job(a, s).await;
    assert_eq!((state.as_str(), attempts), ("failed", 1));
    assert_eq!(status(a, s).await.0, "failed");
    assert_eq!(derived(a, s).await, (0, 0, 0, 0));
    assert_eq!(
        engine_recall_rows(a).await,
        0,
        "the reader can read T, but its job is refused before stage 1 recalls"
    );
}

/// T-J4 + T-J7 (D-M2, D-M3). On the worker login: a PUBLIC synthesis gets its
/// kernel PROV edges in stage 6 (the kernel admits the synthesis endpoint for
/// its owner), one `edge.added` per edge and `synthesis.complete`; a GROUP
/// synthesis gets no kernel edge, no event, and its outbox rows are deferred
/// `private`. After the group one is widened, the `stage6_pending` worklist
/// writes its edges AS its principal. Exactly one job row per synthesis
/// throughout, and the complete job's type, payload and state never change.
/// Kills: public-only gating removed, the worklist not writing, and any path
/// that re-enqueues a job for an existing synthesis.
#[tokio::test]
async fn t_j4_public_edges_in_stage_6_group_deferred_then_written_by_the_worklist() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let public = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    let group = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Group).await;

    for s in [public, group] {
        let w = worker(&db, valid_llm(&db, s)).await;
        assert_eq!(w.run_once().await.expect("run"), JobOutcome::Completed(s));
    }

    let outbox_pub = derived(a, public).await.3;
    let written_pub = kernel_edges(a, public).await;
    assert!(written_pub >= 2, "claims + ATTRIBUTED_TO");
    assert_eq!(
        written_pub, outbox_pub,
        "every outbox row became a kernel edge"
    );
    // The tenancy pair the kernel stamps on each synthesis-sourced edge,
    // PINNED per edge so a rerun at a newer kernel detects a restamp, not only
    // a refusal. At the pinned kernel (head 110) an edge whose endpoint is a
    // registered non-claim type is world-owned and public
    // (`epigraph_node_tenancy`'s non-claim arm). KC-1 (2026-10-08, kernel
    // 251a8c3c, head 121) measured the restamp kernel migration 120 decided
    // (D8): an edge to a public claim is owned by its writer's group, here the
    // worker writing as H1. `expected_edge_pair` pins both kernels exactly;
    // update it with the kernel's next decision, never silently.
    let writer_owned = kernel_owns_edges_by_writer(a).await;
    let pub_edges = edge_tenancy(a, public).await;
    assert_eq!(pub_edges.len() as i64, written_pub);
    assert_eq!(
        edge_pairs(a, public).await,
        pub_edges
            .iter()
            .map(|(t, _, _)| expected_edge_pair(t, writer_owned, h1.personal_group))
            .collect::<Vec<_>>(),
        "every PROV edge of the public synthesis carries its kernel's pinned pair \
         (writer-owned edges: {writer_owned}), sourced at it: {pub_edges:?}"
    );
    let ev = events(a, public).await;
    assert_eq!(
        ev.iter().filter(|e| *e == "edge.added").count() as i64,
        written_pub
    );
    assert_eq!(ev.iter().filter(|e| *e == "synthesis.complete").count(), 1);

    assert_eq!(kernel_edges(a, group).await, 0);
    assert!(
        events(a, group).await.is_empty(),
        "T-J7: no event for a group synthesis"
    );
    let deferred: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM synthesis_provo_edges WHERE synthesis_id = $1 AND deferred_reason = 'private'",
    )
    .bind(group)
    .fetch_one(a)
    .await
    .unwrap();
    assert_eq!(deferred, derived(a, group).await.3, "every row deferred");
    assert!(deferred > 0);

    let before: (String, String, serde_json::Value) =
        sqlx::query_as("SELECT job_type, state, payload FROM synthesis_jobs WHERE id = $1")
            .bind(group)
            .fetch_one(a)
            .await
            .unwrap();

    // Widen (the interlock, all inputs public) and release the outbox, as the
    // visibility route does.
    let mut t = a.begin().await.unwrap();
    sqlx::query("SET LOCAL episcience.allow_widen = 'yes'")
        .execute(&mut *t)
        .await
        .unwrap();
    sqlx::query("UPDATE syntheses SET visibility = 'public' WHERE id = $1")
        .bind(group)
        .execute(&mut *t)
        .await
        .expect("widen");
    sqlx::query("UPDATE synthesis_provo_edges SET deferred_reason = NULL WHERE synthesis_id = $1")
        .bind(group)
        .execute(&mut *t)
        .await
        .unwrap();
    t.commit().await.unwrap();

    let w = worker(&db, valid_llm(&db, group)).await;
    let r = w.run_worklist(50).await.expect("worklist");
    assert_eq!(r.edges_written, 1, "{r:?}");
    assert_eq!(
        r.edges_deferred, 0,
        "a publishable synthesis' released outbox is written, none re-deferred: {r:?}"
    );
    assert_eq!(kernel_edges(a, group).await, deferred);
    let group_edges = edge_tenancy(a, group).await;
    assert_eq!(
        edge_pairs(a, group).await,
        group_edges
            .iter()
            .map(|(t, _, _)| expected_edge_pair(t, writer_owned, h1.personal_group))
            .collect::<Vec<_>>(),
        "the worklist's edges, written as H1, carry the same pinned pairs: {group_edges:?}"
    );
    let after: (String, String, serde_json::Value) =
        sqlx::query_as("SELECT job_type, state, payload FROM synthesis_jobs WHERE id = $1")
            .bind(group)
            .fetch_one(a)
            .await
            .unwrap();
    assert_eq!(before, after, "the complete job row is unchanged");
    for s in [public, group] {
        assert_eq!(job(a, s).await.3, 1, "exactly one job row");
    }
    // Idempotent: nothing is pending any more.
    assert_eq!(w.run_worklist(50).await.unwrap().edges_written, 0);
}

/// A `tracing` buffer for the tests that read what the worker logged.
/// Installed per test for its THREAD: `#[tokio::test]` runs the worker on the
/// test's own thread, and parallel tests cannot write into each other's
/// buffers. The subscriber itself is the process's ([`log_to_captures`]).
#[derive(Clone, Default)]
struct LogCapture(Arc<Mutex<Vec<u8>>>);

thread_local! {
    /// Where this thread's log lines go; nowhere when `None`.
    static CAPTURE: RefCell<Option<LogCapture>> = const { RefCell::new(None) };
}

/// Install the one subscriber of this test process, which writes each line to
/// the capture of the thread that logs it.
///
/// Not a subscriber per capturing thread: `tracing` caches, per log statement
/// and for the whole process, whether anyone wants it, and with a single
/// subscriber registered it asks the thread that reaches the statement first.
/// A test with no subscriber got there first, answered "never", and the
/// capturing test then missed the line. [`worker`] calls this, so it is done
/// before any worker logs.
fn log_to_captures() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        tracing::subscriber::set_global_default(
            tracing_subscriber::fmt()
                .with_writer(|| ThreadLog(CAPTURE.with_borrow(Clone::clone)))
                .with_ansi(false)
                .with_max_level(tracing::Level::INFO)
                .finish(),
        )
        .expect("no other global subscriber in this binary");
    });
}

/// The writer of one log line.
struct ThreadLog(Option<LogCapture>);

impl std::io::Write for ThreadLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Some(log) = &self.0 {
            log.0.lock().unwrap().extend_from_slice(buf);
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Ends the capture of the thread it was made on.
struct CaptureGuard(PhantomData<*const ()>);

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        CAPTURE.set(None);
    }
}

impl LogCapture {
    #[must_use]
    fn install(&self) -> CaptureGuard {
        log_to_captures();
        let before = CAPTURE.replace(Some(self.clone()));
        assert!(before.is_none(), "one capture per thread at a time");
        CaptureGuard(PhantomData)
    }

    /// The captured lines that report deferred PROV edges.
    fn deferral_lines(&self) -> Vec<String> {
        String::from_utf8_lossy(&self.0.lock().unwrap())
            .lines()
            .filter(|l| l.contains("PROV edges deferred"))
            .map(str::to_owned)
            .collect()
    }
}

/// A line is captured although a thread that captures nothing reached its log
/// statement first, and that thread's own line is not. Kills: a subscriber per
/// capturing thread, under which the first thread's answer ("nobody wants
/// this") holds for every other one.
#[test]
fn a_capture_misses_no_line_another_thread_logged_first() {
    let say = |who: &str| tracing::info!("said by {who}");
    let logs = LogCapture::default();
    let _guard = logs.install();
    std::thread::scope(|s| {
        s.spawn(|| say("the other thread"));
    });
    say("this thread");
    let logged = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
    assert!(logged.contains("said by this thread"), "{logged}");
    assert!(!logged.contains("the other thread"), "{logged}");
}

/// Outbox rows of a synthesis deferred `private`.
async fn deferred_private(a: &PgPool, id: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM synthesis_provo_edges WHERE synthesis_id = $1 AND deferred_reason = 'private'",
    )
    .bind(id)
    .fetch_one(a)
    .await
    .unwrap()
}

/// Backlog 28a94e93: a group synthesis' stage 6 defers its PROV edges by
/// design (they are written only once it is public and publishable), and the
/// deferral is LOGGED: one INFO line naming the synthesis and how many rows
/// were deferred. The public synthesis run alongside it defers nothing and
/// logs no such line. Kills: a silent deferral (the item's defect), a line
/// without the synthesis id or the count, and an unconditional log.
#[tokio::test]
async fn stage_6_logs_the_prov_edges_a_group_synthesis_defers() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let public = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    let group = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Group).await;

    let logs = LogCapture::default();
    let _guard = logs.install();
    for s in [public, group] {
        let w = worker(&db, valid_llm(&db, s)).await;
        assert_eq!(w.run_once().await.expect("run"), JobOutcome::Completed(s));
    }

    let deferred = deferred_private(a, group).await;
    assert!(deferred > 0, "the group synthesis' outbox is deferred");
    assert_eq!(deferred_private(a, public).await, 0);
    let lines = logs.deferral_lines();
    assert_eq!(
        lines.len(),
        1,
        "one deferral line, for the group synthesis: {lines:?}"
    );
    assert!(
        lines[0].contains(&format!("synthesis_id={group}"))
            && lines[0].contains(&format!("deferred={deferred}")),
        "the line names the synthesis and the deferred count: {lines:?}"
    );
}

/// Backlog 28a94e93, worklist side: a `stage6_pending` item (a PUBLIC
/// synthesis with a released outbox) that is not publishable, because one of
/// its member claims was narrowed after it was widened, defers the rows its
/// principal can see once more. The period report COUNTS them
/// (`edges_deferred`, part of the `worklist period` log line) and the
/// deferral is logged with the synthesis id and count; no kernel edge is
/// written. Kills: the worklist deferring
/// silently, and a report that drops the count.
#[tokio::test]
async fn the_worklist_counts_and_logs_the_prov_edges_it_defers() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Group).await;
    let w = worker(&db, valid_llm(&db, s)).await;
    assert_eq!(w.run_once().await.expect("run"), JobOutcome::Completed(s));
    let deferred = deferred_private(a, s).await;
    assert!(deferred > 0);

    // Widen it (the interlock, all inputs public) and release the outbox, as
    // the visibility route does; then narrow one member claim (the kernel's
    // declassification interlock), so the public synthesis is no longer
    // publishable when the worklist reaches it.
    let mut t = a.begin().await.unwrap();
    sqlx::query("SET LOCAL episcience.allow_widen = 'yes'")
        .execute(&mut *t)
        .await
        .unwrap();
    sqlx::query("UPDATE syntheses SET visibility = 'public' WHERE id = $1")
        .bind(s)
        .execute(&mut *t)
        .await
        .expect("widen");
    sqlx::query("UPDATE synthesis_provo_edges SET deferred_reason = NULL WHERE synthesis_id = $1")
        .bind(s)
        .execute(&mut *t)
        .await
        .unwrap();
    t.commit().await.unwrap();
    let mut t = a.begin().await.unwrap();
    sqlx::query("SET LOCAL epigraph.allow_declassify = 'yes'")
        .execute(&mut *t)
        .await
        .unwrap();
    let n = sqlx::query(
        "UPDATE claims SET visibility = 'group' WHERE id = (
            SELECT claim_id FROM synthesis_claim_membership WHERE synthesis_id = $1
             ORDER BY claim_id LIMIT 1)",
    )
    .bind(s)
    .execute(&mut *t)
    .await
    .expect("narrow a member claim")
    .rows_affected();
    assert_eq!(n, 1, "one member claim narrowed");
    t.commit().await.unwrap();
    assert!(
        !episcience_db::synthesis::publish::is_publishable(a, s)
            .await
            .unwrap(),
        "precondition: the public synthesis is not publishable"
    );

    let logs = LogCapture::default();
    let _guard = logs.install();
    let r = w.run_worklist(50).await.expect("worklist");
    // Every row was released above, so the rows deferred now are exactly the
    // ones this period deferred (the narrowed claim's row is not visible to
    // H1's stamped session, so it stays unwritten and undeferred).
    let redeferred = deferred_private(a, s).await;
    assert!(redeferred > 0, "the worklist deferred the visible rows");
    assert_eq!(r.edges_deferred, redeferred as u64, "{r:?}");
    assert_eq!(r.edges_written, 1, "the item advanced: {r:?}");
    assert_eq!(kernel_edges(a, s).await, 0, "nothing written");
    let lines = logs.deferral_lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains(&format!("synthesis_id={s}"))
            && lines[0].contains(&format!("deferred={redeferred}")),
        "{lines:?}"
    );
}

/// T-J5 (V1 PIN; EXPECTED TO FLIP at KE-1, when stage 1 moves onto the
/// stamped transaction). On the worker, the kernel engine reads on the
/// UNSTAMPED application pool, so H1's own `group(H1pg)` claim is NOT among
/// the stage-1 seeds of H1's group synthesis, while the public claims are.
/// Kills: running the engine on a privileged pool (the flip would come early
/// and silently).
#[tokio::test]
async fn t_j5_v1_the_worker_seeds_public_claims_only_until_ke_1() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let private = support::claim(
        a,
        h1.agent,
        "origami private folding result",
        0.9,
        epigraph_core::TenancyDecl::group(h1.personal_group),
    )
    .await;
    assert_eq!(support::claim_pair(a, private).await.0, "group");
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Group).await;

    let w = worker(&db, valid_llm(&db, s)).await;
    assert_eq!(w.run_once().await.expect("run"), JobOutcome::Completed(s));
    let members: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT m.claim_id, c.visibility::text FROM synthesis_claim_membership m
           JOIN claims c ON c.id = m.claim_id WHERE m.synthesis_id = $1",
    )
    .bind(s)
    .fetch_all(a)
    .await
    .unwrap();
    assert!(!members.is_empty(), "public origami claims seed it");
    assert!(members.iter().all(|(_, v)| v == "public"), "{members:?}");
    assert!(!members.iter().any(|(c, _)| *c == private));
}

/// T-J6. The `staleness_check` worklist, as the owner: a completed synthesis
/// whose recorded BetP no longer matches the kernel's is marked stale
/// (`belief_drift`, one staleness event naming the drifted claims) and its
/// `staleness_checked_at` advances; one whose only recorded claim the engine
/// cannot see is NOT stale (unknown is never drift) but is checked; the
/// complete job row is unchanged. Kills: advancing without checking, marking
/// stale on an unknown claim, and a recheck that writes a job row.
#[tokio::test]
async fn t_j6_the_staleness_recheck_marks_drift_as_the_owner() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let h2 = support::principal(a, "h2").await;
    let drift = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    let hidden = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    for s in [drift, hidden] {
        let w = worker(&db, valid_llm(&db, s)).await;
        assert_eq!(w.run_once().await.expect("run"), JobOutcome::Completed(s));
    }
    // Recorded BetP far from any real value (drift), and, for the second, a
    // snapshot naming only a claim of ANOTHER principal's group (unknown).
    let other = support::claim(
        a,
        h2.agent,
        "a claim the owner cannot see",
        0.7,
        epigraph_core::TenancyDecl::group(h2.personal_group),
    )
    .await;
    sqlx::query(
        "UPDATE syntheses SET staleness_checked_at = NULL,
                subgraph_snapshot = jsonb_set(subgraph_snapshot, '{belief_intervals}',
                  (SELECT jsonb_agg(jsonb_set(e, '{pignistic_prob}', '-1'::jsonb))
                     FROM jsonb_array_elements(subgraph_snapshot->'belief_intervals') e))
          WHERE id = $1",
    )
    .bind(drift)
    .execute(a)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE syntheses SET staleness_checked_at = NULL,
                subgraph_snapshot = jsonb_set(subgraph_snapshot, '{belief_intervals}',
                  jsonb_build_array(jsonb_build_object('claim_id', $2::text, 'frame_id', null,
                    'belief', 0.0, 'plausibility', 1.0, 'pignistic_prob', -1.0, 'framed', false)))
          WHERE id = $1",
    )
    .bind(hidden)
    .bind(other.to_string())
    .execute(a)
    .await
    .unwrap();
    let jobs_before: Vec<(
        Uuid,
        String,
        serde_json::Value,
        i32,
        chrono::DateTime<chrono::Utc>,
    )> = sqlx::query_as(
        "SELECT id, state, payload, attempts, updated_at FROM synthesis_jobs
              WHERE id = ANY($1) ORDER BY id",
    )
    .bind(vec![drift, hidden])
    .fetch_all(a)
    .await
    .unwrap();

    let w = worker(&db, valid_llm(&db, drift)).await;
    let r = w.run_worklist(50).await.expect("worklist");
    assert_eq!((r.rechecked, r.marked_stale), (2, 1), "{r:?}");

    let row = |id: Uuid| async move {
        sqlx::query_as::<_, (Option<String>, bool)>(
            "SELECT stale_reason, staleness_checked_at IS NOT NULL FROM syntheses WHERE id = $1",
        )
        .bind(id)
        .fetch_one(a)
        .await
        .unwrap()
    };
    assert_eq!(row(drift).await, (Some("belief_drift".into()), true));
    assert_eq!(row(hidden).await, (None, true), "unknown is not drift");
    let events: Vec<(String, Vec<Uuid>)> = sqlx::query_as(
        "SELECT trigger, affected_claim_ids FROM synthesis_staleness_events WHERE synthesis_id = $1",
    )
    .bind(drift)
    .fetch_all(a)
    .await
    .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, "belief_drift");
    assert!(!events[0].1.is_empty());
    let jobs_after: Vec<(
        Uuid,
        String,
        serde_json::Value,
        i32,
        chrono::DateTime<chrono::Utc>,
    )> = sqlx::query_as(
        "SELECT id, state, payload, attempts, updated_at FROM synthesis_jobs
              WHERE id = ANY($1) ORDER BY id",
    )
    .bind(vec![drift, hidden])
    .fetch_all(a)
    .await
    .unwrap();
    assert_eq!(
        jobs_before, jobs_after,
        "a recheck never touches the job row"
    );
    // Checked within the period: not due again.
    assert_eq!(w.run_worklist(50).await.unwrap().rechecked, 0);
}

/// d6e08012. Retiring a cited claim marks the synthesis stale at the next
/// recheck with the reason `claim_superseded`, though no belief moved: the
/// control is the same recheck, just before, over the same beliefs. The event
/// names the retired claim and no other: not the cited claims still current,
/// not a retired claim nobody cites, and not a retired cited claim the owner
/// cannot read. Kills: comparing beliefs only, reading every retired claim,
/// and reporting a claim outside the principal's reach.
#[tokio::test]
async fn retiring_a_cited_claim_marks_the_synthesis_stale_with_its_belief_unchanged() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let h2 = support::principal(a, "h2").await;
    let id = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    let w = worker(&db, valid_llm(&db, id)).await;
    assert_eq!(w.run_once().await.expect("run"), JobOutcome::Completed(id));

    let cited: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT unnest(member_claim_ids) FROM synthesis_clusters WHERE synthesis_id = $1",
    )
    .bind(id)
    .fetch_all(a)
    .await
    .unwrap();
    assert!(
        cited.len() > 1,
        "a cited claim that stays current: {cited:?}"
    );
    let retired = cited[0];
    let uncited = support::any_public_claim(a).await;
    assert!(!cited.contains(&uncited));
    let hidden = support::claim(
        a,
        h2.agent,
        "a cited claim the owner can no longer read",
        0.7,
        epigraph_core::TenancyDecl::group(h2.personal_group),
    )
    .await;
    sqlx::query(
        "UPDATE synthesis_clusters SET member_claim_ids = member_claim_ids || $2
          WHERE id = (SELECT id FROM synthesis_clusters WHERE synthesis_id = $1 LIMIT 1)",
    )
    .bind(id)
    .bind(hidden)
    .execute(a)
    .await
    .unwrap();
    let retire = |claims: Vec<Uuid>| async move {
        let n = sqlx::query("UPDATE claims SET is_current = false WHERE id = ANY($1)")
            .bind(&claims)
            .execute(a)
            .await
            .unwrap()
            .rows_affected();
        assert_eq!(n, claims.len() as u64);
    };
    let recheck = || async {
        // One recheck period (15 minutes, 5037) has passed.
        sqlx::query(
            "UPDATE syntheses SET staleness_checked_at = now() - interval '16 minutes' WHERE id = $1",
        )
        .bind(id)
        .execute(a)
        .await
        .unwrap();
        let r = w.run_worklist(50).await.expect("worklist");
        let reason: Option<String> =
            sqlx::query_scalar("SELECT stale_reason FROM syntheses WHERE id = $1")
                .bind(id)
                .fetch_one(a)
                .await
                .unwrap();
        (r.rechecked, r.marked_stale, reason)
    };

    retire(vec![uncited, hidden]).await;
    assert_eq!(recheck().await, (1, 0, None), "nothing it can see changed");
    // The query filters by itself, also where row security does not (this
    // connection is a superuser's).
    let owner = support::viewer_of(a, h1.agent).await;
    let mut admin = a.acquire().await.unwrap();
    let seen = episcience_db::synthesis::staleness::retired_cited_claims(&mut admin, &owner, id)
        .await
        .expect("retired_cited_claims");
    assert_eq!(seen, Vec::<Uuid>::new());
    drop(admin);

    retire(vec![retired]).await;
    assert_eq!(recheck().await, (1, 1, Some("claim_superseded".into())));
    let events: Vec<(String, Vec<Uuid>)> = sqlx::query_as(
        "SELECT trigger, affected_claim_ids FROM synthesis_staleness_events WHERE synthesis_id = $1",
    )
    .bind(id)
    .fetch_all(a)
    .await
    .unwrap();
    assert_eq!(events, vec![("claim_superseded".into(), vec![retired])]);
}

/// T-J8. The seed filter on the stamped session: for a GROUP(T) synthesis it
/// keeps public claims and T's claims and drops a claim of H1's personal
/// group that H1 CAN read; for a PUBLIC synthesis it keeps public claims
/// only. Order is kept. Kills: filtering on readability instead of the
/// synthesis' own pair.
#[tokio::test]
async fn t_j8_the_seed_filter_keeps_public_and_own_group_claims_only() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let team = support::team_group(a, &h1, &[]).await;
    let public = support::any_public_claim(a).await;
    let team_claim = support::claim(
        a,
        h1.agent,
        "team claim",
        0.8,
        epigraph_core::TenancyDecl::group(team),
    )
    .await;
    let personal = support::claim(
        a,
        h1.agent,
        "personal claim",
        0.8,
        epigraph_core::TenancyDecl::group(h1.personal_group),
    )
    .await;
    let group_syn = enqueue(a, h1.agent, h1.agent, team, Visibility::Group).await;
    let public_syn = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;

    let w = worker(&db, valid_llm(&db, group_syn)).await;
    let v1 = support::viewer_of(a, h1.agent).await;
    let mut tx = w.scoped.begin_as(&v1).await.unwrap();
    let seeds = vec![personal, team_claim, public];
    let kept = episcience_api::jobs::synthesis_job::seed_filter(&mut tx, group_syn, &seeds)
        .await
        .unwrap();
    assert_eq!(kept, vec![team_claim, public]);
    let kept = episcience_api::jobs::synthesis_job::seed_filter(&mut tx, public_syn, &seeds)
        .await
        .unwrap();
    assert_eq!(kept, vec![public]);
}

/// T-J9. A job older than 24 h is failed `expired` without running: the
/// synthesis shows as failed with a reason, nothing derived exists. Kills: the
/// age cap removed or checked after the stages, the synthesis left pending.
#[tokio::test]
async fn t_j9_a_job_older_than_a_day_is_failed_unrun() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    sqlx::query("UPDATE synthesis_jobs SET created_at = now() - interval '25 hours' WHERE id = $1")
        .bind(s)
        .execute(a)
        .await
        .unwrap();
    let w = worker(&db, valid_llm(&db, s)).await;
    assert_eq!(
        w.run_once().await.unwrap(),
        JobOutcome::Failed {
            job: s,
            reason: REASON_EXPIRED.into()
        }
    );
    assert_eq!(status(a, s).await.0, "failed");
    let reason: Option<String> =
        sqlx::query_scalar("SELECT failure_reason FROM syntheses WHERE id = $1")
            .bind(s)
            .fetch_one(a)
            .await
            .unwrap();
    assert!(reason.unwrap_or_default().starts_with("expired"));
    assert_eq!(derived(a, s).await, (0, 0, 0, 0));
}

/// Parity refusal: a job whose principal has an operator link (the kernel
/// refuses that agent's tokens) is failed `principal_operated` unrun.
/// Kills: the `operator_of_author` check removed.
#[tokio::test]
async fn an_operated_principal_is_failed_unrun() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let op = support::principal(a, "operator").await;
    support::human_operator(a, &op).await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    sqlx::query(
        "INSERT INTO operator_links (agent_id, operator_id, operator_group_id) VALUES ($1, $2, $3)",
    )
    .bind(h1.agent)
    .bind(op.agent)
    .bind(op.personal_group)
    .execute(a)
    .await
    .expect("link");
    let w = worker(&db, valid_llm(&db, s)).await;
    assert_eq!(
        w.run_once().await.unwrap(),
        JobOutcome::Failed {
            job: s,
            reason: REASON_OPERATED.into()
        }
    );
    assert_eq!(status(a, s).await.0, "failed");
    assert_eq!(derived(a, s).await, (0, 0, 0, 0));
    assert_eq!(
        engine_recall_rows(a).await,
        0,
        "an operated principal's job never recalls, so it leaves no audit row"
    );
}

/// Parity on the WORKLIST: a principal that gained an operator link after its
/// synthesis completed still holds its live admin membership, so the
/// worklist definer (which filters on live membership only) OFFERS both of its
/// items: a public synthesis with pending outbox rows (`stage6_pending`) that
/// is also due a recheck (`staleness_check`). The worker refuses to act as
/// that principal for either: no kernel edge is written, the recheck does not
/// advance `staleness_checked_at`, and both items count as skipped (which
/// proves they were offered, so the test cannot pass vacuously). Kills: the
/// `authorize` call removed from `write_pending_edges`, and `authorize`
/// replaced by a bare `Viewer::resolve` in `recheck_staleness` (the only
/// parity check on these paths: `StageSession::begin` re-resolves and checks
/// the owner group, never the operator link).
#[tokio::test]
async fn an_operated_principal_gets_nothing_done_from_the_worklist() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let op = support::principal(a, "operator").await;
    support::human_operator(a, &op).await;
    // A group synthesis completes with its outbox deferred, then is widened
    // and its outbox released (as the visibility route does): pending rows
    // on a complete PUBLIC synthesis, never checked for staleness.
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Group).await;
    let w = worker(&db, valid_llm(&db, s)).await;
    assert_eq!(w.run_once().await.expect("run"), JobOutcome::Completed(s));
    let mut t = a.begin().await.unwrap();
    sqlx::query("SET LOCAL episcience.allow_widen = 'yes'")
        .execute(&mut *t)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE syntheses SET visibility = 'public', staleness_checked_at = NULL WHERE id = $1",
    )
    .bind(s)
    .execute(&mut *t)
    .await
    .expect("widen");
    sqlx::query("UPDATE synthesis_provo_edges SET deferred_reason = NULL WHERE synthesis_id = $1")
        .bind(s)
        .execute(&mut *t)
        .await
        .unwrap();
    t.commit().await.unwrap();
    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM synthesis_provo_edges WHERE synthesis_id = $1 AND written_at IS NULL",
    )
    .bind(s)
    .fetch_one(a)
    .await
    .unwrap();
    assert!(pending > 0, "the fixture has pending outbox rows");

    sqlx::query(
        "INSERT INTO operator_links (agent_id, operator_id, operator_group_id) VALUES ($1, $2, $3)",
    )
    .bind(h1.agent)
    .bind(op.agent)
    .bind(op.personal_group)
    .execute(a)
    .await
    .expect("link");

    let r = w.run_worklist(50).await.expect("worklist");
    assert_eq!(
        (r.edges_written, r.rechecked, r.skipped),
        (0, 0, 2),
        "both items offered, both refused: {r:?}"
    );
    assert_eq!(
        kernel_edges(a, s).await,
        0,
        "no kernel edge as an operated principal"
    );
    let checked: bool =
        sqlx::query_scalar("SELECT staleness_checked_at IS NOT NULL FROM syntheses WHERE id = $1")
            .bind(s)
            .fetch_one(a)
            .await
            .unwrap();
    assert!(!checked, "the recheck did not run as an operated principal");
}

/// A principal that writes the owner group through a role assignment, with no
/// membership row, gets its worklist items done: its completed group synthesis
/// is rechecked. Once the assignment ends the item is no longer offered (it is
/// not counted as skipped either). Kills: a worklist that reads the stored
/// membership rows.
#[tokio::test]
async fn a_member_through_a_role_gets_its_synthesis_rechecked() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let owner = support::principal(a, "owner").await;
    let holder = support::principal(a, "holder").await;
    assert!(support::human_operator(a, &holder).await);
    let team = support::team_group(a, &owner, &[]).await;
    sqlx::query(
        "SELECT public.epigraph_define_group_role('role:worklist-writer', 'fixture', $1, \
                                                  'writer', 'holder_only', 'fixture')",
    )
    .bind(team)
    .execute(a)
    .await
    .expect("define the role");
    let assignment: Uuid = sqlx::query_scalar(
        "SELECT public.epigraph_grant_role('role:worklist-writer', $1, NULL, \
                                           NULL, NULL, 'fixture', NULL)",
    )
    .bind(holder.agent)
    .fetch_one(a)
    .await
    .expect("assign the role");
    let s = enqueue(a, holder.agent, holder.agent, team, Visibility::Group).await;
    let w = worker(&db, valid_llm(&db, s)).await;
    assert_eq!(w.run_once().await.expect("run"), JobOutcome::Completed(s));
    let due = || async {
        sqlx::query("UPDATE syntheses SET staleness_checked_at = NULL WHERE id = $1")
            .bind(s)
            .execute(a)
            .await
            .expect("make the recheck due");
    };
    due().await;
    let r = w.run_worklist(50).await.expect("worklist");
    assert_eq!((r.rechecked, r.skipped), (1, 0), "{r:?}");

    sqlx::query("SELECT public.epigraph_end_role_assignment($1, 'fixture', NULL)")
        .bind(assignment)
        .execute(a)
        .await
        .expect("end the assignment");
    due().await;
    let r = w.run_worklist(50).await.expect("worklist");
    assert_eq!((r.rechecked, r.skipped), (0, 0), "{r:?}");
}

/// Stage 6 REPLACES the planned outbox on a retry, on the worker's stamped
/// connection (row security and the grant matrix in force). Attempt 1 planned
/// three claim rows; its stage 6 then wrote one kernel edge and deferred
/// another. Attempt 2 (a retry re-runs from stage 1, and stages 2-3 replace
/// the membership and the clusters) cites the written claim and a NEW one.
/// Afterwards the outbox is exactly attempt 2's plan: the written row stays,
/// the new claim and the attribution are pending, and BOTH rows naming claims
/// the retry dropped are gone (the pending one would have been written as a
/// kernel edge naming a claim not in the synthesis; the deferred one would
/// have been released by a later widening). Kills: planning with the
/// accumulating insert only, and discarding only the undeferred rows.
#[tokio::test]
async fn a_retried_stage_6_plan_drops_the_rows_the_retry_no_longer_cites() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    let mut claims = Vec::new();
    for n in 0..4 {
        claims.push(
            support::claim(
                a,
                h1.agent,
                &format!("outbox replan claim {n}"),
                0.8,
                epigraph_core::TenancyDecl::public(h1.personal_group),
            )
            .await,
        );
    }
    let (written, dropped_pending, dropped_deferred, added) =
        (claims[0], claims[1], claims[2], claims[3]);
    let w = worker(&db, valid_llm(&db, s)).await;
    let v1 = support::viewer_of(a, h1.agent).await;
    let plan = |cited: Vec<Uuid>| {
        let w = &w;
        let v1 = &v1;
        async move {
            let mut tx = w.scoped.begin_as(v1).await.expect("begin_as H1");
            episcience_db::synthesis::publish::stage6_plan_edges_conn(
                &mut tx,
                s,
                &cited,
                None,
                &[],
                h1.agent,
                None,
            )
            .await
            .expect("plan on the worker login");
            tx.commit().await.expect("commit");
        }
    };

    plan(vec![written, dropped_pending, dropped_deferred]).await;
    for (sql, target) in [
        (
            "UPDATE synthesis_provo_edges SET written_at = now() WHERE synthesis_id = $1 AND target_id = $2",
            written,
        ),
        (
            "UPDATE synthesis_provo_edges SET deferred_reason = 'private' WHERE synthesis_id = $1 AND target_id = $2",
            dropped_deferred,
        ),
    ] {
        let n = sqlx::query(sql)
            .bind(s)
            .bind(target)
            .execute(a)
            .await
            .unwrap()
            .rows_affected();
        assert_eq!(n, 1, "attempt 1's outbox row exists");
    }

    plan(vec![written, added]).await;
    let mut rows: Vec<(String, Uuid, bool)> = sqlx::query_as(
        "SELECT target_kind, target_id, written_at IS NOT NULL FROM synthesis_provo_edges
          WHERE synthesis_id = $1",
    )
    .bind(s)
    .fetch_all(a)
    .await
    .unwrap();
    rows.sort();
    let mut want = vec![
        ("agent".to_string(), h1.agent, false),
        ("claim".to_string(), written, true),
        ("claim".to_string(), added, false),
    ];
    want.sort();
    assert_eq!(rows, want, "the outbox is exactly attempt 2's plan");
}

/// The replan cannot see a row whose claim left the principal's reach, and
/// that row never becomes a kernel edge (E1f review D1). H1's PUBLIC
/// synthesis plans [X, Y] on the worker login (X is H2's public claim, Y is
/// H1's). X is narrowed by its owner. The retry cites Y only (its cluster
/// cites Y) and replans: X's unwritten row SURVIVES, because the stamped
/// DELETE is filtered by the claim-visibility policy (asserted, so the case
/// is not vacuous). The synthesis completes. Period 1 writes Y's edge and the
/// attribution. Period 2 finds nothing it can see: a SKIP, not progress.
/// Period 3 holds the item back. X is widened again; period 4 discards X's
/// row (no cluster cites it) as progress and writes no kernel edge naming X;
/// period 5 is offered nothing. Kills: the write-time citation guard removed
/// (period 4 writes an edge naming X), and a period that wrote nothing
/// counted as progress (period 2 reports an edge write and the item takes a
/// slot every period).
#[tokio::test]
async fn a_row_for_a_claim_narrowed_before_the_replan_is_never_written() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let h2 = support::principal(a, "h2").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    let x = support::claim(
        a,
        h2.agent,
        "narrowed before the replan",
        0.8,
        epigraph_core::TenancyDecl::public(h2.personal_group),
    )
    .await;
    let y = support::claim(
        a,
        h1.agent,
        "still cited after the replan",
        0.8,
        epigraph_core::TenancyDecl::public(h1.personal_group),
    )
    .await;
    let w = worker(&db, valid_llm(&db, s)).await;
    let v1 = support::viewer_of(a, h1.agent).await;
    let plan = |cited: Vec<Uuid>| {
        let w = &w;
        let v1 = &v1;
        async move {
            let mut tx = w.scoped.begin_as(v1).await.expect("begin_as H1");
            episcience_db::synthesis::publish::stage6_plan_edges_conn(
                &mut tx,
                s,
                &cited,
                None,
                &[],
                h1.agent,
                None,
            )
            .await
            .expect("plan on the worker login");
            tx.commit().await.expect("commit");
        }
    };
    // X's owner narrows it; widening it back goes through the kernel's admin
    // declassification surface (its interlock setting, in one transaction).
    let set_x = |visibility: &'static str| async move {
        let mut tx = a.begin().await.unwrap();
        sqlx::query("SET LOCAL epigraph.allow_declassify = 'yes'")
            .execute(&mut *tx)
            .await
            .unwrap();
        let n = sqlx::query("UPDATE claims SET visibility = $2 WHERE id = $1")
            .bind(x)
            .bind(visibility)
            .execute(&mut *tx)
            .await
            .expect("X's visibility changes")
            .rows_affected();
        assert_eq!(n, 1);
        tx.commit().await.unwrap();
    };
    let x_rows = || async move {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM synthesis_provo_edges WHERE synthesis_id = $1 AND target_id = $2",
        )
        .bind(s)
        .bind(x)
        .fetch_one(a)
        .await
        .unwrap()
    };
    let x_edges = || async move {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM edges WHERE source_id = $1 AND source_type = 'synthesis' AND target_id = $2",
        )
        .bind(s)
        .bind(x)
        .fetch_one(a)
        .await
        .unwrap()
    };

    plan(vec![x, y]).await;
    set_x("group").await;
    // The retry's stage 3: one cluster citing Y only.
    sqlx::query(
        "INSERT INTO synthesis_clusters
         (id, synthesis_id, cluster_index, title, summary, member_claim_ids,
          support_count, contradict_count)
         VALUES ($1, $2, 0, 'cluster', 'summary', $3, 1, 0)",
    )
    .bind(Uuid::now_v7())
    .bind(s)
    .bind(vec![y])
    .execute(a)
    .await
    .expect("the retry's cluster");
    plan(vec![y]).await;
    assert_eq!(
        x_rows().await,
        1,
        "precondition: the stamped replan could not see (and so kept) X's unwritten row"
    );
    // Completed; checked just now, so only the stage-6 kind offers it.
    let n = sqlx::query(
        "UPDATE syntheses SET status = 'complete', narrative = 'n', narrative_format = 'markdown',
                completed_at = now(), staleness_checked_at = now()
          WHERE id = $1",
    )
    .bind(s)
    .execute(a)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(n, 1);
    assert_eq!(status(a, s).await.1, "public", "it completed public");

    let r1 = w.run_worklist(50).await.expect("period 1");
    assert_eq!((r1.edges_written, r1.skipped), (1, 0), "period 1: {r1:?}");
    assert_eq!(kernel_edges(a, s).await, 2, "Y and the attribution");

    let r2 = w.run_worklist(50).await.expect("period 2");
    assert_eq!(
        (r2.edges_written, r2.skipped, r2.held_back),
        (0, 1, 0),
        "period 2 can see nothing to write: a skip, not progress: {r2:?}"
    );

    set_x("public").await;
    let r3 = w.run_worklist(50).await.expect("period 3");
    assert_eq!(
        (r3.edges_written, r3.skipped, r3.held_back),
        (0, 0, 1),
        "period 3 holds the item back: {r3:?}"
    );

    let r4 = w.run_worklist(50).await.expect("period 4");
    assert_eq!((r4.edges_written, r4.skipped), (1, 0), "period 4: {r4:?}");
    assert_eq!(
        x_rows().await,
        0,
        "X's row is discarded: no cluster cites X"
    );
    assert_eq!(x_edges().await, 0, "no kernel edge names X");
    assert_eq!(kernel_edges(a, s).await, 2);

    let r5 = w.run_worklist(50).await.expect("period 5");
    assert_eq!(
        r5,
        episcience_api::jobs::worker::WorklistReport::default(),
        "nothing is offered any more"
    );
}

/// A worklist item that keeps failing cannot starve the items behind it.
/// With `limit = 1`, H2's synthesis (H2 later linked to an operator, so the
/// worker refuses it, while the membership-only definer keeps offering it) is
/// due first (never checked), and H1's synthesis second (checked long ago).
/// Period 1 attempts H2's item only and skips it. Period 2, on the SAME
/// worker, holds H2's item back, asks the definer for one more item, and
/// rechecks H1's synthesis; the held item is reported, not attempted. Kills:
/// the per-item backoff removed (period 2 offers H2's item again and H1's
/// synthesis is never rechecked), and asking the definer for only `limit`
/// items while holding some back (the held item takes the only slot).
#[tokio::test]
async fn a_failing_worklist_item_is_held_back_and_cannot_starve_the_rest() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let h2 = support::principal(a, "h2").await;
    let op = support::principal(a, "operator").await;
    support::human_operator(a, &op).await;
    let healthy = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    let failing = enqueue(a, h2.agent, h2.agent, h2.personal_group, Visibility::Public).await;
    for s in [healthy, failing] {
        let w = worker(&db, valid_llm(&db, s)).await;
        assert_eq!(w.run_once().await.expect("run"), JobOutcome::Completed(s));
    }
    // Order the staleness worklist: the failing item first (never checked),
    // the healthy one second (due, checked an hour ago).
    for (id, checked) in [(failing, None), (healthy, Some(1))] {
        sqlx::query(
            "UPDATE syntheses SET staleness_checked_at = now() - make_interval(hours => $2) WHERE id = $1",
        )
        .bind(id)
        .bind(checked)
        .execute(a)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO operator_links (agent_id, operator_id, operator_group_id) VALUES ($1, $2, $3)",
    )
    .bind(h2.agent)
    .bind(op.agent)
    .bind(op.personal_group)
    .execute(a)
    .await
    .expect("link");
    let checked = |id: Uuid| async move {
        sqlx::query_scalar::<_, bool>(
            "SELECT coalesce(staleness_checked_at > now() - interval '1 minute', false) FROM syntheses WHERE id = $1",
        )
        .bind(id)
        .fetch_one(a)
        .await
        .unwrap()
    };

    let w = worker(&db, valid_llm(&db, healthy)).await;
    let r1 = w.run_worklist(1).await.expect("period 1");
    assert_eq!(
        (r1.rechecked, r1.skipped, r1.held_back),
        (0, 1, 0),
        "period 1 attempts the failing item only: {r1:?}"
    );
    assert!(!checked(healthy).await);

    let r2 = w.run_worklist(1).await.expect("period 2");
    assert_eq!(
        (r2.rechecked, r2.skipped, r2.held_back),
        (1, 0, 1),
        "period 2 holds the failing item back and rechecks the next: {r2:?}"
    );
    assert!(
        checked(healthy).await,
        "the healthy synthesis was rechecked"
    );
    assert!(!checked(failing).await);
}

/// A worklist success clears the item's backoff record, through the real
/// `run_worklist` (E1f review D3). H2's synthesis is due for a staleness
/// recheck; H2 is linked to an operator, so period 1 skips it (held one
/// period: period 2). Before period 3 the link is removed and period 3
/// rechecks it (a success). The check is made due again and H2 relinked:
/// period 4 skips it, and as a FIRST skip again it is held for period 5 only
/// and attempted in period 6. Kills: the `succeeded` call dropped from the
/// period (the count would continue at 2, holding the item through period 6
/// too).
#[tokio::test]
async fn a_worklist_success_resets_the_items_backoff() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h2 = support::principal(a, "h2").await;
    let op = support::principal(a, "operator").await;
    support::human_operator(a, &op).await;
    let s = enqueue(a, h2.agent, h2.agent, h2.personal_group, Visibility::Public).await;
    let w0 = worker(&db, valid_llm(&db, s)).await;
    assert_eq!(w0.run_once().await.expect("run"), JobOutcome::Completed(s));
    let due = || async move {
        let n = sqlx::query("UPDATE syntheses SET staleness_checked_at = NULL WHERE id = $1")
            .bind(s)
            .execute(a)
            .await
            .unwrap()
            .rows_affected();
        assert_eq!(n, 1);
    };
    let link = |on: bool| async move {
        let q = if on {
            "INSERT INTO operator_links (agent_id, operator_id, operator_group_id) VALUES ($1, $2, $3)"
        } else {
            "DELETE FROM operator_links WHERE agent_id = $1 AND operator_id = $2 AND operator_group_id = $3"
        };
        let n = sqlx::query(q)
            .bind(h2.agent)
            .bind(op.agent)
            .bind(op.personal_group)
            .execute(a)
            .await
            .expect("operator link")
            .rows_affected();
        assert_eq!(n, 1);
    };
    due().await;
    link(true).await;

    let w = worker(&db, valid_llm(&db, s)).await;
    let period = |n: u32| {
        let w = &w;
        async move {
            let r = w.run_worklist(50).await.expect("period");
            // Only the staleness kind offers this synthesis (its edges are
            // written).
            assert_eq!(r.edges_written, 0, "period {n}: {r:?}");
            (r.rechecked, r.skipped, r.held_back)
        }
    };
    assert_eq!(period(1).await, (0, 1, 0), "period 1 skips (operated)");
    assert_eq!(period(2).await, (0, 0, 1), "period 2 holds");
    link(false).await;
    assert_eq!(period(3).await, (1, 0, 0), "period 3 rechecks: a success");
    due().await;
    link(true).await;
    assert_eq!(period(4).await, (0, 1, 0), "period 4 skips again");
    assert_eq!(period(5).await, (0, 0, 1), "period 5 holds");
    assert_eq!(
        period(6).await,
        (0, 1, 0),
        "period 6 attempts it: the success reset the count, so the hold was one period"
    );
}

/// A TRANSIENT failure of either authority check is not a refusal. Another
/// session holds a lock on the table ONE check reads, and the worker's resolve
/// pool runs with a short lock timeout, so that check fails with `55P03`
/// (lock not available) while the queue definers (which read neither table)
/// keep working: the kernel's membership table (`Viewer::resolve`), then the
/// operator-link table (the parity read; resolution succeeds). Each time the
/// job goes back to the queue (one more attempt used, `queued`), never
/// `failed: authority`; once the lock is gone the next claim runs it to
/// `complete`. Kills: classifying a transient resolve or parity-read failure
/// as an authority refusal (the job ended `failed` forever), and failing a
/// job whose authorization was only transiently unavailable.
#[tokio::test]
async fn a_transient_authority_check_failure_is_retried_not_refused() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    // Three attempts: two transient, one that runs.
    sqlx::query("UPDATE synthesis_jobs SET max_attempts = 3 WHERE id = $1")
        .bind(s)
        .execute(a)
        .await
        .unwrap();
    let base = worker(&db, valid_llm(&db, s)).await;
    let short_lock = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(
            db.login_options(WORKER_LOGIN)
                .options([("lock_timeout", "300ms")]),
        )
        .await
        .expect("resolve pool with a short lock timeout");
    let w = Worker::new(
        "worker-test-transient".into(),
        base.scoped.clone(),
        short_lock,
        base.handler.clone(),
        Duration::ZERO,
    );

    for (attempt, table) in [(1, "group_memberships"), (2, "operator_links")] {
        let mut locker = a.begin().await.unwrap();
        sqlx::query(&format!(
            "LOCK TABLE public.{table} IN ACCESS EXCLUSIVE MODE"
        ))
        .execute(&mut *locker)
        .await
        .expect("lock");
        let outcome = w.run_once().await.expect("the queue calls themselves work");
        locker.rollback().await.unwrap();
        match outcome {
            JobOutcome::Retried { job, reason } => {
                assert_eq!(job, s);
                assert!(reason.starts_with("transient: "), "{table}: {reason}");
            }
            other => panic!("{table}: expected a retry, got {other:?}"),
        }
        let (state, _, attempts, rows) = job(a, s).await;
        assert_eq!(
            (state.as_str(), attempts, rows),
            ("queued", attempt, 1),
            "{table}"
        );
    }

    assert_eq!(w.run_once().await.expect("run"), JobOutcome::Completed(s));
}

/// The stage session and `authorize` tell a transient failure from an
/// answer. On a CLOSED resolve pool (a genuine `PoolClosed`), `authorize`
/// returns `Refusal::Transient` and `StageSession::begin` returns
/// `SessionError::Db` (retried), never an authority refusal (terminal).
/// Kills: mapping every resolve or acquire error to an authority refusal.
#[tokio::test]
async fn a_closed_resolve_pool_is_transient_not_an_authority_refusal() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    let w = worker(&db, valid_llm(&db, s)).await;
    w.resolve_pool.close().await;
    match w.authorize(h1.agent).await {
        Err(Refusal::Transient(_)) => {}
        other => panic!("expected a transient refusal, got {other:?}"),
    }
    let session = StageSession::Owner(OwnerSession {
        scoped: w.scoped.clone(),
        resolve_pool: w.resolve_pool.clone(),
        principal: h1.agent,
        synthesis_id: s,
        claim: None,
    });
    match session.begin().await {
        Err(SessionError::Db(_)) => {}
        Err(other) => panic!("expected a transient session error, got {other:?}"),
        Ok(_) => panic!("a closed resolve pool cannot resolve the principal"),
    }
    match session.viewer(h1.agent).await {
        Err(SessionError::Db(_)) => {}
        other => panic!("expected a transient session error, got {other:?}"),
    }
}

/// A transient failure goes back to the queue through the retry definer
/// (never a new job row) until `max_attempts`, then ends `failed`. Kills:
/// finishing on the first transient failure, and retrying forever. The
/// synthesis is `pending`, unannounced, while a retry follows, and failed and
/// announced ONCE by the last attempt, with a fixed reason. Kills: announcing
/// every attempt, a last attempt mistaken for one with a retry left, and the
/// provider's own words in a stored or published reason.
#[tokio::test]
async fn a_transient_failure_is_retried_until_the_attempts_run_out() {
    use episcience_core::synthesis::errors::REASON_PROVIDER;
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    let w = worker(&db, Arc::new(DownLlm)).await;
    for attempt in 1..=2 {
        match w.run_once().await.unwrap() {
            JobOutcome::Retried { job, .. } => assert_eq!(job, s),
            other => panic!("attempt {attempt}: expected a retry, got {other:?}"),
        }
        let (state, _, attempts, rows) = job(a, s).await;
        assert_eq!((state.as_str(), attempts, rows), ("queued", attempt, 1));
        assert_eq!(told(a, s).await, ("pending".into(), None, vec![]));
    }
    assert!(matches!(
        w.run_once().await.unwrap(),
        JobOutcome::Failed { .. }
    ));
    let (row, reason, announced) = told(a, s).await;
    assert_eq!(
        (row.as_str(), announced.len()),
        ("failed", 1),
        "{announced:?}"
    );
    assert_eq!(announced[0], "synthesis.failed");
    assert_eq!(reason.as_deref(), Some(REASON_PROVIDER));
    let (state, err, attempts, rows) = job(a, s).await;
    assert_eq!((state.as_str(), attempts, rows), ("failed", 3, 1));
    let of_the_job = format!("job processing failed: {REASON_PROVIDER}");
    assert_eq!(err, Some(of_the_job));
    let events = failures(a, s).await;
    assert_eq!(events[0].1["failure_reason"], REASON_PROVIDER);
    assert_eq!(w.run_once().await.unwrap(), JobOutcome::Idle);
}

/// A usage limit costs no job an attempt and is met by ONE job, not by each in
/// turn: the job that found it is queued again for after the pause, its
/// synthesis is `pending` with no failure recorded or published, and the
/// second due job is not claimed while the pause lasts. Kills: a limit handled
/// as an ordinary failure, a defer that keeps the attempt, a worker that goes
/// on to the next job, and a row left `failed` or `running`.
#[tokio::test]
async fn a_usage_limit_keeps_the_jobs_queued_and_pauses_the_worker() {
    use episcience_core::synthesis::errors::REASON_LIMITED;
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let first = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    let second = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    let llm = Arc::new(UnavailableLlm {
        limit: true,
        calls: Mutex::new(0),
        serves: Mutex::new(0),
        inner: valid_llm(&db, first),
    });
    let w = worker(&db, llm.clone()).await;
    match w.run_once().await.unwrap() {
        JobOutcome::Deferred { job, reason } => {
            assert_eq!(job, first);
            assert_eq!(reason, REASON_LIMITED);
        }
        other => panic!("a usage limit must put the job back, got {other:?}"),
    }
    let (state, err, attempts, rows) = job(a, first).await;
    assert_eq!((state.as_str(), attempts, rows), ("queued", 0, 1));
    assert_eq!(err.as_deref(), Some(REASON_LIMITED));
    let wait: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM scheduled_at - now())::float8 FROM synthesis_jobs WHERE id = $1",
    )
    .bind(first)
    .fetch_one(a)
    .await
    .unwrap();
    assert!((30.0..=60.0).contains(&wait), "due after the pause: {wait}");
    let (row, reason): (String, Option<String>) =
        sqlx::query_as("SELECT status, failure_reason FROM syntheses WHERE id = $1")
            .bind(first)
            .fetch_one(a)
            .await
            .unwrap();
    assert_eq!((row.as_str(), reason), ("pending", None));
    assert!(events(a, first).await.is_empty(), "no failure is announced");

    assert_eq!(w.run_once().await.unwrap(), JobOutcome::Paused);
    let (state, _, attempts, _) = job(a, second).await;
    assert_eq!((state.as_str(), attempts), ("queued", 0), "never claimed");
    assert_eq!(*llm.calls.lock().unwrap(), 1, "one call met the limit");
}

/// An outage longer than `max_attempts` tries does not fail the job, and the
/// job completes once the model answers. The calls the provider turned away
/// are not charged to its budget. Kills: a defer that spends attempts or
/// calls, and a row that cannot be restarted after one.
#[tokio::test]
async fn a_job_outlasts_an_outage_and_then_completes() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    let llm = Arc::new(UnavailableLlm {
        limit: false,
        calls: Mutex::new(0),
        serves: Mutex::new(0),
        inner: valid_llm(&db, s),
    });
    let mut w = worker(&db, llm.clone()).await;
    w.model_pause_first = Duration::ZERO;
    let due_now = || async {
        sqlx::query("UPDATE synthesis_jobs SET scheduled_at = now() WHERE id = $1")
            .bind(s)
            .execute(a)
            .await
            .unwrap();
    };
    for _ in 0..5 {
        assert!(matches!(
            w.run_once().await.unwrap(),
            JobOutcome::Deferred { .. }
        ));
        assert_eq!(job(a, s).await.2, 0, "no attempt used");
        assert_eq!(calls_recorded(a, s).await, 0, "no call charged");
        due_now().await;
    }
    *llm.serves.lock().unwrap() = 100;
    assert_eq!(w.run_once().await.unwrap(), JobOutcome::Completed(s));
    assert_eq!(status(a, s).await.0, "complete");
}

/// An outage in the middle of an attempt charges the budget the calls the
/// model served, not the one it turned away. Kills: charging neither (each
/// deferral would then pay for the same calls again without limit) or both.
#[tokio::test]
async fn an_attempt_cut_short_by_an_outage_is_charged_the_calls_it_was_served() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    let llm = Arc::new(UnavailableLlm {
        limit: false,
        calls: Mutex::new(0),
        serves: Mutex::new(1),
        inner: valid_llm(&db, s),
    });
    let w = worker(&db, llm.clone()).await;
    assert!(matches!(
        w.run_once().await.unwrap(),
        JobOutcome::Deferred { .. }
    ));
    assert_eq!(*llm.calls.lock().unwrap(), 1);
    assert_eq!(calls_recorded(a, s).await, 1);
}

/// A refused prompt ends the job at once: `failed` after ONE attempt and ONE
/// model call, never back on the queue, with the fact of the refusal, not the
/// provider's message, as the job's `last_error` and the synthesis row's
/// `failure_reason`. A re-run would
/// re-send the same prompt, pay for it again and be refused again. (Contrast
/// `a_transient_failure_is_retried_until_the_attempts_run_out`: a transport
/// failure is still retried.) Kills: a refusal mapped to a retryable job
/// error, and a worker that retries every handler failure but a bad payload.
#[tokio::test]
async fn a_refused_prompt_fails_the_job_without_a_retry() {
    use episcience_core::synthesis::errors::REASON_REFUSED;
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    let llm = Arc::new(RefusingLlm::default());
    let w = worker(&db, llm.clone()).await;
    match w.run_once().await.unwrap() {
        JobOutcome::Failed { job, reason } => {
            assert_eq!(job, s);
            assert!(reason.ends_with(REASON_REFUSED), "{reason}");
        }
        other => panic!("a refusal must fail the job, not retry it: got {other:?}"),
    }
    let (state, err, attempts, rows) = job(a, s).await;
    assert_eq!((state.as_str(), attempts, rows), ("failed", 1, 1));
    let err = err.unwrap_or_default();
    assert!(err.ends_with(REASON_REFUSED), "{err}");
    assert_eq!(*llm.calls.lock().unwrap(), 1, "one model call, paid once");
    let (row_status, failure_reason): (String, Option<String>) =
        sqlx::query_as("SELECT status, failure_reason FROM syntheses WHERE id = $1")
            .bind(s)
            .fetch_one(a)
            .await
            .expect("synthesis row");
    assert_eq!(row_status, "failed");
    assert_eq!(failure_reason.as_deref(), Some(REASON_REFUSED));
    assert_eq!(w.run_once().await.unwrap(), JobOutcome::Idle);
    assert_eq!(*llm.calls.lock().unwrap(), 1, "never called again");
}

/// The reason of a synthesis whose job's last attempt left no result.
const NO_RESULT: &str = "the job's last attempt did not record a result in time";

/// What a caller is told about synthesis `id`: its status, its failure reason
/// and its published events.
async fn told(a: &PgPool, id: Uuid) -> (String, Option<String>, Vec<String>) {
    let (status, reason) =
        sqlx::query_as("SELECT status, failure_reason FROM syntheses WHERE id = $1")
            .bind(id)
            .fetch_one(a)
            .await
            .expect("synthesis row");
    (status, reason, events(a, id).await)
}

/// Fails its first call (a transport error), then hands over to `inner`; it
/// counts every call.
struct FirstCallFailsLlm {
    calls: Mutex<u32>,
    inner: Arc<dyn LlmProvider>,
}

#[async_trait]
impl LlmProvider for FirstCallFailsLlm {
    fn name(&self) -> &str {
        "first-call-fails"
    }
    fn is_active(&self) -> bool {
        true
    }
    fn model_name(&self) -> &str {
        "first-call-fails"
    }
    async fn complete_json(&self, prompt: &str) -> Result<serde_json::Value, LlmError> {
        let n = {
            let mut calls = self.calls.lock().unwrap();
            *calls += 1;
            *calls
        };
        if n == 1 {
            return Err(LlmError::RequestFailed {
                message: "test: a dropped connection".into(),
            });
        }
        self.inner.complete_json(prompt).await
    }
}

/// A job that fails once and then succeeds never told anyone it failed: no
/// `synthesis.failed`, no reason left on the row (one an earlier release
/// recorded is cleared), one `synthesis.complete`. Kills: publishing or
/// marking a failure on an attempt that is retried, and a restart that keeps
/// the old reason.
#[tokio::test]
async fn a_job_that_fails_once_then_succeeds_announces_no_failure() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    let w = worker(
        &db,
        Arc::new(FirstCallFailsLlm {
            calls: Mutex::new(0),
            inner: valid_llm(&db, s),
        }),
    )
    .await;
    assert!(matches!(
        w.run_once().await.unwrap(),
        JobOutcome::Retried { .. }
    ));
    assert_eq!(told(a, s).await, ("pending".into(), None, vec![]));
    sqlx::query("UPDATE syntheses SET status = 'failed', failure_reason = 'old' WHERE id = $1")
        .bind(s)
        .execute(a)
        .await
        .unwrap();
    assert_eq!(w.run_once().await.unwrap(), JobOutcome::Completed(s));
    let (row, reason, announced) = told(a, s).await;
    assert_eq!((row.as_str(), reason), ("complete", None));
    assert!(
        !announced.iter().any(|e| e == "synthesis.failed"),
        "{announced:?}"
    );
    assert_eq!(
        announced
            .iter()
            .filter(|e| *e == "synthesis.complete")
            .count(),
        1,
        "{announced:?}"
    );
}

/// The model calls recorded on synthesis `id`.
async fn calls_recorded(a: &PgPool, id: Uuid) -> i32 {
    sqlx::query_scalar("SELECT llm_call_count FROM syntheses WHERE id = $1")
        .bind(id)
        .fetch_one(a)
        .await
        .expect("synthesis row")
}

/// Answers one call per letter of `script`: `S` a valid answer, `I` one the
/// stage refuses and asks for again, `D` a dropped connection, `O` an outage
/// (turned away, so not counted in `paid`). After the last letter: `S`.
struct ScriptedLlm {
    script: Mutex<std::collections::VecDeque<char>>,
    paid: Mutex<u32>,
    inner: RejectLlm,
}

#[async_trait]
impl LlmProvider for ScriptedLlm {
    fn name(&self) -> &str {
        "scripted"
    }
    fn is_active(&self) -> bool {
        true
    }
    fn model_name(&self) -> &str {
        "scripted"
    }
    async fn complete_json(&self, prompt: &str) -> Result<serde_json::Value, LlmError> {
        let step = self.script.lock().unwrap().pop_front().unwrap_or('S');
        if step == 'O' {
            report_not_served();
            return Err(LlmError::NotAvailable("test: overloaded".into()));
        }
        *self.paid.lock().unwrap() += 1;
        match step {
            'S' => self.inner.complete_json(prompt).await,
            'I' => Ok(serde_json::json!({})),
            'D' => Err(LlmError::RequestFailed {
                message: "test: a dropped connection".into(),
            }),
            other => panic!("unknown step {other}"),
        }
    }
}

/// The call limits, at the default of 20 per attempt and 40 over all, on a
/// synthesis of 12 clusters (12 narrations and the compose: 13 calls). An
/// attempt cut short is made up for by later ones while the calls left cover
/// 13; when they do not, the next attempt stops without a call. Reaching
/// either limit is final. Kills: one limit over all attempts, no ceiling, no
/// limit per attempt, a limit failure that is retried, an attempt started that
/// cannot finish, and each of these off by one.
#[tokio::test]
async fn a_cut_off_attempt_is_retried_until_the_call_ceiling() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    for n in 0..12 {
        support::claim(
            a,
            h1.agent,
            &format!("origami fold number {n}"),
            0.8,
            epigraph_core::TenancyDecl::public(h1.personal_group),
        )
        .await;
    }
    let cut_12 = format!("{}O", "S".repeat(12));
    let cut_13 = format!("IS{}O", "S".repeat(11));
    let cut_14 = format!("ISIS{}O", "S".repeat(10));
    let drop_13 = format!("{}D", "S".repeat(12));
    let twice_each = "IS".repeat(20);
    // (what the model answers, the calls each attempt leaves on the row,
    // whether the synthesis completes)
    let cases: [(String, &[u32], bool); 9] = [
        (cut_12.clone(), &[12, 25], true),
        (cut_12.repeat(2), &[12, 24, 37], true),
        (cut_12.repeat(3), &[12, 24, 36, 36], false),
        (format!("{cut_13}{cut_14}"), &[13, 27, 40], true),
        (cut_14.repeat(2), &[14, 28, 28], false),
        (drop_13, &[13, 26], true),
        (twice_each.clone(), &[20], false),
        (format!("{cut_12}{twice_each}"), &[12, 32], false),
        (
            format!("{}{twice_each}", cut_12.repeat(2)),
            &[12, 24, 40],
            false,
        ),
    ];
    for (script, after_each, completes) in cases {
        let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
        let llm = Arc::new(ScriptedLlm {
            script: Mutex::new(script.chars().collect()),
            paid: Mutex::new(0),
            inner: RejectLlm {
                accepts: true,
                ..RejectLlm::default()
            },
        });
        let mut w = worker(&db, llm.clone()).await;
        w.model_pause_first = Duration::ZERO;
        assert_eq!(w.handler.cost_budget, 20);
        for (n, calls) in after_each.iter().enumerate() {
            let case = format!("{script}, attempt {}", n + 1);
            let outcome = w.run_once().await.unwrap();
            assert_eq!(*llm.paid.lock().unwrap(), *calls, "{case}: {outcome:?}");
            assert_eq!(
                u32::try_from(calls_recorded(a, s).await).unwrap(),
                *calls,
                "{case}"
            );
            let last = n + 1 == after_each.len();
            match outcome {
                JobOutcome::Completed(id) if last && completes => assert_eq!(id, s),
                JobOutcome::Failed { reason, .. } if last && !completes => {
                    assert!(reason.contains("LLM call budget exceeded"), "{reason}");
                }
                JobOutcome::Deferred { .. } | JobOutcome::Retried { .. } if !last => {
                    sqlx::query("UPDATE synthesis_jobs SET scheduled_at = now() WHERE id = $1")
                        .bind(s)
                        .execute(a)
                        .await
                        .unwrap();
                }
                other => panic!("{case}: got {other:?}"),
            }
        }
        let (row, _, announced) = told(a, s).await;
        let end = if completes { "complete" } else { "failed" };
        assert_eq!(row, end, "{script}");
        let failures = announced.iter().filter(|e| *e == "synthesis.failed");
        assert_eq!(failures.count(), usize::from(!completes), "{script}");
        assert_eq!(w.run_once().await.unwrap(), JobOutcome::Idle, "{script}");
    }
}

/// A `claude -p` run that was served and then met an outage counts, although
/// its job waits the outage out like any other: the ceiling stops such a job
/// after 40 runs. One that was served nothing does not count. The stand-in
/// binary prints the figures the real one reports in each case. Kills: a call
/// taken back for its error alone, and one never taken back.
#[tokio::test]
async fn a_served_call_that_ends_in_an_outage_counts_toward_the_ceiling() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let served = serde_json::json!({
        "total_cost_usd": 0.0088,
        "usage": {"input_tokens": 900, "output_tokens": 700},
        "modelUsage": {"claude-sonnet-5-6": {"outputTokens": 700}},
    });
    let refused = serde_json::json!({
        "total_cost_usd": 0,
        "usage": {"input_tokens": 0, "output_tokens": 0},
        "modelUsage": {},
    });
    for (figures, counts) in [(served, true), (refused, false)] {
        let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().display().to_string();
        let mut envelope = serde_json::json!({
            "type": "result", "subtype": "success", "is_error": true,
            "api_error_status": 529, "terminal_reason": "api_error",
            "result": "API Error: 529 stand-in",
        });
        envelope
            .as_object_mut()
            .unwrap()
            .extend(figures.as_object().unwrap().clone());
        std::fs::write(dir.path().join("envelope"), envelope.to_string()).unwrap();
        // Copied into place by a child process, so that no test forking
        // meanwhile holds the script open for writing.
        std::fs::write(
            dir.path().join("src"),
            format!("#!/bin/sh\necho run >> '{d}/runs'\ncat '{d}/envelope'\nexit 1\n"),
        )
        .unwrap();
        let installed = std::process::Command::new("install")
            .args(["-m", "0700", &format!("{d}/src"), &format!("{d}/claude")])
            .status()
            .unwrap();
        assert!(installed.success());
        let llm = ClaudeCliProvider::from_lookup(|name| {
            (name == "EPISCIENCE_CLAUDE_BIN").then(|| format!("{d}/claude"))
        });
        let mut w = worker(&db, Arc::new(llm)).await;
        w.model_pause_first = Duration::ZERO;
        let mut end = None;
        for _ in 0..45 {
            match w.run_once().await.unwrap() {
                JobOutcome::Deferred { .. } => {
                    sqlx::query("UPDATE synthesis_jobs SET scheduled_at = now() WHERE id = $1")
                        .bind(s)
                        .execute(a)
                        .await
                        .unwrap();
                }
                other => {
                    end = Some(other);
                    break;
                }
            }
        }
        let runs = std::fs::read_to_string(dir.path().join("runs")).unwrap();
        let runs = i32::try_from(runs.lines().count()).unwrap();
        let recorded = calls_recorded(a, s).await;
        if counts {
            assert_eq!(recorded, runs, "every served run is on the row");
            assert!((30..=40).contains(&runs), "stopped by the ceiling: {runs}");
            match end {
                Some(JobOutcome::Failed { reason, .. }) => {
                    assert!(reason.contains("LLM call budget exceeded"), "{reason}");
                }
                other => panic!("expected a final failure, got {other:?}"),
            }
        } else {
            assert_eq!((runs, recorded), (45, 0), "{end:?}");
            assert_eq!(job(a, s).await.0, "queued", "still waiting");
        }
    }
}

/// Put synthesis `id`'s running job back on the queue, as an operator does
/// when its worker is gone.
async fn requeue(a: &PgPool, id: Uuid) {
    sqlx::query("UPDATE synthesis_jobs SET state = 'retry' WHERE id = $1")
        .bind(id)
        .execute(a)
        .await
        .expect("requeue");
}

/// A run cut off in the middle (its process killed, say) leaves its calls on
/// the row, the one in flight included, and the next attempt adds to them.
/// Kills: a count written only when an attempt ends.
#[tokio::test]
async fn a_run_cut_off_in_the_middle_leaves_its_calls_on_the_row() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    let (llm, entered, _open) = gate(valid_llm(&db, s));
    let w = worker(&db, llm).await;
    let run = tokio::spawn(async move { w.run_once().await });
    tokio::time::timeout(WAIT, entered).await.unwrap().unwrap();
    run.abort();
    assert!(run.await.unwrap_err().is_cancelled());
    assert_eq!(calls_recorded(a, s).await, 1);

    let other = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    let w = worker(&db, valid_llm(&db, other)).await;
    assert_eq!(w.run_once().await.unwrap(), JobOutcome::Completed(other));
    let one_run = calls_recorded(a, other).await;
    requeue(a, s).await;
    let w = worker(&db, valid_llm(&db, s)).await;
    assert_eq!(w.run_once().await.unwrap(), JobOutcome::Completed(s));
    assert_eq!(calls_recorded(a, s).await, 1 + one_run);
}

/// Two workers on one synthesis each add their calls: neither writes over the
/// other's, and the ceiling stops the one that would pass it before its call.
/// Kills: a count written as an absolute value, and a ceiling checked only
/// against the count an attempt started from.
#[tokio::test]
async fn two_workers_on_one_synthesis_share_its_call_count() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    let (llm, entered, open) = gate(valid_llm(&db, s));
    let mut slow = worker(&db, llm).await;
    // One attempt needs 3 calls (two narrations and the compose), so the
    // ceiling is 6.
    slow.handler.cost_budget = 3;
    let run = tokio::spawn(async move { slow.run_once().await });
    tokio::time::timeout(WAIT, entered).await.unwrap().unwrap();
    requeue(a, s).await;
    let mut quick = worker(
        &db,
        Arc::new(ScriptedLlm {
            script: Mutex::new("SSD".chars().collect()),
            paid: Mutex::new(0),
            inner: RejectLlm {
                accepts: true,
                ..RejectLlm::default()
            },
        }),
    )
    .await;
    quick.handler.cost_budget = 3;
    assert!(matches!(
        quick.run_once().await.unwrap(),
        JobOutcome::Retried { .. }
    ));
    assert_eq!(calls_recorded(a, s).await, 4, "1 of `slow`, 3 of `quick`");
    // Others spend the rest while `slow` waits for its first answer.
    sqlx::query("UPDATE syntheses SET llm_call_count = 6 WHERE id = $1")
        .bind(s)
        .execute(a)
        .await
        .unwrap();
    open.send(()).unwrap();
    // `slow` lost its claim when the job was queued again, so its failure is
    // not the synthesis': the next attempt meets the ceiling and records it.
    assert_eq!(run.await.unwrap().unwrap(), JobOutcome::Lost(s));
    assert_eq!(calls_recorded(a, s).await, 6, "the ceiling holds");
    let (row, _, announced) = told(a, s).await;
    assert_eq!((row.as_str(), announced), ("pending", vec![]));
    assert!(matches!(
        quick.run_once().await.unwrap(),
        JobOutcome::Failed { .. }
    ));
    assert_eq!(calls_recorded(a, s).await, 6);
    let (row, reason, announced) = told(a, s).await;
    assert_eq!(row, "failed");
    assert_eq!(announced, vec!["synthesis.failed"]);
    assert!(reason
        .unwrap()
        .contains("LLM call budget exceeded: limit 6"));
}

/// Set one field of synthesis `id`'s queued payload.
async fn set_payload(a: &PgPool, id: Uuid, field: &str, value: serde_json::Value) {
    let n = sqlx::query(
        "UPDATE synthesis_jobs SET payload = jsonb_set(payload, ARRAY[$2::text], $3) WHERE id = $1",
    )
    .bind(id)
    .bind(field)
    .bind(value)
    .execute(a)
    .await
    .expect("set the payload field")
    .rows_affected();
    assert_eq!(n, 1);
}

/// A workflow row owned `(owner, visibility)`.
async fn workflow(a: &PgPool, owner: Uuid, visibility: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO workflows (id, canonical_name, goal, visibility, owner_group_id)
         VALUES ($1, $2, 'a goal', $4, $3)",
    )
    .bind(id)
    .bind(format!("wf-{id}"))
    .bind(owner)
    .bind(visibility)
    .execute(a)
    .await
    .expect("seed a workflow");
    id
}

/// A queued job that can never run to the end costs NO model call and is not
/// retried: a query over the limit (whatever the row's visibility), and a
/// public synthesis whose workflow does not exist, or is a group's that its
/// principal can read but not write (its edge to either would be refused only
/// at publishing, after every call). What the public row and its event say does
/// not depend on whether the workflow is missing, unreadable or not writable.
/// Kills: the submission's messages published, any check missing from the worker,
/// a workflow check that tests read access only, one placed after stage 4, and
/// one that is retried.
#[tokio::test]
async fn a_job_that_can_never_run_fails_before_any_model_call() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let oversize = "q".repeat(episcience_core::synthesis::MAX_STORED_QUERY_BYTES + 1);
    let admin = support::principal(a, "t-admin").await;
    let team = support::team_group(a, &admin, &[(h1.agent, "reader")]).await;
    let read_only = workflow(a, team, "group").await;
    let unreadable = workflow(a, admin.personal_group, "group").await;
    let mut refusals = Vec::new();
    for (visibility, field, value, says) in [
        (
            Visibility::Group,
            "query",
            serde_json::json!(oversize),
            "the limit is",
        ),
        (
            Visibility::Public,
            "workflow_run_id",
            serde_json::json!(Uuid::now_v7()),
            "a public synthesis cannot be linked to workflow_run_id",
        ),
        (
            Visibility::Public,
            "workflow_run_id",
            serde_json::json!(unreadable),
            "a public synthesis cannot be linked to workflow_run_id",
        ),
        (
            Visibility::Public,
            "workflow_run_id",
            serde_json::json!(read_only),
            "a public synthesis cannot be linked to workflow_run_id",
        ),
    ] {
        let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, visibility).await;
        set_payload(a, s, field, value.clone()).await;
        let llm = Arc::new(RefusingLlm::default());
        let w = worker(&db, llm.clone()).await;
        match w.run_once().await.unwrap() {
            JobOutcome::Failed { job, reason } => {
                assert_eq!(job, s);
                assert!(reason.contains(says), "{reason}");
            }
            other => panic!("{field}: expected a final failure, got {other:?}"),
        }
        assert_eq!(*llm.calls.lock().unwrap(), 0, "{field}: no model call");
        assert_eq!(job(a, s).await.2, 1, "{field}: one attempt");
        assert_eq!(status(a, s).await.0, "failed");
        if field == "workflow_run_id" {
            let (_, reason, _) = told(a, s).await;
            let event: String = sqlx::query_scalar(
                "SELECT payload->>'failure_reason' FROM events
                 WHERE event_type = 'synthesis.failed' AND payload->>'synthesis_id' = $1",
            )
            .bind(s.to_string())
            .fetch_one(a)
            .await
            .unwrap();
            let id = value.as_str().unwrap();
            refusals.push([reason.unwrap(), event].map(|said| said.replace(id, "ID")));
        }
    }
    assert_eq!(refusals.len(), 3);
    assert!(
        refusals
            .iter()
            .flatten()
            .all(|said| *said == refusals[0][0]),
        "the row and the event say the same whatever the workflow is: {refusals:#?}"
    );
}

/// The reasons a last attempt that fails at publishing records on the
/// synthesis, on its job and in `synthesis.failed`, when the database refuses
/// the kernel edge or the completion to the principal (write access that
/// changed while the job ran; SQLSTATE 42501) or fails at the completion, or
/// when the login itself may not insert edges (a missing grant: the same
/// SQLSTATE, and not about the principal). An edge that was not written has the
/// same reason on its outbox row. The refusals are made real on this
/// clone only. Kills: the database's own words in any of the four, a refusal
/// recorded like any other failure (the SQLSTATE lost on either path), and a
/// failure or a missing grant recorded as a refusal.
#[tokio::test]
async fn a_publish_the_database_stops_records_a_fixed_reason() {
    use episcience_core::synthesis::errors::{REASON_DATABASE, REASON_EDGES, REASON_WRITE_REFUSED};
    const COMPLETION: &str = "CREATE FUNCTION public.fixture_stop() RETURNS trigger
        LANGUAGE plpgsql AS $$ BEGIN
            RAISE EXCEPTION 'PLANTED text' USING ERRCODE = '<code>';
        END $$;
        CREATE TRIGGER fixture_stop BEFORE UPDATE ON public.syntheses FOR EACH ROW
            WHEN (NEW.status = 'complete') EXECUTE FUNCTION public.fixture_stop();";
    for (stop, reason) in [
        (
            "CREATE POLICY \"PLANTED\" ON public.edges AS RESTRICTIVE FOR INSERT
                WITH CHECK (source_type <> 'synthesis')"
                .to_string(),
            REASON_WRITE_REFUSED,
        ),
        (COMPLETION.replace("<code>", "42501"), REASON_WRITE_REFUSED),
        (COMPLETION.replace("<code>", "XX000"), REASON_DATABASE),
        (
            "REVOKE INSERT ON public.edges FROM epigraph_app".to_string(),
            REASON_EDGES,
        ),
    ] {
        let db = TestDb::fresh().await;
        let a = &db.admin;
        let h1 = support::principal(a, "h1").await;
        let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
        sqlx::query("UPDATE synthesis_jobs SET max_attempts = 1 WHERE id = $1")
            .bind(s)
            .execute(a)
            .await
            .unwrap();
        sqlx::raw_sql(&stop).execute(a).await.expect("plant");
        let w = worker(&db, valid_llm(&db, s)).await;
        let of_the_job = format!("job processing failed: {reason}");
        assert_eq!(
            w.run_once().await.unwrap(),
            JobOutcome::Failed {
                job: s,
                reason: of_the_job.clone()
            },
            "{stop}"
        );
        assert_eq!(job(a, s).await.1, Some(of_the_job), "{stop}");
        let (row, event): (String, String) = sqlx::query_as(
            "SELECT s.failure_reason, e.payload->>'failure_reason'
               FROM syntheses s JOIN events e
                 ON e.event_type = 'synthesis.failed'
                AND e.payload->>'synthesis_id' = s.id::text
              WHERE s.id = $1",
        )
        .bind(s)
        .fetch_one(a)
        .await
        .expect("one failed row and one event");
        assert_eq!([row, event], [reason, reason], "{stop}");
        let edges: Vec<String> = sqlx::query_scalar(
            "SELECT last_error FROM synthesis_provo_edges
              WHERE synthesis_id = $1 AND last_error IS NOT NULL",
        )
        .bind(s)
        .fetch_all(a)
        .await
        .unwrap();
        let of_the_edge = if stop.contains("public.edges") {
            vec![reason]
        } else {
            vec![]
        };
        assert_eq!(edges, of_the_edge, "{stop}");
    }
}

/// The kernel function that resolves a principal, and the columns it returns.
const READABLE_TEAMS: (&str, &str) = ("epigraph_readable_teams", "group_id uuid, via text");

/// Make the next call of a kernel function of one agent id, and only that one,
/// fail with SQLSTATE `code` on this clone.
async fn next_call_fails(a: &PgPool, (function, columns): (&str, &str), code: &str) {
    // A sequence keeps its count when the failing statement rolls back.
    sqlx::raw_sql(&format!(
        "ALTER FUNCTION public.{function}(uuid) RENAME TO fixture_inner;
        CREATE SEQUENCE public.fixture_calls;
        CREATE FUNCTION public.{function}(p_agent uuid) RETURNS TABLE ({columns})
            LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN
                IF nextval('public.fixture_calls') = 1 THEN
                    RAISE EXCEPTION 'PLANTED text' USING ERRCODE = '{code}';
                END IF;
                RETURN QUERY SELECT * FROM public.fixture_inner(p_agent);
            END $$;
        GRANT EXECUTE ON FUNCTION public.{function}(uuid) TO PUBLIC;"
    ))
    .execute(a)
    .await
    .expect("plant");
}

/// [`TestEmbedder`], but its first `generate_query` (the step just before the
/// job resolves the principal its stages read as) makes the next resolution on
/// this clone, and only that one, fail with SQLSTATE `code`.
#[derive(Debug)]
struct NextResolveFails {
    admin: PgPool,
    code: &'static str,
    armed: Mutex<bool>,
}

#[async_trait]
impl EmbeddingService for NextResolveFails {
    async fn generate(&self, text: &str) -> Result<Vec<f32>, EmbeddingError> {
        TestEmbedder.generate(text).await
    }
    async fn batch_generate(&self, t: &[&str]) -> Result<Vec<Vec<f32>>, EmbeddingError> {
        TestEmbedder.batch_generate(t).await
    }
    fn dimension(&self) -> usize {
        TestEmbedder.dimension()
    }
    fn token_usage(&self) -> TokenUsage {
        TestEmbedder.token_usage()
    }
    fn reset_token_usage(&self) {}
    async fn health_check(&self) -> Result<(), EmbeddingError> {
        TestEmbedder.health_check().await
    }
    async fn generate_query(&self, text: &str) -> Result<Vec<f32>, EmbeddingError> {
        let first = !std::mem::replace(&mut *self.armed.lock().unwrap(), true);
        if first {
            next_call_fails(&self.admin, READABLE_TEAMS, self.code).await;
        }
        TestEmbedder.generate_query(text).await
    }
}

/// The principal a job's stages read as cannot be resolved, once, after the
/// job has started. A transient failure, or one of a schema that is being
/// changed (42703), is a database failure like any other:
/// the job is retried and then completes, or, on its last attempt, the job,
/// the synthesis and `synthesis.failed` get the fixed reason. Any other
/// failure is an authority refusal: ended at once, attempts left or not.
/// Neither seeds nor stores a snapshot. Kills: the database's own words in a
/// stored reason, one class for the two failures, and a run that goes on
/// without the principal's authority.
#[tokio::test]
async fn a_failure_to_resolve_the_owner_mid_job_keeps_its_class_and_a_fixed_reason() {
    use episcience_core::synthesis::errors::REASON_DATABASE;
    for (code, attempts) in [
        ("40001", 3),
        ("40001", 1),
        ("42703", 3),
        ("42703", 1),
        ("XX000", 3),
    ] {
        let what = format!("{code}, {attempts} attempts");
        let db = TestDb::fresh().await;
        let a = &db.admin;
        let h1 = support::principal(a, "h1").await;
        let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
        sqlx::query("UPDATE synthesis_jobs SET max_attempts = $2 WHERE id = $1")
            .bind(s)
            .bind(attempts)
            .execute(a)
            .await
            .unwrap();
        let mut w = worker(&db, valid_llm(&db, s)).await;
        w.handler.embedder = Arc::new(NextResolveFails {
            admin: a.clone(),
            code,
            armed: Mutex::new(false),
        });
        let outcome = w.run_once().await.unwrap();
        let (_, last_error, used, _) = job(a, s).await;
        let snapshot: String =
            sqlx::query_scalar("SELECT subgraph_snapshot::text FROM syntheses WHERE id = $1")
                .bind(s)
                .fetch_one(a)
                .await
                .unwrap();
        assert_eq!(snapshot, "{}", "{what}: no snapshot");
        assert_eq!(derived(a, s).await, (0, 0, 0, 0), "{what}");
        assert_eq!(used, 1, "{what}");

        let of_the_job = format!("job processing failed: {REASON_DATABASE}");
        let refused = "authority: the acting principal cannot be resolved".to_string();
        let (reason, ends) = match (code, attempts) {
            ("XX000", _) => (refused, true),
            (_, 3) => (of_the_job, false),
            _ => (of_the_job, true),
        };
        assert_eq!(last_error.as_deref(), Some(reason.as_str()), "{what}");
        if !ends {
            assert_eq!(outcome, JobOutcome::Retried { job: s, reason }, "{what}");
            assert_eq!(told(a, s).await, ("pending".into(), None, vec![]), "{what}");
            assert_eq!(w.run_once().await.unwrap(), JobOutcome::Completed(s));
            continue;
        }
        assert_eq!(outcome, JobOutcome::Failed { job: s, reason }, "{what}");
        let (row, stored, announced) = told(a, s).await;
        assert_eq!(row, "failed", "{what}");
        assert_eq!(announced, ["synthesis.failed"], "{what}");
        let stored = stored.expect("a reason");
        assert!(!stored.contains("PLANTED"), "{what}: {stored}");
        if code != "XX000" {
            assert_eq!(stored, REASON_DATABASE, "{what}");
        }
        let events = failures(a, s).await;
        assert_eq!(events.len(), 1, "{what}");
        assert_eq!(events[0].1["failure_reason"], stored.as_str(), "{what}");
    }
}

/// Either of the two checks before a job starts fails in the database: the
/// principal's resolution, then the operator read. A transient failure, or one of
/// a schema that is being changed (42703), puts the job back, with nothing said
/// about the synthesis, and the next claim completes it; any other ends the job,
/// and the synthesis and `synthesis.failed` with the queue's fixed reason. The job's reason names the check that failed and nothing
/// else. Kills, for each check: the database's own words in its reason, and one
/// class for the two failures.
#[tokio::test]
async fn a_failed_authority_check_records_which_check_failed() {
    const OPERATOR: (&str, &str) = (
        "epigraph_operator_of_author",
        "operator_id uuid, operator_group_id uuid, retired boolean",
    );
    for (function, check) in [
        (READABLE_TEAMS, "the principal could not be resolved"),
        (OPERATOR, "the operator check could not run"),
    ] {
        for (code, class) in [
            ("40001", "transient"),
            ("42703", "transient"),
            ("XX000", "authority"),
        ] {
            let db = TestDb::fresh().await;
            let a = &db.admin;
            let h1 = support::principal(a, "h1").await;
            let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
            sqlx::query("UPDATE synthesis_jobs SET max_attempts = 3 WHERE id = $1")
                .bind(s)
                .execute(a)
                .await
                .unwrap();
            let w = worker(&db, valid_llm(&db, s)).await;
            next_call_fails(a, function, code).await;

            let reason = format!("{class}: {check}");
            let outcome = w.run_once().await.expect("the queue calls work");
            assert_eq!(job(a, s).await.1.as_ref(), Some(&reason), "{code}");
            if class == "transient" {
                assert_eq!(outcome, JobOutcome::Retried { job: s, reason });
                assert_eq!(told(a, s).await, ("pending".into(), None, vec![]));
                assert_eq!(w.run_once().await.unwrap(), JobOutcome::Completed(s));
                continue;
            }
            assert_eq!(outcome, JobOutcome::Failed { job: s, reason });
            let ended = "the job ended before the synthesis was finished";
            let (row, stored, announced) = told(a, s).await;
            assert_eq!((row.as_str(), stored.as_deref()), ("failed", Some(ended)));
            assert_eq!(announced, ["synthesis.failed"]);
            let events = failures(a, s).await;
            assert_eq!(events[0].1["failure_reason"], ended);
        }
    }
}

/// A check that could not run on the job's last attempt ends the job, and what is
/// stored and announced then names the check without calling the failure
/// `transient`: no attempt follows. Kills: the word of a retried job in a final
/// reason.
#[tokio::test]
async fn a_final_reason_is_not_called_transient() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    sqlx::query("UPDATE synthesis_jobs SET max_attempts = 1 WHERE id = $1")
        .bind(s)
        .execute(a)
        .await
        .unwrap();
    let w = worker(&db, valid_llm(&db, s)).await;
    next_call_fails(a, READABLE_TEAMS, "42703").await;

    let reason = "the principal could not be resolved";
    let ended = JobOutcome::Failed {
        job: s,
        reason: reason.into(),
    };
    assert_eq!(w.run_once().await.expect("the queue calls work"), ended);
    assert_eq!(job(a, s).await.1.as_deref(), Some(reason));
    let failed = (
        "failed".into(),
        Some(reason.into()),
        vec!["synthesis.failed".into()],
    );
    assert_eq!(told(a, s).await, failed);
    assert_eq!(failures(a, s).await[0].1["failure_reason"], reason);
}

/// The workflow check refuses only what publishing would: a public synthesis
/// naming a public workflow, or one of a group its principal writes to,
/// publishes its edge to it, and a group synthesis (whose edges are deferred)
/// completes whatever it names. Kills: a check that ignores the visibility, or
/// that refuses every workflow id or every group's.
#[tokio::test]
async fn a_synthesis_whose_workflow_does_not_block_it_completes() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let admin = support::principal(a, "t-admin").await;
    let team = support::team_group(a, &admin, &[(h1.agent, "writer")]).await;
    let other = support::principal(a, "other").await;
    for (visibility, named, edges) in [
        (
            Visibility::Public,
            workflow(a, other.personal_group, "public").await,
            1_i64,
        ),
        (Visibility::Public, workflow(a, team, "group").await, 1),
        (Visibility::Group, Uuid::now_v7(), 0),
    ] {
        let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, visibility).await;
        set_payload(a, s, "workflow_run_id", serde_json::json!(named)).await;
        let w = worker(&db, valid_llm(&db, s)).await;
        assert_eq!(w.run_once().await.unwrap(), JobOutcome::Completed(s));
        let written: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM edges WHERE source_id = $1 AND target_id = $2 AND target_type = 'workflow'",
        )
        .bind(s)
        .bind(named)
        .fetch_one(a)
        .await
        .unwrap();
        assert_eq!(written, edges);
    }
}

/// `{"max_hops": 1}` takes effect: the run's recorded traversal config has it,
/// with every other field from the row's skill. Kills: dropping a partial
/// config, and filling its gaps from the schema default.
#[tokio::test]
async fn a_partial_traversal_config_is_applied_over_the_skills() {
    use episcience_core::synthesis::skills::load_by_name;
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Group).await;
    sqlx::query("UPDATE syntheses SET skill_name = 'literature' WHERE id = $1")
        .bind(s)
        .execute(a)
        .await
        .unwrap();
    set_payload(a, s, "traversal_config", serde_json::json!({"max_hops": 1})).await;
    let w = worker(&db, valid_llm(&db, s)).await;
    assert_eq!(w.run_once().await.unwrap(), JobOutcome::Completed(s));
    let mut want = load_by_name("literature")
        .and_then(|k| k.traversal_config())
        .expect("the skill has a config");
    assert_ne!(want.max_hops, 1);
    want.max_hops = 1;
    assert_eq!(
        recorded_config(a, s).await,
        serde_json::to_value(want).unwrap()
    );
}

/// A refinement does not repeat its parent's run: its traversal config is the
/// request's thawed by its temperature, and its compose prompt says what the
/// verifier rejected. The second step starts from the request again, so the
/// steps do not compound. The original run is told nothing and thaws nothing.
/// Kills: a temperature stored but not applied, one applied to the parent's
/// thawed config, and a rejection reason that does not reach the retry.
#[tokio::test]
async fn a_refinement_runs_with_other_settings_and_the_rejection_reason() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Group).await;
    let asked = serde_json::json!({"max_hops": 1, "relevance_prune": 0.5});
    set_payload(a, s, "traversal_config", asked).await;
    let llm = Arc::new(RejectLlm::default());
    let w = worker(&db, llm.clone()).await;
    let mut id = s;
    let mut ran = Vec::new();
    for _ in 0..3 {
        assert_eq!(w.run_once().await.unwrap(), JobOutcome::Completed(id));
        let config = recorded_config(a, id).await;
        ran.push((
            config["max_hops"].as_u64().unwrap(),
            (config["relevance_prune"].as_f64().unwrap() * 100.0).round(),
        ));
        id = sqlx::query_scalar("SELECT id FROM syntheses WHERE parent_synthesis_id = $1")
            .bind(id)
            .fetch_one(a)
            .await
            .expect("the refinement");
    }
    assert_eq!(ran, [(1, 50.0), (2, 40.0), (3, 32.0)]);
    let composes = llm.composes.lock().unwrap();
    // Two per run: stage 5 asks once more for a draft with a foreign citation.
    assert_eq!(composes.len(), 6);
    let told = |p: &String| p.contains("rejected") && p.contains(&OUTSIDE_CITATION.to_string());
    for (n, prompt) in composes.iter().enumerate() {
        assert_eq!(told(prompt), n >= 2, "{n}: {prompt}");
    }
}

/// A config queued before submission checked it runs with every field that can
/// be used, not with the defaults. Kills: one bad or unknown field replacing
/// the whole config.
#[tokio::test]
async fn a_queued_config_with_one_unusable_field_keeps_the_others() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let config = |hops: u64| {
        serde_json::json!({
            "max_hops": hops, "edge_types": ["Supports"], "follow_via_paper": false,
            "relevance_prune": 0.5, "max_subgraph_size": 50,
        })
    };
    let mut unknown = config(3);
    unknown["note"] = serde_json::json!("x");
    for (queued, runs) in [(config(12), config(10)), (unknown, config(3))] {
        let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Group).await;
        set_payload(a, s, "traversal_config", queued).await;
        let w = worker(&db, valid_llm(&db, s)).await;
        assert_eq!(w.run_once().await.unwrap(), JobOutcome::Completed(s));
        assert_eq!(recorded_config(a, s).await, runs);
    }
}

/// A job whose stored query is over the submission limit, but not too long to
/// run, completes. Kills: the submission limit applied to stored queries.
#[tokio::test]
async fn a_stored_query_over_the_submission_limit_still_runs() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Group).await;
    // The stub embedder sends recall to its `ILIKE` text search, where the
    // padding matches anything.
    let padding = "%".repeat(episcience_core::synthesis::MAX_QUERY_BYTES);
    let query = serde_json::json!(format!("origami{padding}"));
    set_payload(a, s, "query", query).await;
    let w = worker(&db, valid_llm(&db, s)).await;
    assert_eq!(w.run_once().await.unwrap(), JobOutcome::Completed(s));
}

/// The traversal config the run of synthesis `id` recorded in its snapshot.
async fn recorded_config(a: &PgPool, id: Uuid) -> serde_json::Value {
    sqlx::query_scalar("SELECT subgraph_snapshot->'traversal_config' FROM syntheses WHERE id = $1")
        .bind(id)
        .fetch_one(a)
        .await
        .expect("the recorded traversal config")
}

/// A panic in a stage ends that job, not the worker: `failed` after one
/// attempt and one model call, the synthesis row `failed` with a reason that
/// does not quote the panic message, and the same worker goes on to run the
/// next job. Kills: a panic that unwinds out of `run_once`, one that leaves
/// the row `running`, and one that is retried.
#[tokio::test]
async fn a_panicking_stage_fails_the_job_and_the_worker_goes_on() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let first = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    let llm = Arc::new(PanickingLlm::default());
    let w = worker(&db, llm.clone()).await;
    for (n, s) in [
        (1, first),
        (2, {
            enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await
        }),
    ] {
        match w.run_once().await.unwrap() {
            JobOutcome::Failed { job, reason } => {
                assert_eq!(job, s);
                assert!(reason.contains("stage panicked"), "{reason}");
            }
            other => panic!("a panic must fail the job: got {other:?}"),
        }
        let (state, err, attempts, rows) = job(a, s).await;
        assert_eq!((state.as_str(), attempts, rows), ("failed", 1, 1));
        assert!(!err.unwrap_or_default().contains("private text"));
        let (row_status, reason): (String, Option<String>) =
            sqlx::query_as("SELECT status, failure_reason FROM syntheses WHERE id = $1")
                .bind(s)
                .fetch_one(a)
                .await
                .expect("synthesis row");
        assert_eq!(row_status, "failed");
        assert_eq!(
            reason.as_deref(),
            Some("internal error: a synthesis stage panicked")
        );
        assert_eq!(*llm.calls.lock().unwrap(), n, "one model call per job");
    }
    assert_eq!(w.run_once().await.unwrap(), JobOutcome::Idle);
}

/// [`TestEmbedder`], but its second `generate` (the novelty stage's, after the
/// completion has been committed) panics.
#[derive(Debug, Default)]
struct PanicsOnSecondEmbed(Mutex<u32>);

#[async_trait]
impl EmbeddingService for PanicsOnSecondEmbed {
    async fn generate(&self, text: &str) -> Result<Vec<f32>, EmbeddingError> {
        let n = {
            let mut calls = self.0.lock().unwrap();
            *calls += 1;
            *calls
        };
        assert!(n < 2, "test: a panic after completion");
        TestEmbedder.generate(text).await
    }
    async fn batch_generate(&self, t: &[&str]) -> Result<Vec<Vec<f32>>, EmbeddingError> {
        TestEmbedder.batch_generate(t).await
    }
    fn dimension(&self) -> usize {
        TestEmbedder.dimension()
    }
    fn token_usage(&self) -> TokenUsage {
        TestEmbedder.token_usage()
    }
    fn reset_token_usage(&self) {}
    async fn health_check(&self) -> Result<(), EmbeddingError> {
        TestEmbedder.health_check().await
    }
    async fn generate_query(&self, text: &str) -> Result<Vec<f32>, EmbeddingError> {
        TestEmbedder.generate_query(text).await
    }
}

/// A panic after the synthesis completed leaves it complete and announces no
/// failure. Kills: publishing `synthesis.failed` for a row that was not marked
/// failed.
#[tokio::test]
async fn a_panic_after_completion_announces_no_failure() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    // This skill's novelty backend embeds the whole narrative.
    sqlx::query("UPDATE syntheses SET skill_name = 'literature' WHERE id = $1")
        .bind(s)
        .execute(a)
        .await
        .unwrap();
    let mut w = worker(&db, valid_llm(&db, s)).await;
    w.handler.embedder = Arc::new(PanicsOnSecondEmbed::default());
    match w.run_once().await.unwrap() {
        JobOutcome::Failed { reason, .. } => assert!(reason.contains("panicked"), "{reason}"),
        other => panic!("the panic must have happened: got {other:?}"),
    }
    let (row, reason, announced) = told(a, s).await;
    assert_eq!((row.as_str(), reason), ("complete", None));
    assert!(announced.iter().any(|e| e == "synthesis.complete"));
    assert!(
        !announced.iter().any(|e| e == "synthesis.failed"),
        "{announced:?}"
    );
}

/// A job that met an outage but can be neither deferred nor retried ends, and
/// its synthesis with it: `failed` with the reason and one event, not left
/// `pending`. Kills: ending the job alone.
#[tokio::test]
async fn a_refused_defer_on_the_last_attempt_fails_the_synthesis_too() {
    use episcience_core::synthesis::errors::REASON_OUTAGE;
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    for sql in [
        "ALTER FUNCTION public.episcience_queue_defer RENAME TO episcience_queue_defer_gone",
        "UPDATE synthesis_jobs SET max_attempts = 1",
    ] {
        sqlx::query(sql).execute(a).await.unwrap();
    }
    let llm = Arc::new(UnavailableLlm {
        limit: false,
        calls: Mutex::new(0),
        serves: Mutex::new(0),
        inner: valid_llm(&db, s),
    });
    match worker(&db, llm).await.run_once().await.unwrap() {
        JobOutcome::Failed { reason, .. } => assert!(reason.contains(REASON_OUTAGE), "{reason}"),
        other => panic!("nothing can follow this attempt: got {other:?}"),
    }
    let (row, reason, announced) = told(a, s).await;
    assert_eq!(row, "failed");
    assert_eq!(reason.as_deref(), Some(REASON_OUTAGE));
    assert_eq!(announced, vec!["synthesis.failed"]);
}

/// A worker whose RESOLVE_POOL (the pool every queue-definer call uses) runs
/// with a 300 ms lock timeout, so a queue call blocked on the job row fails
/// with `55P03` (lock not available), a transient failure. Stages run on the
/// worker's own stamped pool, whose lock timeout is longer.
async fn short_lock_worker(db: &TestDb, llm: Arc<dyn LlmProvider>, name: &str) -> Worker {
    let base = worker(db, llm).await;
    let short_lock = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(
            db.login_options(WORKER_LOGIN)
                .options([("lock_timeout", "300ms")]),
        )
        .await
        .expect("resolve pool with a short lock timeout");
    // The worker's own stage pool settings: a stage waits a bounded time too.
    let url = episcience_api::jobs::pools::worker_url(&db.login_url(WORKER_LOGIN));
    let scoped = episcience_api::jobs::pools::stamped(&url, SessionGucMode::Session)
        .await
        .expect("the stamped pool");
    Worker::new(
        name.into(),
        Arc::new(scoped),
        short_lock,
        base.handler.clone(),
        Duration::ZERO,
    )
}

/// `query_start` of every worker-login statement in this database that is
/// waiting on a lock and names `definer`.
async fn waiting_calls(a: &PgPool, definer: &str) -> Vec<chrono::DateTime<chrono::Utc>> {
    sqlx::query_scalar(
        "SELECT query_start FROM pg_stat_activity
          WHERE datname = current_database() AND usename = $1
            AND wait_event_type = 'Lock' AND query_start IS NOT NULL
            AND query LIKE '%' || $2 || '%'",
    )
    .bind(WORKER_LOGIN.0)
    .bind(definer)
    .fetch_all(a)
    .await
    .expect("pg_stat_activity")
}

const WAIT: Duration = Duration::from_secs(90);

/// The queue FINISH is tried again after a transient failure (E1f review
/// D2). A GROUP synthesis runs (nothing propagates into its job row at
/// completion); once the job is `running` another session holds the job
/// row's lock. The worker's `finish(complete)` blocks and times out
/// (`55P03`); the test releases the lock only after seeing that first try
/// end, and the next try completes the job. Kills: the bounded retry
/// disabled (the first `55P03` is returned: `run_once` errs and the job
/// stays `running` until its lease is out, and then runs a second time).
#[tokio::test]
async fn a_finish_blocked_once_is_tried_again_and_completes_the_job() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Group).await;
    let (llm, entered, open) = gate(valid_llm(&db, s));
    let w = short_lock_worker(&db, llm, "worker-test-finish").await;
    let run = tokio::spawn({
        let w = w.clone();
        async move { w.run_once().await }
    });

    tokio::time::timeout(WAIT, entered)
        .await
        .expect("the run reaches the model")
        .expect("gate");
    assert_eq!(job(a, s).await.0, "running", "claimed");
    let mut locker = a.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM synthesis_jobs WHERE id = $1 FOR UPDATE")
        .bind(s)
        .execute(&mut *locker)
        .await
        .expect("lock the job row");
    open.send(()).expect("open the gate");

    let first = tokio::time::timeout(WAIT, async {
        loop {
            if let Some(t) = waiting_calls(a, "episcience_queue_finish").await.first() {
                return *t;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the finish call blocks on the job row");
    tokio::time::timeout(WAIT, async {
        while waiting_calls(a, "episcience_queue_finish")
            .await
            .contains(&first)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the first finish try times out");
    locker.rollback().await.unwrap();

    let outcome = tokio::time::timeout(WAIT, run)
        .await
        .expect("run_once ends")
        .expect("task");
    assert_eq!(
        outcome.expect("the finish was tried again"),
        JobOutcome::Completed(s)
    );
    let (state, err, attempts, rows) = job(a, s).await;
    assert_eq!(
        (state.as_str(), attempts, rows),
        ("complete", 1, 1),
        "{err:?}"
    );
}

/// A queue RETRY that keeps failing transiently is returned, never turned
/// into a `failed` job (E1f review D2). The model fails (a transient run
/// failure), and while the job is `running` another session holds its row's
/// lock, so every try of `episcience_queue_retry` times out. The lock is
/// released only if a `finish` call starts waiting, or once `run_once` has
/// returned. The worker tries the retry exactly `QUEUE_CALL_TRIES` times,
/// then `run_once` errs and the job stays `running`: one attempt used, no
/// finish attempted. Kills: a transient retry failure falling through to
/// `failed()` (the finish would wait, the lock would be released, and the
/// job would end `failed` with `run_once` returning `Ok(Failed)`), and the
/// bounded retry disabled (one try, not four).
#[tokio::test]
async fn a_retry_that_keeps_failing_transiently_leaves_the_job_running() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Group).await;
    let (llm, entered, open) = gate(Arc::new(DownLlm));
    let w = short_lock_worker(&db, llm, "worker-test-retry").await;
    let run = tokio::spawn({
        let w = w.clone();
        async move { w.run_once().await }
    });

    tokio::time::timeout(WAIT, entered)
        .await
        .expect("the run reaches the model")
        .expect("gate");
    let mut locker = a.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM synthesis_jobs WHERE id = $1 FOR UPDATE")
        .bind(s)
        .execute(&mut *locker)
        .await
        .expect("lock the job row");
    open.send(()).expect("open the gate");

    let mut retry_tries = std::collections::BTreeSet::new();
    let mut finish_waited = false;
    tokio::time::timeout(WAIT, async {
        while !run.is_finished() {
            retry_tries.extend(waiting_calls(a, "episcience_queue_retry").await);
            if !waiting_calls(a, "episcience_queue_finish").await.is_empty() {
                finish_waited = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("run_once ends or a finish starts");
    locker.rollback().await.unwrap();
    let outcome = tokio::time::timeout(WAIT, run)
        .await
        .expect("run_once ends")
        .expect("task");

    assert!(
        !finish_waited,
        "no finish is attempted after the retry calls"
    );
    match outcome {
        Err(e) => assert!(e.to_string().contains("lock"), "a lock timeout: {e}"),
        Ok(o) => panic!("the transient retry failure must be returned, got {o:?}"),
    }
    assert_eq!(
        retry_tries.len(),
        episcience_api::jobs::worker::QUEUE_CALL_TRIES as usize,
        "the retry call was tried exactly QUEUE_CALL_TRIES times"
    );
    let (state, _, attempts, rows) = job(a, s).await;
    assert_eq!((state.as_str(), attempts, rows), ("running", 1, 1));
}

/// Every compose prompt that reached the wrapped LLM.
struct ComposeCapture {
    inner: Arc<dyn LlmProvider>,
    composed: Arc<Mutex<Vec<String>>>,
    /// What the composed narrative ends with.
    adds: &'static str,
}

#[async_trait]
impl LlmProvider for ComposeCapture {
    fn name(&self) -> &str {
        "capture"
    }
    fn is_active(&self) -> bool {
        true
    }
    fn model_name(&self) -> &str {
        "capture"
    }
    async fn complete_json(&self, prompt: &str) -> Result<serde_json::Value, LlmError> {
        if prompt.contains("{{CLUSTER_") {
            self.composed.lock().unwrap().push(prompt.to_string());
            let mut answer = self.inner.complete_json(prompt).await?;
            let narrative = answer["narrative"].as_str().expect("a narrative");
            answer["narrative"] = format!("{narrative}{}", self.adds).into();
            return Ok(answer);
        }
        self.inner.complete_json(prompt).await
    }
}

/// The claim lease of the job's row, moved into the past: what the clock does
/// once nobody renews it.
async fn run_out_lease(a: &PgPool, id: Uuid) {
    sqlx::query(
        "UPDATE synthesis_jobs SET lease_expires_at = now() - interval '1 second' WHERE id = $1",
    )
    .bind(id)
    .execute(a)
    .await
    .expect("run out the lease");
}

/// A worker killed while it ran a job (its task aborted at the first model
/// call, clusters already written) leaves the job `running`; once the lease is
/// out another worker claims it and completes the synthesis, on the second
/// attempt. Kills: a running job never claimed again, a claim that ignores the
/// lease, a second run that cannot start from a half-done first one.
#[tokio::test]
async fn a_killed_workers_job_runs_again() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    let (llm, entered, _open) = gate(valid_llm(&db, s));
    let killed = worker(&db, llm).await;
    let run = tokio::spawn(async move { killed.run_once().await });
    tokio::time::timeout(WAIT, entered)
        .await
        .expect("the run reaches the model")
        .expect("gate");
    run.abort();
    assert!(run.await.unwrap_err().is_cancelled());
    assert!(derived(a, s).await.0 > 0, "killed half-way");
    assert_eq!(job(a, s).await.0, "running");

    let w = worker(&db, valid_llm(&db, s)).await;
    assert_eq!(w.run_once().await.unwrap(), JobOutcome::Idle, "leased");
    run_out_lease(a, s).await;
    assert_eq!(w.run_once().await.unwrap(), JobOutcome::Completed(s));
    let (state, err, attempts, rows) = job(a, s).await;
    assert_eq!(
        (state.as_str(), attempts, rows),
        ("complete", 2, 1),
        "{err:?}"
    );
    assert_eq!(status(a, s).await.0, "complete");
}

/// A run longer than its lease keeps the job, because the worker renews the
/// claim while it works. Kills: the renewal removed (the second worker would
/// claim the job, and the first would lose it).
#[tokio::test]
async fn a_run_longer_than_its_lease_keeps_the_job() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Group).await;
    let (llm, entered, open) = gate(valid_llm(&db, s));
    let mut w = worker(&db, llm).await;
    w.lease = Duration::from_secs(5);
    let run = tokio::spawn(async move { w.run_once().await });
    tokio::time::timeout(WAIT, entered)
        .await
        .expect("the run reaches the model")
        .expect("gate");
    tokio::time::sleep(Duration::from_secs(8)).await;
    let other = worker(&db, valid_llm(&db, s)).await;
    assert_eq!(other.run_once().await.unwrap(), JobOutcome::Idle);
    open.send(()).expect("still running");
    assert_eq!(
        tokio::time::timeout(WAIT, run)
            .await
            .expect("run_once ends")
            .expect("task")
            .unwrap(),
        JobOutcome::Completed(s)
    );
    assert_eq!(job(a, s).await.2, 1, "one attempt");
}

/// A worker that lost its claim (it was cut off long enough for another one to
/// claim the job) drops its run and changes nothing: the other claim's worker
/// finishes the job. Kills: the claim watch removed from the run (the first
/// worker would wait at the model for good), a lost claim reported as a failure.
#[tokio::test]
async fn a_worker_that_lost_its_claim_drops_the_run() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Group).await;
    let (llm, entered, _open) = gate(valid_llm(&db, s));
    let mut first = worker(&db, llm).await;
    first.lease = Duration::from_secs(20);
    let run = tokio::spawn(async move { first.run_once().await });
    tokio::time::timeout(WAIT, entered)
        .await
        .expect("the run reaches the model")
        .expect("gate");
    let second = worker(&db, valid_llm(&db, s)).await;
    // Again when the first worker's renewal came between the two calls.
    let taken = tokio::time::timeout(WAIT, async {
        loop {
            run_out_lease(a, s).await;
            match second.run_once().await.unwrap() {
                JobOutcome::Idle => {}
                other => return other,
            }
        }
    })
    .await
    .expect("the second worker claims the job");
    assert_eq!(taken, JobOutcome::Completed(s));
    assert_eq!(
        tokio::time::timeout(WAIT, run)
            .await
            .expect("the first run is dropped, its model call unanswered")
            .expect("task")
            .unwrap(),
        JobOutcome::Lost(s)
    );
    let (state, err, attempts, _) = job(a, s).await;
    assert_eq!((state.as_str(), attempts), ("complete", 2), "{err:?}");
    assert_eq!(status(a, s).await.0, "complete");
}

/// A synthesis with prerequisites is composed with the text of those that
/// completed, and only those its own readers may see: its owner group's one is
/// in the compose prompt, one of another group is not, and neither is one that
/// failed. A lot number from it is accepted in brackets, by stage 6 too. Kills:
/// the prerequisites not handed to the composer or to the citation checks, the
/// audience rule dropped from the read.
#[tokio::test]
async fn a_synthesis_is_composed_with_its_prerequisites_text() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let team = support::team_group(a, &h1, &[]).await;
    let mut pre = vec![];
    for (group, narrative) in [
        (
            h1.personal_group,
            Some("the crease pattern folds flat, lot 1a2b3c4d"),
        ),
        (team, Some("the team only text")),
        (h1.personal_group, None),
    ] {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO syntheses (id, query, agent_id, status, subgraph_snapshot, \
                 clustering_method, llm_provider, llm_model, content_hash, visibility, \
                 owner_group_id, narrative, completed_at) \
             VALUES ($1, 'an earlier question', $2, \
                     CASE WHEN $4::text IS NULL THEN 'failed' ELSE 'complete' END, '{}'::jsonb, \
                     'signed_louvain', 'p', 'm', decode(repeat('00', 32), 'hex'), 'group', $3, \
                     $4, CASE WHEN $4::text IS NULL THEN NULL ELSE now() END)",
        )
        .bind(id)
        .bind(h1.agent)
        .bind(group)
        .bind(narrative)
        .execute(a)
        .await
        .expect("prerequisite");
        pre.push(id);
    }
    let s = Uuid::now_v7();
    episcience_db::SynthesisRepository::create_pending(
        a,
        s,
        "origami",
        h1.agent,
        None,
        &pre,
        "mock",
        "mock-model",
        episcience_core::Ownership::new(h1.personal_group, Visibility::Group),
    )
    .await
    .expect("create_pending");
    let payload = serde_json::json!({
        "synthesis_id": s, "query": "origami", "traversal_config": null,
        "agent_id": h1.agent, "parent_synthesis_id": null,
        "prereq_synthesis_ids": pre, "workflow_run_id": null,
    });
    sqlx::query(
        "INSERT INTO synthesis_jobs (id, job_type, payload, state, principal_id)
         VALUES ($1, 'synthesis', $2, 'queued', $3)",
    )
    .bind(s)
    .bind(payload)
    .bind(h1.agent)
    .execute(a)
    .await
    .expect("job");

    let composed = Arc::new(Mutex::new(vec![]));
    let w = worker(
        &db,
        Arc::new(ComposeCapture {
            inner: valid_llm(&db, s),
            composed: composed.clone(),
            adds: "Lot [1a2b3c4d].",
        }),
    )
    .await;
    assert_eq!(w.run_once().await.unwrap(), JobOutcome::Completed(s));
    let prompts = composed.lock().unwrap().clone();
    assert_eq!(prompts.len(), 1, "one compose call");
    assert!(
        prompts[0].contains("the crease pattern folds flat"),
        "{}",
        prompts[0]
    );
    assert!(prompts[0].contains("an earlier question"));
    assert!(!prompts[0].contains("the team only text"));
    assert_eq!(status(a, s).await.0, "complete");
}

/// A synthesis of `owner`'s with this `status` and `narrative`, and no job.
async fn prior(
    a: &PgPool,
    owner: &Principal,
    status: &str,
    query: &str,
    narrative: Option<&str>,
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO syntheses (id, query, agent_id, status, subgraph_snapshot, \
             clustering_method, llm_provider, llm_model, content_hash, visibility, \
             owner_group_id, narrative, completed_at) \
         VALUES ($1, $2, $3, $4::text, '{}'::jsonb, 'signed_louvain', 'p', 'm', \
                 decode(repeat('00', 32), 'hex'), 'public', $5, $6, \
                 CASE WHEN $4::text = 'complete' THEN now() END)",
    )
    .bind(id)
    .bind(query)
    .bind(owner.agent)
    .bind(status)
    .bind(owner.personal_group)
    .bind(narrative)
    .execute(a)
    .await
    .expect("an earlier synthesis");
    id
}

/// A PUBLIC synthesis says it is composed of those prerequisites whose text its
/// narrative was composed with, and of no other: one that failed and one that
/// was rejected get no `COMPOSED_OF` edge, in the outbox or in the kernel. The
/// row still names all three (the publishability checks read them there).
/// Kills: the edges planned from every prerequisite of the row.
#[tokio::test]
async fn only_prerequisites_whose_text_was_used_get_a_composed_of_edge() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let failed = prior(a, &h1, "failed", "q-failed", None).await;
    let rejected = prior(a, &h1, "rejected", "q-rejected", None).await;
    let used = prior(a, &h1, "complete", "q-used", Some("used text")).await;
    let pre = vec![failed, rejected, used];
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    sqlx::query("UPDATE syntheses SET prereq_synthesis_ids = $2 WHERE id = $1")
        .bind(s)
        .bind(&pre)
        .execute(a)
        .await
        .expect("prerequisites");
    let composed = Arc::new(Mutex::new(vec![]));
    let w = worker(
        &db,
        Arc::new(ComposeCapture {
            inner: valid_llm(&db, s),
            composed: composed.clone(),
            adds: "",
        }),
    )
    .await;
    assert_eq!(w.run_once().await.unwrap(), JobOutcome::Completed(s));
    let prompt = composed.lock().unwrap().join("\n");
    assert!(prompt.contains("used text"), "{prompt}");
    assert!(
        !prompt.contains("q-rejected") && !prompt.contains("q-failed"),
        "{prompt}"
    );
    let planned: Vec<Uuid> = sqlx::query_scalar(
        "SELECT target_id FROM synthesis_provo_edges \
          WHERE synthesis_id = $1 AND predicate = 'COMPOSED_OF'",
    )
    .bind(s)
    .fetch_all(a)
    .await
    .unwrap();
    assert_eq!(planned, vec![used]);
    let in_kernel: Vec<Uuid> = sqlx::query_scalar(
        "SELECT target_id FROM edges WHERE source_id = $1 AND target_id = ANY ($2)",
    )
    .bind(s)
    .bind(&pre)
    .fetch_all(a)
    .await
    .unwrap();
    assert_eq!(in_kernel, vec![used]);
    let on_row: Vec<Uuid> =
        sqlx::query_scalar("SELECT unnest(prereq_synthesis_ids) FROM syntheses WHERE id = $1")
            .bind(s)
            .fetch_all(a)
            .await
            .unwrap();
    assert_eq!(on_row, pre);
}

/// A worker on the pools `episcience-worker` opens (`jobs::pools`), no setting
/// changed.
async fn deployed_worker(db: &TestDb, llm: Arc<dyn LlmProvider>) -> Worker {
    use episcience_api::jobs::pools;
    let url = pools::worker_url(&db.login_url(WORKER_LOGIN));
    let base = worker(db, llm).await;
    let mut handler = base.handler.clone();
    handler.pool = pools::unstamped(&url).await.expect("ENGINE_POOL");
    Worker::new(
        "worker-test-deployed".into(),
        Arc::new(
            pools::stamped(&url, SessionGucMode::Session)
                .await
                .expect("the stamped pool"),
        ),
        pools::unstamped(&url).await.expect("RESOLVE_POOL"),
        handler,
        // Longer than the test, so that a retried job is not claimed again.
        Duration::from_secs(600),
    )
}

/// Another session's row lock on synthesis `id`, held until it is rolled back.
async fn lock_synthesis(a: &PgPool, id: Uuid) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = a.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM syntheses WHERE id = $1 FOR NO KEY UPDATE")
        .bind(id)
        .execute(&mut *tx)
        .await
        .expect("lock the synthesis");
    tx
}

/// A synthesis another session holds locked does not stop the claim: A's job
/// was cut off on its last attempt and its synthesis is locked, and the worker
/// still runs B's job; A's job ends once the lock is gone. On the worker's own
/// pool settings. Kills: the claim's lock timeout (the claim waits as long as
/// the lock is held, up to the pool's timeout, and then fails).
#[tokio::test]
async fn a_locked_synthesis_does_not_stop_the_claim() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let h2 = support::principal(a, "h2").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Group).await;
    let b = enqueue(a, h2.agent, h2.agent, h2.personal_group, Visibility::Group).await;
    sqlx::query(
        "UPDATE synthesis_jobs SET state = 'running', attempts = max_attempts, \
                started_at = now(), lease_expires_at = now() - interval '1 second' WHERE id = $1",
    )
    .bind(s)
    .execute(a)
    .await
    .unwrap();
    let w = deployed_worker(&db, valid_llm(&db, b)).await;
    let lock = lock_synthesis(a, s).await;
    let ran = tokio::time::timeout(WAIT, w.run_once()).await;
    assert_eq!(
        ran.expect("the claim does not wait for the lock").unwrap(),
        JobOutcome::Completed(b)
    );
    assert_eq!(job(a, s).await.0, "running", "left to a later claim");
    lock.rollback().await.unwrap();
    assert_eq!(w.run_once().await.unwrap(), JobOutcome::Idle);
    assert_eq!(job(a, s).await.0, "failed");
}

/// A job claimed again while another session (a suspended worker, inside a
/// stage) still holds its synthesis locked: the run gives up on the lock while
/// its lease is being renewed, goes back to the queue, and B's job runs, the
/// lock still held. On the worker's own pool settings. Kills: the pools' lock
/// timeout (the run would wait, and renew its claim, for as long as the lock is
/// held).
#[tokio::test]
async fn a_run_blocked_on_a_locked_synthesis_gives_the_queue_back() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let h2 = support::principal(a, "h2").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Group).await;
    sqlx::query(
        "UPDATE synthesis_jobs SET state = 'running', attempts = 1, started_at = now(), \
                lease_expires_at = now() - interval '1 second' WHERE id = $1",
    )
    .bind(s)
    .execute(a)
    .await
    .unwrap();
    let b = enqueue(a, h2.agent, h2.agent, h2.personal_group, Visibility::Group).await;
    sqlx::query("UPDATE synthesis_jobs SET scheduled_at = now() + interval '1 hour' WHERE id = $1")
        .bind(b)
        .execute(a)
        .await
        .unwrap();
    let mut w = deployed_worker(&db, valid_llm(&db, b)).await;
    w.lease = Duration::from_secs(30);
    let lock = lock_synthesis(a, s).await;
    let ran = tokio::time::timeout(Duration::from_secs(60), w.run_once())
        .await
        .expect("the run does not wait for the lock")
        .unwrap();
    match ran {
        JobOutcome::Retried { job, reason } => {
            assert_eq!(job, s);
            // The lock timeout's own words go to the log only.
            assert_eq!(
                reason,
                format!(
                    "job processing failed: {}",
                    episcience_core::synthesis::errors::REASON_DATABASE
                )
            );
        }
        o => panic!("expected a retry, got {o:?}"),
    }
    assert_eq!(job(a, s).await.0, "queued");
    sqlx::query("UPDATE synthesis_jobs SET scheduled_at = now() WHERE id = $1")
        .bind(b)
        .execute(a)
        .await
        .unwrap();
    assert_eq!(w.run_once().await.unwrap(), JobOutcome::Completed(b));
    lock.rollback().await.unwrap();
}

/// A finish that runs into its lock timeout is called again and its result
/// kept: the job of a refused principal ends `failed`, with its synthesis,
/// after another session held the synthesis locked during the first call. On
/// the worker's own pool settings. Kills: the lock timeout treated as an
/// answer (the job ends with its synthesis left `pending`), the finish not
/// tried again, the finish's own lock timeout (its first call would still be
/// waiting when the lock goes).
#[tokio::test]
async fn a_finish_that_times_out_on_a_lock_is_called_again() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Group).await;
    sqlx::query("UPDATE synthesis_jobs SET job_type = 'unknown' WHERE id = $1")
        .bind(s)
        .execute(a)
        .await
        .unwrap();
    let w = deployed_worker(&db, valid_llm(&db, s)).await;
    let lock = lock_synthesis(a, s).await;
    let run = tokio::spawn(async move { w.run_once().await });
    let mut calls = std::collections::BTreeSet::new();
    tokio::time::timeout(WAIT, async {
        while calls.len() < 2 && !run.is_finished() {
            calls.extend(waiting_calls(a, "episcience_queue_finish").await);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("a second finish call, or the end of the run");
    lock.rollback().await.unwrap();
    let ran = tokio::time::timeout(WAIT, run)
        .await
        .expect("run_once ends")
        .expect("task")
        .expect("the finish got through");
    assert!(
        matches!(ran, JobOutcome::Failed { job, .. } if job == s),
        "{ran:?}"
    );
    assert_eq!(calls.len(), 2, "the first call timed out");
    assert_eq!(job(a, s).await.0, "failed");
    assert_eq!(status(a, s).await.0, "failed");
}

/// A run that no longer has its job's claim, and whose model call then fails:
/// it writes nothing to the synthesis and publishes nothing, on the retry route
/// (a failed call) and on the defer route (an outage), also when the defer
/// itself is refused and the job falls back to a retry. The job may be running
/// under another claim, on any attempt, or queued again; that job goes on.
/// Kills: the claim check before the failure is recorded or before the row goes
/// back to `pending`; a lost claim taken for a job with no attempts left.
#[tokio::test]
async fn a_run_that_lost_its_claim_records_no_failure() {
    let running =
        |attempts: &str| format!("claim_token = gen_random_uuid(), attempts = {attempts}");
    let queued = "state = 'queued', claim_token = NULL, lease_expires_at = NULL, \
                  started_at = NULL, scheduled_at = now() + interval '1 hour'";
    for (outage, defer_refused) in [(false, false), (true, false), (true, true)] {
        for (taken, job_is, row_is) in [
            (running("2"), "running", "running"),
            (running("max_attempts"), "running", "running"),
            (queued.to_string(), "queued", "pending"),
        ] {
            let what = format!("outage {outage}, defer refused {defer_refused}, {taken}");
            let db = TestDb::fresh().await;
            let a = &db.admin;
            let h1 = support::principal(a, "h1").await;
            let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
            if defer_refused {
                sqlx::query(
                    "ALTER FUNCTION public.episcience_queue_defer \
                     RENAME TO episcience_queue_defer_gone",
                )
                .execute(a)
                .await
                .unwrap();
            }
            let llm: Arc<dyn LlmProvider> = if outage {
                Arc::new(UnavailableLlm {
                    limit: false,
                    calls: Mutex::new(0),
                    serves: Mutex::new(0),
                    inner: Arc::new(DownLlm),
                })
            } else {
                Arc::new(DownLlm)
            };
            let (llm, entered, open) = gate(llm);
            let w = worker(&db, llm).await;
            let run = tokio::spawn(async move { w.run_once().await });
            tokio::time::timeout(WAIT, entered)
                .await
                .expect("the run reaches the model")
                .expect("gate");
            for sql in [
                format!("UPDATE synthesis_jobs SET {taken} WHERE id = $1"),
                format!("UPDATE syntheses SET status = '{row_is}' WHERE id = $1"),
            ] {
                sqlx::query(&sql).bind(s).execute(a).await.unwrap();
            }
            open.send(()).expect("open the gate");
            let ran = tokio::time::timeout(WAIT, run)
                .await
                .expect("run_once ends")
                .expect("task");
            assert_eq!(ran.unwrap(), JobOutcome::Lost(s), "{what}");
            assert_eq!(status(a, s).await.0, row_is, "{what}");
            assert_eq!(events(a, s).await, Vec::<String>::new(), "{what}");
            assert_eq!(job(a, s).await.0, job_is, "{what}");
        }
    }
}

/// The claim is lost after the queue refused the retry and before the worker
/// records that no attempt follows: the job is another claim's by then, on its
/// last attempt, and nothing is written to its synthesis or published. Kills:
/// the claim check of `no_attempt_follows` removed.
#[tokio::test]
async fn a_claim_lost_after_a_refused_retry_records_no_failure() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    // The definer's refusal of a job with no attempts left, held back until
    // the advisory lock is free.
    sqlx::query(
        "CREATE OR REPLACE FUNCTION public.episcience_queue_retry(\
             p_job uuid, p_token uuid, p_delay interval, p_error text) \
         RETURNS void LANGUAGE plpgsql VOLATILE SECURITY DEFINER \
         SET search_path = public, pg_temp AS $fn$ BEGIN \
             PERFORM pg_advisory_xact_lock(97); \
             RAISE EXCEPTION 'no attempts left' USING ERRCODE = '55000'; \
         END $fn$",
    )
    .execute(a)
    .await
    .unwrap();
    let mut refusal = a.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(97)")
        .execute(&mut *refusal)
        .await
        .unwrap();
    let w = worker(&db, Arc::new(DownLlm)).await;
    let run = tokio::spawn(async move { w.run_once().await });
    tokio::time::timeout(WAIT, async {
        while waiting_calls(a, "episcience_queue_retry").await.is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the run asks for a retry");
    assert_eq!(status(a, s).await.0, "pending", "waiting for the retry");
    for sql in [
        "UPDATE synthesis_jobs SET claim_token = gen_random_uuid(), attempts = max_attempts \
          WHERE id = $1",
        "UPDATE syntheses SET status = 'running' WHERE id = $1",
    ] {
        sqlx::query(sql).bind(s).execute(a).await.unwrap();
    }
    refusal.rollback().await.unwrap();
    let ran = tokio::time::timeout(WAIT, run)
        .await
        .expect("run_once ends")
        .expect("task");
    assert_eq!(ran.unwrap(), JobOutcome::Lost(s));
    assert_eq!(status(a, s).await.0, "running");
    assert_eq!(events(a, s).await, Vec::<String>::new());
    assert_eq!(job(a, s).await.0, "running");
}

/// `synthesis.failed` payloads of synthesis `id`, with the actor.
async fn failures(a: &PgPool, id: Uuid) -> Vec<(Option<Uuid>, serde_json::Value)> {
    sqlx::query_as(
        "SELECT actor_id, payload FROM events \
          WHERE event_type = 'synthesis.failed' AND payload ->> 'synthesis_id' = $1",
    )
    .bind(id.to_string())
    .fetch_all(a)
    .await
    .expect("events")
}

/// Every way the queue itself ends a PUBLIC synthesis is announced once: a job
/// cut off on its last attempt, an expired one and a refused principal's each
/// publish one `synthesis.failed` with the reason on the row, the job's
/// principal and the workflow run, and neither a later pass nor another worker
/// publishes a second one. A group synthesis is ended the same way and not
/// announced, and a failure the run announced itself is not announced again.
/// Kills: the mark not set by the claim or by the finish, the mark not
/// cleared, the mark set for a synthesis that had already ended, the event
/// published for a group synthesis, or by a worker that publishes none.
#[tokio::test]
async fn a_synthesis_the_queue_ended_is_announced_once() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let run_id = Uuid::now_v7();
    let mut ended = vec![];
    for (what, set, reason) in [
        (
            "cut off",
            "state = 'running', attempts = max_attempts, started_at = now(), \
             lease_expires_at = now() - interval '1 second'",
            NO_RESULT,
        ),
        (
            "expired",
            "created_at = now() - interval '25 hours'",
            "expired: the job was more than 24 hours old",
        ),
        (
            "refused",
            "",
            "the job ended before the synthesis was finished",
        ),
    ] {
        for visibility in [Visibility::Public, Visibility::Group] {
            let p = support::principal(a, "p").await;
            let s = enqueue(a, p.agent, p.agent, p.personal_group, visibility).await;
            sqlx::query(
                "UPDATE synthesis_jobs \
                    SET payload = payload || jsonb_build_object('workflow_run_id', $2::text) \
                  WHERE id = $1",
            )
            .bind(s)
            .bind(run_id.to_string())
            .execute(a)
            .await
            .unwrap();
            if set.is_empty() {
                revoke(a, p.personal_group, p.agent).await;
            } else {
                sqlx::query(&format!("UPDATE synthesis_jobs SET {set} WHERE id = $1"))
                    .bind(s)
                    .execute(a)
                    .await
                    .unwrap();
            }
            ended.push((what, visibility, s, p.agent, reason));
        }
    }
    let w = worker(&db, Arc::new(DownLlm)).await;
    let mut passes = 0;
    while w.run_once().await.unwrap() != JobOutcome::Idle {
        passes += 1;
        assert!(passes < 20, "the queue drains");
    }
    for again in [w, worker(&db, Arc::new(DownLlm)).await] {
        assert_eq!(again.run_once().await.unwrap(), JobOutcome::Idle);
    }
    for (what, visibility, s, principal, reason) in ended {
        let what = format!("{what}, {visibility:?}");
        assert_eq!(status(a, s).await.0, "failed", "{what}");
        let want = if visibility == Visibility::Public {
            vec![(
                Some(principal),
                serde_json::json!({
                    "synthesis_id": s,
                    "workflow_run_id": run_id,
                    "failure_reason": reason,
                }),
            )]
        } else {
            vec![]
        };
        assert_eq!(failures(a, s).await, want, "{what}");
    }

    let p = support::principal(a, "p").await;
    let s = enqueue(a, p.agent, p.agent, p.personal_group, Visibility::Public).await;
    sqlx::query("UPDATE synthesis_jobs SET max_attempts = 1 WHERE id = $1")
        .bind(s)
        .execute(a)
        .await
        .unwrap();
    let w = worker(&db, Arc::new(DownLlm)).await;
    assert!(matches!(
        w.run_once().await.unwrap(),
        JobOutcome::Failed { .. }
    ));
    assert_eq!(w.run_once().await.unwrap(), JobOutcome::Idle);
    assert_eq!(failures(a, s).await.len(), 1, "announced by the run only");

    // A worker that publishes no events publishes none for the queue either.
    let p = support::principal(a, "p").await;
    let s = enqueue(a, p.agent, p.agent, p.personal_group, Visibility::Public).await;
    revoke(a, p.personal_group, p.agent).await;
    let mut quiet = worker(&db, Arc::new(DownLlm)).await;
    quiet.handler.publish_events = false;
    assert!(matches!(
        quiet.run_once().await.unwrap(),
        JobOutcome::Failed { .. }
    ));
    assert_eq!(status(a, s).await.0, "failed");
    assert_eq!(failures(a, s).await, vec![]);
}

/// The worker never acts on the payload's `agent_id`: a job row whose
/// principal is H1 but whose payload names H2 runs as H1 (the database
/// forced the principal at insert for app sessions; here a privileged
/// fixture wrote a disagreeing payload). The synthesis completes as H1
/// and its ATTRIBUTED_TO edge names H1. Kills: `run` receiving
/// `payload.agent_id` as the acting principal.
#[tokio::test]
async fn the_worker_acts_as_the_queue_principal_never_the_payload() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let h2: Principal = support::principal(a, "h2").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    sqlx::query(
        "UPDATE synthesis_jobs SET payload = jsonb_set(payload, '{agent_id}', to_jsonb($2::text)) WHERE id = $1",
    )
    .bind(s)
    .bind(h2.agent.to_string())
    .execute(a)
    .await
    .unwrap();
    let w = worker(&db, valid_llm(&db, s)).await;
    assert_eq!(w.run_once().await.unwrap(), JobOutcome::Completed(s));
    let attributed: Vec<Uuid> = sqlx::query_scalar(
        "SELECT target_id FROM synthesis_provo_edges WHERE synthesis_id = $1 AND predicate = 'ATTRIBUTED_TO'",
    )
    .bind(s)
    .fetch_all(a)
    .await
    .unwrap();
    assert_eq!(attributed, vec![h1.agent]);
}

/// Backlog 41841f7b: every stage-1 recall the worker performs is
/// audited, and the audit row names the ACTING principal (the job row's
/// `principal_id`, the identity every stage transaction is stamped as). On the
/// worker's unprivileged login, a text-seeded synthesis writes EXACTLY ONE
/// kernel `recall_events` row (`tool = 'engine::recall'`), owned by
/// `(agent_id = H1, owner_group_id = H1's personal group)`, recording the
/// seeds it returned. The payload names H2, so a row naming the payload's
/// agent instead of the queue principal fails here too. Kills: the audit row
/// written agent-less on the unstamped engine pool (refused by
/// `recall_events_tenancy`, zero rows), and the payload's agent as its owner.
#[tokio::test]
async fn a_worker_synthesis_writes_one_recall_audit_row_as_the_acting_principal() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let h2: Principal = support::principal(a, "h2").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    sqlx::query(
        "UPDATE synthesis_jobs SET payload = jsonb_set(payload, '{agent_id}', to_jsonb($2::text)) WHERE id = $1",
    )
    .bind(s)
    .bind(h2.agent.to_string())
    .execute(a)
    .await
    .unwrap();
    let w = worker(&db, valid_llm(&db, s)).await;
    assert_eq!(w.run_once().await.unwrap(), JobOutcome::Completed(s));

    let rows: Vec<(Option<Uuid>, Option<Uuid>, Vec<Uuid>)> = sqlx::query_as(
        "SELECT agent_id, owner_group_id, returned_claim_ids FROM recall_events
          WHERE tool = 'engine::recall' AND query_text = 'origami'",
    )
    .fetch_all(a)
    .await
    .unwrap();
    assert_eq!(
        rows.len(),
        1,
        "one engine recall audit row per worker synthesis: {rows:?}"
    );
    let (agent, owner_group, returned) = &rows[0];
    assert_eq!(*agent, Some(h1.agent), "the row names the acting principal");
    assert_eq!(
        *owner_group,
        Some(h1.personal_group),
        "owned by the acting principal's personal group"
    );
    assert!(
        !returned.is_empty(),
        "the row records the seeds stage 1 recalled"
    );
}

/// Backlog 41841f7b / R-58, the ACTING principal is not the synthesis'
/// author nor its owner group: a TEAM-owned group synthesis authored by the
/// team's admin and run by a writer member H1 writes its one audit row as H1,
/// owned by H1's personal group (not the team, not the author). Kills: the
/// author's or the owner group's viewer passed to stage 1 in place of the
/// job principal's.
#[tokio::test]
async fn the_recall_audit_row_names_the_acting_principal_not_the_author_or_owner_group() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let admin = support::principal(a, "t-admin").await;
    let h1 = support::principal(a, "h1").await;
    let team = support::team_group(a, &admin, &[(h1.agent, "writer")]).await;
    let s = enqueue(a, admin.agent, h1.agent, team, Visibility::Group).await;
    let w = worker(&db, valid_llm(&db, s)).await;
    assert_eq!(w.run_once().await.unwrap(), JobOutcome::Completed(s));
    assert_eq!(status(a, s).await.2, team, "the synthesis is team-owned");

    let rows: Vec<(Option<Uuid>, Option<Uuid>)> = sqlx::query_as(
        "SELECT agent_id, owner_group_id FROM recall_events WHERE tool = 'engine::recall'",
    )
    .fetch_all(a)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![(Some(h1.agent), Some(h1.personal_group))],
        "one row, as the acting writer H1 (author {}, owner group {team})",
        admin.agent
    );
}

/// A job whose payload names ANOTHER synthesis is failed unrun (moved here
/// from the deleted legacy runner's test): the worker acts as job A's row
/// principal on A's owner session, so without the check the stages would
/// run on the payload's synthesis B under A's authority. Job A (H1's
/// synthesis) carries a payload naming B (H2's PUBLIC synthesis, readable by
/// H1): the job ends `failed` with the payload reason, A with it, B keeps its
/// status, and neither gets a derived row. Kills: the worker's payload/job
/// consistency check removed (the job would then end with a stage error or a
/// retry, never this reason).
#[tokio::test]
async fn a_payload_that_names_another_synthesis_is_failed_unrun() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let h2 = support::principal(a, "h2").await;
    let b = support::pending_synthesis(a, &h2, Visibility::Public).await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    sqlx::query(
        "UPDATE synthesis_jobs SET payload = jsonb_set(payload, '{synthesis_id}', to_jsonb($2::text)) WHERE id = $1",
    )
    .bind(s)
    .bind(b.to_string())
    .execute(a)
    .await
    .unwrap();
    let w = worker(&db, valid_llm(&db, s)).await;
    assert_eq!(
        w.run_once().await.unwrap(),
        JobOutcome::Failed {
            job: s,
            reason: "invalid synthesis payload: it names another synthesis".into()
        }
    );
    let (state, err, attempts, rows) = job(a, s).await;
    assert_eq!((state.as_str(), attempts, rows), ("failed", 1, 1));
    assert!(err.unwrap_or_default().contains("names another synthesis"));
    for (id, want) in [(s, "failed"), (b, "pending")] {
        assert_eq!(status(a, id).await.0, want, "{id}");
        assert_eq!(derived(a, id).await, (0, 0, 0, 0), "{id}");
    }
}

/// The in-process writer writes only the synthesis PROV shapes stage 6 plans.
/// The outbox's CHECKs pin each column to its vocabulary; the writer pins the
/// PAIRING: `ATTRIBUTED_TO` naming a claim (both words allowed, the pair
/// never planned) is refused, recorded
/// on the row (one attempt, the reason) and never becomes a kernel edge,
/// while the synthesis' real rows are written. Kills: the shape check
/// removed (the kernel's HTTP route validated relationships; the repository
/// the worker now calls does not).
#[tokio::test]
async fn an_outbox_row_outside_the_prov_shapes_is_refused_not_written() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    let w = worker(&db, valid_llm(&db, s)).await;
    assert_eq!(w.run_once().await.unwrap(), JobOutcome::Completed(s));
    let before = kernel_edges(a, s).await;
    // A claim the synthesis CITES, so the uncited-claim guard keeps the row
    // and only the shape check can refuse it.
    let target: Uuid = sqlx::query_scalar(
        "SELECT member_claim_ids[1] FROM synthesis_clusters WHERE synthesis_id = $1
          ORDER BY cluster_index LIMIT 1",
    )
    .bind(s)
    .fetch_one(a)
    .await
    .expect("a cited claim");
    sqlx::query(
        "INSERT INTO synthesis_provo_edges (synthesis_id, predicate, target_kind, target_id)
         VALUES ($1, 'ATTRIBUTED_TO', 'claim', $2)",
    )
    .bind(s)
    .bind(target)
    .execute(a)
    .await
    .expect("plant a foreign outbox row");

    let r = w.run_worklist(50).await.unwrap();
    assert_eq!((r.edges_written, r.skipped), (0, 1), "{r:?}");
    assert_eq!(kernel_edges(a, s).await, before, "no kernel edge for it");
    let (attempts, err): (i32, Option<String>) = sqlx::query_as(
        "SELECT attempt_count, last_error FROM synthesis_provo_edges
          WHERE synthesis_id = $1 AND predicate = 'ATTRIBUTED_TO' AND target_kind = 'claim'",
    )
    .bind(s)
    .fetch_one(a)
    .await
    .unwrap();
    assert_eq!(attempts, 1);
    assert!(err
        .unwrap_or_default()
        .contains("not a synthesis PROV edge shape"));
}

/// The Reject path on the worker login (the one multi-write path the accept
/// tests never reach): the verifier rejects, and in ONE stamped transaction
/// the parent is marked `rejected`, a refinement child is inserted in the
/// parent's pair and authored by the queue principal, its `REFINES` outbox
/// row names the parent, and its job is queued acting as the same principal.
/// The parent's job is `complete` after one attempt (a rejection is an
/// outcome, not a failure), and the next claim runs the child. Kills: any of
/// those four inserts refused on the application login (the worker would
/// retry every LLM stage to the same refusal and end `failed`), and a child
/// authored or enqueued as anyone but the acting principal.
#[tokio::test]
async fn a_rejected_synthesis_spawns_its_refinement_on_the_worker_login() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Group).await;
    let w = worker(&db, Arc::new(RejectLlm::default())).await;

    assert_eq!(w.run_once().await.expect("run"), JobOutcome::Completed(s));
    assert_eq!(status(a, s).await.0, "rejected");
    let (state, err, attempts, _) = job(a, s).await;
    assert_eq!((state.as_str(), err, attempts), ("complete", None, 1));

    let children: Vec<(Uuid, Uuid, String, Uuid, String)> = sqlx::query_as(
        "SELECT id, agent_id, visibility, owner_group_id, status FROM syntheses
          WHERE parent_synthesis_id = $1",
    )
    .bind(s)
    .fetch_all(a)
    .await
    .unwrap();
    assert_eq!(children.len(), 1, "exactly one refinement child");
    let (child, author, vis, owner, st) = children[0].clone();
    assert_eq!(
        (author, vis.as_str(), owner, st.as_str()),
        (h1.agent, "group", h1.personal_group, "pending"),
        "the child keeps the parent's pair and is authored by the acting principal"
    );
    let refines: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM synthesis_provo_edges
          WHERE synthesis_id = $1 AND predicate = 'REFINES' AND target_kind = 'synthesis' AND target_id = $2",
    )
    .bind(child)
    .bind(s)
    .fetch_one(a)
    .await
    .unwrap();
    assert_eq!(refines, 1);
    let (cstate, cprincipal): (String, Uuid) =
        sqlx::query_as("SELECT state, principal_id FROM synthesis_jobs WHERE id = $1")
            .bind(child)
            .fetch_one(a)
            .await
            .unwrap();
    assert_eq!((cstate.as_str(), cprincipal), ("queued", h1.agent));

    // The next claim runs the child (and, rejected again, refines it once more).
    assert_eq!(
        w.run_once().await.expect("run"),
        JobOutcome::Completed(child)
    );
    assert_eq!(status(a, child).await.0, "rejected");
}

/// Public syntheses the queue ended and nobody has announced yet, oldest first.
async fn unannounced(db: &TestDb, n: usize) -> Vec<Uuid> {
    let a = &db.admin;
    let mut quiet = worker(db, Arc::new(DownLlm)).await;
    quiet.handler.publish_events = false;
    let mut ended = vec![];
    for _ in 0..n {
        let p = support::principal(a, "p").await;
        let s = enqueue(a, p.agent, p.agent, p.personal_group, Visibility::Public).await;
        revoke(a, p.personal_group, p.agent).await;
        assert!(matches!(
            quiet.run_once().await.unwrap(),
            JobOutcome::Failed { job, .. } if job == s
        ));
        ended.push(s);
    }
    assert_eq!(marked(a).await, ended);
    ended
}

/// The jobs whose failure is still to be announced, oldest first.
async fn marked(a: &PgPool) -> Vec<Uuid> {
    sqlx::query_scalar(
        "SELECT id FROM synthesis_jobs WHERE failure_unannounced ORDER BY completed_at, id",
    )
    .fetch_all(a)
    .await
    .unwrap()
}

/// An event that cannot be written for a passing reason is kept for later: with
/// `events` locked past the lock timeout every mark stays, the pass stops at the
/// first one instead of waiting for each, and once the lock is gone each event
/// is published exactly once. On the worker's own pools. Kills: the error
/// swallowed and the mark cleared, or the pass going on after it.
#[tokio::test]
async fn a_failure_is_announced_later_when_events_is_locked() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let ended = unannounced(&db, 3).await;
    let mut w = deployed_worker(&db, Arc::new(DownLlm)).await;
    w.announce_delay = Duration::ZERO;

    let mut lock = a.begin().await.unwrap();
    sqlx::query("LOCK TABLE events IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let ran = tokio::time::timeout(WAIT, w.run_once())
        .await
        .expect("the pass ends");
    assert_eq!(ran.unwrap(), JobOutcome::Idle);
    let waited = started.elapsed();
    // One lock timeout is 10 s; two are 20.
    assert!(
        (Duration::from_secs(9)..Duration::from_secs(18)).contains(&waited),
        "one wait, not one for each mark: {waited:?}"
    );
    assert_eq!(marked(a).await, ended, "every mark is still set");
    lock.rollback().await.unwrap();

    for _ in 0..2 {
        assert_eq!(w.run_once().await.unwrap(), JobOutcome::Idle);
        for s in &ended {
            assert_eq!(failures(a, *s).await.len(), 1, "published once");
        }
    }
    assert_eq!(marked(a).await, Vec::<Uuid>::new());
}

/// An event the database refuses is not tried again, and does not hold back the
/// ones behind it. Kills: a rollback on every error, which would hand out the
/// same mark first for ever.
#[tokio::test]
async fn a_refused_failure_event_does_not_hold_back_the_next() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let ended = unannounced(&db, 2).await;
    for ddl in [
        "CREATE FUNCTION public.test_refuse_event() RETURNS trigger LANGUAGE plpgsql AS \
         $f$ BEGIN RAISE EXCEPTION 'refused by the test'; END $f$"
            .to_string(),
        format!(
            "CREATE TRIGGER test_refuse_event BEFORE INSERT ON events FOR EACH ROW \
             WHEN (NEW.payload ->> 'synthesis_id' = '{}') \
             EXECUTE FUNCTION public.test_refuse_event()",
            ended[0]
        ),
    ] {
        sqlx::query(&ddl).execute(a).await.expect("the refusal");
    }
    let w = worker(&db, Arc::new(DownLlm)).await;
    assert_eq!(w.run_once().await.unwrap(), JobOutcome::Idle);
    assert_eq!(failures(a, ended[0]).await.len(), 0, "refused");
    assert_eq!(failures(a, ended[1]).await.len(), 1, "the next one");
    assert_eq!(marked(a).await, Vec::<Uuid>::new());
}

/// Every `synthesis.failed` insert whose synthesis is not `spared` fails with
/// SQLSTATE `code` on this clone, until [`events_written_again`].
async fn events_fail(a: &PgPool, spared: Uuid, code: &str) {
    sqlx::raw_sql(&format!(
        "CREATE FUNCTION public.fixture_event() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'fixture' USING ERRCODE = '{code}'; END $$;
         CREATE TRIGGER fixture_event BEFORE INSERT ON events FOR EACH ROW
             WHEN (NEW.payload ->> 'synthesis_id' <> '{spared}')
             EXECUTE FUNCTION public.fixture_event();"
    ))
    .execute(a)
    .await
    .expect("plant");
}

async fn events_written_again(a: &PgPool) {
    sqlx::raw_sql("DROP FUNCTION public.fixture_event() CASCADE")
        .execute(a)
        .await
        .expect("unplant");
}

/// An event that meets a schema being changed ends the pass and keeps every
/// mark, however many passes that takes; once the schema is there, each event is
/// published exactly once. Kills: the mark cleared, and a pass that goes on
/// after such a mark.
#[tokio::test]
async fn a_failure_event_waits_for_a_schema_change() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let mut w = worker(&db, Arc::new(DownLlm)).await;
    w.announce_delay = Duration::ZERO;
    for code in ["42P01", "42703", "42883", "0A000"] {
        let ended = unannounced(&db, 3).await;
        // The last one could be written: a pass that got to it would show.
        events_fail(a, ended[2], code).await;
        for _ in 0..3 {
            assert_eq!(w.run_once().await.unwrap(), JobOutcome::Idle);
            assert_eq!(marked(a).await, ended, "{code}: every mark is kept");
            assert_eq!(failures(a, ended[2]).await.len(), 0, "{code}: pass ended");
        }
        events_written_again(a).await;
        for _ in 0..2 {
            assert_eq!(w.run_once().await.unwrap(), JobOutcome::Idle);
            for s in &ended {
                assert_eq!(failures(a, *s).await.len(), 1, "{code}: published once");
            }
        }
        assert_eq!(marked(a).await, Vec::<Uuid>::new(), "{code}");
    }
}

/// No event is lost when more failures wait than one pass announces: 50 go out
/// in the first pass after the schema is there, the rest in the next, each once.
/// Kills: a limit on the marks kept, and a pass with no limit.
#[tokio::test]
async fn every_waiting_failure_event_is_published_however_many() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let ended = unannounced(&db, 52).await;
    events_fail(a, Uuid::nil(), "42703").await;
    let mut w = worker(&db, Arc::new(DownLlm)).await;
    w.announce_delay = Duration::ZERO;
    for _ in 0..2 {
        assert_eq!(w.run_once().await.unwrap(), JobOutcome::Idle);
        assert_eq!(marked(a).await, ended, "every mark is kept");
    }
    events_written_again(a).await;
    assert_eq!(w.run_once().await.unwrap(), JobOutcome::Idle);
    assert_eq!(marked(a).await, ended[50..], "one pass, oldest first");
    for _ in 0..2 {
        assert_eq!(w.run_once().await.unwrap(), JobOutcome::Idle);
    }
    for s in &ended {
        assert_eq!(failures(a, *s).await.len(), 1, "published once");
    }
}

/// Answers every call with text that is not JSON, reported as the CLI provider
/// reports it: the parse error, then the whole answer.
struct ProseLlm;

const PROSE: &str = "claude -p `result` is not JSON: expected value. Raw: PLANTED claim text";

#[async_trait]
impl LlmProvider for ProseLlm {
    fn name(&self) -> &str {
        "prose"
    }
    fn is_active(&self) -> bool {
        true
    }
    fn model_name(&self) -> &str {
        "prose"
    }
    async fn complete_json(&self, _prompt: &str) -> Result<serde_json::Value, LlmError> {
        Err(LlmError::MalformedResponse {
            message: PROSE.into(),
        })
    }
}

/// A run that ends because the model's answers are not JSON logs that and the
/// length of the last one, never the answer. Kills: the provider's message in
/// the error the run ends with.
#[tokio::test]
async fn a_run_that_ends_on_a_malformed_answer_does_not_log_it() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let p = support::principal(a, "p").await;
    let s = enqueue(a, p.agent, p.agent, p.personal_group, Visibility::Public).await;
    sqlx::query("UPDATE synthesis_jobs SET max_attempts = 1 WHERE id = $1")
        .bind(s)
        .execute(a)
        .await
        .unwrap();
    let w = worker(&db, Arc::new(ProseLlm)).await;
    let log = LogCapture::default();
    let _guard = log.install();
    let ran = w.run_once().await.unwrap();
    assert!(matches!(ran, JobOutcome::Failed { job, .. } if job == s));
    let logged = String::from_utf8_lossy(&log.0.lock().unwrap()).into_owned();
    let end = logged
        .lines()
        .find(|l| l.contains("synthesis stage failed"))
        .expect("the end is logged");
    let length = format!("malformed JSON (a message of {} bytes)", PROSE.len());
    assert!(end.contains(&length), "{end}");
    assert!(!logged.contains("PLANTED"), "{logged}");
}

/// Answers every call with the same error.
struct ErrsLlm(MakeError);

type MakeError = fn() -> LlmError;

#[async_trait]
impl LlmProvider for ErrsLlm {
    fn name(&self) -> &str {
        "errs"
    }
    fn is_active(&self) -> bool {
        true
    }
    fn model_name(&self) -> &str {
        "errs"
    }
    async fn complete_json(&self, _: &str) -> Result<serde_json::Value, LlmError> {
        Err(self.0())
    }
}

/// The lines of `log`.
fn lines(log: &LogCapture) -> Vec<String> {
    let bytes = log.0.lock().unwrap();
    let text = String::from_utf8_lossy(&bytes);
    text.lines().map(str::to_owned).collect()
}

/// The one line that says `what`.
fn line<'a>(log: &'a [String], what: &str) -> &'a str {
    let found: Vec<&String> = log.iter().filter(|l| l.contains(what)).collect();
    assert_eq!(found.len(), 1, "{what}: {log:#?}");
    found[0]
}

/// Whatever error a model call ends in, the log says what kind it was and how
/// long its message is, and never quotes the message: not where a call is
/// repeated, not where the run ends. Kills: a provider's words in any of the
/// lines, and a line that says nothing.
#[tokio::test]
async fn the_log_never_quotes_a_model_provider() {
    use episcience_core::synthesis::errors::{REASON_OUTAGE, REASON_PROVIDER, REASON_REFUSED};
    const TEXT: &str = "PLANTED provider words";
    let ended = "synthesis stage failed";
    let cases: [(MakeError, &str, String); 5] = [
        (
            || LlmError::RequestFailed {
                message: TEXT.into(),
            },
            ended,
            REASON_PROVIDER.into(),
        ),
        (
            || LlmError::MissingApiKey {
                provider: TEXT.into(),
            },
            ended,
            REASON_PROVIDER.into(),
        ),
        (
            || LlmError::Refusal {
                message: TEXT.into(),
            },
            ended,
            format!("{REASON_REFUSED} (a message of {} bytes)", TEXT.len()),
        ),
        (
            || LlmError::MalformedResponse {
                message: TEXT.into(),
            },
            ended,
            format!("malformed JSON (a message of {} bytes)", TEXT.len()),
        ),
        (
            || LlmError::NotAvailable(TEXT.into()),
            "the model provider is unavailable synthesis_id=",
            REASON_OUTAGE.into(),
        ),
    ];
    let db = TestDb::fresh().await;
    let a = &db.admin;
    for (error, says, want) in cases {
        let what = format!("{:?}", error());
        let p = support::principal(a, "p").await;
        let s = enqueue(a, p.agent, p.agent, p.personal_group, Visibility::Public).await;
        sqlx::query("UPDATE synthesis_jobs SET max_attempts = 1 WHERE id = $1")
            .bind(s)
            .execute(a)
            .await
            .unwrap();
        let w = worker(&db, Arc::new(ErrsLlm(error))).await;
        let log = LogCapture::default();
        let guard = log.install();
        w.run_once().await.unwrap();
        std::mem::drop(guard);
        let log = lines(&log);
        assert!(line(&log, says).contains(&want), "{what}: {log:#?}");
        if what.starts_with("Malformed") {
            let again = line(&log, "LLM returned malformed JSON; retrying");
            assert!(
                again.contains(&format!("message_len={}", TEXT.len())),
                "{again}"
            );
        }
        assert!(
            !log.iter().any(|l| l.contains("PLANTED")),
            "{what}: {log:#?}"
        );
        // The next case's job is the only one left.
        sqlx::query("UPDATE synthesis_jobs SET state = 'failed'")
            .execute(a)
            .await
            .unwrap();
    }
}

/// The same for a run whose synthesis was deleted while the model was asked.
/// Kills: the provider's words in the line that ends such a run.
#[tokio::test]
async fn the_log_of_a_deleted_synthesis_never_quotes_a_model_provider() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let p = support::principal(a, "p").await;
    let s = enqueue(a, p.agent, p.agent, p.personal_group, Visibility::Public).await;
    let error: MakeError = || LlmError::RequestFailed {
        message: "PLANTED provider words".into(),
    };
    let len = error().to_string().len();
    let (llm, entered, open) = gate(Arc::new(ErrsLlm(error)));
    let w = worker(&db, llm).await;
    let log = LogCapture::default();
    let _guard = log.install();
    let delete = async {
        entered.await.expect("the run reaches the model");
        sqlx::query("UPDATE syntheses SET status = 'deleted' WHERE id = $1")
            .bind(s)
            .execute(a)
            .await
            .unwrap();
        open.send(()).expect("open the gate");
    };
    let (ran, ()) = tokio::join!(w.run_once(), delete);
    ran.unwrap();
    let log = lines(&log);
    assert!(
        line(&log, "no longer live; stopping without a retry")
            .contains(&format!("(a message of {len} bytes)")),
        "{log:#?}"
    );
    assert!(!log.iter().any(|l| l.contains("PLANTED")), "{log:#?}");
}

/// [`TestEmbedder`] whose provider refuses every call, in its own words, once it
/// has answered this many for a narrative.
#[derive(Debug)]
struct RefusedEmbedder(Mutex<u32>);

fn embedding_refused() -> EmbeddingError {
    EmbeddingError::ApiError {
        message: "PLANTED provider body".into(),
        status_code: Some(418),
    }
}

#[async_trait]
impl EmbeddingService for RefusedEmbedder {
    async fn generate(&self, text: &str) -> Result<Vec<f32>, EmbeddingError> {
        {
            let mut left = self.0.lock().unwrap();
            if *left == 0 {
                return Err(embedding_refused());
            }
            *left -= 1;
        }
        TestEmbedder.generate(text).await
    }
    async fn batch_generate(&self, _: &[&str]) -> Result<Vec<Vec<f32>>, EmbeddingError> {
        Err(embedding_refused())
    }
    fn dimension(&self) -> usize {
        TestEmbedder.dimension()
    }
    fn token_usage(&self) -> TokenUsage {
        TestEmbedder.token_usage()
    }
    fn reset_token_usage(&self) {}
    async fn health_check(&self) -> Result<(), EmbeddingError> {
        Err(embedding_refused())
    }
    async fn generate_query(&self, _: &str) -> Result<Vec<f32>, EmbeddingError> {
        Err(embedding_refused())
    }
}

/// A failed embedding call is logged with its HTTP status and without the
/// provider's answer: for the query, for the narrative and for its novelty. Kills:
/// the answer in a line, and the status dropped from one.
#[tokio::test]
async fn the_log_never_quotes_an_embedding_provider() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let p = support::principal(a, "p").await;
    let s = enqueue(a, p.agent, p.agent, p.personal_group, Visibility::Public).await;
    // This skill's novelty backend embeds the narrative a second time.
    sqlx::query("UPDATE syntheses SET skill_name = 'literature' WHERE id = $1")
        .bind(s)
        .execute(a)
        .await
        .unwrap();
    // The second attempt completes: a novelty score is optional.
    for (answered, says) in [(0, "synthesis stage failed"), (1, "stage 7 novelty failed")] {
        let mut w = worker(&db, valid_llm(&db, s)).await;
        w.handler.embedder = Arc::new(RefusedEmbedder(Mutex::new(answered)));
        sqlx::query("UPDATE synthesis_jobs SET scheduled_at = now() WHERE id = $1")
            .bind(s)
            .execute(a)
            .await
            .unwrap();
        let log = LogCapture::default();
        let guard = log.install();
        w.run_once().await.unwrap();
        std::mem::drop(guard);
        let log = lines(&log);
        for says in ["generate_query failed", says] {
            assert!(line(&log, says).contains("HTTP status 418"), "{log:#?}");
        }
        assert!(!log.iter().any(|l| l.contains("PLANTED")), "{log:#?}");
    }
    assert_eq!(told(a, s).await.0, "complete");
}

/// The server logs a query it could not embed as the worker does: the HTTP status and
/// the length of the provider's answer, not its words, for the REST search and for
/// the MCP tool; neither caller is told more. Kills: the answer in either line, and
/// the status dropped from it.
#[tokio::test]
async fn the_servers_log_never_quotes_an_embedding_provider() {
    let db = TestDb::fresh().await;
    let p = support::principal(&db.admin, "p").await;
    let app = support::app_db_for(&db.admin).await;
    let embedder: Arc<dyn EmbeddingService> = Arc::new(RefusedEmbedder(Mutex::new(0)));
    let dir = tempfile::tempdir().expect("dir");
    let rest = axum_test::TestServer::new(episcience_api::create_router(ElnState {
        db: app.clone(),
        record_signer: None,
        blob_dir: dir.path().into(),
        jwt_config: Arc::new(JwtConfig::from_secret(&token::jwt_secret_bytes())),
        max_upload_bytes: 1024,
        embedder: embedder.clone(),
    }))
    .expect("server");
    let mcp = EpiscienceServer::new(app, embedder, dir.path().into(), 1024);
    let mut caller = Extensions::new();
    let auth = AuthContext {
        agent_id: p.agent,
        client_id: Uuid::new_v4(),
        owner_id: None,
        client_type: "human".into(),
        scopes: vec![token::CLAIMS_READ.into()],
        token_jti: None,
        token_exp: None,
    };
    mcp.attach_caller(&mut caller, auth).await.expect("caller");

    let log = LogCapture::default();
    let guard = log.install();
    let answer = rest
        .post("/api/v1/eln/syntheses/search")
        .add_header(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {}", token::mint_test_jwt(p.agent))
                .parse::<axum::http::HeaderValue>()
                .expect("header"),
        )
        .json(&serde_json::json!({"query": "a query"}))
        .await;
    let args = RecallSynthesisArgs {
        query: "a query".into(),
        limit: None,
        min_score: None,
        include_stale: None,
    };
    let told = mcp
        .recall_synthesis(Parameters(args), caller)
        .await
        .expect_err("not embedded");
    std::mem::drop(guard);
    assert_eq!(answer.status_code(), 500);
    assert_eq!(told.message, episcience_api::mcp::errors::TOOL_FAILED);
    let log = lines(&log);
    let said: Vec<&String> = log.iter().filter(|l| l.contains("embed query")).collect();
    assert_eq!(said.len(), 2, "{log:#?}");
    for line in said {
        assert!(
            line.contains("HTTP status 418 (a message of 21 bytes)"),
            "{log:#?}"
        );
    }
    let rest = answer.text();
    assert!(
        !log.iter().chain([&rest]).any(|l| l.contains("PLANTED")),
        "{log:#?} {rest}"
    );
}

/// Writes a stand-in for the `claude` CLI that runs `script`. A child writes it, so
/// that no fork of this process holds it open.
fn write_cli(cli: &std::path::Path, script: &str) {
    let made = std::process::Command::new("sh")
        .args([
            "-c",
            "printf '#!/bin/sh\n%s\n' \"$1\" > \"$2\" && chmod 700 \"$2\"",
            "sh",
            script,
        ])
        .arg(cli)
        .status()
        .expect("sh");
    assert!(made.success());
}

/// Never answers a call.
struct NeverAnswers;

#[async_trait]
impl LlmProvider for NeverAnswers {
    fn name(&self) -> &str {
        "never-answers"
    }
    fn model_name(&self) -> &str {
        "never-answers"
    }
    fn is_active(&self) -> bool {
        true
    }
    async fn complete_json(&self, _prompt: &str) -> Result<serde_json::Value, LlmError> {
        std::future::pending().await
    }
}

/// Kills: the CLI's own words (its error line, which names the account's limit),
/// in the line that reports a usage limit, and the status dropped from it.
#[tokio::test]
async fn the_log_never_quotes_the_cli() {
    let dir = tempfile::tempdir().expect("dir");
    let (cli, envelope) = (dir.path().join("cli"), dir.path().join("envelope"));
    let provider = ClaudeCliProvider::from_lookup(|name| {
        (name == "EPISCIENCE_CLAUDE_BIN").then(|| cli.display().to_string())
    });
    write_cli(
        &cli,
        &format!(
            "cat '{}'; echo 'PLANTED stderr' >&2; exit 1",
            envelope.display()
        ),
    );
    let reply = |status: Option<u16>| {
        serde_json::json!({
            "type": "result", "subtype": "success", "is_error": true,
            "api_error_status": status, "terminal_reason": "api_error",
            "result": "PLANTED result",
        })
        .to_string()
    };
    for (out, says) in [
        (reply(Some(429)), "status=429"),
        (reply(Some(529)), "API status 529"),
        (reply(None), "no API connection"),
        (String::new(), "exit status: 1"),
    ] {
        std::fs::write(&envelope, out).unwrap();
        log_to_captures();
        let log = LogCapture::default();
        let guard = log.install();
        provider.complete_json("q").await.expect_err("an error");
        std::mem::drop(guard);
        let log = lines(&log);
        line(&log, says);
        assert!(!log.iter().any(|l| l.contains("PLANTED")), "{log:#?}");
    }
}

/// Each way an answer can be malformed is in the log, in this program's words and
/// once per call. Kills: a reason left out, one reason for all, the tag not named,
/// and the model's text or key logged with it.
#[tokio::test]
async fn the_log_tells_what_is_malformed_in_a_cli_answer() {
    let dir = tempfile::tempdir().expect("dir");
    let (cli, answer) = (dir.path().join("cli"), dir.path().join("answer"));
    let provider = ClaudeCliProvider::from_lookup(|name| {
        (name == "EPISCIENCE_CLAUDE_BIN").then(|| cli.display().to_string())
    });
    write_cli(&cli, &format!("cat '{}'", answer.display()));
    let envelope = |key: &str, value: serde_json::Value| {
        let mut e = serde_json::json!({"type": "result", "subtype": "success", "is_error": false});
        e[key] = value;
        e.to_string()
    };
    for (out, says) in [
        ("PLANTED line".to_string(), "no JSON envelope"),
        (
            envelope("other", "PLANTED".into()),
            "missing string `result`",
        ),
        (
            envelope("result", "PLANTED prose".into()),
            "is not JSON: expected value at line 1",
        ),
        (
            envelope(
                "structured_output",
                serde_json::json!({"PLANTED key": "PLANTED </parameter> text"}),
            ),
            "tool-call markup (</parameter>)",
        ),
        (
            envelope(
                "structured_output",
                serde_json::json!({"k": "PLANTED </invoke>"}),
            ),
            "tool-call markup (</invoke>)",
        ),
    ] {
        std::fs::write(&answer, out).unwrap();
        let log = LogCapture::default();
        let guard = log.install();
        let e = provider.complete_json("q").await.expect_err("an error");
        std::mem::drop(guard);
        assert!(matches!(e, LlmError::MalformedResponse { .. }), "{e:?}");
        let log = lines(&log);
        assert!(
            line(&log, "a claude -p answer is malformed").contains(says),
            "{log:#?}"
        );
        assert!(!log.iter().any(|l| l.contains("PLANTED")), "{log:#?}");
    }
}

/// The one line about a failed model API call, from a call of `inner` cut off after
/// `limit`.
async fn api_failure_line(inner: impl LlmProvider, limit: Duration) -> String {
    let log = LogCapture::default();
    let guard = log.install();
    TimeLimited::new(inner, limit)
        .complete_json("q")
        .await
        .expect_err("an error");
    std::mem::drop(guard);
    let log = lines(&log);
    assert!(!log.iter().any(|l| l.contains("PLANTED")), "{log:#?}");
    line(&log, "a model API call failed").to_string()
}

/// The log tells a model API call that got no answer in time from one that never
/// reached the provider, and both from a refused one. Kills: the kind left out, the
/// same kind for two of them, and the message logged.
#[tokio::test]
async fn the_log_tells_why_a_model_api_call_failed() {
    let says = api_failure_line(NeverAnswers, Duration::from_millis(50)).await;
    assert!(says.contains("kind=\"timed out\""), "{says}");
    let cases: [(MakeError, &str); 3] = [
        (
            || LlmError::RequestFailed {
                message: "HTTP request failed: PLANTED url".into(),
            },
            "kind=\"no response\"",
        ),
        (
            || LlmError::RequestFailed {
                message: "API returned HTTP 529 PLANTED: PLANTED".into(),
            },
            "kind=\"refused\" limit_secs=60 http_status=529",
        ),
        (
            || LlmError::RequestFailed {
                message: "PLANTED no answer after 60s".into(),
            },
            "kind=\"other\"",
        ),
    ];
    for (error, want) in cases {
        let says = api_failure_line(ErrsLlm(error), Duration::from_secs(60)).await;
        assert!(says.contains(want), "{says}");
    }
}

/// A run whose failure event cannot be written yet leaves the failure to the
/// queue, which ends the synthesis with the job; the event is published once,
/// after the database is ready again. The job keeps the run's reason. An event
/// the database refuses does not change how the run ends. Kills: the event
/// dropped for a passing reason, and the failure taken back for a lasting one.
#[tokio::test]
async fn a_failed_runs_event_that_cannot_be_written_yet_is_published_later() {
    use episcience_core::synthesis::errors::REASON_PROVIDER;
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let mut w = worker(&db, Arc::new(DownLlm)).await;
    w.announce_delay = Duration::ZERO;
    let ended = "the job ended before the synthesis was finished";
    for (code, kept) in [("40001", true), ("42703", true), ("23514", false)] {
        let p = support::principal(a, "p").await;
        let s = enqueue(a, p.agent, p.agent, p.personal_group, Visibility::Public).await;
        sqlx::query("UPDATE synthesis_jobs SET max_attempts = 1 WHERE id = $1")
            .bind(s)
            .execute(a)
            .await
            .unwrap();
        events_fail(a, Uuid::nil(), code).await;
        let ran = w.run_once().await.unwrap();
        assert!(matches!(ran, JobOutcome::Failed { job, .. } if job == s));
        let (status, reason, _) = told(a, s).await;
        assert_eq!(status, "failed", "{code}");
        assert_eq!(reason.as_deref() == Some(ended), kept, "{code}: {reason:?}");
        let last_error = job(a, s).await.1.expect("the run's reason");
        assert!(last_error.contains(REASON_PROVIDER), "{code}: {last_error}");
        assert_eq!(
            marked(a).await,
            if kept { vec![s] } else { vec![] },
            "{code}"
        );

        events_written_again(a).await;
        for _ in 0..2 {
            assert_eq!(w.run_once().await.unwrap(), JobOutcome::Idle);
            assert_eq!(failures(a, s).await.len(), usize::from(kept), "{code}");
        }
        assert_eq!(marked(a).await, Vec::<Uuid>::new(), "{code}");
    }
}

/// After a pass that failed, a worker and its clones announce nothing until the
/// pause ends, so an error that lasts is logged once a pause, not at every
/// claim; then they try again. Kills: no pause, a pause of one clone only, and a
/// pause that does not end.
#[tokio::test]
async fn announcing_pauses_after_a_pass_that_failed() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let ended = unannounced(&db, 1).await;
    events_fail(a, Uuid::nil(), "42703").await;
    let log = LogCapture::default();
    let _guard = log.install();
    let warnings = || {
        String::from_utf8_lossy(&log.0.lock().unwrap())
            .matches("a failed synthesis was not announced")
            .count()
    };
    let w = worker(&db, Arc::new(DownLlm)).await;
    let clone = w.clone();
    for w in [&w, &clone, &w] {
        assert_eq!(w.run_once().await.unwrap(), JobOutcome::Idle);
        assert_eq!(warnings(), 1, "tried once");
    }

    let mut brief = worker(&db, Arc::new(DownLlm)).await;
    brief.announce_delay = Duration::from_millis(200);
    assert_eq!(brief.run_once().await.unwrap(), JobOutcome::Idle);
    assert_eq!(warnings(), 2);
    events_written_again(a).await;
    assert_eq!(w.run_once().await.unwrap(), JobOutcome::Idle);
    assert_eq!(marked(a).await, ended, "still paused");
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(brief.run_once().await.unwrap(), JobOutcome::Idle);
    assert_eq!(failures(a, ended[0]).await.len(), 1, "after the pause");
}

/// The retry call fails for a reason that is not "the attempts are used": the
/// job is not ended for it. It stays under its claim, nothing is said about the
/// synthesis, and once the lease is out it runs again and completes, or, if
/// that was its last attempt, the claim ends it with one event and says only
/// that no result was recorded in time: this worker was not cut off. Kills: every
/// failure of the call read as the end of the attempts, and a cause the claim
/// does not know.
#[tokio::test]
async fn a_retry_call_that_fails_does_not_end_the_job() {
    for (code, attempts) in [("42P01", 3), ("42703", 3), ("0A000", 3), ("42703", 1)] {
        let what = format!("{code}, {attempts} attempts");
        let db = TestDb::fresh().await;
        let a = &db.admin;
        let h1 = support::principal(a, "h1").await;
        let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
        sqlx::query("UPDATE synthesis_jobs SET max_attempts = $2 WHERE id = $1")
            .bind(s)
            .bind(attempts)
            .execute(a)
            .await
            .unwrap();
        sqlx::raw_sql(&format!(
            "ALTER FUNCTION public.episcience_queue_retry(uuid, uuid, interval, text)
                 RENAME TO fixture_retry;
             CREATE FUNCTION public.episcience_queue_retry(uuid, uuid, interval, text)
                 RETURNS void LANGUAGE plpgsql AS
                 $$ BEGIN RAISE EXCEPTION 'fixture' USING ERRCODE = '{code}'; END $$;
             GRANT EXECUTE ON FUNCTION
                 public.episcience_queue_retry(uuid, uuid, interval, text) TO PUBLIC;"
        ))
        .execute(a)
        .await
        .expect("plant");
        next_call_fails(a, READABLE_TEAMS, "40001").await;
        let w = worker(&db, valid_llm(&db, s)).await;

        let e = w.run_once().await.expect_err("the call's own error");
        let got = e.as_database_error().and_then(|d| d.code());
        assert_eq!(got.as_deref(), Some(code), "{what}");
        let (state, _, used, _) = job(a, s).await;
        assert_eq!((state.as_str(), used), ("running", 1), "{what}");
        assert_eq!(told(a, s).await, ("pending".into(), None, vec![]), "{what}");

        run_out_lease(a, s).await;
        let next = w.run_once().await.unwrap();
        if attempts > 1 {
            assert_eq!(next, JobOutcome::Completed(s), "{what}");
        } else {
            assert_eq!(next, JobOutcome::Idle, "{what}");
            let (row, reason, announced) = told(a, s).await;
            assert_eq!(row, "failed", "{what}");
            assert_eq!(reason.as_deref(), Some(NO_RESULT), "{what}");
            let last_error = "the claim of the last attempt ran out with no result recorded";
            assert_eq!(job(a, s).await.1.as_deref(), Some(last_error), "{what}");
            assert_eq!(announced, ["synthesis.failed"], "{what}");
        }
    }
}

/// Always answers with the same summary.
struct CitesLlm(&'static str);

#[async_trait]
impl LlmProvider for CitesLlm {
    fn name(&self) -> &str {
        "cites"
    }
    fn is_active(&self) -> bool {
        true
    }
    fn model_name(&self) -> &str {
        "cites"
    }
    async fn complete_json(&self, _: &str) -> Result<serde_json::Value, LlmError> {
        Ok(serde_json::json!({"title": "t", "summary": self.0}))
    }
}

/// A shortened id the model wrote, that is no member's, fails the synthesis with
/// a fixed reason on its row, its job and its event. Kills: the model's token in
/// any of them.
#[tokio::test]
async fn a_shortened_citation_is_recorded_with_a_fixed_reason() {
    use episcience_core::synthesis::errors::REASON_CITATION;
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h1 = support::principal(a, "h1").await;
    let s = enqueue(a, h1.agent, h1.agent, h1.personal_group, Visibility::Public).await;
    sqlx::query("UPDATE synthesis_jobs SET max_attempts = 1 WHERE id = $1")
        .bind(s)
        .execute(a)
        .await
        .unwrap();
    let w = worker(&db, Arc::new(CitesLlm("Seen in [1a2b3c4d]."))).await;
    let of_the_job = format!("job processing failed: {REASON_CITATION}");
    let failed = JobOutcome::Failed {
        job: s,
        reason: of_the_job.clone(),
    };
    assert_eq!(w.run_once().await.unwrap(), failed);
    assert_eq!(job(a, s).await.1, Some(of_the_job));
    assert_eq!(told(a, s).await.1.as_deref(), Some(REASON_CITATION));
    let events = failures(a, s).await;
    assert_eq!(events[0].1["failure_reason"], REASON_CITATION);
}
