//! Security floor for dependencies whose resolved version carries a published
//! advisory: the workspace `Cargo.lock` must resolve each of them at or above
//! the first release that fixes it.
//!
//! - `openssl` < 0.10.80: the rust-openssl memory-safety advisories of 2026
//!   (CVE-2026-41676 `Deriver::derive`, CVE-2026-41678 AES key wrap,
//!   CVE-2026-41681 `MdCtxRef::digest_final`, CVE-2026-41898 PSK/cookie
//!   callback length, CVE-2026-42327 `X509Ref::ocsp_responders`).
//!
//! - `jsonwebtoken` < 10.3.0: type confusion in claim validation lets a
//!   mistyped `exp`/`nbf` skip its check (CVE-2026-25537, fixed in 10.3.0); the
//!   floor the kernel (epigraph) pins in
//!   `crates/epigraph-auth/tests/dependency_security_floor.rs`. Every copy in
//!   this lockfile is the kernel's 10.x (`jsonwebtoken-kernel` in the workspace
//!   manifest); the 9.x line EpiScience once declared for its own tests is
//!   gone, and this floor keeps it from coming back.
//!
//! - `rmcp` < 3.9.0: the MCP SDK behind the Streamable HTTP listener
//!   (`episcience-mcp-server`). 0.15 validates neither `Host` nor `Origin`
//!   (CVE-2026-42559, fixed 1.4.0), leaks its session table to
//!   unauthenticated callers (CVE-2026-63128, 2.0.0), and carries the client
//!   advisories fixed through 3.9.0 (CVE-2026-63127, GHSA-c9xm-49cp-xcr9,
//!   CVE-2026-64684, RUSTSEC-2026-0457, RUSTSEC-2026-0462). The same floor the kernel pins
//!   in `crates/epigraph-auth/tests/dependency_security_floor.rs`, so the
//!   lockfile carries one rmcp line, not the kernel's and an older one.
//!
//! - `serde_json` < 1.0.157: unbounded recursion when deserializing nested raw
//!   values (RUSTSEC-2026-0650, fixed in 1.0.157).
//!
//! - The TLS and HTTP stack under `sqlx` and `reqwest`: `rustls` < 0.23.46
//!   (RUSTSEC-2026-0285, -0346, -0348, -0349), `rustls-webpki` < 0.103.16
//!   (RUSTSEC-2026-0382), `h2` < 0.4.16 (RUSTSEC-2026-0258) and `url` < 2.5.9
//!   (RUSTSEC-2026-0592).
//!
//! - `crossbeam-epoch` < 0.9.20: RUSTSEC-2026-0204.
//!
//! `webpki-roots` (RUSTSEC-2026-0381) has no floor here: the lockfile also
//! holds 0.26.11, which only re-exports the 1.x roots, and this test compares
//! every copy. `cargo audit` (`.github/workflows/audit.yml`) covers it.
//!
//! Every resolved copy of a package is checked, not just the first, and the
//! comparison is numeric (a string compare orders 0.10.9 above 0.10.80).

use std::path::PathBuf;

/// (package, first fixed version). A package listed here MUST be in the lockfile:
/// a floor that silently passes because the package vanished pins nothing.
const FLOORS: &[(&str, [u64; 3])] = &[
    ("openssl", [0, 10, 80]),
    ("jsonwebtoken", [10, 3, 0]),
    ("rmcp", [3, 9, 0]),
    ("serde_json", [1, 0, 157]),
    ("rustls", [0, 23, 46]),
    ("rustls-webpki", [0, 103, 16]),
    ("h2", [0, 4, 16]),
    ("url", [2, 5, 9]),
    ("crossbeam-epoch", [0, 9, 20]),
];

fn workspace_lockfile() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.lock");
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("read workspace lockfile {}: {e}", path.display()))
}

/// Every `version` the lockfile resolves for `name`, one per `[[package]]` entry.
fn resolved_versions(lock: &str, name: &str) -> Vec<String> {
    let name_line = format!("name = \"{name}\"");
    lock.split("[[package]]")
        .filter(|entry| entry.lines().any(|l| l.trim() == name_line))
        .map(|entry| {
            entry
                .lines()
                .find_map(|l| l.trim().strip_prefix("version = \""))
                .and_then(|rest| rest.strip_suffix('"'))
                .unwrap_or_else(|| panic!("lockfile entry for {name} has no version line"))
                .to_string()
        })
        .collect()
}

/// `major.minor.patch` as numbers; a pre-release/build suffix on the patch is
/// dropped (a pre-release of the fixed version is treated as the fixed version,
/// which only matters if one were ever resolved, and none is today).
fn parse_semver(v: &str) -> [u64; 3] {
    let mut parts = v.split('.').map(|p| {
        let digits: String = p.chars().take_while(char::is_ascii_digit).collect();
        digits
            .parse::<u64>()
            .unwrap_or_else(|_| panic!("unparseable version component in {v:?}"))
    });
    let mut out = [0u64; 3];
    for slot in &mut out {
        *slot = parts
            .next()
            .unwrap_or_else(|| panic!("version {v:?} has fewer than three components"));
    }
    out
}

#[test]
fn parse_semver_orders_numerically_not_lexically() {
    // The floor is only as good as the comparison: "0.10.9" > "0.10.80" as strings.
    assert!(parse_semver("0.10.9") < parse_semver("0.10.80"));
    assert!(parse_semver("0.9.117") < parse_semver("0.10.0"));
    assert_eq!(parse_semver("0.10.81"), [0, 10, 81]);
}

/// Every resolved copy of a floored package below its floor, as
/// `"<name> <resolved> < <floor>"`. Panics when a floored package is absent from
/// `lock`: a floor that passes because its package vanished pins nothing.
fn floor_violations(lock: &str, floors: &[(&str, [u64; 3])]) -> Vec<String> {
    let mut violations = Vec::new();
    for (name, floor) in floors {
        let versions = resolved_versions(lock, name);
        assert!(
            !versions.is_empty(),
            "{name} is not in Cargo.lock: drop its floor deliberately rather than let it pass vacuously"
        );
        for v in versions {
            if parse_semver(&v) < *floor {
                violations.push(format!(
                    "{name} {v} < {}.{}.{}",
                    floor[0], floor[1], floor[2]
                ));
            }
        }
    }
    violations
}

/// A synthetic lockfile in Cargo's v4 layout, one `[[package]]` per (name, version).
fn synthetic_lock(packages: &[(&str, &str)]) -> String {
    let mut lock = String::from("# This file is automatically @generated by Cargo.\nversion = 4\n");
    for (name, version) in packages {
        lock.push_str(&format!(
            "\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
        ));
    }
    lock
}

#[test]
fn every_resolved_copy_is_checked_not_just_the_first() {
    // The regression the floor exists for: a second copy below the floor beside
    // a fixed one. The fixed copy comes FIRST so a first-match scan misses it.
    let lock = synthetic_lock(&[("openssl", "0.10.81"), ("openssl", "0.10.70")]);
    assert_eq!(
        floor_violations(&lock, &[("openssl", [0, 10, 80])]),
        vec!["openssl 0.10.70 < 0.10.80".to_string()]
    );
}

#[test]
#[should_panic(expected = "openssl is not in Cargo.lock")]
fn a_floored_package_missing_from_the_lockfile_fails_rather_than_passes() {
    let lock = synthetic_lock(&[("openssl-sys", "0.9.117"), ("serde", "1.0.200")]);
    floor_violations(&lock, &[("openssl", [0, 10, 80])]);
}

#[test]
fn a_package_whose_name_extends_the_floored_name_does_not_count_against_it() {
    // openssl-sys 0.9.x sorts below openssl's 0.10.80 floor; it must not be read
    // as a copy of openssl (nor satisfy openssl's presence check on its own).
    let lock = synthetic_lock(&[("openssl-sys", "0.9.117"), ("openssl", "0.10.81")]);
    assert_eq!(
        floor_violations(&lock, &[("openssl", [0, 10, 80])]),
        Vec::<String>::new()
    );
}

#[test]
fn lockfile_resolves_no_dependency_below_its_security_floor() {
    let violations = floor_violations(&workspace_lockfile(), FLOORS);
    assert!(
        violations.is_empty(),
        "Cargo.lock resolves a dependency below its security floor: {}",
        violations.join("; ")
    );
}
