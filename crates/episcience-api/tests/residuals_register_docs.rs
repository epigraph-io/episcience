//! The tenancy contract's residuals register states what the code does
//! (backlog b7a15c4f, 3f5f5b16, 77f9bea2).
//!
//! Each row of the register in `docs/tenancy-contract.md` names an accepted
//! residual, its effect and what closes it. The rows checked here quote the
//! verifier's own constants, so renaming an audience or a variable without
//! updating the register fails this test.

use std::path::Path;

use episcience_api::auth::upload_token::{UPLOAD_PATH, UPLOAD_TOKEN_KEY_VAR};
use episcience_api::config::{JWT_JWKS_VAR, JWT_SECRET_VAR, KERNEL_AUDIENCE_ON_CALL_VAR};
use episcience_api::mcp::http::EXTENSION_AUDIENCE;
use episcience_api::middleware::EXPECTED_AUDIENCE;

fn tenancy_contract() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/tenancy-contract.md");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// The register row whose first cell is `residual`, as its three cells
/// (residual, effect, closed by).
fn register_row(doc: &str, residual: &str) -> (String, String) {
    let register = doc
        .split_once("## Residuals register")
        .expect("docs/tenancy-contract.md has a residuals register")
        .1;
    let prefix = format!("| {residual} |");
    let line = register
        .lines()
        .find(|l| l.starts_with(&prefix))
        .unwrap_or_else(|| panic!("the register has no row `{residual}`"));
    let cells: Vec<&str> = line
        .trim()
        .trim_matches('|')
        .split(" | ")
        .map(str::trim)
        .collect();
    assert_eq!(cells.len(), 3, "row `{residual}` has three cells: {line}");
    (cells[1].to_string(), cells[2].to_string())
}

#[test]
fn self_attested_external_verification_is_accepted_and_names_what_a_consumer_checks() {
    let doc = tenancy_contract();
    let (_, closed_by) = register_row(&doc, "Self-attested external verification");
    assert!(
        closed_by.starts_with("accepted") && closed_by.contains("backlog b7a15c4f"),
        "the residual is accepted, citing b7a15c4f: {closed_by}"
    );
    for field in ["`integrity_ok`", "`self_attested`", "`last_verified_by`"] {
        assert!(
            closed_by.contains(field),
            "the accepted row names {field}: {closed_by}"
        );
    }
    assert!(
        !closed_by.contains("verifier role"),
        "a verifier role is not planned: {closed_by}"
    );
}

#[test]
fn revocation_lag_names_both_listeners_audiences_and_accepts_the_rest_window() {
    let doc = tenancy_contract();
    let (effect, closed_by) = register_row(&doc, "Revocation lag (B-S1)");
    assert!(
        effect.contains("denylist"),
        "the denylist narrowing stays: {effect}"
    );
    assert!(
        effect.contains(&format!("`aud = {EXTENSION_AUDIENCE}`"))
            && effect.contains("EXTENSION_AUDIENCE"),
        "the MCP listener's tools/call audience is named: {effect}"
    );
    assert!(
        effect.contains("5 minutes"),
        "the exchanged token's lifetime is named: {effect}"
    );
    assert!(
        effect.contains(
            "Revoking only the refresh token leaves the subject access token exchangeable"
        ),
        "a refresh-only revocation keeps the one-hour lag on tools/call too: {effect}"
    );
    assert!(
        !effect.contains("so a revocation reaches `tools/call` within 5 minutes"),
        "the 5-minute bound covers only an access-token revocation or an inactive client: {effect}"
    );
    assert!(
        effect.contains(KERNEL_AUDIENCE_ON_CALL_VAR),
        "the transition switch that re-admits kernel tokens on tools/call is named: {effect}"
    );
    assert!(
        effect.contains(&format!("`EXPECTED_AUDIENCE` = `{EXPECTED_AUDIENCE}`")),
        "the REST listener's audience is named: {effect}"
    );
    assert!(
        effect.contains("ACCEPTED") && effect.contains("backlog 3f5f5b16"),
        "the REST window is accepted, citing 3f5f5b16: {effect}"
    );
    assert_eq!(
        closed_by,
        "REST requiring an audience-scoped EpiScience token (not planned)"
    );
}

#[test]
fn shared_token_secret_is_the_hs256_accept_window_beside_the_kernel_jwk_set() {
    let doc = tenancy_contract();
    assert!(
        !doc.contains("verifies kernel tokens with the shared HMAC secret"),
        "the shared secret is no longer the verifier"
    );
    let (effect, closed_by) = register_row(&doc, "Shared token secret");
    assert!(
        effect.contains(JWT_JWKS_VAR) && effect.contains(JWT_SECRET_VAR),
        "the row names both verifier variables: {effect}"
    );
    assert!(
        effect.contains("accept window") && effect.contains("backlog 1a8bde83"),
        "the shared secret is the HS256 accept window, citing 1a8bde83: {effect}"
    );
    // The window has no minting-time cutoff (`JwtConfig::with_hs256_accept`
    // only adds the decoding key), so the row must say what the secret
    // still lets its holder do.
    assert!(
        effect.contains("nothing checks when a token was minted")
            && effect.contains("a holder of the secret can mint tokens"),
        "the row states the open window's exposure: {effect}"
    );
    assert!(
        closed_by.contains("accept window"),
        "retiring the accept window closes it: {closed_by}"
    );
}

#[test]
fn blob_dedup_skip_and_resumable_upload_are_dropped_and_the_hash_oracle_stays_open() {
    let doc = tenancy_contract();
    let register = doc
        .split_once("## Residuals register")
        .expect("docs/tenancy-contract.md has a residuals register")
        .1;
    let note = register
        .split("\n\n")
        .find(|p| p.starts_with("Dropped blob upload follow-ups"))
        .expect("the register records the dropped blob upload follow-ups")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        note.contains("dropped (operator 2026-11-30, backlog 77f9bea2)"),
        "the note cites the decision and 77f9bea2: {note}"
    );
    assert!(
        note.contains("declared hash") && note.contains("resumable upload session"),
        "the note names both dropped features: {note}"
    );
    // The large-file path the note points to is the upload route itself:
    // renaming the route without updating the note fails here.
    assert!(
        note.contains("`attach_blob`") && note.contains(&format!("`PUT {UPLOAD_PATH}`")),
        "the note names the token-bound upload mode and its route: {note}"
    );
    // The switch that turns the mode on is quoted through its constant.
    assert!(
        note.contains(&format!("`{UPLOAD_TOKEN_KEY_VAR}`")),
        "the note names the upload token key variable: {note}"
    );
    assert!(
        note.contains("second blob"),
        "the note says a resend with a fresh token can record a second blob: {note}"
    );
    assert!(
        note.contains("sent again in full"),
        "the note says an interrupted upload does not resume: {note}"
    );
    // Dropping the dedup-skip removes nothing from the oracle.
    let (_, closed_by) = register_row(&doc, "Blob hash oracle");
    assert_eq!(closed_by, "open", "the blob hash oracle stays open");
}
