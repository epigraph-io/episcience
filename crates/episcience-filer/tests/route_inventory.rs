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
