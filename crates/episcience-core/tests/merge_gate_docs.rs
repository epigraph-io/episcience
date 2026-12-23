//! The merge gate of `docs/intro/05-workflows.md`, Workflow E, opens only on
//! the named reviewer's valid approval of a claim that names this PR and its
//! current head commit (backlog 3f50cc07).
//!
//! The gate script is taken from the document and RUN (bash and jq), with a
//! stub `curl` that answers the claim and verify routes and a stub `gh` that
//! answers `pr view` and records `pr ready`. The verify answers are serialized
//! `VerificationResult`s, the type the route returns, so a renamed field fails
//! here too. The claim answer has the field names of the kernel's
//! `ClaimResponse` (epigraph-api, `routes/claims.rs`), which this crate cannot
//! name.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use episcience_core::VerificationResult;
use uuid::Uuid;

const AUTHOR: Uuid = Uuid::from_u128(0xA);
const REVIEWER: Uuid = Uuid::from_u128(0xB);
const CLAIM: Uuid = Uuid::from_u128(0xC);

const PR_URL: &str = "https://github.com/o/r/pull/12";
const HEAD: &str = "1111111111111111111111111111111111111111";
const OLD_HEAD: &str = "2222222222222222222222222222222222222222";
const T0: &str = "2026-01-01T00:00:00Z";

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
    /// The arguments of the `gh pr ready` call, if there was one.
    ready: Option<String>,
    exit_ok: bool,
    stdout: String,
}

impl Outcome {
    /// Closed by the check that prints `reason`, not by a crash on the way.
    fn assert_refused(&self, case: &str, reason: &str) {
        self.assert_closed(case);
        assert!(self.stdout.contains(reason), "{case}: {}", self.stdout);
    }

    fn assert_closed(&self, case: &str) {
        assert!(
            self.ready.is_none() && !self.exit_ok,
            "{case}: {}",
            self.stdout
        );
    }
}

/// What the stubs answer: (body, exit code) each.
#[derive(Clone)]
struct World {
    /// The claim route, first and second read.
    claim: [(String, i32); 2],
    verify: (String, i32),
    view: (String, i32),
}

impl World {
    /// The reviewer's valid approval of a claim that names the PR and its head.
    fn approved() -> Self {
        let claim = (claim(&review_text(PR_URL, HEAD), T0), 0);
        World {
            claim: [claim.clone(), claim],
            verify: (json(&[row(REVIEWER, "approved", true, true)]), 0),
            view: (view(PR_URL, HEAD), 0),
        }
    }

    fn with_text(text: &str) -> Self {
        let claim = (claim(text, T0), 0);
        World {
            claim: [claim.clone(), claim],
            ..Self::approved()
        }
    }

    fn with_rows(rows: &[VerificationResult]) -> Self {
        World {
            verify: (json(rows), 0),
            ..Self::approved()
        }
    }

    fn run(&self, case: &str) -> Outcome {
        let dir: PathBuf =
            Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("merge-gate-{case}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (name, (body, rc)) in [
            ("claim1", &self.claim[0]),
            ("claim2", &self.claim[1]),
            ("verify", &self.verify),
            ("view", &self.view),
        ] {
            std::fs::write(dir.join(name), body).unwrap();
            std::fs::write(dir.join(format!("{name}.rc")), rc.to_string()).unwrap();
        }
        // The URL is the last argument. A claim read answers `claim2` once the
        // verify route has been read. Any other URL fails like an HTTP error.
        stub(
            &dir,
            "curl",
            &format!(
                r#"for url in "$@"; do :; done
case "$url" in
  http://epigraph.invalid/api/v1/claims/{CLAIM})
    if [ -e "$GATE_DIR/verified" ]; then f=claim2; else f=claim1; fi ;;
  http://episcience.invalid/api/v1/eln/claims/{CLAIM}/countersignatures/verify)
    f=verify; : > "$GATE_DIR/verified" ;;
  *) exit 22 ;;
esac
cat "$GATE_DIR/$f"; exit "$(cat "$GATE_DIR/$f.rc")""#
            ),
        );
        stub(
            &dir,
            "gh",
            r#"case "$*" in
  "pr view --json url,headRefOid") cat "$GATE_DIR/view"; exit "$(cat "$GATE_DIR/view.rc")" ;;
  "pr ready"*) echo "$*" > "$GATE_DIR/ready" ;;
  *) exit 1 ;;
esac"#,
        );
        let out = Command::new("bash")
            .arg("-c")
            .arg(gate_script())
            .env(
                "PATH",
                format!("{}:{}", dir.display(), std::env::var("PATH").unwrap()),
            )
            .env("GATE_DIR", &dir)
            .env("TOKEN", "stub")
            .env("EPIGRAPH_URL", "http://epigraph.invalid")
            .env("EPISCIENCE_URL", "http://episcience.invalid")
            .env("REVIEW_CLAIM", CLAIM.to_string())
            .env("REVIEWER", REVIEWER.to_string())
            .output()
            .expect("bash runs");
        Outcome {
            ready: std::fs::read_to_string(dir.join("ready"))
                .ok()
                .map(|c| c.trim().to_string()),
            exit_ok: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        }
    }
}

/// The review claim's text as step 2 of the document lays it out.
fn review_text(url: &str, head: &str) -> String {
    format!("PR: {url}\nHead: {head}\nSynthesis: s\n\nThe narrative.")
}

fn claim(text: &str, updated_at: &str) -> String {
    serde_json::json!({"id": CLAIM, "content": text, "updated_at": updated_at}).to_string()
}

fn view(url: &str, head: &str) -> String {
    serde_json::json!({"url": url, "headRefOid": head}).to_string()
}

fn json(rows: &[VerificationResult]) -> String {
    serde_json::to_string(rows).unwrap()
}

#[test]
fn the_reviewers_valid_approval_of_this_head_opens_the_gate() {
    let o = World::with_rows(&[
        row(AUTHOR, "approved", true, true),
        row(REVIEWER, "approved", true, true),
    ])
    .run("open");
    assert!(o.exit_ok, "{}", o.stdout);
    assert_eq!(o.ready.as_deref(), Some(&*format!("pr ready {PR_URL}")));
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
        World::with_rows(&rows)
            .run(case)
            .assert_refused(case, "has no valid approval");
    }
}

#[test]
fn an_approval_of_another_pr_or_commit_keeps_the_gate_closed() {
    let other = "https://github.com/o/r/pull/7";
    let longer = format!("{PR_URL}3");
    let buried = format!(
        "{}\nPR: {PR_URL}\nHead: {HEAD}",
        review_text(other, OLD_HEAD)
    );
    for (case, text) in [
        ("stale-head", review_text(PR_URL, OLD_HEAD)),
        ("other-pr", review_text(other, HEAD)),
        ("claim-123-pr-12", review_text(&longer, HEAD)),
        ("short-head", review_text(PR_URL, &HEAD[..12])),
        ("named-below-line-2", buried),
        ("no-lines", "The narrative.".to_string()),
    ] {
        World::with_text(&text)
            .run(case)
            .assert_refused(case, "does not name");
    }
    // The other way round: the claim names /12, the PR is /123.
    let mut w = World::approved();
    w.view.0 = view(&longer, HEAD);
    w.run("claim-12-pr-123")
        .assert_refused("claim-12-pr-123", "does not name");
}

#[test]
fn a_claim_that_changes_during_the_check_keeps_the_gate_closed() {
    let good = review_text(PR_URL, HEAD);
    let stale = review_text(PR_URL, OLD_HEAD);
    // Verified on the approved old text, which then becomes the right one.
    let mut w = World::approved();
    w.claim[0].0 = claim(&stale, T0);
    w.run("text-changed")
        .assert_refused("text-changed", "changed during the check");
    // Changed and changed back around the verify read: only the time differs.
    let mut w = World::approved();
    w.claim[1].0 = claim(&good, "2026-01-01T00:00:01Z");
    w.run("changed-back")
        .assert_refused("changed-back", "changed during the check");
}

#[test]
fn a_failed_or_unreadable_read_keeps_the_gate_closed() {
    type Edit = fn(&mut World, (String, i32));
    let reads: [(&str, Edit); 4] = [
        ("claim-before", |w, a| w.claim[0] = a),
        ("claim-after", |w, a| w.claim[1] = a),
        ("verify", |w, a| w.verify = a),
        ("view", |w, a| w.view = a),
    ];
    let good = World::approved();
    let good = [
        &good.claim[0].0,
        &good.claim[1].0,
        &good.verify.0,
        &good.view.0,
    ];
    for ((read, edit), good) in reads.into_iter().zip(good) {
        for (kind, answer) in [
            // The right body, but the command failed.
            ("failed", (good.clone(), 22)),
            ("empty", (String::new(), 0)),
            ("error-object", (r#"{"error":"not found"}"#.to_string(), 0)),
            ("not-json", ("<html></html>".to_string(), 0)),
        ] {
            let mut w = World::approved();
            edit(&mut w, answer);
            let case = format!("{read}-{kind}");
            w.run(&case).assert_closed(&case);
        }
    }
}

#[test]
fn a_pr_view_without_its_fields_matches_no_claim() {
    let mut w = World::with_text(&review_text("", ""));
    w.view.0 = "{}".to_string();
    w.run("blank-view").assert_closed("blank-view");
}
