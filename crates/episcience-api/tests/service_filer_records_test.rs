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
//! Also here: who owns an observation of a `public` sample, for the filer and
//! for writers without its team, and its evidence when the text is already a
//! public claim, the answer to each refusal of the kernel's operator binding,
//! and the answer while another writer holds the lock of the same text.
//!
//! Not covered here: reporting the workflow outcome, which is a kernel route.

#[path = "support/mcp_http.rs"]
mod mcp_http;
#[path = "../../episcience-db/tests/support/mod.rs"]
mod testdb;
#[path = "support/token.rs"]
mod token;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::http::header::{HeaderName, HeaderValue, AUTHORIZATION};
use axum::http::StatusCode;
use axum_test::multipart::{MultipartForm, Part};
use axum_test::{TestResponse, TestServer};
use epigraph_core::TenancyDecl;
use epigraph_embeddings::{EmbeddingConfig, EmbeddingService, MockProvider};
use episcience_api::auth::tenancy::observation_decl;
use episcience_api::errors::{
    OPERATOR_LINK_REQUIRED, OPERATOR_SCOPE_REFUSED, ROLE_HOLDER_REQUIRED, TRY_AGAIN,
};
use episcience_api::middleware::JwtConfig;
use episcience_api::state::ElnState;
use episcience_db::{RecordSigner, SampleRepository};
use mcp_http::{bearer_auth, start_mcp, McpClient};
use serde_json::{json, Value};
use sqlx::PgPool;
use testdb::{human_operator, principal, Principal, TestDb};
use token::{jwt_secret_bytes, mcp_jwt, mint, mint_test_jwt, TokenSpec};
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

/// Arm the kernel's operator binding on this clone.
async fn arm(pool: &PgPool) {
    let armed: bool =
        sqlx::query_scalar("SELECT armed_now FROM public.epigraph_arm_operator_binding()")
            .fetch_one(pool)
            .await
            .expect("arm the binding");
    assert!(armed, "CALIBRATION: this call armed the binding");
}

/// A new role whose holder writes in `group`, by the kernel's own verb. The
/// binding's id.
async fn writer_role(pool: &PgPool, role: &str, group: Uuid) -> Uuid {
    sqlx::query_scalar(
        "SELECT public.epigraph_define_group_role($1, 'fixture role', $2, 'writer', \
                                                  'holder_only'::text, 'filer fixture')",
    )
    .bind(role)
    .bind(group)
    .fetch_one(pool)
    .await
    .expect("define the role")
}

/// `holder` holds `role` from a few seconds ago on.
async fn grant_role(pool: &PgPool, role: &str, holder: Uuid) {
    sqlx::query(
        "SELECT public.epigraph_grant_role($1, $2, now() - interval '5 seconds', NULL, NULL, \
                                           'filer fixture')",
    )
    .bind(role)
    .bind(holder)
    .execute(pool)
    .await
    .expect("grant the role");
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
    arm(a).await;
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

/// Post an observation on `sample` as `agent` over REST.
async fn rest_observe(srv: &TestServer, agent: Uuid, sample: Uuid, content: &str) -> TestResponse {
    srv.post(&format!("/api/v1/eln/samples/{sample}/observations"))
        .add_header(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", mint_test_jwt(agent))).expect("bearer"),
        )
        .json(&json!({ "content": content }))
        .await
}

/// The JSON-RPC answer to the same observation over MCP.
async fn mcp_observe(mcp: SocketAddr, agent: Uuid, sample: Uuid, content: &str) -> Value {
    let mut client = McpClient::new(mcp, Some(mcp_jwt(agent)));
    assert!(client.initialize().await.is_success());
    client
        .call_tool(
            "add_observation",
            json!({"sample_id": sample, "content": content}),
        )
        .await
        .body
        .expect("a JSON-RPC body")
}

/// Both servers on `pool`'s database.
async fn servers(pool: &PgPool, blob_dir: &std::path::Path) -> (TestServer, SocketAddr) {
    let (srv, _) = rest(pool, blob_dir).await;
    let mcp = start_mcp(
        pool.clone(),
        blob_dir.to_path_buf(),
        bearer_auth(&jwt_secret_bytes()),
    )
    .await;
    (srv, mcp)
}

/// A public sample `by` prepared, owned by `group`, put there on the admin
/// pool so that no route under test decides its owner.
async fn public_sample(pool: &PgPool, by: Uuid, group: Uuid) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO samples (id, name, sample_type, prepared_by, content_hash, owner_group_id, \
                              visibility) \
         VALUES ($1, 'public fixture', 'chemical', $2, $3, $4, 'public')",
    )
    .bind(id)
    .bind(by)
    .bind(id.as_bytes().repeat(2))
    .bind(group)
    .execute(pool)
    .await
    .expect("a public sample");
    id
}

/// The claim, its evidence and the edge between them are all `public`; the
/// claim is `author`'s, and the claim and its evidence belong to `owner`. The
/// edge belongs to `edge_owner`: the kernel gives a public edge to its
/// writer's personal group (the world group if the writer has none live),
/// whatever its ends are owned by.
async fn assert_public_observation(
    pool: &PgPool,
    recorded: &Value,
    author: Uuid,
    owner: Uuid,
    edge_owner: Uuid,
) {
    let (claim, evidence) = (id(recorded, "claim_id"), id(recorded, "evidence_id"));
    let sql = "SELECT agent_id, owner_group_id, visibility::text FROM claims WHERE id = $1";
    let public = "public".to_string();
    assert_eq!(
        row(pool, sql, claim).await,
        (author, owner, public.clone()),
        "the claim"
    );
    let sql = "SELECT claim_id, owner_group_id, visibility::text FROM evidence WHERE id = $1";
    assert_eq!(
        row(pool, sql, evidence).await,
        (claim, owner, public.clone()),
        "the evidence"
    );
    let sql = "SELECT target_id, owner_group_id, visibility::text FROM edges WHERE source_id = $1";
    assert_eq!(
        row(pool, sql, evidence).await,
        (claim, edge_owner, public),
        "the edge"
    );
}

/// `agent`'s observation of `sample` is refused with `text` on both surfaces:
/// 403 over REST, a caller error over MCP. Nothing is written.
async fn assert_refused(
    pool: &PgPool,
    (srv, mcp): (&TestServer, SocketAddr),
    agent: Uuid,
    sample: Uuid,
    text: &str,
) {
    let before = totals(pool).await;
    let r = rest_observe(srv, agent, sample, "refused over rest").await;
    assert_eq!(r.status_code(), StatusCode::FORBIDDEN, "{}", r.text());
    assert_eq!(r.json::<Value>(), json!({ "error": text }));
    let body = mcp_observe(mcp, agent, sample, "refused over mcp").await;
    assert_eq!(body["error"]["code"], json!(-32602), "{body}");
    assert_eq!(body["error"]["message"], json!(text), "{body}");
    assert_eq!(totals(pool).await, before, "a refusal writes nothing");
}

/// `agent` observes `sample` over REST and over MCP; each time the claim and
/// its evidence are public and `team`'s, and the edge `edge_owner`'s.
async fn observe_for_the_team(
    pool: &PgPool,
    (srv, mcp): (&TestServer, SocketAddr),
    agent: Uuid,
    sample: Uuid,
    team: Uuid,
    edge_owner: Uuid,
) {
    let r = rest_observe(srv, agent, sample, "seen over rest").await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    assert_public_observation(pool, &r.json(), agent, team, edge_owner).await;

    let body = mcp_observe(mcp, agent, sample, "seen over mcp").await;
    let text = body["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("a tool result: {body}"));
    let recorded: Value = serde_json::from_str(text).expect("the tool's JSON");
    assert_public_observation(pool, &recorded, agent, team, edge_owner).await;
}

/// On an armed database the filer observes a PUBLIC run of its team, over
/// REST and over MCP: the claim and its evidence are public and the team's.
///
/// Kills: a public observation owned by the author's default group.
#[tokio::test]
async fn an_observation_of_a_teams_public_run_belongs_to_the_team() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h = operator(a, "filer-operator").await;
    let g = team(a, "public target", &h).await;
    let f = filer(a, &h, g).await;
    let own = testdb::personal_group_of(a, f.agent).await;
    arm(a).await;
    let blobs = tempfile::TempDir::new().expect("blob dir");
    let (srv, mcp) = servers(a, blobs.path()).await;

    let mut open = run(g, "public campaign");
    open["visibility"] = json!("public");
    let r = f.post(&srv, "/api/v1/eln/workflow_runs", &open).await;
    assert_eq!(r.status_code(), StatusCode::CREATED, "{}", r.text());
    let sample = id(&r.json(), "sample_id");
    let sql = "SELECT prepared_by, owner_group_id, visibility::text FROM samples WHERE id = $1";
    assert_eq!(
        row(a, sql, sample).await,
        (f.agent, g, "public".to_string()),
        "CALIBRATION: a public sample of the team"
    );

    observe_for_the_team(a, (&srv, mcp), f.agent, sample, g, own).await;
}

/// A caller who may not write in the sample's team gives the team no row. Both
/// surfaces answer as for a missing sample, a reader of the team included, and
/// the owner rule itself falls back to the caller's default group.
///
/// Kills: the team taken as owner without the caller's write access.
#[tokio::test]
async fn an_observer_outside_the_samples_team_gives_the_team_no_row() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h = operator(a, "team-owner").await;
    let outsider = principal(a, "outsider").await;
    let reader = principal(a, "reader").await;
    let g = testdb::team_group(a, &h, &[(reader.agent, "reader")]).await;
    let sample = public_sample(a, h.agent, g).await;
    let blobs = tempfile::TempDir::new().expect("blob dir");
    let (srv, mcp) = servers(a, blobs.path()).await;

    let before = totals(a).await;
    for p in [outsider, reader] {
        let r = rest_observe(&srv, p.agent, sample, "from outside").await;
        assert_eq!(r.status_code(), StatusCode::NOT_FOUND, "{}", r.text());
        let body = mcp_observe(mcp, p.agent, sample, "from outside").await;
        assert_eq!(
            body["error"]["message"],
            json!(format!("sample {sample} not found")),
            "{body}"
        );

        let viewer = testdb::viewer_of(a, p.agent).await;
        let mut conn = a.acquire().await.expect("a connection");
        let seen = SampleRepository::get_readable(&mut *conn, sample, &viewer)
            .await
            .expect("a public sample is readable");
        assert_eq!(seen.owner_group_id, Some(g), "CALIBRATION");
        let decl = observation_decl(&mut conn, &viewer, &seen)
            .await
            .unwrap_or_else(|_| panic!("a default declaration"));
        assert_eq!(decl.visibility_bind(), Some("public"));
        assert_eq!(decl.owner_group_bind(), Some(p.personal_group));
    }
    assert_eq!(totals(a).await, before, "a refusal writes nothing");
}

/// A PUBLIC sample owned by a PERSONAL group, observed by an agent that may
/// write in that group: the claim stays the agent's default group's. Once the
/// binding is armed the kernel refuses that owner, since the agent's operator
/// does not write it (`OPL02`): 403 with the fixed text on both surfaces.
///
/// Kills: a personal group taken as the owner like a team, and
/// `OperatorScopeRefused` answered as a server failure.
#[tokio::test]
async fn an_observation_of_a_personal_public_sample_keeps_the_default_owner() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h = operator(a, "filer-operator").await;
    let g = team(a, "the filer's team", &h).await;
    let f = filer(a, &h, g).await;
    let own = testdb::personal_group_of(a, f.agent).await;
    sqlx::query("SELECT 1 FROM public.epigraph_team_group_add_member($1, $2, 'writer', 'filer')")
        .bind(h.personal_group)
        .bind(f.agent)
        .execute(a)
        .await
        .expect("the filer writes in its operator's personal group");
    let sample = public_sample(a, h.agent, h.personal_group).await;
    let blobs = tempfile::TempDir::new().expect("blob dir");
    let (srv, mcp) = servers(a, blobs.path()).await;

    let r = rest_observe(&srv, f.agent, sample, "before arming").await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    assert_public_observation(a, &r.json(), f.agent, own, own).await;

    arm(a).await;
    assert_refused(a, (&srv, mcp), f.agent, sample, OPERATOR_SCOPE_REFUSED).await;
}

/// An agent bound to no human operator, on an armed database: the kernel
/// refuses its claim (`OPL01`), both where its default group would own the
/// claim and where the sample's team would. 403 with the fixed text on both
/// surfaces.
///
/// Kills: `OperatorLinkRequired` answered as a server failure.
#[tokio::test]
async fn an_observation_by_an_unbound_agent_is_refused_with_a_clear_text() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h = operator(a, "team-owner").await;
    let unbound = principal(a, "unbound").await;
    let g = testdb::team_group(a, &h, &[(unbound.agent, "writer")]).await;
    let own = public_sample(a, unbound.agent, unbound.personal_group).await;
    let teams = public_sample(a, h.agent, g).await;
    let blobs = tempfile::TempDir::new().expect("blob dir");
    let (srv, mcp) = servers(a, blobs.path()).await;
    arm(a).await;

    for sample in [own, teams] {
        assert_refused(
            a,
            (&srv, mcp),
            unbound.agent,
            sample,
            OPERATOR_LINK_REQUIRED,
        )
        .await;
    }
}

/// A writer of the team whose own personal-group membership is revoked still
/// observes the team's public sample: the claim and its evidence are the
/// team's. The kernel gives the edge to the world group, since the writer has
/// no live personal group.
///
/// Kills: the caller's default group asked for although the team is the owner.
#[tokio::test]
async fn a_team_writer_without_a_personal_group_observes_for_the_team() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h = operator(a, "team-owner").await;
    let writer = principal(a, "writer").await;
    let g = testdb::team_group(a, &h, &[(writer.agent, "writer")]).await;
    let sample = public_sample(a, h.agent, g).await;
    let revoked = sqlx::query(
        "UPDATE public.group_memberships SET revoked_at = now() \
          WHERE group_id = $1 AND agent_id = $2 AND revoked_at IS NULL",
    )
    .bind(writer.personal_group)
    .bind(writer.agent)
    .execute(a)
    .await
    .expect("revoke the personal membership");
    assert_eq!(revoked.rows_affected(), 1, "CALIBRATION");
    let blobs = tempfile::TempDir::new().expect("blob dir");
    let (srv, mcp) = servers(a, blobs.path()).await;

    let world = Uuid::nil();
    observe_for_the_team(a, (&srv, mcp), writer.agent, sample, g, world).await;
}

/// A person who writes in the team only through a role bound to it: the
/// observation of the team's public sample is the team's. Once the binding has
/// ended, the sample answers as a missing one.
///
/// Kills: write access read from the membership rows alone.
#[tokio::test]
async fn a_writer_by_role_observes_for_the_team() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h = operator(a, "team-owner").await;
    let holder = operator(a, "role-holder").await;
    let g = team(a, "role target", &h).await;
    let binding = writer_role(a, "role:fixture-observer", g).await;
    grant_role(a, "role:fixture-observer", holder.agent).await;
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM public.group_memberships WHERE group_id = $1 AND agent_id = $2",
    )
    .bind(g)
    .bind(holder.agent)
    .fetch_one(a)
    .await
    .expect("membership rows");
    assert_eq!(rows, 0, "CALIBRATION: no membership row of its own");
    let sample = public_sample(a, h.agent, g).await;
    let blobs = tempfile::TempDir::new().expect("blob dir");
    let (srv, mcp) = servers(a, blobs.path()).await;

    let own = holder.personal_group;
    observe_for_the_team(a, (&srv, mcp), holder.agent, sample, g, own).await;

    let ended: bool =
        sqlx::query_scalar("SELECT public.epigraph_end_group_role_binding($1, 'filer fixture')")
            .bind(binding)
            .fetch_one(a)
            .await
            .expect("end the binding");
    assert!(ended, "CALIBRATION");
    let before = totals(a).await;
    let r = rest_observe(&srv, holder.agent, sample, "after the end").await;
    assert_eq!(r.status_code(), StatusCode::NOT_FOUND, "{}", r.text());
    assert_eq!(totals(a).await, before, "a refusal writes nothing");
}

/// The filer is attached to a role nobody holds, on an armed database: the
/// kernel refuses its claim (`ROL01`), 403 with the fixed text on both
/// surfaces. Once its operator holds the role the same call is served.
///
/// Kills: `RoleHolderRequired` answered as a server failure.
#[tokio::test]
async fn an_observation_by_an_agent_of_a_role_without_a_holder_is_refused() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h = operator(a, "filer-operator").await;
    let g = team(a, "filer target", &h).await;
    let f = filer(a, &h, g).await;
    let own = testdb::personal_group_of(a, f.agent).await;
    let role = "role:fixture-vacant";
    writer_role(a, role, g).await;
    sqlx::query(
        "SELECT public.epigraph_attach_agent_to_role($1, $2, now() - interval '5 seconds', \
                                                     NULL, 'filer fixture')",
    )
    .bind(role)
    .bind(f.agent)
    .execute(a)
    .await
    .expect("attach the filer to the role");
    let sample = public_sample(a, h.agent, g).await;
    let blobs = tempfile::TempDir::new().expect("blob dir");
    let (srv, mcp) = servers(a, blobs.path()).await;
    arm(a).await;

    assert_refused(a, (&srv, mcp), f.agent, sample, ROLE_HOLDER_REQUIRED).await;

    grant_role(a, role, h.agent).await;
    observe_for_the_team(a, (&srv, mcp), f.agent, sample, g, own).await;
}

/// `agent` observes, on `sample`, what a public claim of `claim_owner`
/// already states: one text over REST (then again over MCP, which answers
/// with the same rows) and another over MCP. Each time the claim is reused as
/// it is and the new evidence is public. The owner of each evidence row.
async fn evidence_owners_on_a_known_text(
    pool: &PgPool,
    (srv, mcp): (&TestServer, SocketAddr),
    agent: Uuid,
    sample: Uuid,
    (author, claim_owner): (Uuid, Uuid),
) -> [Uuid; 2] {
    let known = |text: String| async move {
        let decl = TenancyDecl::public(claim_owner);
        let claim = testdb::claim(pool, author, &text, 0.8, decl).await;
        (text, claim)
    };
    let over_mcp = |text: String| async move {
        let body = mcp_observe(mcp, agent, sample, &text).await;
        let json = body["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("a tool result: {body}"));
        serde_json::from_str::<Value>(json).expect("the tool's JSON")
    };

    let (text, first) = known(format!("known, over rest {}", Uuid::new_v4())).await;
    let r = rest_observe(srv, agent, sample, &text).await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    let rest: Value = r.json();
    let again = over_mcp(text).await;
    assert_eq!(id(&again, "evidence_id"), id(&rest, "evidence_id"));

    let (text, second) = known(format!("known, over mcp {}", Uuid::new_v4())).await;
    let tool = over_mcp(text).await;

    let mut owners = [Uuid::nil(); 2];
    for (i, (recorded, claim)) in [(&rest, first), (&tool, second)].into_iter().enumerate() {
        assert_eq!(id(recorded, "claim_id"), claim, "the claim is reused");
        assert_eq!(
            testdb::claim_pair(pool, claim).await,
            ("public".to_string(), claim_owner),
            "the claim keeps its owner"
        );
        let sql = "SELECT claim_id, owner_group_id, visibility::text FROM evidence WHERE id = $1";
        let (of, owner, visibility) = row(pool, sql, id(recorded, "evidence_id")).await;
        assert_eq!((of, visibility.as_str()), (claim, "public"));
        owners[i] = owner;
    }
    owners
}

/// A writer of the team observes the team's PUBLIC sample, and the text is
/// already a public claim: a stranger's, the writer's own, that of a team the
/// writer is not in, or the team's. The evidence is the team's each time.
///
/// Kills: the owner left to the kernel, which then picks the writer's
/// personal group on every claim but the team's.
#[tokio::test]
async fn evidence_for_a_teams_public_sample_is_the_teams_whoever_owns_the_claim() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h = operator(a, "team-owner").await;
    let (writer, stranger) = (principal(a, "writer").await, principal(a, "stranger").await);
    let g = testdb::team_group(a, &h, &[(writer.agent, "writer")]).await;
    let elsewhere = testdb::team_group(a, &stranger, &[]).await;
    let sample = public_sample(a, h.agent, g).await;
    let blobs = tempfile::TempDir::new().expect("blob dir");
    let (srv, mcp) = servers(a, blobs.path()).await;

    for (whose, claim) in [
        ("a stranger's", (stranger.agent, stranger.personal_group)),
        ("the writer's own", (writer.agent, writer.personal_group)),
        ("another team's", (stranger.agent, elsewhere)),
        ("the team's", (h.agent, g)),
    ] {
        let owners =
            evidence_owners_on_a_known_text(a, (&srv, mcp), writer.agent, sample, claim).await;
        assert_eq!(owners, [g; 2], "the text is {whose} claim");
    }
}

/// The text is already the public claim of ANOTHER team, or of a person, and
/// the caller has a role there as well. Where the caller may write for that
/// team its evidence is that team's, on a sample of the caller's team and on
/// one without a team. A team the caller only reads, and a person's group,
/// take nothing: the evidence is the sample's team's.
///
/// Kills: the sample's team named on that claim (the kernel refuses it, 403),
/// a membership that cannot write counted, and a personal group taken for a
/// team.
#[tokio::test]
async fn evidence_on_the_claim_of_another_team_the_writer_is_in_is_that_teams() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h = operator(a, "filer-operator").await;
    let g = team(a, "the sample's team", &h).await;
    let f = filer(a, &h, g).await;
    let own = testdb::personal_group_of(a, f.agent).await;
    let writes = team(a, "a team the filer writes in", &h).await;
    let reads = team(a, "a team the filer reads", &h).await;
    for (group, role) in [
        (writes, "writer"),
        (reads, "reader"),
        (h.personal_group, "writer"),
    ] {
        sqlx::query("SELECT 1 FROM public.epigraph_team_group_add_member($1, $2, $3, 'filer')")
            .bind(group)
            .bind(f.agent)
            .bind(role)
            .execute(a)
            .await
            .expect("the filer joins the group");
    }
    let teams = public_sample(a, h.agent, g).await;
    let teamless = public_sample(a, f.agent, own).await;
    let blobs = tempfile::TempDir::new().expect("blob dir");
    let (srv, mcp) = servers(a, blobs.path()).await;

    for (case, sample, claim_owner, owner) in [
        ("written, the team's sample", teams, writes, writes),
        ("written, no team's sample", teamless, writes, writes),
        ("only read", teams, reads, g),
        ("a person's", teams, h.personal_group, g),
    ] {
        let claim = (h.agent, claim_owner);
        let owners = evidence_owners_on_a_known_text(a, (&srv, mcp), f.agent, sample, claim).await;
        assert_eq!(owners, [owner; 2], "{case}");
    }
}

/// A public sample that is no team's, observed with a text that is already
/// the public claim of a person whose group the caller may write in. The
/// evidence is the caller's default group's, as a new claim's would be.
///
/// Kills: the owner named for a team's sample only. The row would then take
/// the claim's group.
#[tokio::test]
async fn evidence_for_a_public_sample_without_a_team_is_the_default_groups() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h = operator(a, "filer-operator").await;
    let g = team(a, "the filer's team", &h).await;
    let f = filer(a, &h, g).await;
    let own = testdb::personal_group_of(a, f.agent).await;
    sqlx::query("SELECT 1 FROM public.epigraph_team_group_add_member($1, $2, 'writer', 'filer')")
        .bind(h.personal_group)
        .bind(f.agent)
        .execute(a)
        .await
        .expect("the filer writes in its operator's personal group");
    let sample = public_sample(a, f.agent, own).await;
    let blobs = tempfile::TempDir::new().expect("blob dir");
    let (srv, mcp) = servers(a, blobs.path()).await;

    let claim = (h.agent, h.personal_group);
    let owners = evidence_owners_on_a_known_text(a, (&srv, mcp), f.agent, sample, claim).await;
    assert_eq!(owners, [own; 2]);
}

/// While another transaction holds the lock of an observation's text, the
/// observation is answered "try again" on both surfaces (503 over REST) and
/// writes nothing; once the lock is free the same request is recorded.
///
/// Kills: the kernel's lock refusal answered as a server failure.
#[tokio::test]
async fn an_observation_whose_text_is_locked_is_told_to_try_again() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let h = operator(a, "team-owner").await;
    let g = testdb::team_group(a, &h, &[]).await;
    let sample = public_sample(a, h.agent, g).await;
    let blobs = tempfile::TempDir::new().expect("blob dir");
    let (srv, mcp) = servers(a, blobs.path()).await;
    let content = "a text another writer holds";
    let before = totals(a).await;

    let mut other = a.begin().await.expect("the other writer");
    let hash = epigraph_crypto::ContentHasher::hash(content.as_bytes());
    epigraph_db::ClaimRepository::lock_content_hash_agent(&mut other, &hash, h.agent)
        .await
        .expect("the lock is free");
    let (r, body) = tokio::join!(
        rest_observe(&srv, h.agent, sample, content),
        mcp_observe(mcp, h.agent, sample, content)
    );
    assert_eq!(
        r.status_code(),
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        r.text()
    );
    assert_eq!(r.json::<Value>(), json!({ "error": TRY_AGAIN }));
    assert_eq!(body["error"]["code"], json!(-32603), "{body}");
    assert_eq!(body["error"]["message"], json!(TRY_AGAIN), "{body}");
    assert_eq!(totals(a).await, before, "a refusal writes nothing");

    other.rollback().await.expect("release the lock");
    let r = rest_observe(&srv, h.agent, sample, content).await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
}
