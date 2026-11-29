//! The wiki-curator runbook signs the kernel's version-2 agent assertion
//! (backlog 4bde205e).
//!
//! The kernel verifies an agent's `client_assertion` against
//! `epigraph_crypto::oauth_assertion_message(issuer, timestamp, nonce)`
//! first (epigraph c771617bb); the bare `timestamp || nonce` of version 1
//! is deprecated and refused once the kernel sets
//! `EPIGRAPH_ASSERTION_V1=refuse`. The kernel rev pinned here predates that
//! builder, so its golden bytes are copied below from the kernel's test
//! `the_oauth_assertion_message_is_the_documented_byte_string`
//! (`crates/epigraph-crypto/src/domain.rs`, epigraph f3febcea1).

use std::path::Path;

/// The kernel's golden version-2 message: issuer `https://epigraph.example`,
/// timestamp `0x6553F100`, nonce `00 01 .. 0f`.
const KERNEL_GOLDEN_V2_MESSAGE: &[u8] =
    b"epigraph-sig-v1:oauth-assertion:https://epigraph.example:\
    \x00\x00\x00\x00\x65\x53\xf1\x00\
    \x00\x01\x02\x03\x04\x05\x06\x07\x08\x09\x0a\x0b\x0c\x0d\x0e\x0f";

/// The line that introduces the runbook's worked example.
const WORKED_EXAMPLE_MARKER: &str = "gives these 81 bytes";

fn runbook() -> String {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/runbooks/wiki-curator-agent.md");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// The bytes of the runbook's worked example: the first fenced block after
/// [`WORKED_EXAMPLE_MARKER`], each line a run of hex followed by a comment.
fn worked_example_bytes(doc: &str) -> Vec<u8> {
    let after = doc
        .split_once(WORKED_EXAMPLE_MARKER)
        .unwrap_or_else(|| panic!("the runbook has a worked example ({WORKED_EXAMPLE_MARKER:?})"))
        .1;
    let block = after
        .split_once("```text\n")
        .expect("the worked example is a ```text block")
        .1
        .split_once("```")
        .expect("the worked example's block is closed")
        .0;
    let hex: String = block
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    hex::decode(&hex).unwrap_or_else(|e| panic!("the worked example is hex: {e}"))
}

#[test]
fn the_runbook_signs_the_version_2_message_for_the_published_issuer() {
    let doc = runbook();
    assert!(
        !doc.contains("signature over those 24 bytes"),
        "the runbook must not sign the bare version-1 `timestamp || nonce`"
    );
    // The signed message and the assertion both start with the same
    // `timestamp || nonce` bytes, in that order: exactly two such lines, and
    // none with the order swapped.
    let ts_nonce = "printf '%s%s' \"$TS\" \"$NONCE\" | xxd -r -p";
    assert_eq!(
        doc.matches(ts_nonce).count(),
        2,
        "the message and the assertion both decode {ts_nonce:?}"
    );
    assert!(
        !doc.contains("\"$NONCE\" \"$TS\""),
        "the nonce never precedes the timestamp"
    );
    for needle in [
        "TS=$(printf '%016x' \"$(date +%s)\")",
        "NONCE=$(openssl rand -hex 16)",
        "printf 'epigraph-sig-v1:oauth-assertion:%s:' \"$ISSUER\"",
        "-in assertion-msg.bin -out assertion-sig.bin",
        "cat assertion-sig.bin; } | openssl base64 -A",
        "/.well-known/oauth-authorization-server",
        "jq -er .issuer",
        "openssl pkeyutl -sign -rawin -inkey curator.pem",
        "--data-urlencode \"client_assertion=$ASSERTION\"",
    ] {
        assert!(
            doc.contains(needle),
            "the runbook's signing snippet holds {needle:?}"
        );
    }
}

#[test]
fn the_runbook_worked_example_is_the_kernel_golden_message() {
    let got = worked_example_bytes(&runbook());
    assert_eq!(got.len(), 81);
    assert_eq!(
        got, KERNEL_GOLDEN_V2_MESSAGE,
        "the runbook's worked example must be the kernel's golden v2 message"
    );
}
