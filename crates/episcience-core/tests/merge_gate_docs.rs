//! The merge gate of `docs/intro/05-workflows.md`, Workflow E, opens only on
//! the named reviewer's valid approval (backlog 3f50cc07).
//!
//! The gate script is taken from the document and RUN (bash and jq), with a
//! stub `curl` that answers a verify response and a stub `gh` that records
//! that it was called. The answers are serialized `VerificationResult`s, the
//! type the verify route returns, so a renamed field fails here too.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use episcience_core::VerificationResult;
use uuid::Uuid;

const AUTHOR: Uuid = Uuid::from_u128(0xA);
const REVIEWER: Uuid = Uuid::from_u128(0xB);
const CLAIM: Uuid = Uuid::from_u128(0xC);

/// The document's gate script: the one ```bash block of Workflow E that calls
/// `gh pr ready`.
fn gate_script() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/intro/05-workflows.md");
    let doc = std::fs::read_to_string(&path).expect("05-workflows.md");
    let (_, workflow_e) = doc
        .split_once("\n## Workflow E")
        .expect("the document has a Workflow E");
    let blocks: Vec<&str> = workflow_e
        .split("```bash\n")
        .skip(1)
        .map(|b| b.split("\n```").next().unwrap())
        .filter(|b| b.contains("gh pr ready"))
        .collect();
    assert_eq!(blocks.len(), 1, "one gate script in Workflow E");
    blocks[0].to_string()
}

fn row(signer: Uuid, meaning: &str, content: bool, signature: bool) -> VerificationResult {
    VerificationResult {
        countersignature_id: Uuid::from_u128(0xD),
        claim_id: CLAIM,
        signer_id: signer,
        signature_meaning: meaning.to_string(),
        content_hash_valid: content,
        signature_valid: signature,
    }
}

fn stub(dir: &Path, name: &str, body: &str) {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

struct Outcome {
    /// `gh pr ready` ran.
    opened: bool,
    exit_ok: bool,
    stdout: String,
    requested: String,
}

/// Runs the gate against `answer`; `curl` exits with `curl_rc`.
fn run_gate(case: &str, answer: &str, curl_rc: i32) -> Outcome {
    let dir: PathBuf = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("merge-gate-{case}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("answer"), answer).unwrap();
    stub(
        &dir,
        "curl",
        &format!("for a in \"$@\"; do echo \"$a\"; done > \"$GATE_DIR/request\"\ncat \"$GATE_DIR/answer\"\nexit {curl_rc}"),
    );
    stub(&dir, "gh", "echo \"$*\" > \"$GATE_DIR/gh\"");
    let out = Command::new("bash")
        .arg("-c")
        .arg(gate_script())
        .env(
            "PATH",
            format!("{}:{}", dir.display(), std::env::var("PATH").unwrap()),
        )
        .env("GATE_DIR", &dir)
        .env("TOKEN", "stub")
        .env("EPISCIENCE_URL", "http://episcience.invalid")
        .env("REVIEW_CLAIM", CLAIM.to_string())
        .env("REVIEWER", REVIEWER.to_string())
        .output()
        .expect("bash runs");
    Outcome {
        opened: std::fs::read_to_string(dir.join("gh")).is_ok_and(|c| c.trim() == "pr ready"),
        exit_ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        requested: std::fs::read_to_string(dir.join("request")).unwrap_or_default(),
    }
}

fn json(rows: &[VerificationResult]) -> String {
    serde_json::to_string(rows).unwrap()
}

#[test]
fn the_reviewers_valid_approval_opens_the_gate() {
    let rows = [
        row(AUTHOR, "approved", true, true),
        row(REVIEWER, "approved", true, true),
    ];
    let o = run_gate("open", &json(&rows), 0);
    assert!(o.opened && o.exit_ok, "{}", o.stdout);
    assert!(
        o.requested.lines().any(|l| l
            == format!(
                "http://episcience.invalid/api/v1/eln/claims/{CLAIM}/countersignatures/verify"
            )),
        "the gate reads the verify route: {}",
        o.requested
    );
}

#[test]
fn any_other_list_keeps_the_gate_closed() {
    let cases = [
        ("none", vec![]),
        ("author-only", vec![row(AUTHOR, "approved", true, true)]),
        ("old-content", vec![row(REVIEWER, "approved", false, true)]),
        (
            "bad-signature",
            vec![row(REVIEWER, "approved", true, false)],
        ),
        ("other-meaning", vec![row(REVIEWER, "reviewed", true, true)]),
        // Each condition holds on some row, but no row meets them all.
        (
            "split",
            vec![
                row(AUTHOR, "approved", true, true),
                row(REVIEWER, "witnessed", true, true),
                row(REVIEWER, "approved", false, false),
            ],
        ),
    ];
    for (case, rows) in cases {
        let o = run_gate(case, &json(&rows), 0);
        assert!(!o.opened && !o.exit_ok, "{case}: {}", o.stdout);
        // The filter counted zero; the script did not just crash.
        assert!(
            o.stdout.contains("Refusing to ready PR"),
            "{case}: {}",
            o.stdout
        );
    }
}

#[test]
fn a_failed_request_or_an_unreadable_answer_keeps_the_gate_closed() {
    let valid = json(&[row(REVIEWER, "approved", true, true)]);
    for (case, answer, curl_rc) in [
        ("request-failed", valid.as_str(), 22),
        ("empty-body", "", 0),
        ("error-object", r#"{"error":"not found"}"#, 0),
        ("not-json", "<html></html>", 0),
    ] {
        let o = run_gate(case, answer, curl_rc);
        assert!(!o.opened && !o.exit_ok, "{case}: {}", o.stdout);
    }
}
