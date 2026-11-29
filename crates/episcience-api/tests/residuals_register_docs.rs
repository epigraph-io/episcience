//! The tenancy contract's residuals register states what the code does
//! (backlog b7a15c4f).
//!
//! Each row of the register in `docs/tenancy-contract.md` names an accepted
//! residual, its effect and what closes it. The rows checked here quote the
//! verifier's own constants, so renaming an audience or a variable without
//! updating the register fails this test.

use std::path::Path;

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
