//! `docs/intro/02-concepts-science.md` agrees with the code and the schema
//! (backlog e43d4e41).
//!
//! The allowed values are read from the schema baseline
//! (`migrations/5032_legacy_baseline.sql`), never restated here, so a test
//! cannot agree with the doc by copying it:
//! - every JSON example that names a `sample_type` uses a value the
//!   `samples_sample_type_check` CHECK and `SampleType` both accept;
//! - every JSON example that names a `relationship` uses a value the
//!   `sample_claims_relationship_check` CHECK accepts;
//! - the transitions the doc lists as allowed are exactly the ones
//!   `SampleStatus::can_transition_to` allows, and the ones it names as
//!   rejected are refused by it.

use std::collections::BTreeSet;
use std::path::Path;

use episcience_core::sample::{SampleStatus, SampleType};

fn repo_file(rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn concepts_doc() -> String {
    repo_file("docs/intro/02-concepts-science.md")
}

/// The quoted literals of the CHECK constraint `name` in the schema baseline.
fn check_values(name: &str) -> BTreeSet<String> {
    let baseline = repo_file("migrations/5032_legacy_baseline.sql");
    let needle = format!("CONSTRAINT {name} CHECK");
    let line = baseline
        .lines()
        .find(|l| l.contains(&needle))
        .unwrap_or_else(|| panic!("the baseline has no `{needle}`"));
    let values: BTreeSet<String> = line
        .split('\'')
        .skip(1)
        .step_by(2)
        .filter(|v| *v != "character varying")
        .map(str::to_string)
        .collect();
    assert!(values.len() >= 2, "parsed too few values from `{line}`");
    values
}

/// Every ```json block of `doc`, parsed. A block that is not valid JSON
/// fails the test rather than being skipped, so no example escapes the checks.
fn json_examples(doc: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let mut rest = doc;
    while let Some(start) = rest.find("```json\n") {
        let body = &rest[start + "```json\n".len()..];
        let end = body.find("\n```").expect("an unterminated ```json block");
        let block = &body[..end];
        out.push(
            serde_json::from_str(block)
                .unwrap_or_else(|e| panic!("a ```json example is not valid JSON ({e}):\n{block}")),
        );
        rest = &body[end..];
    }
    assert!(!out.is_empty(), "the doc has no ```json example");
    out
}

fn string_fields<'a>(examples: &'a [serde_json::Value], key: &str) -> Vec<&'a str> {
    examples
        .iter()
        .filter_map(|e| e.get(key).and_then(serde_json::Value::as_str))
        .collect()
}

#[test]
fn every_sample_type_example_is_one_the_samples_check_accepts() {
    let allowed = check_values("samples_sample_type_check");
    let examples = json_examples(&concepts_doc());
    let used = string_fields(&examples, "sample_type");
    assert!(
        !used.is_empty(),
        "expected the samples example to name a sample_type"
    );
    for value in used {
        assert!(
            allowed.contains(value),
            "example sample_type `{value}` is refused by samples_sample_type_check {allowed:?}"
        );
        assert!(
            value.parse::<SampleType>().is_ok(),
            "example sample_type `{value}` is refused by SampleType"
        );
    }
}

#[test]
fn every_relationship_example_is_one_the_sample_claims_check_accepts() {
    let allowed = check_values("sample_claims_relationship_check");
    let examples = json_examples(&concepts_doc());
    let used = string_fields(&examples, "relationship");
    assert!(
        !used.is_empty(),
        "expected an observation example naming a relationship"
    );
    for value in used {
        assert!(
            allowed.contains(value),
            "example relationship `{value}` is refused by sample_claims_relationship_check {allowed:?}"
        );
    }
}

/// The `` `a → b` `` pairs on the doc line that starts with `marker`.
fn transitions_on(doc: &str, marker: &str) -> BTreeSet<(String, String)> {
    let line = doc
        .lines()
        .find(|l| l.starts_with(marker))
        .unwrap_or_else(|| panic!("the doc has no line starting with `{marker}`"));
    let pairs: BTreeSet<(String, String)> = line
        .split('`')
        .skip(1)
        .step_by(2)
        .filter_map(|code| {
            let (from, to) = code.split_once(" → ")?;
            Some((from.trim().to_string(), to.trim().to_string()))
        })
        .collect();
    assert!(!pairs.is_empty(), "no `a → b` pair on `{line}`");
    pairs
}

fn status(name: &str) -> SampleStatus {
    name.parse()
        .unwrap_or_else(|e| panic!("the doc names an unknown status `{name}`: {e}"))
}

#[test]
fn the_documented_status_transitions_are_the_ones_the_code_allows() {
    let statuses = check_values("samples_status_check");
    let mut allowed = BTreeSet::new();
    for from in &statuses {
        for to in &statuses {
            if status(from).can_transition_to(status(to)) {
                allowed.insert((from.clone(), to.clone()));
            }
        }
    }
    let doc = concepts_doc();
    let documented = transitions_on(&doc, "**Allowed transitions:**");
    assert_eq!(
        documented, allowed,
        "the doc's allowed transitions differ from SampleStatus::can_transition_to"
    );
    for (from, to) in transitions_on(&doc, "**Rejected, for example:**") {
        assert!(
            !status(&from).can_transition_to(status(&to)),
            "the doc calls `{from} → {to}` rejected, but can_transition_to allows it"
        );
    }
}

/// Every `.rs` file under `crates/episcience-api/src/routes`, concatenated.
fn episcience_route_sources() -> String {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../episcience-api/src/routes");
    let mut out = String::new();
    for entry in std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display())) {
        let path = entry.expect("a routes dir entry").path();
        if path.extension().is_some_and(|x| x == "rs") {
            out.push_str(&std::fs::read_to_string(&path).expect("a route source"));
        }
    }
    assert!(out.contains(".route("), "found no route registrations");
    out
}

#[test]
fn the_doc_says_the_kernel_owns_experiments_as_the_code_does() {
    // The code: the episcience baseline never creates the experiment tables
    // and the episcience API registers no experiment route.
    let baseline = repo_file("migrations/5032_legacy_baseline.sql");
    for table in ["experiments", "experiment_results"] {
        assert!(
            !baseline.contains(&format!("CREATE TABLE public.{table} (")),
            "the episcience baseline creates `{table}`; the kernel is meant to own it"
        );
    }
    assert!(
        !episcience_route_sources().contains("/experiments"),
        "episcience registers an experiments route; update §1 and the glossary"
    );
    // The doc and glossary must say so, not that experiments have no route.
    let doc = concepts_doc();
    assert!(
        doc.contains("**The kernel owns experiments, not episcience.**"),
        "§1 does not say the kernel owns experiments"
    );
    let glossary = repo_file("docs/intro/04-glossary.md");
    for (name, text) in [
        ("02-concepts-science.md", &doc),
        ("04-glossary.md", &glossary),
    ] {
        for stale in [
            "there is no `experiments` route",
            "no `experiments` API route",
            "endpoint is planned but not present",
            "A future `experiments` endpoint",
        ] {
            assert!(!text.contains(stale), "{name} still says \"{stale}\"");
        }
    }
}
