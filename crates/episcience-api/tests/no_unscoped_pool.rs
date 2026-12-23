//! R6 (brief 6.3): no unscoped pool on a path that should be stamped.
//!
//! A source scan (no database) of `episcience-api/src` and
//! `episcience-db/src` for `PgPool`, `.pool` and `execute(&pool`, per file,
//! against an EXACT register: a file whose count moves in EITHER direction,
//! or a new file with any, fails, so the register only changes on purpose.
//! Each entry says why the pool is there and which batch removes it. E1g
//! took the request path off pools entirely: no route, MCP tool, repository
//! or state file holds one (they reach the database only through
//! `EpiscienceDb::read_as` / `write_as`). What remains: `RESOLVE_POOL`
//! (kernel parity: `Viewer::resolve` on a plain pool, in the worker and in
//! `EpiscienceDb`, which also runs the bearer gates' revocation lookup there), `ENGINE_POOL` (`V1-engine-takes-pool`, until KE-1: the
//! kernel engine's recall and belief reads only; novelty reads on the stamped
//! stage transaction), and the boot probes. E1h deleted the legacy in-process
//! runner and the pool forms of stages 2-4 and 6, so this is the final set
//! until KE-1 retires `ENGINE_POOL`.
//!
//! Two narrower rules pin the worker (E1f): every transaction it opens is a
//! stage session's (`session.begin()`, which stamps and re-checks authority;
//! the failures the queue ended itself are announced in `jobs/announce.rs`, on
//! a stamped transaction that sees public rows only),
//! and every statement it runs on `RESOLVE_POOL` calls an EpiScience
//! maintenance-owned definer (the queue and the worklist): the unstamped pool
//! never reads or writes an EpiScience table directly.
use std::path::{Path, PathBuf};

use regex::Regex;

/// `(file, count, why)`.
const REGISTER: &[(&str, usize, &str)] = &[
    ("crates/episcience-api/src/jobs/pools.rs", 2, "RESOLVE_POOL + ENGINE_POOL: the worker's two unstamped pools (resolve/parity/queue definers; the engine, V1-engine-takes-pool until KE-1)"),
    ("crates/episcience-api/src/jobs/session.rs", 2, "RESOLVE_POOL: the owner session's per-stage re-resolve (Viewer::resolve on a plain pool, kernel parity)"),
    ("crates/episcience-api/src/jobs/synthesis_job.rs", 4, "ENGINE_POOL: the handler's pool field and constructor, handed to the pipeline for the engine's recall and belief reads (stages 1-2, V1-engine-takes-pool until KE-1). Novelty (stage 7) runs on the stamped stage transaction"),
    ("crates/episcience-api/src/jobs/worker.rs", 4, "RESOLVE_POOL (Viewer::resolve, the operator-link parity read, the queue and worklist definers; the field and Worker::new take it) + ENGINE_POOL (the belief recheck)"),
    ("crates/episcience-db/src/synthesis/pipeline.rs", 12, "ENGINE_POOL in stages 1-2 (V1-engine-takes-pool, until KE-1): the field, the constructor, recall, the theme seed's two viewer-spliced kernel reads (theme members, their stored embeddings), stage 2's viewer-spliced stored-embedding relevance read (the pool handed to the traversal closure and `stored_embedding_relevance`'s parameter) and get_belief; plus the unit tests' lazy pool (never connected)"),
    ("crates/episcience-db/src/synthesis/staleness.rs", 2, "ENGINE_POOL: get_belief takes a plain pool (V1-engine-takes-pool, until KE-1)"),
    ("crates/episcience-db/src/tenancy.rs", 4, "RESOLVE_POOL: EpiscienceDb resolves the caller (Viewer::resolve, the operator-link parity read, the access-token revocation lookup) on its private unstamped pool, kernel parity; it is never handed out and never touches an EpiScience table"),
    ("crates/episcience-db/src/tenancy_contract.rs", 3, "BOOT_PROBE: the contract and schema probes run on a plain pool before serving (the privileged-session check is executor-generic)"),
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("repository root")
        .to_path_buf()
}

/// Source with `//` comment lines blanked (docs mention pools too).
fn code(path: &Path) -> String {
    std::fs::read_to_string(path)
        .expect("read source")
        .lines()
        .map(|l| {
            if l.trim_start().starts_with("//") {
                ""
            } else {
                l
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).expect("read dir") {
        let p = e.expect("entry").path();
        if p.is_dir() {
            rs_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

fn counts() -> Vec<(String, usize)> {
    let root = repo_root();
    let needle = Regex::new(r"PgPool|\.pool\b|execute\(&pool").unwrap();
    let mut files = Vec::new();
    for d in ["crates/episcience-api/src", "crates/episcience-db/src"] {
        rs_files(&root.join(d), &mut files);
    }
    files.sort();
    files
        .into_iter()
        .filter_map(|p| {
            let n = needle.find_iter(&code(&p)).count();
            let rel = p.strip_prefix(&root).unwrap().to_string_lossy().to_string();
            (n > 0).then_some((rel, n))
        })
        .collect()
}

#[test]
fn unscoped_pool_uses_match_the_register_exactly() {
    let found = counts();
    let mut problems = Vec::new();
    for (file, n) in &found {
        match REGISTER.iter().find(|(f, _, _)| f == file) {
            None => problems.push(format!("{file}: {n} use(s), not registered")),
            Some((_, want, _)) if want != n => {
                problems.push(format!("{file}: {n} use(s), the register says {want}"))
            }
            Some(_) => {}
        }
    }
    for (file, _, _) in REGISTER {
        if !found.iter().any(|(f, _)| f == file) {
            problems.push(format!(
                "{file}: registered but has no use left (remove it)"
            ));
        }
    }
    assert!(problems.is_empty(), "R6:\n{}", problems.join("\n"));
}

/// Every transaction the worker loop opens is a stage session's.
#[test]
fn the_worker_opens_transactions_only_through_its_stage_session() {
    let src = code(&repo_root().join("crates/episcience-api/src/jobs/worker.rs"));
    let begin = Regex::new(r"(\w+)\s*\.begin\(\)").unwrap();
    let opened: Vec<String> = begin
        .captures_iter(&src)
        .map(|c| c[1].to_string())
        .collect();
    assert!(
        !opened.is_empty(),
        "the scan found the worker's transactions"
    );
    assert!(
        opened.iter().all(|r| r == "session"),
        "a transaction not opened by a stage session: {opened:?}"
    );
}

/// Every statement the worker runs on RESOLVE_POOL calls an EpiScience
/// definer: the literal statements executed on it, and the literals handed
/// to `queue_call` (the one non-literal `sqlx::query`, which runs its
/// argument on RESOLVE_POOL with a bounded retry). Kills: a new unstamped
/// statement on the worker that is not a definer call, directly or through
/// `queue_call`.
#[test]
fn the_workers_unstamped_statements_are_definer_calls_only() {
    let src = code(&repo_root().join("crates/episcience-api/src/jobs/worker.rs"));
    let stmt = Regex::new(
        r#"(?s)sqlx::query(?:_as|_scalar)?(?:::<[^>]*>)?\(\s*"([^"]*)"[^;]*?\.(?:execute|fetch_one|fetch_all|fetch_optional)\(&self\.resolve_pool\)"#,
    )
    .unwrap();
    let mut sqls: Vec<String> = stmt.captures_iter(&src).map(|c| c[1].to_string()).collect();
    let via_queue_call = Regex::new(r#"(?s)\.queue_call\(\s*"([^"]*)""#).unwrap();
    sqls.extend(via_queue_call.captures_iter(&src).map(|c| c[1].to_string()));
    // The only statement built from a non-literal is `queue_call`'s own, on
    // RESOLVE_POOL, fed only by the literals checked here.
    let non_literal =
        Regex::new(r#"sqlx::query(?:_as|_scalar)?(?:::<[^>]*>)?\(\s*[^"\s]"#).unwrap();
    let dynamic: Vec<&str> = non_literal.find_iter(&src).map(|m| m.as_str()).collect();
    assert_eq!(
        dynamic,
        vec!["sqlx::query(s"],
        "non-literal statements: {dynamic:?}"
    );
    assert!(
        Regex::new(
            r"(?s)let q = sqlx::query\(sql\)\.bind\(job\.job_id\)\.bind\(job\.claim_token\);.*?q\.execute\(&self\.resolve_pool\)"
        )
        .unwrap()
        .is_match(&src),
        "queue_call runs its literal on RESOLVE_POOL"
    );
    assert!(
        sqls.len() >= 4,
        "the scan found the queue and worklist calls: {sqls:?}"
    );
    for s in &sqls {
        assert!(
            s.contains("public.episcience_"),
            "an unstamped worker statement that is not a definer call: {s}"
        );
    }
}

/// The scanner itself: a stamped-transaction read is not an unstamped use,
/// and a raw pool is.
#[test]
fn the_needle_tells_a_pool_from_a_connection() {
    let needle = Regex::new(r"PgPool|\.pool\b|execute\(&pool").unwrap();
    assert!(needle.is_match("fn f(pool: &PgPool)"));
    assert!(needle.is_match("x.execute(&pool).await"));
    assert!(needle.is_match("self.pool.clone()"));
    assert!(!needle.is_match("q.execute(&mut *tx).await"));
    assert!(!needle.is_match("self.pooling"));
}
