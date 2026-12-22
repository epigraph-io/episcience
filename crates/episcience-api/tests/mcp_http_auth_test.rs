//! MCP caller identity and token acceptance over the REAL HTTP stack
//! (batch E1a: T-A1 MCP, T-A3 MCP, T-A5, T-A9, and the development opt-out).
//!
//! Every case goes through `episcience_api::mcp::http::router`, the router the
//! binary serves: bearer layer -> rmcp session -> `ServerHandler::call_tool`
//! -> tool. Direct `server.tool(..)` calls would bypass `call_tool` and could
//! not catch a removed gate.
//!
//! Run with `DATABASE_URL` pointing at a migrated throwaway `*_test` database.
#[path = "../../episcience-db/tests/support/mod.rs"]
mod testdb;

use rmcp::handler::server::wrapper::Parameters;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

#[path = "support/token.rs"]
mod token;
use token::{jwt_secret_bytes, mcp_jwt, mcp_read_only_jwt, mint, TokenSpec};

#[path = "support/mcp_http.rs"]
mod mcp_http;
use mcp_http::{
    bearer_auth, bearer_auth_transition, start_mcp, start_mcp_with_hosts, tool_json, McpClient,
};

use episcience_api::mcp::http::{HostCheck, EXTENSION_AUDIENCE_REQUIRED};

const TOOL_COUNT: usize = 13;

/// The run's shared clone of the E1 template (scripts/e1-test-db.sh). Refuses
/// port 5432 and any database name not ending in `_test`; no default DSN.
async fn connect() -> PgPool {
    testdb::shared_pool("DATABASE_URL").await
}

async fn seed_agent(pool: &PgPool) -> Uuid {
    let id = Uuid::now_v7();
    let pk: Vec<u8> = (0..32u8)
        .map(|i| (id.as_u128() >> (i % 16)) as u8 ^ i)
        .collect();
    sqlx::query(
        r#"INSERT INTO agents (id, public_key, display_name, agent_type, role, state)
           VALUES ($1, $2, $3, 'service', 'custom', 'active')"#,
    )
    .bind(id)
    .bind(&pk)
    .bind(format!("mcp-http-auth-{id}"))
    .execute(pool)
    .await
    .expect("seed agent");
    // As the kernel's OAuth mint path does for every token's agent: a live
    // personal group (admin). Without one the caller may write no group, and
    // the request path refuses every write before it begins (E1g).
    sqlx::query("SELECT public.epigraph_ensure_personal_group($1)")
        .bind(id)
        .execute(pool)
        .await
        .expect("provision the agent's personal group");
    id
}

async fn start(pool: &PgPool) -> (std::net::SocketAddr, tempfile::TempDir) {
    let blob_dir = tempfile::TempDir::new().expect("blob dir");
    let addr = start_mcp(
        pool.clone(),
        blob_dir.path().to_path_buf(),
        bearer_auth(&jwt_secret_bytes()),
    )
    .await;
    (addr, blob_dir)
}

// T-A1 (MCP). Kills: dropping the iss / aud / exp pins, or the bearer layer.
#[tokio::test]
async fn mcp_refuses_wrong_or_missing_iss_aud_and_expired_tokens() {
    let pool = connect().await;
    let (addr, _blobs) = start(&pool).await;
    let good = TokenSpec::valid(Uuid::now_v7());

    // Control: a valid token initializes.
    let mut client = McpClient::new(addr, Some(mint(&good)));
    assert_eq!(client.initialize().await, reqwest::StatusCode::OK);

    let cases = [
        (
            "another extension's aud",
            TokenSpec {
                aud: Some("other-ext".into()),
                ..good.clone()
            },
        ),
        (
            "missing aud",
            TokenSpec {
                aud: None,
                ..good.clone()
            },
        ),
        (
            "wrong iss",
            TokenSpec {
                iss: Some("not-epigraph".into()),
                ..good.clone()
            },
        ),
        (
            "missing iss",
            TokenSpec {
                iss: None,
                ..good.clone()
            },
        ),
        (
            "expired 5s ago",
            TokenSpec {
                exp_offset_secs: -5,
                ..good.clone()
            },
        ),
    ];
    for (label, spec) in cases {
        let mut client = McpClient::new(addr, Some(mint(&spec)));
        assert_eq!(
            client.initialize().await,
            reqwest::StatusCode::UNAUTHORIZED,
            "{label}"
        );
    }
    // No bearer at all.
    let mut client = McpClient::new(addr, None);
    assert_eq!(client.initialize().await, reqwest::StatusCode::UNAUTHORIZED);
}

/// The federation gateway's discovery-token shape: a SERVICE client's token
/// with no `agent_id`, no `owner_id` and a non-claims scope, carrying every
/// claim the kernel's `EpiGraphClaims` requires (`sub` as a uuid, `iss`,
/// `aud`, `exp`, `iat`, `nbf`, `jti`, `scopes`, `client_type`).
fn discovery_spec() -> TokenSpec {
    TokenSpec {
        agent_id: None,
        scopes: vec!["episcience:tools".to_string()],
        client_type: "service".to_string(),
        ..TokenSpec::valid(Uuid::now_v7())
    }
}

// T-A9. A valid principal-less token (the gateway discovery shape above)
// initializes and lists every tool, and every tools/call is refused: the
// kernel-audience discovery token for its audience, and an
// `episcience`-audience principal-less token with principal_required. Kills:
// requiring the principal (or an owner) in the HTTP layer (discovery would
// break), or dropping it from call_tool (the call would run).
#[tokio::test]
async fn principal_less_token_lists_tools_but_cannot_call_them() {
    let pool = connect().await;
    let (addr, _blobs) = start(&pool).await;
    let discovery = mint(&discovery_spec());
    let mut client = McpClient::new(addr, Some(discovery));
    assert_eq!(client.initialize().await, reqwest::StatusCode::OK);

    let tools = client.list_tools().await;
    let listed = tools.result()["tools"]
        .as_array()
        .expect("tools array")
        .len();
    assert_eq!(listed, TOOL_COUNT, "discovery must see every tool");

    let reply = client.call_tool("list_syntheses", json!({})).await;
    assert!(
        reply.error_message().contains(EXTENSION_AUDIENCE_REQUIRED),
        "got: {}",
        reply.error_message()
    );

    // The same shape for this server's audience reaches the principal check.
    let mut client = McpClient::new(
        addr,
        Some(mint(&TokenSpec {
            aud: Some(token::EXTENSION_AUDIENCE.to_string()),
            ..discovery_spec()
        })),
    );
    assert_eq!(client.initialize().await, reqwest::StatusCode::OK);
    let reply = client.call_tool("list_syntheses", json!({})).await;
    assert!(
        reply.error_message().contains("principal_required"),
        "got: {}",
        reply.error_message()
    );

    // Even a principal-less token that holds claims scopes cannot call.
    let scoped = mint(&TokenSpec {
        agent_id: None,
        ..TokenSpec::mcp(Uuid::now_v7())
    });
    let mut client = McpClient::new(addr, Some(scoped));
    assert_eq!(client.initialize().await, reqwest::StatusCode::OK);
    let reply = client.call_tool("list_syntheses", json!({})).await;
    assert!(reply.error_message().contains("principal_required"));
}

// The claims the kernel's token type REQUIRES are required here too: a
// discovery-shaped token missing any one of `iat`, `nbf`, `jti` or
// `client_type` (or with a non-uuid `sub`) is refused at `initialize` with
// 401, while the complete shape is accepted. This is why a hand-minted
// gateway discovery token must carry them all (docs/kernel-pin.md). Kills: a
// validator that silently accepts a token the kernel's own validator refuses
// (for example a local claims type with serde defaults), which would make the
// deploy precondition on the discovery token's shape wrong.
#[tokio::test]
async fn discovery_token_missing_a_required_claim_is_refused() {
    let pool = connect().await;
    let (addr, _blobs) = start(&pool).await;

    let mut client = McpClient::new(addr, Some(mint(&discovery_spec())));
    assert_eq!(client.initialize().await, reqwest::StatusCode::OK);

    for claim in ["iat", "nbf", "jti", "client_type"] {
        let token = mint(&TokenSpec {
            omit: vec![claim],
            ..discovery_spec()
        });
        let mut client = McpClient::new(addr, Some(token));
        assert_eq!(
            client.initialize().await,
            reqwest::StatusCode::UNAUTHORIZED,
            "a discovery token without `{claim}` must be refused"
        );
    }

    // `sub` present but not a uuid.
    let mut payload: serde_json::Value = serde_json::from_slice(&base64_url_decode(
        mint(&discovery_spec()).split('.').nth(1).expect("payload"),
    ))
    .expect("payload JSON");
    payload["sub"] = json!("gateway-discovery");
    let token = jsonwebtoken_kernel::encode(
        &jsonwebtoken_kernel::Header::new(jsonwebtoken_kernel::Algorithm::HS256),
        &payload,
        &jsonwebtoken_kernel::EncodingKey::from_secret(&jwt_secret_bytes()),
    )
    .expect("re-sign");
    let mut client = McpClient::new(addr, Some(token));
    assert_eq!(
        client.initialize().await,
        reqwest::StatusCode::UNAUTHORIZED,
        "a non-uuid sub must be refused"
    );
}

fn base64_url_decode(s: &str) -> Vec<u8> {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(s)
        .expect("base64url")
}

// T-A3 (MCP). A claims:read-only token is refused on every write tool with
// insufficient_scope, and may call a read tool. Kills: removing the scope
// check from call_tool, or mapping a write tool to claims:read.
#[tokio::test]
async fn read_only_token_is_refused_on_every_write_tool() {
    let pool = connect().await;
    let (addr, _blobs) = start(&pool).await;
    let agent = seed_agent(&pool).await;
    let mut client = McpClient::new(addr, Some(mcp_read_only_jwt(agent)));
    assert_eq!(client.initialize().await, reqwest::StatusCode::OK);

    let marker = format!("e1a-ro-{}", Uuid::now_v7());
    let writes = [
        ("synthesize", json!({"query": marker})),
        (
            "propose_protocol",
            json!({"title": marker, "steps": [{"order": 1, "instruction": "x"}]}),
        ),
        (
            "add_observation",
            json!({"sample_id": Uuid::now_v7(), "content": marker}),
        ),
        (
            "countersign",
            json!({"claim_id": Uuid::now_v7(), "signature_meaning": "approved",
                   "signature_hex": "00".repeat(64), "public_key_hex": "00".repeat(32)}),
        ),
        ("attach_blob", json!({"file_bytes_base64": "aGVsbG8="})),
        (
            "register_external_blob",
            json!({"location_uri": format!("pvc://gate/{marker}"), "content_hash": "ab".repeat(32),
                   "hash_algorithm": "sha256", "size_bytes": 1, "filename": "gate.dcd"}),
        ),
        ("wiki_generate_article", json!({"theme_id": Uuid::now_v7()})),
        (
            "attach_figure",
            json!({"figures": [{"links": [{"claim_id": Uuid::now_v7(), "relation": "illustrates"}],
                                "file_bytes_base64": "aGVsbG8="}]}),
        ),
    ];
    for (tool, args) in writes {
        let reply = client.call_tool(tool, args).await;
        assert!(
            reply.error_message().contains("insufficient_scope"),
            "{tool}: got {}",
            reply.error_message()
        );
    }
    let written: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM protocols WHERE title = $1)
              + (SELECT count(*) FROM syntheses WHERE query = $1)",
    )
    .bind(&marker)
    .fetch_one(&pool)
    .await
    .expect("count");
    assert_eq!(written, 0, "a refused write tool must write nothing");

    // Control: the same token may call a read tool.
    let reply = client.call_tool("list_syntheses", json!({})).await;
    reply.result();
}

// T-A5. propose_protocol over HTTP stores authored_by = the token's agent,
// for two different callers on the same server. Kills: any server-wide
// identity (a service-agent fallback, a constant, the first caller cached).
#[tokio::test]
async fn propose_protocol_is_authored_by_the_calling_agent() {
    let pool = connect().await;
    let (addr, _blobs) = start(&pool).await;
    for _ in 0..2 {
        let agent = seed_agent(&pool).await;
        let mut client = McpClient::new(addr, Some(mcp_jwt(agent)));
        assert_eq!(client.initialize().await, reqwest::StatusCode::OK);
        let reply = client
            .call_tool(
                "propose_protocol",
                json!({"title": "caller identity", "steps": [{"order": 1, "instruction": "x"}]}),
            )
            .await;
        let id: Uuid = tool_json(reply.result())["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let authored_by: Uuid =
            sqlx::query_scalar("SELECT authored_by FROM protocols WHERE id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .expect("protocol row");
        assert_eq!(authored_by, agent, "authored_by must be the caller");
    }
}

// T-A5 (synthesize twin). Two callers on ONE server each call `synthesize`;
// the synthesis row AND its job payload are owned by that caller, the owner
// sees the private row, and the other caller cannot get it. Kills: the
// synthesize arm ignoring the handed-over caller for the row owner
// (`create_pending_tx`) or for the job payload's `agent_id` (the worker acts
// as that agent), and any server-wide identity.
#[tokio::test]
async fn synthesize_is_owned_by_the_calling_agent() {
    let pool = connect().await;
    let (addr, _blobs) = start(&pool).await;
    let mut created = Vec::new();
    for _ in 0..2 {
        let agent = seed_agent(&pool).await;
        let mut client = McpClient::new(addr, Some(mcp_jwt(agent)));
        assert_eq!(client.initialize().await, reqwest::StatusCode::OK);
        let marker = format!("e1a-synth-owner-{}", Uuid::now_v7());
        let reply = client
            .call_tool("synthesize", json!({"query": marker}))
            .await;
        let id: Uuid = tool_json(reply.result())["synthesis_id"]
            .as_str()
            .expect("synthesis_id")
            .parse()
            .expect("uuid");
        let (owner, visibility): (Uuid, String) =
            sqlx::query_as("SELECT agent_id, visibility FROM syntheses WHERE id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .expect("synthesis row");
        assert_eq!(owner, agent, "syntheses.agent_id must be the caller");
        assert_eq!(
            visibility, "group",
            "default visibility (the kernel vocabulary)"
        );
        let payload_agent: Option<String> =
            sqlx::query_scalar("SELECT payload->>'agent_id' FROM synthesis_jobs WHERE id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .expect("job row");
        assert_eq!(
            payload_agent.as_deref(),
            Some(agent.to_string().as_str()),
            "the job payload's agent_id must be the caller"
        );
        created.push((agent, id, client));
    }

    // The owner reads its private synthesis; the other caller cannot.
    let (_, h1_synthesis, _) = &created[0];
    let h1_synthesis = *h1_synthesis;
    {
        let (_, _, h1) = &mut created[0];
        let listed = h1.call_tool("list_syntheses", json!({"limit": 500})).await;
        let ids: Vec<String> = tool_json(listed.result())
            .as_array()
            .expect("array")
            .iter()
            .map(|r| r["id"].as_str().unwrap_or_default().to_string())
            .collect();
        assert!(
            ids.contains(&h1_synthesis.to_string()),
            "the owner must list its own private synthesis"
        );
        let got = h1
            .call_tool("get_synthesis", json!({"synthesis_id": h1_synthesis}))
            .await;
        assert_eq!(
            tool_json(got.result())["id"].as_str(),
            Some(h1_synthesis.to_string().as_str())
        );
    }
    let (_, _, h2) = &mut created[1];
    let got = h2
        .call_tool("get_synthesis", json!({"synthesis_id": h1_synthesis}))
        .await;
    assert!(
        got.error_message().contains("not found"),
        "another caller must not read the private synthesis, got {}",
        got.error_message()
    );
}

/// Arguments that make each read tool SUCCEED for `synthesis` (owned by the
/// caller). Panics on a read tool with no entry, so a new read tool must be
/// added here (and so is covered by the scope tests below).
fn read_tool_args(tool: &str, synthesis: Uuid) -> serde_json::Value {
    match tool {
        "recall_synthesis" => json!({"query": "scope coverage"}),
        "get_synthesis" => json!({"synthesis_id": synthesis}),
        "list_syntheses" => json!({"limit": 500}),
        // A PUBLIC claim every caller can read (scripts/ci-seed.sql): the
        // tool answers "not found" for a claim the caller cannot read.
        "list_countersignatures" => {
            json!({"claim_id": Uuid::from_u128(0xaaaaaaaa_aaaa_aaaa_aaaa_aaaaaaaaaaaa)})
        }
        "list_figures" => json!({"claim_ids": [Uuid::now_v7()]}),
        other => panic!("read tool {other} has no arguments in read_tool_args"),
    }
}

// T-A3 (MCP read half). Every tool the scope table maps to `claims:read`
// SUCCEEDS over HTTP with a `claims:read`-only token, and is refused with
// insufficient_scope for a `claims:write`-only token (write does not imply
// read). Kills: mapping any read tool to `claims:write` (read-only callers
// would break), or skipping the scope check for reads.
#[tokio::test]
async fn read_tools_need_exactly_claims_read() {
    use episcience_api::auth::scopes::{CLAIMS_READ, MCP_TOOL_SCOPES};
    let pool = connect().await;
    let (addr, _blobs) = start(&pool).await;
    let agent = seed_agent(&pool).await;

    // A synthesis the caller owns, so get_synthesis has a row to return.
    let mut rw = McpClient::new(addr, Some(mcp_jwt(agent)));
    assert_eq!(rw.initialize().await, reqwest::StatusCode::OK);
    let created = rw
        .call_tool("synthesize", json!({"query": "read scope fixture"}))
        .await;
    let synthesis: Uuid = tool_json(created.result())["synthesis_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let read_tools: Vec<&str> = MCP_TOOL_SCOPES
        .iter()
        .filter(|(_, scope)| *scope == CLAIMS_READ)
        .map(|(name, _)| *name)
        .collect();
    assert_eq!(
        read_tools.len(),
        5,
        "the scope table lists five read tools: {read_tools:?}"
    );

    let mut ro = McpClient::new(addr, Some(mcp_read_only_jwt(agent)));
    assert_eq!(ro.initialize().await, reqwest::StatusCode::OK);
    let write_only = mint(&TokenSpec {
        scopes: vec![token::CLAIMS_WRITE.to_string()],
        ..TokenSpec::mcp(agent)
    });
    let mut wo = McpClient::new(addr, Some(write_only));
    assert_eq!(wo.initialize().await, reqwest::StatusCode::OK);

    for tool in read_tools {
        let args = read_tool_args(tool, synthesis);
        // `result()` panics on a JSON-RPC error, so this asserts success.
        let ok = ro.call_tool(tool, args.clone()).await;
        let _ = tool_json(ok.result());
        let refused = wo.call_tool(tool, args).await;
        assert!(
            refused.error_message().contains("insufficient_scope"),
            "{tool}: a claims:write-only token must be refused, got {}",
            refused.error_message()
        );
    }
}

// A session is bound to the caller that opened it. Another caller's valid
// token on that session id gets rmcp's unknown-session answer (404 for
// tools/list and tools/call since rmcp 3.x, 202 for DELETE), writes nothing, closes nothing,
// and the owner's session keeps working; a refreshed token of the SAME client and agent keeps the
// session; a caller cannot ride a principal-less (discovery) session; the
// owner's DELETE ends the session. Kills: removing the binding layer (the
// foreign call would run as the foreign caller and the foreign DELETE would
// tear the session down), binding on the raw token instead of the caller, or
// binding on the OAuth client alone (the same client with another agent).
#[tokio::test]
async fn a_session_is_bound_to_the_caller_that_opened_it() {
    let pool = connect().await;
    let (addr, _blobs) = start(&pool).await;
    let (h1, h2) = (seed_agent(&pool).await, seed_agent(&pool).await);
    let h1_client_id = Uuid::now_v7();
    let h1_token = |_: ()| {
        mint(&TokenSpec {
            sub: Some(h1_client_id),
            ..TokenSpec::mcp(h1)
        })
    };

    let mut owner = McpClient::new(addr, Some(h1_token(())));
    assert_eq!(owner.initialize().await, reqwest::StatusCode::OK);
    let session = owner.session().expect("session id");

    let marker = format!("e1a-session-{}", Uuid::now_v7());
    let mut intruder = McpClient::on_session(addr, Some(mcp_jwt(h2)), session.clone());
    assert_eq!(
        intruder.list_tools().await.status,
        reqwest::StatusCode::NOT_FOUND
    );
    let call = intruder
        .call_tool(
            "propose_protocol",
            json!({"title": marker, "steps": [{"order": 1, "instruction": "x"}]}),
        )
        .await;
    assert_eq!(call.status, reqwest::StatusCode::NOT_FOUND);
    // rmcp answers DELETE of an unknown id with 202, so a foreign DELETE gets
    // 202 too, but closes nothing: the refreshed owner below still lists, and
    // the same-client call below is still refused (the binding survived).
    assert_eq!(
        intruder.delete_session().await,
        reqwest::StatusCode::ACCEPTED
    );
    // The SAME OAuth client carrying a different agent is a different
    // principal: refused too (the binding is (client, agent), not the client).
    let mut same_client = McpClient::on_session(
        addr,
        Some(mint(&TokenSpec {
            sub: Some(h1_client_id),
            ..TokenSpec::mcp(h2)
        })),
        session.clone(),
    );
    let call = same_client
        .call_tool(
            "propose_protocol",
            json!({"title": marker, "steps": [{"order": 1, "instruction": "x"}]}),
        )
        .await;
    assert_eq!(call.status, reqwest::StatusCode::NOT_FOUND);
    let written: i64 = sqlx::query_scalar("SELECT count(*) FROM protocols WHERE title = $1")
        .bind(&marker)
        .fetch_one(&pool)
        .await
        .expect("count");
    assert_eq!(written, 0, "a foreign caller must not act on the session");

    // The owner's session survived, including with a refreshed token (new jti
    // and exp, same client and agent).
    let mut refreshed = McpClient::on_session(addr, Some(h1_token(())), session.clone());
    let tools = refreshed.list_tools().await;
    assert_eq!(
        tools.result()["tools"].as_array().unwrap().len(),
        TOOL_COUNT
    );

    // A caller cannot ride a principal-less discovery session.
    let mut discovery = McpClient::new(
        addr,
        Some(mint(&TokenSpec {
            agent_id: None,
            scopes: vec!["episcience:tools".to_string()],
            ..TokenSpec::mcp(Uuid::now_v7())
        })),
    );
    assert_eq!(discovery.initialize().await, reqwest::StatusCode::OK);
    let mut rider = McpClient::on_session(
        addr,
        Some(mcp_jwt(h2)),
        discovery.session().expect("discovery session"),
    );
    let ride = rider
        .call_tool(
            "propose_protocol",
            json!({"title": marker, "steps": [{"order": 1, "instruction": "x"}]}),
        )
        .await;
    assert_eq!(ride.status, reqwest::StatusCode::NOT_FOUND);

    // The owner ends its own session.
    assert!(owner.delete_session().await.is_success());
    assert_eq!(
        refreshed.list_tools().await.status,
        reqwest::StatusCode::NOT_FOUND,
        "a deleted session is gone"
    );
}

/// One raw HTTP exchange on `/mcp`, reduced to what a caller can observe:
/// status, the sorted header names and values (minus `date`), and the body.
async fn raw_exchange(
    addr: std::net::SocketAddr,
    method: reqwest::Method,
    token: &str,
    session: &str,
    body: Option<serde_json::Value>,
) -> (reqwest::StatusCode, Vec<(String, String)>, Vec<u8>) {
    let mut req = reqwest::Client::new()
        .request(method, format!("http://{addr}/mcp"))
        .header("authorization", format!("Bearer {token}"))
        .header("accept", "application/json, text/event-stream")
        .header("mcp-session-id", session);
    if let Some(b) = body {
        req = req
            .header("content-type", "application/json")
            .body(b.to_string());
    }
    let resp = req.send().await.expect("send");
    let status = resp.status();
    let mut headers: Vec<(String, String)> = resp
        .headers()
        .iter()
        .filter(|(k, _)| k.as_str() != "date")
        .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("?").to_string()))
        .collect();
    headers.sort();
    // A request that reaches a live session's SSE stream never completes;
    // bound the read so that case fails instead of hanging the suite.
    let body = tokio::time::timeout(std::time::Duration::from_secs(10), resp.bytes())
        .await
        .unwrap_or_else(|_| panic!("no complete answer within 10 s (status {status}): the request reached a live session"))
        .expect("body")
        .to_vec();
    (status, headers, body)
}

// Review E1a-D3: for a well-formed POST (tools/list, tools/call), GET (SSE)
// and DELETE, a session bound to ANOTHER caller is answered exactly as rmcp
// answers a session id that does not exist (status, headers, body), so a
// caller holding a candidate id cannot learn that it exists; and the foreign
// DELETE closes nothing. Kills: the refusal built as a `(StatusCode, &str)`
// tuple (adds a `content-type`), a foreign DELETE answered 401 (rmcp says 202
// for an unknown id), and a foreign DELETE forwarded to rmcp (it would close
// the owner's session).
#[tokio::test]
async fn a_foreign_session_is_answered_like_an_unknown_one() {
    let pool = connect().await;
    let (addr, _blobs) = start(&pool).await;
    let (h1, h2) = (seed_agent(&pool).await, seed_agent(&pool).await);

    let mut owner = McpClient::new(addr, Some(mcp_jwt(h1)));
    assert_eq!(owner.initialize().await, reqwest::StatusCode::OK);
    let bound = owner.session().expect("session id");
    let unknown = Uuid::new_v4().to_string();
    let intruder = mcp_jwt(h2);

    let list = json!({"jsonrpc": "2.0", "id": 7, "method": "tools/list", "params": {}});
    let call = json!({"jsonrpc": "2.0", "id": 8, "method": "tools/call",
        "params": {"name": "list_syntheses", "arguments": {}}});
    let cases = [
        ("POST tools/list", reqwest::Method::POST, Some(list)),
        ("POST tools/call", reqwest::Method::POST, Some(call)),
        ("GET", reqwest::Method::GET, None),
        ("DELETE", reqwest::Method::DELETE, None),
    ];
    for (name, method, body) in cases {
        let on_unknown =
            raw_exchange(addr, method.clone(), &intruder, &unknown, body.clone()).await;
        let on_bound = raw_exchange(addr, method, &intruder, &bound, body).await;
        assert!(
            on_unknown.0.is_client_error() || on_unknown.0 == reqwest::StatusCode::ACCEPTED,
            "{name}: control must be rmcp's unknown-session answer, got {}",
            on_unknown.0
        );
        assert_eq!(on_bound, on_unknown, "{name}: foreign != unknown");
    }

    // Nothing was closed: the owner still lists on its session.
    let tools = owner.list_tools().await;
    assert_eq!(
        tools.result()["tools"].as_array().unwrap().len(),
        TOOL_COUNT
    );
}

// Backlog 1a8bde83, over the production stack: once the kernel signs EdDSA
// (`EPIGRAPH_JWT_SIGNING_KEY`), the token its RFC 8693 exchange mints for
// this server initializes and calls a tool as its agent through a listener
// that holds only the kernel's published keys; an HS256 token from the shared
// secret is refused there (the accept window is closed) and admitted only
// while the window is open. Kills: the listener still verifying by the
// shared secret alone (the EdDSA token is refused), and a window that stays
// open without the secret.
#[tokio::test]
async fn a_kernel_eddsa_token_calls_a_tool_through_a_jwks_listener() {
    use episcience_api::mcp::http::{BearerAuth, KernelAudienceOnCall, McpHttpAuth};
    let pool = connect().await;
    let agent = seed_agent(&pool).await;
    let kernel = epigraph_auth::JwtConfig::from_ed25519_seed(&[42; 32]);
    let jwks = serde_json::to_string(&kernel.jwks()).expect("JWK Set");
    let (subject, _) = kernel
        .issue_access_token(
            Uuid::now_v7(),
            vec!["claims:read".to_string(), "claims:write".to_string()],
            "human",
            None,
            Some(agent),
            chrono::Duration::minutes(10),
            epigraph_auth::AccessTokenBinding::default(),
        )
        .expect("kernel mint");
    let exchanged = kernel
        .exchange_token(&subject, "episcience", &["episcience".to_string()], None)
        .expect("kernel token exchange")
        .token;
    // The boot path's verifier for `EPIGRAPH_JWT_JWKS` alone.
    let jwks_only = McpHttpAuth::Bearer(BearerAuth::new(
        episcience_api::config::jwt_verifier(Some(jwks.clone()), None)
            .expect("the kernel's JWK Set is accepted"),
        KernelAudienceOnCall::Refuse,
    ));
    let blob_dir = tempfile::TempDir::new().expect("blob dir");
    let addr = start_mcp(pool.clone(), blob_dir.path().to_path_buf(), jwks_only).await;

    let mut client = McpClient::new(addr, Some(exchanged.clone()));
    assert_eq!(client.initialize().await, reqwest::StatusCode::OK);
    let marker = format!("eddsa-{}", Uuid::now_v7());
    let id: Uuid = tool_json(propose(&mut client, &marker).await.result())["id"]
        .as_str()
        .expect("protocol id")
        .parse()
        .expect("uuid");
    let authored_by: Uuid = sqlx::query_scalar("SELECT authored_by FROM protocols WHERE id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .expect("protocol row");
    assert_eq!(authored_by, agent, "the call acts as the token's agent");

    let mut hs256 = McpClient::new(addr, Some(mcp_jwt(agent)));
    assert_eq!(
        hs256.initialize().await,
        reqwest::StatusCode::UNAUTHORIZED,
        "no HS256 token without the accept window"
    );

    // The accept window, composed as `config::jwt_verifier` composes it (the
    // test secret may be the dev literal, which that function refuses).
    let window = McpHttpAuth::Bearer(BearerAuth::new(
        epigraph_auth::JwtConfig::verifier_from_jwks(&jwks)
            .expect("JWK Set")
            .with_hs256_accept(&jwt_secret_bytes()),
        KernelAudienceOnCall::Refuse,
    ));
    let window = start_mcp(pool.clone(), blob_dir.path().to_path_buf(), window).await;
    for token in [mcp_jwt(agent), exchanged] {
        let mut client = McpClient::new(window, Some(token));
        assert_eq!(client.initialize().await, reqwest::StatusCode::OK);
        client.call_tool("list_syntheses", json!({})).await.result();
    }
}

/// `initialize` with a valid bearer and an explicit `Host` header; the status.
async fn initialize_with_host(addr: std::net::SocketAddr, host: &str, token: &str) -> u16 {
    reqwest::Client::new()
        .post(format!("http://{addr}/mcp"))
        .header("host", host)
        .header("authorization", format!("Bearer {token}"))
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .body(
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-03-26", "capabilities": {},
                "clientInfo": {"name": "episcience-test", "version": "0"}}})
            .to_string(),
        )
        .send()
        .await
        .expect("send initialize")
        .status()
        .as_u16()
}

// The DNS-rebinding guard (rmcp's Host check, CVE-2026-42559 class; rmcp 0.15
// checked nothing). A TCP listener serves loopback names, its listen address
// and the operator's `EPISCIENCE_MCP_ALLOWED_HOSTS` entries (on any port), and
// refuses every other Host with 403 even with a valid bearer: a page whose
// DNS rebinds to the listener sends its own name. A unix-socket listener has
// no Host check. Kills: the bump left on rmcp 0.15 (every Host served), the
// listener built without the allowlist (rmcp's loopback-only default would
// refuse the operator's name), and a unix socket given the TCP check.
#[tokio::test]
async fn the_tcp_listener_serves_only_allowlisted_hosts() {
    let pool = connect().await;
    let h1 = seed_agent(&pool).await;
    let token = mcp_jwt(h1);
    let blob_dir = tempfile::TempDir::new().expect("blob dir");
    let tcp = HostCheck::for_listen("192.0.2.10:8093", &["episcience.internal".to_string()]);
    let addr = start_mcp_with_hosts(
        pool.clone(),
        blob_dir.path().to_path_buf(),
        bearer_auth(&jwt_secret_bytes()),
        tcp,
    )
    .await;
    for served in [
        "127.0.0.1:8093",
        "localhost",
        "[::1]:8093",
        "192.0.2.10:8093",
        "episcience.internal",
        "EPISCIENCE.internal:443",
    ] {
        assert_eq!(
            initialize_with_host(addr, served, &token).await,
            200,
            "{served} must be served"
        );
    }
    for refused in [
        "evil.example",
        "evil.example:8093",
        "episcience.internal.evil.example",
        "192.0.2.11:8093",
    ] {
        assert_eq!(
            initialize_with_host(addr, refused, &token).await,
            403,
            "{refused} must be refused"
        );
    }

    let unix = start_mcp_with_hosts(
        pool.clone(),
        blob_dir.path().to_path_buf(),
        bearer_auth(&jwt_secret_bytes()),
        HostCheck::for_listen("unix:/run/episcience/mcp.sock", &[]),
    )
    .await;
    assert_eq!(
        initialize_with_host(unix, "evil.example", &token).await,
        200,
        "a unix-socket listener has no Host check"
    );
}

// The development opt-out attaches no caller: tools list, calls are refused.
// Kills: an opt-out that injects a permissive or service caller.
#[tokio::test]
async fn unauthenticated_mode_can_list_but_never_call() {
    let pool = connect().await;
    let blob_dir = tempfile::TempDir::new().expect("blob dir");
    let addr = start_mcp(
        pool.clone(),
        blob_dir.path().to_path_buf(),
        episcience_api::mcp::http::McpHttpAuth::Unauthenticated,
    )
    .await;
    let mut client = McpClient::new(addr, None);
    assert_eq!(client.initialize().await, reqwest::StatusCode::OK);
    let tools = client.list_tools().await;
    assert_eq!(
        tools.result()["tools"].as_array().unwrap().len(),
        TOOL_COUNT
    );
    let reply = client.call_tool("list_syntheses", json!({})).await;
    assert!(
        reply.error_message().starts_with("Unauthorized"),
        "got: {}",
        reply.error_message()
    );
}

// Defence in depth: a tool method reached without `call_tool` (no caller in
// the extensions) refuses instead of running as anyone.
#[tokio::test]
async fn tool_method_without_a_caller_is_refused() {
    use std::sync::Arc;
    let pool = connect().await;
    let embedder: Arc<dyn epigraph_embeddings::EmbeddingService> = Arc::new(
        epigraph_embeddings::MockProvider::new(epigraph_embeddings::EmbeddingConfig::openai(1536)),
    );
    let server = episcience_api::mcp::EpiscienceServer::new(
        testdb::app_db_for(&pool).await,
        embedder,
        std::env::temp_dir(),
        1024,
    );
    let err = server
        .list_syntheses(
            Parameters(episcience_api::mcp::queries::ListSynthesesArgs {
                limit: None,
                offset: None,
                include_stale: None,
                skill_name: None,
            }),
            rmcp::model::Extensions::new(),
        )
        .await
        .expect_err("no caller, no call");
    assert!(err.message.contains("no authenticated caller"));
}

// ── Audience (backlog c9b82fae): tools/call needs aud = episcience ─────────
//
// The kernel gateway exchanges the caller's kernel token (aud = epigraph-api)
// for a short-lived token with aud = episcience (RFC 8693) and forwards only
// that on tools/call; its discovery session still sends a kernel-audience
// token to initialize and list tools.

/// Write one protocol titled `marker` through `client`; the reply.
async fn propose(client: &mut McpClient, marker: &str) -> mcp_http::Reply {
    client
        .call_tool(
            "propose_protocol",
            json!({"title": marker, "steps": [{"order": 1, "instruction": "x"}]}),
        )
        .await
}

async fn protocols_titled(pool: &PgPool, marker: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM protocols WHERE title = $1")
        .bind(marker)
        .fetch_one(pool)
        .await
        .expect("count protocols")
}

// Strict mode (the default): a valid kernel-audience token for a real,
// fully scoped principal still opens a session and lists tools, but every
// tools/call is refused before any tool runs (a read and a write; nothing is
// written). Control: the same agent's episcience-audience token calls. Kills:
// no audience gate on tools/call (the confused-deputy path: a kernel token
// forwarded or replayed to this server acts as its holder), a gate only on
// writes, or a strict default that is not strict.
#[tokio::test]
async fn tools_call_with_a_kernel_audience_token_is_refused_in_strict_mode() {
    let pool = connect().await;
    let (addr, _blobs) = start(&pool).await;
    let agent = seed_agent(&pool).await;
    let marker = format!("aud-strict-{}", Uuid::now_v7());

    let mut kernel = McpClient::new(addr, Some(mint(&TokenSpec::valid(agent))));
    assert_eq!(kernel.initialize().await, reqwest::StatusCode::OK);
    assert_eq!(
        kernel.list_tools().await.result()["tools"]
            .as_array()
            .map(Vec::len),
        Some(TOOL_COUNT)
    );
    let read = kernel.call_tool("list_syntheses", json!({})).await;
    assert!(
        read.error_message().contains(EXTENSION_AUDIENCE_REQUIRED),
        "a kernel-audience read must be refused: {}",
        read.error_message()
    );
    let write = propose(&mut kernel, &marker).await;
    assert!(
        write.error_message().contains(EXTENSION_AUDIENCE_REQUIRED),
        "a kernel-audience write must be refused: {}",
        write.error_message()
    );
    assert_eq!(protocols_titled(&pool, &marker).await, 0, "nothing written");

    // Control: the same principal through the exchanged audience.
    let mut exchanged = McpClient::new(
        addr,
        Some(mint(&TokenSpec {
            aud: Some("episcience".to_string()),
            ..TokenSpec::valid(agent)
        })),
    );
    assert_eq!(exchanged.initialize().await, reqwest::StatusCode::OK);
    exchanged
        .call_tool("list_syntheses", json!({}))
        .await
        .result();
}

// An episcience-audience token (what the kernel's token exchange mints) opens
// a session, lists every tool, reads, and writes as its agent. Kills: a bearer
// layer that still accepts only the kernel audience (every federated call
// would fail once the gateway exchanges), or one that validates the new
// audience but drops the principal or scopes it carries.
#[tokio::test]
async fn tools_call_with_an_episcience_audience_token_is_accepted() {
    let pool = connect().await;
    let (addr, _blobs) = start(&pool).await;
    let agent = seed_agent(&pool).await;
    let marker = format!("aud-ext-{}", Uuid::now_v7());
    let token = mint(&TokenSpec {
        aud: Some("episcience".to_string()),
        ..TokenSpec::valid(agent)
    });

    let mut client = McpClient::new(addr, Some(token));
    assert_eq!(client.initialize().await, reqwest::StatusCode::OK);
    assert_eq!(
        client.list_tools().await.result()["tools"]
            .as_array()
            .map(Vec::len),
        Some(TOOL_COUNT)
    );
    client.call_tool("list_syntheses", json!({})).await.result();
    let reply = propose(&mut client, &marker).await;
    let id: Uuid = tool_json(reply.result())["id"]
        .as_str()
        .expect("protocol id")
        .parse()
        .expect("uuid");
    let authored_by: Uuid = sqlx::query_scalar("SELECT authored_by FROM protocols WHERE id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .expect("protocol row");
    assert_eq!(authored_by, agent, "the call acts as the token's agent");

    // Same audience, but expired or from another issuer: refused at the
    // bearer layer like a kernel token would be.
    for (label, spec) in [
        (
            "expired",
            TokenSpec {
                aud: Some("episcience".to_string()),
                exp_offset_secs: -5,
                ..TokenSpec::valid(agent)
            },
        ),
        (
            "wrong iss",
            TokenSpec {
                aud: Some("episcience".to_string()),
                iss: Some("not-epigraph".to_string()),
                ..TokenSpec::valid(agent)
            },
        ),
        (
            "audience list",
            TokenSpec {
                aud_list: Some(vec!["episcience".to_string()]),
                ..TokenSpec::valid(agent)
            },
        ),
    ] {
        let mut client = McpClient::new(addr, Some(mint(&spec)));
        assert_eq!(
            client.initialize().await,
            reqwest::StatusCode::UNAUTHORIZED,
            "{label}"
        );
    }
}

// Discovery is unchanged in strict mode: the gateway's kernel-audience
// discovery token (service client, no agent) and a kernel-audience agent
// token both initialize and list every tool. Kills: an over-tight fix that
// requires aud = episcience at the bearer layer (the gateway could no longer
// discover episcience's tools).
#[tokio::test]
async fn discovery_with_a_kernel_audience_token_is_accepted_in_strict_mode() {
    let pool = connect().await;
    let (addr, _blobs) = start(&pool).await;
    let agent = seed_agent(&pool).await;
    for (label, token) in [
        ("gateway discovery token", mint(&discovery_spec())),
        ("kernel agent token", mint(&TokenSpec::valid(agent))),
    ] {
        let mut client = McpClient::new(addr, Some(token));
        assert_eq!(
            client.initialize().await,
            reqwest::StatusCode::OK,
            "{label}"
        );
        assert_eq!(
            client.list_tools().await.result()["tools"]
                .as_array()
                .map(Vec::len),
            Some(TOOL_COUNT),
            "{label}"
        );
    }
}

// The deploy-transition switch: the SAME kernel-audience token and the SAME
// calls are refused by a strict listener and admitted by one with the switch
// set. With the switch set the audience check is widened by exactly one
// audience: another extension's token is still refused at the bearer layer,
// and a principal-less kernel token is still refused on tools/call. Kills: a
// switch that is ignored, one that is on by default, or one that turns
// audience checking off altogether.
#[tokio::test]
async fn the_transition_switch_admits_a_kernel_token_on_tools_call_only_when_set() {
    let pool = connect().await;
    let (strict, _b1) = start(&pool).await;
    let blobs = tempfile::TempDir::new().expect("blob dir");
    let transition = start_mcp(
        pool.clone(),
        blobs.path().to_path_buf(),
        bearer_auth_transition(&jwt_secret_bytes()),
    )
    .await;
    let agent = seed_agent(&pool).await;
    let kernel_token = mint(&TokenSpec::valid(agent));

    let refused = format!("aud-switch-off-{}", Uuid::now_v7());
    let mut off = McpClient::new(strict, Some(kernel_token.clone()));
    assert_eq!(off.initialize().await, reqwest::StatusCode::OK);
    let reply = propose(&mut off, &refused).await;
    assert!(
        reply.error_message().contains(EXTENSION_AUDIENCE_REQUIRED),
        "switch unset: {}",
        reply.error_message()
    );
    assert_eq!(protocols_titled(&pool, &refused).await, 0);

    let admitted = format!("aud-switch-on-{}", Uuid::now_v7());
    let mut on = McpClient::new(transition, Some(kernel_token));
    assert_eq!(on.initialize().await, reqwest::StatusCode::OK);
    on.call_tool("list_syntheses", json!({})).await.result();
    propose(&mut on, &admitted).await.result();
    assert_eq!(protocols_titled(&pool, &admitted).await, 1);

    // The exchanged audience still works with the switch set.
    let mut ext = McpClient::new(transition, Some(mcp_jwt(agent)));
    assert_eq!(ext.initialize().await, reqwest::StatusCode::OK);
    ext.call_tool("list_syntheses", json!({})).await.result();

    // Another extension's token: refused at the bearer layer either way.
    let other = mint(&TokenSpec {
        aud: Some("other-ext".to_string()),
        ..TokenSpec::valid(agent)
    });
    for addr in [strict, transition] {
        let mut client = McpClient::new(addr, Some(other.clone()));
        assert_eq!(client.initialize().await, reqwest::StatusCode::UNAUTHORIZED);
    }

    // The switch widens the audience only: no principal, no call.
    let mut discovery = McpClient::new(transition, Some(mint(&discovery_spec())));
    assert_eq!(discovery.initialize().await, reqwest::StatusCode::OK);
    let reply = discovery.call_tool("list_syntheses", json!({})).await;
    assert!(
        reply.error_message().contains("principal_required"),
        "got: {}",
        reply.error_message()
    );
}
