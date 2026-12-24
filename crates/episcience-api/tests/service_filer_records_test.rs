//! A non-interactive SERVICE FILER writes one experiment's EpiScience records
//! over REST as its own agent, into its operator's team (backlog c4cad28e;
//! the identity `docs/experiment-filer.md` describes). The kernel half, from
//! the client's first token to a claim with evidence, is the kernel's
//! `crates/epigraph-api/tests/service_filer_identity.rs`.
//!
//! The filer is an UNLINKED `service` OAuth client on the kernel's
//! author-binding allowlist. An operator link would make it an operated
//! agent, which EpiScience refuses on every request
//! (`t_a6_an_operated_principal_is_refused_on_rest_and_mcp`).
//!
//! The kernel's own verbs set every identity up, the operator binding is
//! ARMED, and the server runs on the application login, so the writes meet
//! the checks a deployment has. The token is minted here in the kernel's
//! shape: this repository runs no token endpoint.
//!
//! Not covered here: a run recorded as `public` (this one is kept to the
//! team), and reporting the workflow outcome, which is a kernel route.

#[path = "../../episcience-db/tests/support/mod.rs"]
mod testdb;
#[path = "support/token.rs"]
mod token;

use std::sync::Arc;

use axum::http::header::{HeaderName, HeaderValue, AUTHORIZATION};
use axum::http::StatusCode;
use axum_test::multipart::{MultipartForm, Part};
use axum_test::{TestResponse, TestServer};
use epigraph_embeddings::{EmbeddingConfig, EmbeddingService, MockProvider};
use episcience_api::middleware::JwtConfig;
use episcience_api::state::ElnState;
use episcience_db::RecordSigner;
use serde_json::{json, Value};
use sqlx::PgPool;
use testdb::{human_operator, principal, Principal, TestDb};
use token::{jwt_secret_bytes, mint, TokenSpec};
use uuid::Uuid;

/// The scopes the kernel's documentation gives a filer. No admin scope.
const FILER_SCOPES: [&str; 4] = [
    "claims:read",
    "claims:write",
    "evidence:write",
    "edges:write",
];

/// The REST server as the binary builds it, on the application login.
async fn rest(pool: &PgPool, blob_dir: &std::path::Path) -> (TestServer, RecordSigner) {
    let db = testdb::app_db_for(pool).await;
    let signer = testdb::record_signer(&db).await.expect("the server's key");
    let embedder: Arc<dyn EmbeddingService> =
        Arc::new(MockProvider::new(EmbeddingConfig::openai(1536)));
    let server = TestServer::new(episcience_api::create_router(ElnState {
        db,
        record_signer: Some(signer.clone()),
        blob_dir: blob_dir.to_path_buf(),
        jwt_config: Arc::new(JwtConfig::from_secret(&jwt_secret_bytes())),
        max_upload_bytes: 64 * 1024,
        embedder,
    }))
    .expect("build TestServer");
    (server, signer)
}

/// A registered human operator.
async fn operator(pool: &PgPool, label: &str) -> Principal {
    let h = principal(pool, label).await;
    assert!(human_operator(pool, &h).await, "the kernel has a registry");
    h
}

/// A team group `admin` administers, made by the kernel's own verb.
async fn team(pool: &PgPool, name: &str, admin: &Principal) -> Uuid {
    sqlx::query_scalar("SELECT public.epigraph_create_team_group($1, $2, 'filer fixture')")
        .bind(name)
        .bind(admin.agent)
        .fetch_one(pool)
        .await
        .expect("create the team")
}

/// An unlinked service filer for the human `h`, writer of `g` only.
struct Filer {
    client: Uuid,
    agent: Uuid,
}

/// The operator's steps, in their documented order: the service client and its
/// agent, the allowance naming `h`, then the writer membership of `g` (which
/// the kernel refuses to an agent that belongs to no human yet).
async fn filer(pool: &PgPool, h: &Principal, g: Uuid) -> Filer {
    let agent = principal(pool, "filer").await.agent;
    sqlx::query("UPDATE public.agents SET agent_type = 'service' WHERE id = $1")
        .bind(agent)
        .execute(pool)
        .await
        .expect("a service agent");
    let client: Uuid = sqlx::query_scalar(
        "INSERT INTO public.oauth_clients \
           (client_id, client_name, client_type, allowed_scopes, granted_scopes, status, \
            agent_id, legal_entity_name, legal_contact_email) \
         VALUES ($1, 'service filer', 'service', $2, $2, 'active', $3, 'Fixture Org', \
                 'fixture@example.invalid') RETURNING id",
    )
    .bind(format!("fixture-filer-{}", agent.simple()))
    .bind(FILER_SCOPES.map(String::from).to_vec())
    .bind(agent)
    .fetch_one(pool)
    .await
    .expect("the service client");
    let binding: String = sqlx::query_scalar(
        "SELECT effective_binding \
           FROM public.epigraph_allow_author_binding_client($1, $2, 'filer fixture')",
    )
    .bind(client)
    .bind(h.agent)
    .fetch_one(pool)
    .await
    .expect("allow the client");
    assert_eq!(binding, "client_allowlist");
    sqlx::query("SELECT 1 FROM public.epigraph_team_group_add_member($1, $2, 'writer', 'filer')")
        .bind(g)
        .bind(agent)
        .execute(pool)
        .await
        .expect("the filer joins the team");
    Filer { client, agent }
}

impl Filer {
    fn bearer(&self) -> (HeaderName, HeaderValue) {
        let token = mint(&TokenSpec {
            sub: Some(self.client),
            scopes: FILER_SCOPES.map(String::from).to_vec(),
            client_type: "service".to_string(),
            ..TokenSpec::valid(self.agent)
        });
        (
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).expect("bearer"),
        )
    }

    async fn post(&self, server: &TestServer, path: &str, body: &Value) -> TestResponse {
        let (n, v) = self.bearer();
        server.post(path).add_header(n, v).json(body).await
    }

    /// Upload one small file to `sample`, naming `uploader` if given.
    async fn upload(
        &self,
        server: &TestServer,
        sample: Uuid,
        uploader: Option<Uuid>,
    ) -> TestResponse {
        let mut form = MultipartForm::new()
            .add_part(
                "file",
                Part::bytes(b"frame,energy\n0,-1.5\n".to_vec())
                    .file_name("energy.csv")
                    .mime_type("text/csv"),
            )
            .add_text("sample_id", sample.to_string());
        if let Some(u) = uploader {
            form = form.add_text("uploader_id", u.to_string());
        }
        let (n, v) = self.bearer();
        server
            .post("/api/v1/eln/blobs")
            .add_header(n, v)
            .multipart(form)
            .await
    }
}

fn id(body: &Value, field: &str) -> Uuid {
    body[field]
        .as_str()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("{field} in {body}"))
}

/// `(author, owner group, visibility)` of one row, read on the admin pool.
async fn row(pool: &PgPool, sql: &'static str, id: Uuid) -> (Uuid, Uuid, String) {
    sqlx::query_as(sql)
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
}

/// `(samples, blobs, claims, evidence)`, whole tables.
async fn totals(pool: &PgPool) -> (i64, i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM samples), (SELECT count(*) FROM blobs), \
                (SELECT count(*) FROM claims), (SELECT count(*) FROM evidence)",
    )
    .fetch_one(pool)
    .await
    .expect("totals")
}

/// A run record for `group`, kept to the group.
fn run(group: Uuid, name: &str) -> Value {
    json!({
        "workflow_id": Uuid::now_v7(),
        "canonical_name": name,
        "started_at": "2026-01-02T03:04:05Z",
        "owner_group_id": group,
        "visibility": "group",
    })
}

/// The whole record: the run sample, a file and a signed observation with its
/// evidence are the filer's and the team's. Then nothing is written when the
/// filer names its human as the author, or files into a team of that human it
/// is no member of.
///
/// Kills: an author taken from anything but the token's agent (the operator,
/// the server's signing agent, a body field), and a record owned by the
/// filer's personal group or by a group outside its membership.
#[tokio::test]
async fn an_allowlisted_service_filer_files_a_run_as_itself_into_its_team() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h = operator(a, "filer-operator").await;
    let g = team(a, "filer target", &h).await;
    let other = team(a, "another team of the operator", &h).await;
    let f = filer(a, &h, g).await;
    let armed: bool =
        sqlx::query_scalar("SELECT armed_now FROM public.epigraph_arm_operator_binding()")
            .fetch_one(a)
            .await
            .expect("arm the binding");
    assert!(armed, "CALIBRATION: this call armed the binding");
    let (links, human): (i64, Option<Uuid>) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM public.operator_links WHERE agent_id = $1), \
                public.epigraph_human_of($1, true)",
    )
    .bind(f.agent)
    .fetch_one(a)
    .await
    .expect("the filer's binding");
    assert_eq!((links, human), (0, Some(h.agent)), "unlinked, for H");

    let blobs = tempfile::TempDir::new().expect("blob dir");
    let (srv, signer) = rest(a, blobs.path()).await;
    let mine = (f.agent, g, "group".to_string());

    let r = f
        .post(&srv, "/api/v1/eln/workflow_runs", &run(g, "campaign"))
        .await;
    assert_eq!(r.status_code(), StatusCode::CREATED, "{}", r.text());
    let sample = id(&r.json(), "sample_id");
    let sql = "SELECT prepared_by, owner_group_id, visibility::text FROM samples WHERE id = $1 \
                AND sample_type = 'workflow_run'";
    assert_eq!(row(a, sql, sample).await, mine, "the run sample");

    let r = f.upload(&srv, sample, None).await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    let blob = id(&r.json(), "id");
    let sql = "SELECT uploader_id, owner_group_id, visibility::text FROM blobs WHERE id = $1";
    assert_eq!(row(a, sql, blob).await, mine, "the blob");
    let on: Option<Uuid> = sqlx::query_scalar("SELECT sample_id FROM blobs WHERE id = $1")
        .bind(blob)
        .fetch_one(a)
        .await
        .expect("the blob's sample");
    assert_eq!(on, Some(sample));

    let observations = format!("/api/v1/eln/samples/{sample}/observations");
    let observation = json!({"content": "the run converged", "relationship": "measurement"});
    let r = f.post(&srv, &observations, &observation).await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    let body: Value = r.json();
    let (claim, evidence) = (id(&body, "claim_id"), id(&body, "evidence_id"));
    let sql = "SELECT agent_id, owner_group_id, visibility::text FROM claims WHERE id = $1";
    assert_eq!(row(a, sql, claim).await, mine, "the claim");
    let (of, raw, owner, visibility): (Uuid, String, Uuid, String) = sqlx::query_as(
        "SELECT claim_id, raw_content, owner_group_id, visibility::text FROM evidence \
          WHERE id = $1",
    )
    .bind(evidence)
    .fetch_one(a)
    .await
    .expect("the evidence row");
    assert_eq!(
        (of, owner, visibility.as_str()),
        (claim, g, "group"),
        "the evidence"
    );
    let raw: Value = serde_json::from_str(&raw).expect("an observation statement");
    assert_eq!(raw["observed_by"], json!(f.agent), "{raw}");
    assert_eq!(raw["sample_id"], json!(sample), "{raw}");
    // The server signs both rows. Its key is no author.
    let signers: Vec<Option<Uuid>> = sqlx::query_scalar(
        "SELECT signer_id FROM claims WHERE id = $1 AND signature IS NOT NULL \
         UNION ALL \
         SELECT signer_id FROM evidence WHERE id = $2 AND signature IS NOT NULL",
    )
    .bind(claim)
    .bind(evidence)
    .fetch_all(a)
    .await
    .expect("the signers");
    assert_eq!(signers, vec![Some(signer.agent_id()); 2], "both signed");
    assert_ne!(signer.agent_id(), f.agent);

    // Refusals, each leaving every table as it was. Naming the filer itself
    // (or nobody, above) is accepted; naming its human is not.
    let before = totals(a).await;
    let mut as_human = run(g, "as the human");
    as_human["prepared_by"] = json!(h.agent);
    let r = f.post(&srv, "/api/v1/eln/workflow_runs", &as_human).await;
    assert_eq!(r.status_code(), StatusCode::FORBIDDEN, "{}", r.text());
    assert!(r.text().contains("prepared_by"), "{}", r.text());
    let r = f.upload(&srv, sample, Some(h.agent)).await;
    assert_eq!(r.status_code(), StatusCode::FORBIDDEN, "{}", r.text());
    assert!(r.text().contains("uploader_id"), "{}", r.text());
    let r = f
        .post(
            &srv,
            &observations,
            &json!({"content": "as the human", "agent_id": h.agent}),
        )
        .await;
    assert_eq!(r.status_code(), StatusCode::FORBIDDEN, "{}", r.text());
    assert!(r.text().contains("agent_id"), "{}", r.text());
    let r = f
        .post(&srv, "/api/v1/eln/workflow_runs", &run(other, "elsewhere"))
        .await;
    assert_eq!(r.status_code(), StatusCode::FORBIDDEN, "{}", r.text());
    assert!(r.text().contains("owner_group_id"), "{}", r.text());
    assert_eq!(totals(a).await, before, "a refusal writes nothing");
}
