//! Which kernel (EpiGraph) crates EpiScience may link.
//!
//! EpiScience takes the LLM client from `epigraph-service` (feature `llm`) and
//! `epigraph-interfaces`. It used to take it from `epigraph-cli`, which linked
//! the operator CLI's whole library and, through it, the kernel's MCP server
//! crate (backlog 59b01559). This file keeps those out of the lockfile, keeps
//! the workspace manifest from pinning a kernel crate nothing uses, and keeps
//! the `epigraph-service` link to its `llm` module: EpiScience's direction is
//! fewer kernel links, with kernel data reached over the kernel's REST and MCP
//! APIs (docs/kernel-pin.md), so no other service module is called here.

use std::path::{Path, PathBuf};

/// Kernel crates that must not be linked by any workspace member, directly or
/// through another crate, dev-dependencies included.
const FORBIDDEN: &[&str] = &[
    "epigraph-api",
    "epigraph-cli",
    "epigraph-events",
    "epigraph-mcp",
];

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// The package names a lockfile resolves.
fn locked_names(lock: &str) -> Vec<&str> {
    lock.split("[[package]]")
        .skip(1)
        .filter_map(|entry| {
            entry
                .lines()
                .find_map(|l| l.trim().strip_prefix("name = \""))
                .and_then(|rest| rest.strip_suffix('"'))
        })
        .collect()
}

/// The `epigraph-*` dependency keys a manifest declares, in any table and in
/// either spelling (`epigraph-db = {..}`, `epigraph-db.workspace = true`).
fn declared_kernel_crates(manifest: &str) -> Vec<String> {
    manifest
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("epigraph-") && l.contains('='))
        .map(|l| {
            l.chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                .collect()
        })
        .collect()
}

/// The modules named right after `epigraph_service::` in `source`, comments
/// included. A brace import or a glob reads as an empty name.
fn service_modules(source: &str) -> Vec<String> {
    source
        .split("epigraph_service::")
        .skip(1)
        .map(|rest| {
            rest.chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect()
        })
        .collect()
}

fn members() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(workspace_root().join("crates"))
        .expect("read crates/")
        .map(|e| e.expect("crates/ entry").path())
        .filter(|p| p.join("Cargo.toml").is_file())
        .collect();
    dirs.sort();
    assert!(
        dirs.len() >= 4,
        "expected the workspace members, found {dirs:?}"
    );
    dirs
}

fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display())) {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|x| x == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn the_lockfile_links_no_kernel_front_end_or_events_crate() {
    let lock = read(&workspace_root().join("Cargo.lock"));
    let names = locked_names(&lock);
    // Positive control: the scan sees the kernel crates that are linked.
    for present in ["epigraph-db", "epigraph-interfaces"] {
        assert!(
            names.contains(&present),
            "{present} is not in Cargo.lock: the scan or the dependency list changed"
        );
    }
    let linked: Vec<&&str> = FORBIDDEN.iter().filter(|f| names.contains(*f)).collect();
    assert!(
        linked.is_empty(),
        "Cargo.lock links kernel crates EpiScience must not link: {linked:?}"
    );
}

/// An unused `[workspace.dependencies]` entry never reaches the lockfile, so
/// the manifest is checked on its own.
#[test]
fn every_pinned_kernel_crate_is_used_by_a_member() {
    let pinned = declared_kernel_crates(&read(&workspace_root().join("Cargo.toml")));
    assert!(
        pinned.iter().any(|p| p == "epigraph-db"),
        "the manifest scan found no epigraph-db pin: {pinned:?}"
    );
    let used: Vec<String> = members()
        .iter()
        .flat_map(|m| declared_kernel_crates(&read(&m.join("Cargo.toml"))))
        .collect();
    let unused: Vec<&String> = pinned.iter().filter(|p| !used.contains(p)).collect();
    assert!(
        unused.is_empty(),
        "[workspace.dependencies] pins kernel crates no member uses: {unused:?}"
    );
}

#[test]
fn only_the_llm_module_of_the_service_crate_is_used() {
    let this_file = Path::new(file!()).file_name().expect("a file name");
    let mut seen = 0;
    let mut other = Vec::new();
    for member in members() {
        let mut files = Vec::new();
        for sub in ["src", "tests"] {
            if member.join(sub).is_dir() {
                rust_sources(&member.join(sub), &mut files);
            }
        }
        for file in files {
            if file.file_name() == Some(this_file) {
                continue;
            }
            for module in service_modules(&read(&file)) {
                seen += 1;
                if module != "llm" {
                    other.push(format!("{}: epigraph_service::{module}", file.display()));
                }
            }
        }
    }
    assert!(seen > 0, "no epigraph_service:: path found: the scan broke");
    assert!(
        other.is_empty(),
        "epigraph-service is linked for its `llm` module only: {other:?}"
    );
}

#[test]
fn the_scans_read_each_spelling_they_claim_to() {
    assert_eq!(
        declared_kernel_crates(
            "epigraph-db = { git = \"x\" }\n  epigraph-events.workspace = true\n# epigraph-cli = 1\nserde = \"1\"\n"
        ),
        vec!["epigraph-db", "epigraph-events"]
    );
    assert_eq!(
        service_modules("use epigraph_service::llm::X; epigraph_service::{ingest, llm}; epigraph_service::ctx::Y"),
        vec!["llm", "", "ctx"]
    );
    assert_eq!(
        locked_names("version = 4\n\n[[package]]\nname = \"a\"\nversion = \"1\"\n\n[[package]]\nname = \"b\"\n"),
        vec!["a", "b"]
    );
}
