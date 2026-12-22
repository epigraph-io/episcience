//! Every observation EpiScience records is signed by the server's registered
//! key and carries a signed evidence row (backlog 52dec060), over REST and
//! MCP, at the sample's tenancy.

#[path = "../../episcience-db/tests/support/mod.rs"]
mod testdb;
#[path = "support/token.rs"]
mod token;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::http::{header::AUTHORIZATION, HeaderValue, StatusCode};
use axum_test::TestServer;
use epigraph_core::TenancyDecl;
use epigraph_crypto::{AgentSigner, ContentHasher, SignatureVerifier, SignedEntity};
use epigraph_embeddings::{EmbeddingConfig, EmbeddingService, MockProvider};
use episcience_api::mcp::observations::AddObservationArgs;
use episcience_api::mcp::EpiscienceServer;
use episcience_api::middleware::{AuthContext, JwtConfig};
use episcience_api::state::ElnState;
use episcience_db::RecordSigner;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{ContentBlock, Extensions};
use serde_json::{json, Value};
use sqlx::PgPool;
use testdb::{principal, Principal, TestDb};
use token::{jwt_secret_bytes, mint_test_jwt};
use uuid::Uuid;

struct Surfaces {
    rest: TestServer,
    mcp: EpiscienceServer,
    signer: Option<RecordSigner>,
}

/// Both surfaces on one database, with or without the signing key.
async fn surfaces(pool: &PgPool, signing: bool) -> Surfaces {
    let db = testdb::app_db_for(pool).await;
    let signer = if signing {
        testdb::record_signer(&db).await
    } else {
        None
    };
    let embedder: Arc<dyn EmbeddingService> =
        Arc::new(MockProvider::new(EmbeddingConfig::openai(1536)));
    let blob_dir = std::env::temp_dir();
    let mcp = EpiscienceServer::new(db.clone(), embedder.clone(), blob_dir.clone(), 1024)
        .with_record_signer(signer.clone());
    let rest = TestServer::new(episcience_api::create_router(ElnState {
        db,
        record_signer: signer.clone(),
        blob_dir,
        jwt_config: Arc::new(JwtConfig::from_secret(&jwt_secret_bytes())),
        max_upload_bytes: 1024,
        embedder,
    }))
    .expect("build TestServer");
    Surfaces { rest, mcp, signer }
}

impl Surfaces {
    async fn rest_observe(&self, by: Uuid, sample: Uuid, content: &str) -> (StatusCode, Value) {
        let bearer = HeaderValue::from_str(&format!("Bearer {}", mint_test_jwt(by))).unwrap();
        let r = self
            .rest
            .post(&format!("/api/v1/eln/samples/{sample}/observations"))
            .add_header(AUTHORIZATION, bearer)
            .json(&json!({"content": content, "relationship": "measurement"}))
            .await;
        (r.status_code(), r.json())
    }

    async fn mcp_observe(&self, by: Uuid, sample: Uuid, content: &str) -> Result<Value, String> {
        let mut ext = Extensions::new();
        let auth = AuthContext {
            agent_id: by,
            client_id: Uuid::new_v4(),
            owner_id: None,
            client_type: "human".to_string(),
            scopes: vec!["claims:write".to_string()],
            token_exp: None,
            token_jti: None,
        };
        self.mcp
            .attach_caller(&mut ext, auth)
            .await
            .expect("caller");
        let args = AddObservationArgs {
            sample_id: sample,
            content: content.to_string(),
            relationship: Some("measurement".to_string()),
        };
        match self.mcp.add_observation(Parameters(args), ext).await {
            Ok(r) => match r.content.first() {
                Some(ContentBlock::Text(t)) => Ok(serde_json::from_str(&t.text).expect("JSON")),
                other => panic!("unexpected content: {other:?}"),
            },
            Err(e) => Err(e.message.to_string()),
        }
    }
}

async fn sample(pool: &PgPool, by: &Principal, visibility: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO samples (id, name, sample_type, prepared_by, content_hash, owner_group_id, \
                              visibility) \
         VALUES ($1, 's', 'chemical', $2, decode(md5($1::text) || md5($1::text), 'hex'), $3, $4)",
    )
    .bind(id)
    .bind(by.agent)
    .bind(by.personal_group)
    .bind(visibility)
    .execute(pool)
    .await
    .expect("sample");
    id
}

fn id(body: &Value, field: &str) -> Uuid {
    body[field]
        .as_str()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("{field} in {body}"))
}

/// `(claims, evidence, links)`, whole tables.
async fn totals(pool: &PgPool) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM claims), (SELECT count(*) FROM evidence), \
                (SELECT count(*) FROM sample_claims)",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

type Signed = (Vec<u8>, Option<Vec<u8>>, Option<Uuid>);

fn assert_signed_by(signer: &RecordSigner, kind: SignedEntity, row: &Signed, body: &str) {
    let (hash, signature, signer_id) = row;
    assert_eq!(hash[..], ContentHasher::hash(body.as_bytes())[..]);
    assert_eq!(*signer_id, Some(signer.agent_id()));
    let digest: [u8; 32] = hash[..].try_into().unwrap();
    let signature: [u8; 64] = signature.as_ref().expect("signed")[..].try_into().unwrap();
    let scheme =
        SignatureVerifier::verify_entity(&signer.public_key(), kind, &digest, &signature).unwrap();
    assert!(scheme.is_some(), "the stored signature verifies");
}

/// The stored evidence row's signature, tenancy and statement are checked;
/// returns its visibility.
async fn assert_evidence(
    pool: &PgPool,
    signer: &RecordSigner,
    body: &Value,
    by: Uuid,
    sample: Uuid,
    content: &str,
) -> String {
    let (claim, evidence) = (id(body, "claim_id"), id(body, "evidence_id"));
    let (raw, kind, of_claim, visibility): (String, String, Uuid, String) = sqlx::query_as(
        "SELECT raw_content, evidence_type, claim_id, visibility::text FROM evidence WHERE id = $1",
    )
    .bind(evidence)
    .fetch_one(pool)
    .await
    .expect("evidence row");
    assert_eq!((kind.as_str(), of_claim), ("observation", claim));
    assert_eq!(
        serde_json::from_str::<Value>(&raw).unwrap(),
        json!({
            "type": "episcience.observation.v1",
            "sample_id": sample,
            "observed_by": by,
            "relationship": "measurement",
            "content": content,
        })
    );
    let row: Signed =
        sqlx::query_as("SELECT content_hash, signature, signer_id FROM evidence WHERE id = $1")
            .bind(evidence)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_signed_by(signer, SignedEntity::Evidence, &row, &raw);

    let edges: Vec<(String, Option<Uuid>, bool)> = sqlx::query_as(
        "SELECT relationship, signer_id, signature IS NOT NULL FROM edges \
          WHERE source_id = $1 AND target_id = $2",
    )
    .bind(evidence)
    .bind(claim)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(edges.len(), 1, "one evidence edge: {edges:?}");
    assert!(edges[0].0.eq_ignore_ascii_case("supports"), "{edges:?}");
    assert_eq!((edges[0].1, edges[0].2), (Some(signer.agent_id()), true));
    visibility
}

/// Kills: a zero or wrong public key, a dropped signature, the author recorded
/// as signer, and a surface that skips the evidence row.
#[tokio::test]
async fn an_observation_on_either_surface_is_a_signed_claim_with_signed_evidence() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let s = surfaces(a, true).await;
    let signer = s.signer.as_ref().unwrap();
    let h = principal(a, "h").await;
    let sample = sample(a, &h, "public").await;

    let over_rest = format!("rest {}", Uuid::new_v4());
    let (status, rest) = s.rest_observe(h.agent, sample, &over_rest).await;
    assert_eq!(status, StatusCode::OK, "{rest}");
    let over_mcp = format!("mcp {}", Uuid::new_v4());
    let mcp = s.mcp_observe(h.agent, sample, &over_mcp).await.unwrap();

    for (body, content) in [(&rest, &over_rest), (&mcp, &over_mcp)] {
        let claim = id(body, "claim_id");
        let (stored, author, truth): (String, Uuid, f64) =
            sqlx::query_as("SELECT content, agent_id, truth_value FROM claims WHERE id = $1")
                .bind(claim)
                .fetch_one(a)
                .await
                .unwrap();
        assert_eq!((&stored, author, truth), (content, h.agent, 0.5));
        let row: Signed =
            sqlx::query_as("SELECT content_hash, signature, signer_id FROM claims WHERE id = $1")
                .bind(claim)
                .fetch_one(a)
                .await
                .unwrap();
        assert_signed_by(signer, SignedEntity::Claim, &row, content);
        assert_ne!(signer.agent_id(), h.agent);
        let vis = assert_evidence(a, signer, body, h.agent, sample, content).await;
        assert_eq!(vis, "public");
    }
}

/// Kills: a retry that adds a second evidence row, and two samples sharing one
/// (the evidence text must name the sample).
#[tokio::test]
async fn repeating_an_observation_is_idempotent_and_each_sample_has_its_own_evidence() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let s = surfaces(a, true).await;
    let signer = s.signer.as_ref().unwrap();
    let h = principal(a, "h").await;
    let (first, second) = (sample(a, &h, "public").await, sample(a, &h, "public").await);
    let content = format!("clear and viscous {}", Uuid::new_v4());

    let (_, one) = s.rest_observe(h.agent, first, &content).await;
    let before = totals(a).await;
    let again = s.mcp_observe(h.agent, first, &content).await.unwrap();
    assert_eq!(id(&one, "claim_id"), id(&again, "claim_id"));
    assert_eq!(id(&one, "evidence_id"), id(&again, "evidence_id"));
    assert_eq!(totals(a).await, before, "a repeat writes nothing");

    let (_, other) = s.rest_observe(h.agent, second, &content).await;
    assert_eq!(id(&one, "claim_id"), id(&other, "claim_id"));
    assert_ne!(id(&one, "evidence_id"), id(&other, "evidence_id"));
    assert_evidence(a, signer, &other, h.agent, second, &content).await;
}

/// The same evidence already stored without a signature: a repeat is a clear
/// conflict on either surface and writes nothing. Kills: an internal error
/// (REST 500), and answering with the unsigned row.
#[tokio::test]
async fn a_repeat_of_evidence_stored_unsigned_is_a_conflict() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let s = surfaces(a, true).await;
    let h = principal(a, "h").await;
    let sample = sample(a, &h, "public").await;
    let content = format!("a faint yellow {}", Uuid::new_v4());
    let (_, one) = s.rest_observe(h.agent, sample, &content).await;
    let stripped =
        sqlx::query("UPDATE evidence SET signature = NULL, signer_id = NULL WHERE id = $1")
            .bind(id(&one, "evidence_id"))
            .execute(a)
            .await
            .unwrap();
    assert_eq!(stripped.rows_affected(), 1);
    let before = totals(a).await;

    let (status, body) = s.rest_observe(h.agent, sample, &content).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("without a signature"), "{body}");
    let refused = s.mcp_observe(h.agent, sample, &content).await.unwrap_err();
    assert!(refused.contains("without a signature"), "{refused}");
    assert_eq!(totals(a).await, before);
}

/// Kills: falling back to an unsigned write when no key is configured.
#[tokio::test]
async fn without_a_signing_key_observations_are_refused_and_nothing_is_written() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let s = surfaces(a, false).await;
    let h = principal(a, "h").await;
    let sample = sample(a, &h, "public").await;
    let before = totals(a).await;

    let (status, body) = s.rest_observe(h.agent, sample, "unsigned over rest").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.to_string().contains("EPISCIENCE_SIGNING_KEY"));
    let refused = s.mcp_observe(h.agent, sample, "unsigned over mcp").await;
    assert!(refused.unwrap_err().contains("EPISCIENCE_SIGNING_KEY"));
    assert_eq!(totals(a).await, before);
}

/// An observation of a group sample whose text already exists as a PUBLIC
/// claim gets its own group claim: evidence on the public claim would be
/// public and would name the group sample and its observer. A later public
/// observation of the same text still finds the public claim. Kills: reusing
/// a claim of another visibility.
#[tokio::test]
async fn a_group_observation_never_lands_on_a_public_claim() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let s = surfaces(a, true).await;
    let signer = s.signer.as_ref().unwrap();
    let h = principal(a, "h").await;
    let (open, private) = (sample(a, &h, "public").await, sample(a, &h, "group").await);
    let content = format!("87% well-formed tiles {}", Uuid::new_v4());

    let (_, public) = s.rest_observe(h.agent, open, &content).await;
    let (status, group) = s.rest_observe(h.agent, private, &content).await;
    assert_eq!(status, StatusCode::OK, "{group}");
    assert_ne!(id(&public, "claim_id"), id(&group, "claim_id"));
    assert_eq!(
        testdb::claim_pair(a, id(&group, "claim_id")).await,
        ("group".to_string(), h.personal_group)
    );
    let vis = assert_evidence(a, signer, &group, h.agent, private, &content).await;
    assert_eq!(vis, "group");
    let leaked: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM evidence WHERE visibility::text = 'public' \
            AND raw_content LIKE '%' || $1::text || '%'",
    )
    .bind(private)
    .fetch_one(a)
    .await
    .unwrap();
    assert_eq!(leaked, 0, "no public evidence names the group sample");

    let retry = s.mcp_observe(h.agent, private, &content).await.unwrap();
    assert_eq!(id(&retry, "claim_id"), id(&group, "claim_id"));
    let reopened = s.mcp_observe(h.agent, open, &content).await.unwrap();
    assert_eq!(id(&reopened, "claim_id"), id(&public, "claim_id"));
}

/// Observing what a legacy unsigned claim (here another author's) already
/// states adds signed evidence and leaves that claim as it was. Kills: a
/// signature written onto another write's row.
#[tokio::test]
async fn a_reused_unsigned_claim_gains_signed_evidence_and_is_not_altered() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let s = surfaces(a, true).await;
    let signer = s.signer.as_ref().unwrap();
    let (h1, h2) = (principal(a, "h1").await, principal(a, "h2").await);
    let sample = sample(a, &h2, "public").await;
    let content = format!("a legacy finding {}", Uuid::new_v4());
    let decl = TenancyDecl::public(h1.personal_group);
    let legacy = testdb::claim(a, h1.agent, &content, 0.8, decl).await;

    let body = s.mcp_observe(h2.agent, sample, &content).await.unwrap();
    assert_eq!(id(&body, "claim_id"), legacy);
    assert_evidence(a, signer, &body, h2.agent, sample, &content).await;
    let (author, truth, signed): (Uuid, f64, bool) = sqlx::query_as(
        "SELECT agent_id, truth_value, signature IS NOT NULL FROM claims WHERE id = $1",
    )
    .bind(legacy)
    .fetch_one(a)
    .await
    .unwrap();
    assert_eq!((author, truth, signed), (h1.agent, 0.8, false));
}

/// Two claims state the text, the older one retired: the observation lands on
/// the current one. Kills: choosing the oldest claim, or any claim, without
/// asking which is current.
#[tokio::test]
async fn an_observation_reuses_the_current_claim_before_an_older_retired_one() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let s = surfaces(a, true).await;
    let (h1, h2) = (principal(a, "h1").await, principal(a, "h2").await);
    let sample = sample(a, &h2, "public").await;
    let content = format!("stable for a week {}", Uuid::new_v4());
    let decl = || TenancyDecl::public(h1.personal_group);
    let retired = testdb::claim(a, h1.agent, &content, 0.8, decl()).await;
    sqlx::query(
        "UPDATE claims SET is_current = false, created_at = created_at - interval '1 day' \
          WHERE id = $1",
    )
    .bind(retired)
    .execute(a)
    .await
    .unwrap();
    // `testdb::claim` would answer with the retired row; this always inserts.
    let claim = epigraph_core::Claim::new(
        content.clone(),
        epigraph_core::AgentId::from_uuid(h1.agent),
        [0u8; 32],
        epigraph_core::TruthValue::new(0.8).unwrap(),
    );
    let mut conn = a.acquire().await.unwrap();
    let current: Uuid = epigraph_db::ClaimRepository::create_strict(&mut conn, &claim, decl())
        .await
        .unwrap()
        .id
        .into();
    drop(conn);
    assert_ne!(retired, current);

    let (status, body) = s.rest_observe(h2.agent, sample, &content).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(id(&body, "claim_id"), current);
}

/// Kills: a second agent per process for one key, a signer typed as a human,
/// and a key accepted although nothing it signs would verify.
#[tokio::test]
async fn a_signing_key_resolves_to_one_software_agent_and_must_be_a_verifier() {
    let db = TestDb::fresh().await;
    let a = &db.admin;
    let app = testdb::app_db_for(a).await;
    let key = |b: u8| AgentSigner::from_bytes(&[b; 32]).unwrap();
    let (x, y) = tokio::join!(app.register_signer(key(9)), app.register_signer(key(9)));
    let (x, y) = (x.unwrap(), y.unwrap());
    assert_eq!(x.agent_id(), y.agent_id());
    let agent_type: String = sqlx::query_scalar("SELECT agent_type FROM agents WHERE id = $1")
        .bind(x.agent_id())
        .fetch_one(a)
        .await
        .unwrap();
    assert_eq!(agent_type, "software_agent");
    assert!(!format!("{x:?}").contains(&hex::encode([9u8; 32])));

    sqlx::query(
        "INSERT INTO agents (id, public_key, display_name, agent_type, role, state, key_kind) \
         VALUES ($1, $2, 'placeholder', 'human', 'custom', 'active', 'derived')",
    )
    .bind(Uuid::new_v4())
    .bind(&key(10).public_key()[..])
    .execute(a)
    .await
    .unwrap();
    let e = app.register_signer(key(10)).await.unwrap_err();
    assert!(e.contains("derived"), "{e}");
}

fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The observation path is the only code here that writes a kernel claim, and
/// it takes a `RecordSigner`. Kills: a second claim writer added beside it
/// (which could write a zero key again).
#[test]
fn the_signed_observation_path_is_the_only_kernel_claim_writer() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for c in std::fs::read_dir(crates).unwrap() {
        let src = c.unwrap().path().join("src");
        if src.is_dir() {
            rust_sources(&src, &mut files);
        }
    }
    let writers: Vec<_> = files
        .iter()
        .filter(|f| {
            let text = std::fs::read_to_string(f).unwrap();
            // Unit-test fixtures may seed claims directly.
            let code = text.split("#[cfg(test)]").next().unwrap();
            [
                "Claim::new(",
                "ClaimRepository::create",
                "INSERT INTO claims",
                "INSERT INTO public.claims",
            ]
            .iter()
            .any(|w| code.contains(w))
        })
        .map(|f| f.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(writers, ["sample.rs"]);
}
