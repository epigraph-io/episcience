//! `attach_figure` / `list_figures` (backlog d2ab4f4e) and `PUT
//! /api/v1/eln/figures/upload`, through the real MCP tools and REST router: a
//! file is tied to an EXISTING claim, owned as the claim dictates, and an MCP
//! session uploads bytes with its figure token alone.
//!
//! Every refusal is paired with a success of the same shape, so a refusal
//! cannot come from a bad argument or route.
//!
//! Run under `scripts/e1-test-db.sh` (a fresh template clone per test).
#[path = "../../episcience-db/tests/support/mod.rs"]
mod testdb;

#[path = "support/token.rs"]
mod token;

#[path = "support/mcp_http.rs"]
mod mcp_http;

use axum::http::header::{HeaderName, HeaderValue, AUTHORIZATION};
use axum::http::StatusCode;
use axum_test::{TestResponse, TestServer};
use base64::Engine;
use epigraph_core::TenancyDecl;
use epigraph_crypto::ContentHasher;
use epigraph_db::RevokedAccessTokenRepository;
use epigraph_embeddings::{EmbeddingConfig, EmbeddingService, MockProvider};
use episcience_api::auth::upload_token::{
    FigureGrant, FigureGrantItem, FigureSource, FigureTokenKey, UploadGrant, UploadTokenKey,
};
use episcience_api::figures::figure_blob_id;
use episcience_api::mcp::figures::{
    AttachFigureArgs, FigureArg, FigureLinkArg, FigureRelation, FigureVisibility, ListFiguresArgs,
};
use episcience_api::mcp::http::HostCheck;
use episcience_api::mcp::EpiscienceServer;
use episcience_api::middleware::{AuthContext, JwtConfig};
use episcience_api::state::ElnState;
use episcience_core::{BlobClaimRelation, Ownership, Visibility};
use mcp_http::{bearer_auth, serve_mcp, tool_json, McpClient};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Extensions};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use testdb::{claim, claim_pair, principal, team_group, Principal, TestDb};
use token::{jwt_secret_bytes, mcp_jwt, mint, mint_test_jwt, TokenSpec};
use uuid::Uuid;

const KEY: &[u8] = b"test-upload-token-key-0123456789abcdef";
const UPLOAD: &str = "/api/v1/eln/figures/upload";

/// The figure token key.
fn key() -> FigureTokenKey {
    FigureTokenKey::new(KEY).expect("a 38-byte key")
}

/// The blob upload key, always configured next to the figure one: it must turn
/// nothing on here.
fn blob_key() -> UploadTokenKey {
    UploadTokenKey::new(b"test-blob-upload-key-0123456789abcdef").expect("a 37-byte key")
}

fn embedder() -> Arc<dyn EmbeddingService> {
    Arc::new(MockProvider::new(EmbeddingConfig::openai(1536)))
}

async fn rest(pool: &PgPool, blob_dir: &Path, with_key: bool) -> TestServer {
    TestServer::new(rest_router(pool, blob_dir, with_key).await).expect("build TestServer")
}

async fn rest_router(pool: &PgPool, blob_dir: &Path, with_key: bool) -> axum::Router {
    let state = ElnState {
        db: testdb::app_db_for(pool).await,
        blob_dir: blob_dir.to_path_buf(),
        jwt_config: Arc::new(JwtConfig::from_secret(&jwt_secret_bytes())),
        max_upload_bytes: 1024 * 1024,
        embedder: embedder(),
        record_signer: None,
    };
    episcience_api::create_router_with_uploads(state, Some(blob_key()), with_key.then(key))
}

async fn mcp(pool: &PgPool, blob_dir: &Path) -> EpiscienceServer {
    EpiscienceServer::new(
        testdb::app_db_for(pool).await,
        embedder(),
        blob_dir.to_path_buf(),
        1024 * 1024,
    )
    .with_upload_tokens(
        Some(blob_key()),
        Some("https://eln.example.test".to_string()),
    )
    .with_figure_tokens(Some(key()))
}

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
                token_jti: Some(Uuid::new_v4()),
                token_exp: Some(chrono::Utc::now().timestamp() + 3600),
            },
        )
        .await
        .expect("the caller resolves");
    ext
}

struct Fx {
    db: TestDb,
    blobs: tempfile::TempDir,
    rest: TestServer,
    tool: EpiscienceServer,
    h1: Principal,
    h2: Principal,
}

async fn setup() -> Fx {
    let db = TestDb::fresh().await;
    let blobs = tempfile::TempDir::new().expect("blob dir");
    let rest = rest(&db.admin, blobs.path(), true).await;
    let tool = mcp(&db.admin, blobs.path()).await;
    let h1 = principal(&db.admin, "h1").await;
    let h2 = principal(&db.admin, "h2").await;
    Fx {
        db,
        blobs,
        rest,
        tool,
        h1,
        h2,
    }
}

impl Fx {
    async fn public_claim(&self, by: &Principal, owner: Uuid) -> Uuid {
        self.claim(by, TenancyDecl::public(owner), "public").await
    }

    async fn group_claim(&self, by: &Principal, owner: Uuid) -> Uuid {
        self.claim(by, TenancyDecl::group(owner), "group").await
    }

    async fn claim(&self, by: &Principal, decl: TenancyDecl, visibility: &str) -> Uuid {
        let text = format!("figure caption {}", Uuid::now_v7());
        let id = claim(&self.db.admin, by.agent, &text, 0.7, decl).await;
        assert_eq!(claim_pair(&self.db.admin, id).await.0, visibility);
        id
    }

    async fn attach(&self, who: Uuid, args: AttachFigureArgs) -> Result<Value, String> {
        let ext = as_caller(&self.tool, who).await;
        self.tool
            .attach_figure(Parameters(args), ext)
            .await
            .map(|r| body_json(&r))
            .map_err(|e| e.message.to_string())
    }

    async fn list(&self, who: Uuid, args: ListFiguresArgs) -> Value {
        let ext = as_caller(&self.tool, who).await;
        body_json(
            &self
                .tool
                .list_figures(Parameters(args), ext)
                .await
                .expect("list_figures"),
        )
    }

    async fn figures_of(&self, who: Uuid, claim: Uuid) -> Vec<Value> {
        self.list(
            who,
            ListFiguresArgs {
                claim_ids: vec![claim],
                ..Default::default()
            },
        )
        .await["figures"]
            .as_array()
            .expect("figures")
            .clone()
    }

    async fn count(&self, table: &str) -> i64 {
        sqlx::query_scalar(&format!("SELECT count(*) FROM public.{table}"))
            .fetch_one(&self.db.admin)
            .await
            .expect("count")
    }

    /// Every file under the blob directory, staging files included.
    fn files(&self) -> usize {
        fn under(dir: &Path) -> usize {
            std::fs::read_dir(dir)
                .expect("read blob dir")
                .map(|e| e.expect("entry").path())
                .map(|p| if p.is_dir() { under(&p) } else { 1 })
                .sum()
        }
        under(self.blobs.path())
    }

    async fn set_claim_visibility(&self, claim: Uuid, visibility: &str) {
        let mut tx = self.db.admin.begin().await.expect("begin");
        // The kernel's interlock for making a claim public.
        sqlx::query("SET LOCAL epigraph.allow_declassify = 'yes'")
            .execute(&mut *tx)
            .await
            .expect("declassification setting");
        sqlx::query("UPDATE claims SET visibility = $2 WHERE id = $1")
            .bind(claim)
            .bind(visibility)
            .execute(&mut *tx)
            .await
            .expect("change the claim's visibility");
        tx.commit().await.expect("commit");
        assert_eq!(claim_pair(&self.db.admin, claim).await.0, visibility);
    }

    /// `(owner_group_id, visibility)` of a blob.
    async fn blob_pair(&self, id: Uuid) -> (Uuid, String) {
        sqlx::query_as("SELECT owner_group_id, visibility::text FROM blobs WHERE id = $1")
            .bind(id)
            .fetch_one(&self.db.admin)
            .await
            .expect("blob pair")
    }
}

fn body_json(result: &CallToolResult) -> Value {
    match result.content.first().expect("tool result content") {
        ContentBlock::Text(t) => serde_json::from_str(&t.text).expect("body is JSON"),
        other => panic!("unexpected content variant: {other:?}"),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn links(claims: &[Uuid]) -> Vec<FigureLinkArg> {
    claims
        .iter()
        .map(|c| FigureLinkArg {
            claim_id: *c,
            relation: FigureRelation::IsFigureFor,
        })
        .collect()
}

fn inline(bytes: &[u8], claims: &[Uuid]) -> FigureArg {
    FigureArg {
        links: links(claims),
        file_bytes_base64: Some(b64(bytes)),
        filename: Some("fig.png".into()),
        mime_type: Some("image/png".into()),
        ..Default::default()
    }
}

fn upload(bytes: &[u8], claims: &[Uuid]) -> FigureArg {
    FigureArg {
        links: links(claims),
        content_hash: Some(sha256_hex(bytes)),
        size_bytes: Some(bytes.len() as u64),
        filename: Some("fig.png".into()),
        mime_type: Some("image/png".into()),
        ..Default::default()
    }
}

/// A call for these figures; those on public claims are to be public.
fn many(figures: Vec<FigureArg>) -> AttachFigureArgs {
    AttachFigureArgs {
        figures,
        owner_group_id: None,
        visibility: Some(FigureVisibility::Public),
    }
}

fn one(figure: FigureArg) -> AttachFigureArgs {
    many(vec![figure])
}

fn id_of(v: &Value) -> Uuid {
    v.as_str().expect("an id").parse().expect("a uuid")
}

/// The PUT as an MCP session's shell sends it: the figure token as the bearer.
async fn put(server: &TestServer, token: &str, bytes: &[u8]) -> TestResponse {
    server
        .put(UPLOAD)
        .add_header(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).expect("token header"),
        )
        .bytes(bytes.to_vec().into())
        .await
}

/// A token's grant for one public file of `by`'s personal group.
fn grant(by: &Principal, claim: Uuid, bytes: &[u8], ttl: i64) -> FigureGrant {
    let owner = Ownership::new(by.personal_group, Visibility::Public);
    FigureGrant {
        agent_id: by.agent,
        session_jti: Uuid::new_v4(),
        exp: chrono::Utc::now().timestamp() + ttl,
        owner_group_id: None,
        visibility: Some(Visibility::Public),
        items: vec![FigureGrantItem {
            sha256: sha256_hex(bytes),
            size_bytes: bytes.len() as u64,
            blob_id: figure_blob_id(by.agent, &owner, &Sha256::digest(bytes).into()),
            filename: "fig.png".into(),
            mime_type: "image/png".into(),
            source: FigureSource::default(),
            links: vec![(claim, BlobClaimRelation::IsFigureFor)],
        }],
    }
}

// The whole flow over MCP HTTP: one call declares two figures of a paper, one
// token uploads both with no access token, and the links are on the
// existing claims with every source field. No claim is created. A repeated PUT
// and a repeated call add nothing. A body the token does not list is refused.
// A figure token whose session `jti` is on the denylist is refused.
// Kills: the route behind the access-token gate; the grant dropping a source field;
// a random blob id (a replay makes a second blob); the session's jti not
// carried from the bearer, or not checked at the PUT.
#[tokio::test]
async fn an_mcp_session_uploads_a_batch_with_its_figure_token_alone() {
    let fx = setup().await;
    let caption = fx.public_claim(&fx.h1, fx.h1.personal_group).await;
    let finding = fx.public_claim(&fx.h1, fx.h1.personal_group).await;
    let claims_before = fx.count("claims").await;
    let addr = serve_mcp(
        mcp(&fx.db.admin, fx.blobs.path()).await,
        bearer_auth(&jwt_secret_bytes()),
        HostCheck::for_listen("127.0.0.1:0", &[]),
    )
    .await;
    let session = mcp_jwt(fx.h1.agent);
    let mut client = McpClient::new(addr, Some(session.clone()));
    assert!(client.initialize().await.is_success());

    let (a, b) = (vec![1u8; 70_000], vec![2u8; 50_000]);
    let args = json!({"visibility": "public", "figures": [
        {"links": [{"claim_id": caption, "relation": "is_figure_for"},
                   {"claim_id": finding, "relation": "illustrates"}],
         "content_hash": sha256_hex(&a).to_uppercase(), "size_bytes": a.len(),
         "filename": "p3-f1.png", "mime_type": "image/png", "figure_label": "Figure 1",
         "source_page": 3, "bounding_box": [10.5, 20.0, 300.25, 410.0],
         "source_url": "https://example.org/paper.pdf"},
        {"links": [{"claim_id": finding, "relation": "data_for"}],
         "content_hash": sha256_hex(&b), "size_bytes": b.len(), "filename": "t1.csv"},
    ]});
    let reply = client.call_tool("attach_figure", args.clone()).await;
    let issued = tool_json(reply.result());
    assert_eq!(issued["figures"][0]["status"], json!("awaiting_upload"));
    assert_eq!(
        issued["upload"]["upload_url"],
        json!(format!("https://eln.example.test{UPLOAD}"))
    );
    assert_eq!(fx.count("blobs").await, 0, "nothing stored before the PUT");
    let token = issued["upload"]["token"].as_str().unwrap().to_string();

    for (i, bytes) in [&a, &b].into_iter().enumerate() {
        let r = put(&fx.rest, &token, bytes).await;
        assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
        let v: Value = r.json();
        assert_eq!(v["blob_id"], issued["figures"][i]["blob_id"]);
        assert_eq!(v["sha256"], json!(sha256_hex(bytes)));
        assert_eq!(
            v["content_hash"],
            json!(hex::encode(ContentHasher::hash(bytes)))
        );
        assert_eq!(v["links"][0]["created"], json!(true));
    }

    let on_caption = fx.figures_of(fx.h2.agent, caption).await;
    assert_eq!(on_caption.len(), 1, "a public figure is readable by others");
    let f = &on_caption[0];
    assert_eq!(f["relation"], json!("is_figure_for"));
    assert_eq!(f["figure_label"], json!("Figure 1"));
    assert_eq!(f["source_page"], json!(3));
    assert_eq!(f["bounding_box"], json!([10.5, 20.0, 300.25, 410.0]));
    assert_eq!(f["source_url"], json!("https://example.org/paper.pdf"));
    assert_eq!(f["sha256"], json!(sha256_hex(&a)));
    assert_eq!(f["filename"], json!("p3-f1.png"));
    assert_eq!(f["attached_by"], json!(fx.h1.agent));
    let mut relations: Vec<String> = fx
        .figures_of(fx.h1.agent, finding)
        .await
        .iter()
        .map(|f| f["relation"].as_str().unwrap().to_string())
        .collect();
    relations.sort();
    assert_eq!(relations, ["data_for", "illustrates"]);
    assert_eq!(fx.count("claims").await, claims_before, "no claim created");

    let replay = put(&fx.rest, &token, &a).await;
    assert_eq!(replay.status_code(), StatusCode::OK, "{}", replay.text());
    assert_eq!(replay.json::<Value>()["links"][0]["created"], json!(false));
    let again = client.call_tool("attach_figure", args).await;
    assert_eq!(
        tool_json(again.result())["figures"][0]["blob_id"],
        issued["figures"][0]["blob_id"]
    );
    let other = vec![3u8; a.len()];
    let r = put(&fx.rest, &token, &other).await;
    assert_eq!(r.status_code(), StatusCode::CONFLICT, "{}", r.text());
    let r = put(&fx.rest, &token, &a[1..]).await;
    assert_eq!(r.status_code(), StatusCode::CONFLICT, "{}", r.text());
    assert_eq!(
        (fx.count("blobs").await, fx.count("blob_claims").await),
        (2, 3)
    );

    let claims = JwtConfig::from_secret(&jwt_secret_bytes())
        .validate_token_for_audience(&session, "episcience")
        .expect("the session token");
    let exp = chrono::DateTime::from_timestamp(claims.exp, 0).unwrap();
    assert!(
        RevokedAccessTokenRepository::revoke(&fx.db.admin, claims.jti, claims.sub, exp)
            .await
            .expect("revoke")
    );
    let r = put(&fx.rest, &token, &a).await;
    assert_eq!(r.status_code(), StatusCode::UNAUTHORIZED, "{}", r.text());
}

// A figure token ends no later than the access token it was issued under, and
// a long session does not lengthen it.
// Kills: the session's expiry not carried from the bearer, or not applied.
#[tokio::test]
async fn a_figure_token_ends_with_its_session() {
    let fx = setup().await;
    let c = fx.public_claim(&fx.h1, fx.h1.personal_group).await;
    let addr = serve_mcp(
        mcp(&fx.db.admin, fx.blobs.path()).await,
        bearer_auth(&jwt_secret_bytes()),
        HostCheck::for_listen("127.0.0.1:0", &[]),
    )
    .await;
    for (session_secs, want) in [(120, 120), (3600, 540)] {
        let before = chrono::Utc::now().timestamp();
        let session = mint(&TokenSpec {
            exp_offset_secs: session_secs,
            ..TokenSpec::mcp(fx.h1.agent)
        });
        let mut client = McpClient::new(addr, Some(session));
        assert!(client.initialize().await.is_success());
        let bytes = b"short session".to_vec();
        let reply = client
            .call_tool(
                "attach_figure",
                json!({"visibility": "public", "figures": [
                    {"links": [{"claim_id": c, "relation": "illustrates"}],
                     "content_hash": sha256_hex(&bytes), "size_bytes": bytes.len()}]}),
            )
            .await;
        let issued = tool_json(reply.result());
        let at = issued["upload"]["expires_at"].as_str().unwrap();
        let life = chrono::DateTime::parse_from_rfc3339(at)
            .unwrap()
            .timestamp()
            - before;
        assert!(
            (want..want + 30).contains(&life),
            "a {session_secs} s session gave a {life} s token"
        );
        let signed = key()
            .verify_figures(
                issued["upload"]["token"].as_str().unwrap(),
                chrono::Utc::now().timestamp(),
            )
            .expect("a live token");
        assert_eq!(
            signed.exp,
            before + life,
            "the signed expiry is the one shown"
        );
    }
}

// A figure of a team's group claim belongs to the team, whoever attaches it:
// a team reader sees it, an outsider sees nothing. A reader cannot attach one,
// an outsider is told the claim does not exist, and another owner is refused.
// Kills: the writer's personal group as owner; a public blob for a group
// claim (`one` asks for public); the writable check removed; a hidden claim told apart from none.
#[tokio::test]
async fn a_group_claims_figure_belongs_to_the_claims_group() {
    let fx = setup().await;
    let reader = principal(&fx.db.admin, "reader").await;
    let outsider = principal(&fx.db.admin, "outsider").await;
    let team = team_group(
        &fx.db.admin,
        &fx.h2,
        &[(fx.h1.agent, "writer"), (reader.agent, "reader")],
    )
    .await;
    let c = fx.group_claim(&fx.h2, team).await;

    let done = fx
        .attach(fx.h1.agent, one(inline(b"team figure", &[c])))
        .await
        .expect("a team writer attaches");
    let blob = id_of(&done["figures"][0]["blob_id"]);
    assert_eq!(done["figures"][0]["status"], json!("attached"));
    assert_eq!(
        done["figures"][0]["sha256"],
        json!(sha256_hex(b"team figure"))
    );
    assert!(done.get("upload").is_none());
    assert_eq!(fx.blob_pair(blob).await, (team, "group".to_string()));
    assert_eq!(fx.figures_of(reader.agent, c).await.len(), 1);
    assert!(fx.figures_of(outsider.agent, c).await.is_empty());
    let by_blob = ListFiguresArgs {
        blob_id: Some(blob),
        ..Default::default()
    };
    assert_eq!(fx.list(outsider.agent, by_blob).await["figures"], json!([]));

    let e = fx
        .attach(reader.agent, one(inline(b"by a reader", &[c])))
        .await
        .unwrap_err();
    assert!(e.contains("write access"), "{e}");
    let missing = Uuid::now_v7();
    let hidden = fx
        .attach(outsider.agent, one(inline(b"x", &[c])))
        .await
        .unwrap_err();
    let absent = fx
        .attach(outsider.agent, one(inline(b"x", &[missing])))
        .await
        .unwrap_err();
    assert_eq!(
        hidden.replace(&c.to_string(), "ID"),
        absent.replace(&missing.to_string(), "ID")
    );
    let e = fx
        .attach(
            fx.h1.agent,
            AttachFigureArgs {
                owner_group_id: Some(fx.h1.personal_group),
                ..one(inline(b"mine", &[c]))
            },
        )
        .await
        .unwrap_err();
    assert!(e.contains("claim's own group"), "{e}");
    assert_eq!(fx.count("blobs").await, 1);
}

// Public claims: the file goes to the claims' own group, or to a named group
// when the claims have several; without either the call is refused, not
// defaulted to the caller's personal group. `group` keeps it to that
// group. Who may read it has no default either.
// Kills: a personal-group default; a named group taken without the writable
// check; a missing `visibility` taken as public, or `group` ignored.
#[tokio::test]
async fn a_public_claims_figure_has_a_named_or_evident_owner() {
    let fx = setup().await;
    let team = team_group(&fx.db.admin, &fx.h2, &[(fx.h1.agent, "writer")]).await;
    let of_team = fx.public_claim(&fx.h2, team).await;
    let of_h1 = fx.public_claim(&fx.h1, fx.h1.personal_group).await;
    let both = [of_team, of_h1];

    let v = fx
        .attach(fx.h1.agent, one(inline(b"evident", &[of_team])))
        .await
        .expect("the claim's group is the owner");
    assert_eq!(
        fx.blob_pair(id_of(&v["figures"][0]["blob_id"])).await,
        (team, "public".to_string())
    );

    let e = fx
        .attach(fx.h1.agent, one(inline(b"ambiguous", &both)))
        .await
        .unwrap_err();
    assert!(e.contains("name an owner_group_id"), "{e}");
    let e = fx
        .attach(
            fx.h1.agent,
            AttachFigureArgs {
                owner_group_id: Some(fx.h2.personal_group),
                ..one(inline(b"ambiguous", &both))
            },
        )
        .await
        .unwrap_err();
    assert!(e.contains("not a group the caller may write"), "{e}");

    let v = fx
        .attach(
            fx.h1.agent,
            AttachFigureArgs {
                owner_group_id: Some(team),
                visibility: Some(FigureVisibility::Group),
                ..one(inline(b"ambiguous", &both))
            },
        )
        .await
        .expect("a named owner");
    assert_eq!(
        fx.blob_pair(id_of(&v["figures"][0]["blob_id"])).await,
        (team, "group".to_string())
    );
    for figure in [
        inline(b"unstated", &[of_team]),
        upload(b"unstated", &[of_team]),
    ] {
        let unstated = AttachFigureArgs {
            visibility: None,
            ..one(figure)
        };
        let e = fx.attach(fx.h1.agent, unstated).await.unwrap_err();
        assert!(e.contains("visibility public"), "{e}");
    }
    assert_eq!(fx.count("blobs").await, 2);
    let outsider = principal(&fx.db.admin, "outsider").await;
    assert_eq!(fx.figures_of(fx.h2.agent, of_h1).await.len(), 1);
    assert!(fx.figures_of(outsider.agent, of_h1).await.is_empty());
}

// Someone who can read a public claim but not write its owner group attaches
// nothing to it: not inline, not by upload, not with a stored blob, not with a
// token that names it, and not by naming a group of their own as owner. The
// same calls succeed on their own claim.
// Kills: the ownership check removed from any of the paths.
#[tokio::test]
async fn another_teams_public_claim_takes_no_files() {
    let fx = setup().await;
    let team = team_group(&fx.db.admin, &fx.h2, &[]).await;
    let theirs = fx.public_claim(&fx.h2, team).await;
    let mine = fx.public_claim(&fx.h1, fx.h1.personal_group).await;
    let stored = fx
        .attach(fx.h1.agent, one(inline(b"stored", &[mine])))
        .await
        .expect("a file of my own");
    let stored = id_of(&stored["figures"][0]["blob_id"]);
    let ways = |claim: Uuid| {
        [
            inline(b"inline", &[claim]),
            upload(b"uploaded", &[claim]),
            FigureArg {
                links: links(&[claim]),
                blob_id: Some(stored),
                ..Default::default()
            },
        ]
        .map(|figure| AttachFigureArgs {
            owner_group_id: Some(fx.h1.personal_group),
            ..one(figure)
        })
    };
    for args in ways(theirs) {
        let label = format!("{args:?}");
        let e = fx.attach(fx.h1.agent, args).await.unwrap_err();
        assert!(e.contains("the group that owns it"), "{label}: {e}");
    }
    let bytes = b"by token".to_vec();
    let put_on = |claim: Uuid| {
        let g = FigureGrant {
            owner_group_id: Some(fx.h1.personal_group),
            ..grant(&fx.h1, claim, &bytes, 300)
        };
        key().sign_figures(&g).unwrap()
    };
    let r = put(&fx.rest, &put_on(theirs), &bytes).await;
    assert_eq!(r.status_code(), StatusCode::FORBIDDEN, "{}", r.text());
    assert!(fx.figures_of(fx.h2.agent, theirs).await.is_empty());

    for args in ways(mine) {
        fx.attach(fx.h1.agent, args).await.expect("control");
    }
    let r = put(&fx.rest, &put_on(mine), &bytes).await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
}

// `list_figures` pages with its own cursor, names the owner of each file, and
// refuses a cursor it cannot have made, also one with a date the database
// cannot compare.
// Kills: `next_cursor` missing, present on the last page, or not applied; an
// impossible date passed on (the answer is then the database's error text).
#[tokio::test]
async fn list_figures_pages_with_a_cursor() {
    let fx = setup().await;
    let c = fx.public_claim(&fx.h1, fx.h1.personal_group).await;
    let figures = [Some(2), None, Some(1)]
        .iter()
        .enumerate()
        .map(|(i, page)| FigureArg {
            source_page: *page,
            ..inline(format!("figure {i}").as_bytes(), &[c])
        })
        .collect();
    fx.attach(fx.h1.agent, many(figures))
        .await
        .expect("three figures");
    let mut pages = Vec::new();
    let mut given = None;
    let mut cursor = None;
    loop {
        let v = fx
            .list(
                fx.h2.agent,
                ListFiguresArgs {
                    claim_ids: vec![c],
                    limit: Some(1),
                    cursor,
                    ..Default::default()
                },
            )
            .await;
        let figures = v["figures"].as_array().unwrap();
        assert_eq!(figures.len(), 1);
        assert_eq!(figures[0]["owner_group_id"], json!(fx.h1.personal_group));
        assert_eq!(figures[0]["by_claim_owner"], json!(true));
        pages.push(figures[0]["source_page"].as_i64());
        cursor = v
            .get("next_cursor")
            .map(|x| x.as_str().unwrap().to_string());
        given = given.or(cursor.clone());
        if cursor.is_none() || pages.len() > 3 {
            break;
        }
    }
    assert_eq!(pages, [Some(1), Some(2), None]);

    let coder = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let given: Value = serde_json::from_slice(&coder.decode(given.unwrap()).unwrap()).unwrap();
    let dated = |date: &str| {
        let mut forged = given.clone();
        forged["created_at"] = json!(date);
        coder.encode(forged.to_string())
    };
    let ask = |cursor: String| {
        let args = ListFiguresArgs {
            claim_ids: vec![c],
            cursor: Some(cursor),
            ..Default::default()
        };
        let fx = &fx;
        async move {
            let ext = as_caller(&fx.tool, fx.h1.agent).await;
            fx.tool.list_figures(Parameters(args), ext).await
        }
    };
    for bad in [
        "bm90IGEgY3Vyc29y".to_string(),
        dated("-200000-01-01T00:00:00Z"),
        dated("+200000-01-01T00:00:00Z"),
    ] {
        let e = ask(bad).await.unwrap_err();
        assert_eq!(e.message, "cursor is not a next_cursor of list_figures");
    }
    ask(dated("2000-01-01T00:00:00Z"))
        .await
        .expect("control: a possible date");
}

// A blob already stored is attached by id, with the SHA-256 the server
// computes from its bytes. One the caller cannot write is not found, and a
// public blob is not taken by a group claim.
// Kills: the writable check replaced by a readable one; the source hash left
// empty; the group-claim rule left to a generic database refusal.
#[tokio::test]
async fn a_stored_blob_is_attached_by_id() {
    let fx = setup().await;
    let mine = fx.public_claim(&fx.h1, fx.h1.personal_group).await;
    let v = fx
        .attach(fx.h1.agent, one(inline(b"stored", &[mine])))
        .await
        .unwrap();
    let blob = id_of(&v["figures"][0]["blob_id"]);
    let by_id = |claim: Uuid| {
        one(FigureArg {
            links: vec![FigureLinkArg {
                claim_id: claim,
                relation: FigureRelation::DataFor,
            }],
            blob_id: Some(blob),
            ..Default::default()
        })
    };
    let v = fx.attach(fx.h1.agent, by_id(mine)).await.expect("by id");
    assert_eq!(v["figures"][0]["blob_id"], json!(blob));
    assert_eq!(v["figures"][0]["sha256"], json!(sha256_hex(b"stored")));
    assert_eq!(v["figures"][0]["links"][0]["created"], json!(true));

    let theirs = fx.public_claim(&fx.h2, fx.h2.personal_group).await;
    let e = fx.attach(fx.h2.agent, by_id(theirs)).await.unwrap_err();
    assert!(e.contains("not found"), "{e}");
    let private = fx.group_claim(&fx.h1, fx.h1.personal_group).await;
    let e = fx.attach(fx.h1.agent, by_id(private)).await.unwrap_err();
    assert!(e.contains("group blob of its own group"), "{e}");
    assert_eq!(
        (fx.count("blobs").await, fx.count("blob_claims").await),
        (1, 2)
    );
}

// A batch with one bad figure stores nothing, no row and no FILE, and issues no
// token; without the bad figure the same batch is stored. So does one whose
// token would be too large. Malformed figures are refused naming
// their position.
// Kills: a commit per figure; a file placed before a later figure's claims, or
// the token's size, are checked; a source given twice or not at all accepted; a
// hash declared twice (the PUT would store only the first's links).
#[tokio::test]
async fn a_batch_is_all_or_nothing() {
    let fx = setup().await;
    let c = fx.public_claim(&fx.h1, fx.h1.personal_group).await;
    let good = inline(b"good", &[c]);
    let batch = |second: FigureArg| many(vec![good.clone(), second]);
    let bad = [
        inline(b"unknown claim", &[Uuid::now_v7()]),
        inline(b"", &[c]),
        inline(b"no links", &[]),
        FigureArg {
            blob_id: Some(Uuid::now_v7()),
            ..inline(b"two sources", &[c])
        },
        FigureArg {
            size_bytes: None,
            ..upload(b"no size", &[c])
        },
        FigureArg {
            size_bytes: Some(1024 * 1024 + 1),
            ..upload(b"too large", &[c])
        },
        FigureArg {
            source_page: Some(0),
            ..inline(b"page", &[c])
        },
    ];
    for second in bad {
        let label = format!("{second:?}");
        let e = fx.attach(fx.h1.agent, batch(second)).await.unwrap_err();
        assert!(e.starts_with("figures[1]: "), "{label}: {e}");
        assert_eq!((fx.count("blobs").await, fx.files()), (0, 0), "{label}");
    }
    let twice = many(vec![upload(b"dup", &[c]), upload(b"dup", &[c])]);
    let e = fx.attach(fx.h1.agent, twice).await.unwrap_err();
    assert!(e.contains("same content_hash twice"), "{e}");

    let mut too_large = vec![good.clone()];
    too_large.extend((0..24).map(|i| FigureArg {
        figure_label: Some("x".repeat(200)),
        ..upload(format!("upload {i}").as_bytes(), &[c])
    }));
    let e = fx.attach(fx.h1.agent, many(too_large)).await.unwrap_err();
    assert!(e.contains("fewer figures"), "{e}");
    assert_eq!((fx.count("blobs").await, fx.files()), (0, 0));

    fx.attach(fx.h1.agent, batch(inline(b"also good", &[c])))
        .await
        .expect("control");
    assert_eq!((fx.count("blobs").await, fx.files()), (2, 2));
}

// The token is the route's whole authority, so every way it can be wrong is
// refused and stores nothing: missing, sent valid in the X-Figure-Token header
// instead of Authorization, rewritten, expired, a blob upload token, the
// agent's own valid access token. With only the blob upload key set the route
// is off and MCP issues no figure token. The control grant succeeds.
// Kills: X-Figure-Token accepted beside Authorization; the MAC, expiry or kind
// check removed; the route, or the tool's
// upload figures, turned on by the blob upload key.
#[tokio::test]
async fn only_a_valid_figure_token_uploads() {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let fx = setup().await;
    let c = fx.public_claim(&fx.h1, fx.h1.personal_group).await;
    let bytes = b"the figure".to_vec();
    let good = key().sign_figures(&grant(&fx.h1, c, &bytes, 300)).unwrap();

    let none = fx.rest.put(UPLOAD).bytes(bytes.clone().into()).await;
    assert_eq!(none.status_code(), StatusCode::UNAUTHORIZED);
    let other_header = fx
        .rest
        .put(UPLOAD)
        .add_header(
            HeaderName::from_static("x-figure-token"),
            HeaderValue::from_str(&good).unwrap(),
        )
        .bytes(bytes.clone().into())
        .await;
    assert_eq!(other_header.status_code(), StatusCode::UNAUTHORIZED);
    let forged =
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&grant(&fx.h2, c, &bytes, 300)).unwrap());
    let parts: Vec<&str> = good.split('.').collect();
    let blob_token = blob_key()
        .sign(&UploadGrant {
            blob_id: Uuid::now_v7(),
            agent_id: fx.h1.agent,
            sample_id: None,
            owner_group_id: None,
            visibility: None,
            sha256: sha256_hex(&bytes),
            size_bytes: bytes.len() as u64,
            exp: chrono::Utc::now().timestamp() + 300,
            filename: "fig.png".into(),
            mime_type: "image/png".into(),
            labels: vec![],
            properties: json!({}),
        })
        .unwrap();
    for (what, token) in [
        ("rewritten", format!("{}.{forged}.{}", parts[0], parts[2])),
        (
            "expired",
            key().sign_figures(&grant(&fx.h1, c, &bytes, -1)).unwrap(),
        ),
        ("a blob token", blob_token),
        ("an access token", mint_test_jwt(fx.h1.agent)),
    ] {
        let r = put(&fx.rest, &token, &bytes).await;
        assert_eq!(
            r.status_code(),
            StatusCode::UNAUTHORIZED,
            "{what}: {}",
            r.text()
        );
        assert!(r.text().contains("invalid or expired"), "{what}");
    }
    let off = rest(&fx.db.admin, fx.blobs.path(), false).await;
    let r = put(&off, &good, &bytes).await;
    assert_eq!(r.status_code(), StatusCode::SERVICE_UNAVAILABLE);
    let tool = mcp(&fx.db.admin, fx.blobs.path())
        .await
        .with_figure_tokens(None);
    let ext = as_caller(&tool, fx.h1.agent).await;
    let e = tool
        .attach_figure(Parameters(one(upload(&bytes, &[c]))), ext)
        .await
        .unwrap_err();
    assert!(e.message.contains("not configured"), "{}", e.message);
    assert_eq!(fx.count("blobs").await, 0);

    let r = put(&fx.rest, &good, &bytes).await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
}

// Write access is decided again at the PUT: a writer demoted after the token
// was issued stores nothing.
// Kills: the route trusting the token for the claim's group.
#[tokio::test]
async fn a_demoted_writers_token_stores_nothing() {
    let fx = setup().await;
    let team = team_group(&fx.db.admin, &fx.h2, &[(fx.h1.agent, "writer")]).await;
    let c = fx.group_claim(&fx.h2, team).await;
    let (first, second) = (b"before".to_vec(), b"after!".to_vec());
    let v = fx
        .attach(
            fx.h1.agent,
            many(vec![upload(&first, &[c]), upload(&second, &[c])]),
        )
        .await
        .expect("issued while a writer");
    let token = v["upload"]["token"].as_str().unwrap();
    let r = put(&fx.rest, token, &first).await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    sqlx::query(
        "UPDATE group_memberships SET role = 'reader' WHERE group_id = $1 AND agent_id = $2",
    )
    .bind(team)
    .bind(fx.h1.agent)
    .execute(&fx.db.admin)
    .await
    .expect("demote H1 to reader");
    let r = put(&fx.rest, token, &second).await;
    assert_eq!(r.status_code(), StatusCode::FORBIDDEN, "{}", r.text());
    assert_eq!(fx.count("blobs").await, 1);
}

// The token binds who will own and read the file. When the claim is published
// after the token was issued, the PUT stores nothing, rather than publish a
// file that was handed over for the team alone; so it does when a public claim
// is narrowed. Once the claim is as it was, the same token stores the file as
// announced.
// Kills: the PUT resolving the pair without comparing it with the token's.
#[tokio::test]
async fn a_claim_whose_visibility_changed_refuses_the_upload() {
    let fx = setup().await;
    let team = team_group(&fx.db.admin, &fx.h2, &[(fx.h1.agent, "writer")]).await;
    let own = fx.h1.personal_group;
    let public = Some(FigureVisibility::Public);
    for (issued_as, changed_to, named, visibility) in [
        ("group", "public", None, None),
        ("group", "public", None, public),
        ("public", "group", None, public),
        // Named for the public claim; a group claim's file cannot have it.
        ("public", "group", Some(own), public),
    ] {
        let c = if issued_as == "group" {
            fx.group_claim(&fx.h2, team).await
        } else {
            fx.public_claim(&fx.h2, team).await
        };
        let bytes = format!("{issued_as} claim, owner {named:?}, {visibility:?}").into_bytes();
        let before = (fx.count("blobs").await, fx.files());
        let v = fx
            .attach(
                fx.h1.agent,
                AttachFigureArgs {
                    owner_group_id: named,
                    visibility,
                    ..one(upload(&bytes, &[c]))
                },
            )
            .await
            .expect("issued");
        let token = v["upload"]["token"].as_str().unwrap();

        fx.set_claim_visibility(c, changed_to).await;
        let r = put(&fx.rest, token, &bytes).await;
        assert_eq!(r.status_code(), StatusCode::CONFLICT, "{}", r.text());
        assert!(r.text().contains("changed since"), "{}", r.text());
        assert_eq!((fx.count("blobs").await, fx.files()), before);

        fx.set_claim_visibility(c, issued_as).await;
        let r = put(&fx.rest, token, &bytes).await;
        assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
        let blob = id_of(&r.json::<Value>()["blob_id"]);
        assert_eq!(json!(blob), v["figures"][0]["blob_id"]);
        assert_eq!(
            fx.blob_pair(blob).await,
            (named.unwrap_or(team), issued_as.to_string())
        );
    }
}

// Attaching the same file again changes nothing and says so: the answer, of the
// call and of the PUT, carries the stored name, type, label, page and
// visibility, not the ones just sent. A file narrowed in between is reported
// `group`, though the call asks for public.
// Kills: the request echoed back; the kept link's fields not read.
#[tokio::test]
async fn a_repeated_attach_reports_what_is_stored() {
    let fx = setup().await;
    let own = fx.h1.personal_group;
    let c = fx.public_claim(&fx.h1, own).await;
    let bytes = b"the same bytes".to_vec();
    let first = FigureArg {
        figure_label: Some("Figure 1".into()),
        source_page: Some(3),
        ..inline(&bytes, &[c])
    };
    let v = fx.attach(fx.h1.agent, one(first)).await.unwrap();
    let blob = id_of(&v["figures"][0]["blob_id"]);
    sqlx::query("UPDATE blobs SET visibility = 'group' WHERE id = $1")
        .bind(blob)
        .execute(&fx.db.admin)
        .await
        .expect("narrow the file");

    let renamed = |f: FigureArg| FigureArg {
        filename: Some("other.csv".into()),
        mime_type: Some("text/csv".into()),
        figure_label: Some("Figure 2".into()),
        source_page: Some(4),
        ..f
    };
    let called = fx
        .attach(fx.h1.agent, one(renamed(inline(&bytes, &[c]))))
        .await
        .unwrap();
    let issued = fx
        .attach(fx.h1.agent, one(renamed(upload(&bytes, &[c]))))
        .await
        .unwrap();
    let r = put(
        &fx.rest,
        issued["upload"]["token"].as_str().unwrap(),
        &bytes,
    )
    .await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    for view in [called["figures"][0].clone(), r.json::<Value>()] {
        assert_eq!(view["blob_id"], json!(blob));
        assert_eq!(view["filename"], json!("fig.png"), "{view}");
        assert_eq!(view["mime_type"], json!("image/png"));
        assert_eq!(view["size_bytes"], json!(bytes.len()));
        assert_eq!(view["owner_group_id"], json!(own));
        assert_eq!(view["visibility"], json!("group"));
        let link = &view["links"][0];
        assert_eq!(link["created"], json!(false));
        assert_eq!(link["figure_label"], json!("Figure 1"));
        assert_eq!(link["source_page"], json!(3));
    }
}

// A body that stalls is cut off when its token expires, and its staging file
// goes with it.
// Kills: no limit on how long the route waits for the body.
#[tokio::test]
async fn a_stalled_upload_ends_with_its_token() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let fx = setup().await;
    let c = fx.public_claim(&fx.h1, fx.h1.personal_group).await;
    let bytes = vec![7u8; 1000];
    let app = rest_router(&fx.db.admin, fx.blobs.path(), true).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.ok() });

    let token = key().sign_figures(&grant(&fx.h1, c, &bytes, 3)).unwrap();
    let mut conn = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "PUT {UPLOAD} HTTP/1.1\r\nHost: eln\r\nAuthorization: Bearer {token}\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    conn.write_all(head.as_bytes()).await.unwrap();
    conn.write_all(&bytes[..500]).await.unwrap();
    let mut reply = vec![0u8; 1024];
    let n = tokio::time::timeout(std::time::Duration::from_secs(20), conn.read(&mut reply))
        .await
        .expect("the server answers a stalled upload")
        .unwrap();
    let reply = String::from_utf8_lossy(&reply[..n]).to_string();
    assert!(reply.starts_with("HTTP/1.1 408"), "{reply}");
    assert_eq!((fx.count("blobs").await, fx.files()), (0, 0));
}

// Two concurrent calls with the same files, and with the same links of stored
// files, in opposite orders both succeed; each answer keeps its caller's order.
// Kills: files stored, or links written, in the caller's order (Postgres ends
// one of the two calls as a deadlock); the answer in the order of writing.
#[tokio::test]
async fn opposite_order_batches_do_not_deadlock() {
    const FILES: usize = 12;
    let fx = setup().await;
    let own = fx.h1.personal_group;
    for round in 0..5 {
        let claims = [
            fx.public_claim(&fx.h1, own).await,
            fx.public_claim(&fx.h1, own).await,
        ];
        let bytes: Vec<Vec<u8>> = (0..FILES)
            .map(|i| format!("round {round} file {i}").into_bytes())
            .collect();
        let forth: Vec<FigureArg> = bytes.iter().map(|b| inline(b, &claims[..1])).collect();
        let back: Vec<FigureArg> = forth.iter().rev().cloned().collect();
        let (a, b) = tokio::join!(
            fx.attach(fx.h1.agent, many(forth)),
            fx.attach(fx.h1.agent, many(back))
        );
        let (a, b) = (a.expect("in order"), b.expect("in reverse"));
        for i in 0..FILES {
            let expected = json!(sha256_hex(&bytes[i]));
            for file in [&a["figures"][i], &b["figures"][FILES - 1 - i]] {
                assert_eq!(file["sha256"], expected);
                assert_eq!(file["links"][0]["claim_id"], json!(claims[0]));
            }
            assert_eq!(b["figures"][i]["index"], json!(i));
        }

        // The files are stored now, so only the links can collide.
        let claims = [
            fx.public_claim(&fx.h1, own).await,
            fx.public_claim(&fx.h1, own).await,
        ];
        let turned = [claims[1], claims[0]];
        let stored = |i: usize, claims: &[Uuid]| FigureArg {
            links: links(claims),
            blob_id: Some(id_of(&a["figures"][i]["blob_id"])),
            ..Default::default()
        };
        let forth = (0..FILES).map(|i| stored(i, &claims)).collect();
        let back = (0..FILES).rev().map(|i| stored(i, &turned)).collect();
        let (c, d) = tokio::join!(
            fx.attach(fx.h1.agent, many(forth)),
            fx.attach(fx.h1.agent, many(back))
        );
        let (c, d) = (c.expect("in order"), d.expect("in reverse"));
        for i in 0..FILES {
            for (figure, claims) in [
                (&c["figures"][i], claims),
                (&d["figures"][FILES - 1 - i], turned),
            ] {
                assert_eq!(figure["blob_id"], a["figures"][i]["blob_id"]);
                assert_eq!(figure["links"][0]["claim_id"], json!(claims[0]));
                assert_eq!(figure["links"][1]["claim_id"], json!(claims[1]));
            }
        }
    }
}

// One call puts two files on two claims while another transaction writes the
// claims in claim id order. The file stored first is on the higher claim; the
// call still locks the lower claim first, and both finish.
// Kills: a claim locked only when its link is written.
#[tokio::test]
async fn a_batch_locks_its_claims_in_claim_id_order() {
    const WRITE: &str = "UPDATE claims SET visibility = 'group' WHERE id = $1";
    let fx = setup().await;
    let own = fx.h1.personal_group;
    let mut claims = [
        fx.public_claim(&fx.h1, own).await,
        fx.public_claim(&fx.h1, own).await,
    ];
    claims.sort_unstable();
    let [low, high] = claims;
    let mut files = [b"one figure".to_vec(), b"another figure".to_vec()];
    files.sort_by_key(|bytes| {
        let owner = Ownership {
            owner_group_id: own,
            visibility: Visibility::Group,
        };
        figure_blob_id(fx.h1.agent, &owner, &Sha256::digest(bytes).into())
    });

    let mut other = fx.db.admin.begin().await.unwrap();
    sqlx::query(WRITE)
        .bind(low)
        .execute(&mut *other)
        .await
        .expect("the lower claim");
    let attach = fx.attach(
        fx.h1.agent,
        AttachFigureArgs {
            visibility: Some(FigureVisibility::Group),
            ..many(vec![inline(&files[0], &[high]), inline(&files[1], &[low])])
        },
    );
    tokio::pin!(attach);
    // Longer than `deadlock_timeout` (1 s), so another order fails every time.
    let early = tokio::time::timeout(Duration::from_secs(3), &mut attach).await;
    assert!(early.is_err(), "the call did not wait: {early:?}");
    sqlx::query(WRITE)
        .bind(high)
        .execute(&mut *other)
        .await
        .expect("the other writer takes the higher claim");
    other.commit().await.expect("the other writer commits");
    let stored = attach.await.expect("the files are attached");

    let ids = [0, 1].map(|i| id_of(&stored["figures"][i]["blob_id"]));
    assert!(ids[0] < ids[1], "the file on the higher claim is first");
    for (blob, claim) in [(ids[0], high), (ids[1], low)] {
        let on: Vec<(Uuid, String)> =
            sqlx::query_as("SELECT claim_id, visibility FROM blob_claims WHERE blob_id = $1")
                .bind(blob)
                .fetch_all(&fx.db.admin)
                .await
                .unwrap();
        assert_eq!(on, [(claim, "group".to_string())]);
    }
}

// A team's file made public since cannot go on a group claim again. The batch
// is refused as it is checked, by the call and by the PUT, naming the reason;
// a new file before it leaves nothing on disk.
// Kills: the stored blob's pair not compared before files are placed (the
// table's guard refuses later, and the first file stays).
#[tokio::test]
async fn a_stored_file_with_wider_readers_is_refused_before_any_file() {
    let fx = setup().await;
    let own = fx.h1.personal_group;
    let c = fx.group_claim(&fx.h1, own).await;
    let bytes = b"the team's file".to_vec();
    let token = key()
        .sign_figures(&FigureGrant {
            items: vec![FigureGrantItem {
                blob_id: figure_blob_id(
                    fx.h1.agent,
                    &Ownership::group(own),
                    &Sha256::digest(&bytes).into(),
                ),
                ..grant(&fx.h1, c, &bytes, 300).items.remove(0)
            }],
            ..grant(&fx.h1, c, &bytes, 300)
        })
        .unwrap();
    let r = put(&fx.rest, &token, &bytes).await;
    assert_eq!(r.status_code(), StatusCode::OK, "{}", r.text());
    let blob = id_of(&r.json::<Value>()["blob_id"]);
    // One transaction, with the interlock a file needs before it is made public.
    let set = |visibility: &'static str| {
        let sql = format!(
            "SELECT set_config('episcience.allow_widen', 'yes', true); \
             UPDATE blobs SET visibility = '{visibility}' WHERE id = '{blob}'"
        );
        let admin = &fx.db.admin;
        async move { sqlx::raw_sql(&sql).execute(admin).await }
    };
    sqlx::query("DELETE FROM blob_claims")
        .execute(&fx.db.admin)
        .await
        .expect("a group claim holds no link of a public file");
    set("public").await.expect("publish the file");

    let batch = |again: FigureArg| many(vec![inline(b"new", &[c]), again]);
    for again in [inline(&bytes, &[c]), upload(&bytes, &[c])] {
        let e = fx.attach(fx.h1.agent, batch(again)).await.unwrap_err();
        assert!(e.starts_with("figures[1]: "), "{e}");
        assert!(e.contains("already stored"), "{e}");
        assert_eq!((fx.count("blobs").await, fx.files()), (1, 1));
    }
    let r = put(&fx.rest, &token, &bytes).await;
    assert_eq!(r.status_code(), StatusCode::CONFLICT, "{}", r.text());
    assert!(r.text().contains("already stored"), "{}", r.text());

    set("group").await.expect("as it was");
    fx.attach(fx.h1.agent, batch(inline(&bytes, &[c])))
        .await
        .expect("control");
    assert_eq!((fx.count("blobs").await, fx.files()), (2, 2));
}
