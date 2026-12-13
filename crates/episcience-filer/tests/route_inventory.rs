//! Every route the shadow plan names is a real route (backlog e43d4e41).
//!
//! The plan's `route` fields name the surface a later phase calls. An
//! EpiScience route is checked against the API's route registrations, read
//! as source text: the filer must not depend on `episcience-api`
//! (`shadow_only.rs`). A kernel route is not checked here, because the kernel
//! source is not in this repository; it only has to name a method and a path.

use std::path::Path;

use episcience_filer::plan::{
    ROUTE_BLOBS, ROUTE_DATA_POINTER, ROUTE_KERNEL_CLAIMS, ROUTE_OBSERVATIONS, ROUTE_SAMPLES,
    ROUTE_WORKFLOW_RUNS,
};

const ROUTES: &[(&str, &str)] = &[
    ("ROUTE_WORKFLOW_RUNS", ROUTE_WORKFLOW_RUNS),
    ("ROUTE_SAMPLES", ROUTE_SAMPLES),
    ("ROUTE_OBSERVATIONS", ROUTE_OBSERVATIONS),
    ("ROUTE_BLOBS", ROUTE_BLOBS),
    ("ROUTE_KERNEL_CLAIMS", ROUTE_KERNEL_CLAIMS),
    ("ROUTE_DATA_POINTER", ROUTE_DATA_POINTER),
];

/// Every `.rs` file under `crates/episcience-api/src/routes`, concatenated.
fn api_route_sources() -> String {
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

/// `path` is registered for POST, directly or as a `.nest` prefix plus a
/// nested `.route`.
fn registers_post(sources: &str, path: &str) -> bool {
    if sources.contains(&format!(".route(\"{path}\", post(")) {
        return true;
    }
    path.char_indices()
        .filter(|&(_, c)| c == '/')
        .any(|(at, _)| {
            let (prefix, suffix) = path.split_at(at);
            !prefix.is_empty()
                && sources.contains(&format!(".nest(\"{prefix}\""))
                && sources.contains(&format!(".route(\"{suffix}\", post("))
        })
}

#[test]
fn every_planned_route_names_a_service_method_and_path() {
    for (name, route) in ROUTES {
        let rest = route
            .strip_prefix("episcience POST ")
            .or_else(|| route.strip_prefix("kernel POST "))
            .unwrap_or_else(|| {
                panic!("{name} = {route:?} does not name `episcience|kernel POST <path>`")
            });
        assert!(
            rest.starts_with("/api/") && !rest.contains(' '),
            "{name} = {route:?} does not name a path"
        );
    }
}

#[test]
fn every_planned_episcience_route_is_registered_by_the_api() {
    let sources = api_route_sources();
    let mut checked = 0;
    for (name, route) in ROUTES {
        if let Some(path) = route.strip_prefix("episcience POST ") {
            assert!(
                registers_post(&sources, path),
                "{name} names `POST {path}`, which episcience-api does not register"
            );
            checked += 1;
        }
    }
    assert!(
        checked >= 4,
        "only {checked} episcience routes were checked"
    );
}

/// The `RegisterExternalBody` fields the external-blob route cannot do
/// without: not an `Option` and no `#[serde(default)]` above them.
fn required_external_blob_fields() -> Vec<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../episcience-api/src/routes/blobs.rs");
    let source = std::fs::read_to_string(&path).expect("the blobs route source");
    let body = source
        .split_once("struct RegisterExternalBody {")
        .and_then(|(_, rest)| rest.split_once("\n}"))
        .map(|(body, _)| body)
        .expect("struct RegisterExternalBody in routes/blobs.rs");
    let mut required = Vec::new();
    let mut defaulted = false;
    for line in body.lines().map(str::trim) {
        if line.starts_with("#[serde(default") {
            defaulted = true;
        } else if let Some((name, ty)) = line.trim_end_matches(',').split_once(':') {
            if !line.starts_with("//") && !defaulted && !ty.trim().starts_with("Option<") {
                required.push(name.trim().to_string());
            }
            defaulted = false;
        }
    }
    required
}

/// The `data_pointer` row of the filer doc's "What it reuses" table.
fn data_pointer_doc_row() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/experiment-filer.md");
    let doc = std::fs::read_to_string(&path).expect("docs/experiment-filer.md");
    let rows: Vec<&str> = doc
        .lines()
        .filter(|l| l.starts_with("| `data_pointer` |"))
        .collect();
    assert_eq!(rows.len(), 1, "expected one `data_pointer` row: {rows:?}");
    rows[0].to_string()
}

#[test]
fn the_data_pointer_row_maps_every_field_the_external_blob_route_requires() {
    let required = required_external_blob_fields();
    for field in [
        "filename",
        "size_bytes",
        "content_hash",
        "hash_algorithm",
        "location_uri",
    ] {
        assert!(
            required.iter().any(|f| f == field),
            "{field} is no longer a required RegisterExternalBody field ({required:?}); \
             update this test and the doc"
        );
    }
    let row = data_pointer_doc_row();
    for field in &required {
        assert!(
            row.contains(&format!("`{field}`")),
            "the data_pointer row does not say where the required `{field}` comes from: {row}"
        );
    }
}

#[test]
fn the_data_pointer_location_is_the_manifest_file_not_the_data_directory() {
    // The server verifies an external blob by hashing the bytes at
    // `location_uri` against `content_hash`; the plan carries the hash of
    // the manifest file, so `location_uri` must name that file.
    let row = data_pointer_doc_row();
    assert!(
        row.contains("`location_uri` = `<data_root_uri>/<manifest_file>`"),
        "the data_pointer row must map `location_uri` to the manifest file: {row}"
    );
    assert!(
        !row.contains("`location_uri` = the data root URI"),
        "the data_pointer row points `location_uri` at the data directory: {row}"
    );
}
