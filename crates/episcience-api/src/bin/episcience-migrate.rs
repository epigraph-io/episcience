//! `episcience-migrate` -- EpiScience's own schema ledger.
//!
//! ```text
//! episcience-migrate run             apply pending EpiScience migrations
//! episcience-migrate run --to <v>    apply pending migrations up to version v
//!                                    (an expand step before its data step)
//! episcience-migrate status          embedded versions, recorded versions
//! episcience-migrate adopt-baseline  record 5032 on a legacy database whose
//!                                    live tables match the committed fingerprint
//! episcience-migrate verify          ledger complete and consistent, kernel
//!                                    ledger isolated, tenancy contract v2
//!                                    holds, the tenancy catalog matches the
//!                                    model (definers, row security, grants,
//!                                    policies, guards, no sentinel-owned
//!                                    row), every countersignature link is
//!                                    whole; exit code = the deploy guard
//! episcience-migrate backfill-signature-hashes
//!                                    fill the link hash of every
//!                                    countersignature written without one
//!                                    (before 5037, by an older binary, or in
//!                                    an e1e-undo window); idempotent
//! episcience-migrate recompute-embeddings [--apply]
//!                                    count the stored search vectors of the
//!                                    complete syntheses; with --apply, embed
//!                                    every narrative again and replace them
//!                                    (reads the worker's embedder variables;
//!                                    refuses the mock embedder)
//! episcience-migrate fingerprint-sql print the exact fingerprint query that
//!                                    adopt-baseline runs, as one self-contained
//!                                    SELECT (no database, no environment)
//! ```
//!
//! Every subcommand except `fingerprint-sql` reads ONLY
//! `EPISCIENCE_MIGRATION_DATABASE_URL` (`recompute-embeddings` also reads the
//! embedder variables), and refuses to start while
//! `DATABASE_URL` is set: the runtime DSN and the migration DSN are different
//! credentials, and a migrator that silently fell back to the runtime DSN is
//! how a runtime credential ends up needing DDL rights. Every subcommand
//! refuses to start while a retired service-client variable is set
//! (`config::RETIRED_SERVICE_VARS`). No `.env` file is read.
//!
//! Every connection runs with `search_path = episcience_meta`, so sqlx's
//! `_sqlx_migrations` ledger is `episcience_meta._sqlx_migrations` and the
//! kernel's `public._sqlx_migrations` is never written (the kernel's migrator
//! refuses a database holding versions it does not embed). DSNs are never
//! printed.

use episcience_db::countersign_links;
use episcience_db::ledger::{self, AdoptOutcome, MIGRATION_URL_VAR};

const USAGE: &str =
    "usage: episcience-migrate <run [--to <version>]|status|adopt-baseline|verify|backfill-signature-hashes|recompute-embeddings [--apply]|fingerprint-sql>\n\
    reads EPISCIENCE_MIGRATION_DATABASE_URL; refuses while DATABASE_URL is set";

/// Resolve the migration DSN from an environment lookup.
fn resolve_url(get: impl Fn(&str) -> Option<String>) -> Result<String, String> {
    if get("DATABASE_URL").is_some() {
        return Err(format!(
            "refusing: DATABASE_URL is set. episcience-migrate reads only {MIGRATION_URL_VAR}; \
             unset DATABASE_URL (the runtime DSN) and run it with the migration DSN"
        ));
    }
    match get(MIGRATION_URL_VAR) {
        Some(u) if !u.trim().is_empty() => Ok(u),
        _ => Err(format!("{MIGRATION_URL_VAR} is not set")),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Run(Option<i64>),
    Status,
    AdoptBaseline,
    Verify,
    BackfillSignatureHashes,
    RecomputeEmbeddings { apply: bool },
    FingerprintSql,
}

fn parse_command(args: &[String]) -> Result<Command, String> {
    match args {
        [c] if c == "run" => Ok(Command::Run(None)),
        [c, flag, v] if c == "run" && flag == "--to" => v
            .parse::<i64>()
            .map(|v| Command::Run(Some(v)))
            .map_err(|_| format!("--to needs a version number, got {v:?}\n{USAGE}")),
        [c] if c == "status" => Ok(Command::Status),
        [c] if c == "adopt-baseline" => Ok(Command::AdoptBaseline),
        [c] if c == "verify" => Ok(Command::Verify),
        [c] if c == "backfill-signature-hashes" => Ok(Command::BackfillSignatureHashes),
        [c] if c == "recompute-embeddings" => Ok(Command::RecomputeEmbeddings { apply: false }),
        [c, flag] if c == "recompute-embeddings" && flag == "--apply" => {
            Ok(Command::RecomputeEmbeddings { apply: true })
        }
        [c] if c == "fingerprint-sql" => Ok(Command::FingerprintSql),
        _ => Err(USAGE.to_string()),
    }
}

#[tokio::main]
async fn main() {
    std::process::exit(real_main().await);
}

async fn real_main() -> i32 {
    if let Err(e) = episcience_api::config::refuse_retired_service_vars(
        "episcience-migrate",
        episcience_api::config::env_value,
    ) {
        eprintln!("episcience-migrate: {e}");
        return 2;
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = match parse_command(&args) {
        Ok(c) => c,
        Err(u) => {
            eprintln!("{u}");
            return 2;
        }
    };
    if cmd == Command::FingerprintSql {
        // Needs no database: the pre-deploy comparison runs this text on a
        // read-only session and diffs it against the committed fingerprint.
        println!("{}", ledger::fingerprint_sql_inline().trim());
        return 0;
    }
    let url = match resolve_url(episcience_api::config::env_value) {
        Ok(u) => u,
        Err(e) => {
            eprintln!("episcience-migrate: {e}");
            return 2;
        }
    };
    let mut conn = match ledger::connect(&url).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("episcience-migrate: connect: {e}");
            return 1;
        }
    };

    let result = match cmd {
        Command::Run(target) => ledger::run_to(&mut conn, target)
            .await
            .map(|()| match target {
                None => println!("episcience-migrate: run complete"),
                Some(v) => println!("episcience-migrate: run complete up to {v}"),
            }),
        Command::AdoptBaseline => ledger::adopt_baseline(&mut conn).await.map(|o| match o {
            AdoptOutcome::Adopted => println!(
                "episcience-migrate: live tables match the 5032 fingerprint; 5032 recorded in \
                 episcience_meta._sqlx_migrations"
            ),
            AdoptOutcome::AlreadyRecorded => {
                println!("episcience-migrate: 5032 already recorded; nothing to do")
            }
        }),
        Command::Status => status(&mut conn).await,
        Command::BackfillSignatureHashes => countersign_links::backfill(&mut conn).await.map(|n| {
            println!(
                "episcience-migrate: backfill-signature-hashes filled {n} countersignature(s)"
            );
        }),
        Command::RecomputeEmbeddings { apply } => recompute_embeddings(&mut conn, apply).await,
        Command::FingerprintSql => unreachable!("handled before connecting"),
        Command::Verify => ledger::verify(&mut conn).await.map(|()| {
            println!(
                "episcience-migrate: verify OK (ledger complete and consistent; kernel ledger \
                 isolated; tenancy contract v2 holds; tenancy catalog matches the model; \
                 countersignature links whole; derived rows in their parents' pair)"
            );
        }),
    };
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("episcience-migrate: {e}");
            1
        }
    }
}

async fn recompute_embeddings(
    conn: &mut sqlx::PgConnection,
    apply: bool,
) -> Result<(), ledger::LedgerError> {
    let embedder = episcience_api::providers::embedder_from_env();
    if apply && embedder.is_mock() {
        return Err(ledger::LedgerError::Refused(
            "recompute-embeddings: only the mock embedder is configured; set \
             EPISCIENCE_EMBED_MODE=openai and OPENAI_API_KEY, as for the worker"
                .into(),
        ));
    }
    let r = episcience_db::synthesis::reembed::recompute(
        conn,
        embedder.service.as_ref(),
        &embedder.model,
        apply,
    )
    .await?;
    println!("complete syntheses: {}", r.found);
    println!("stored vectors by model, before: {:?}", r.by_model);
    if apply {
        println!("recomputed under {}: {}", embedder.model, r.written);
    } else {
        println!("nothing written; pass --apply to recompute them");
    }
    Ok(())
}

async fn status(conn: &mut sqlx::PgConnection) -> Result<(), ledger::LedgerError> {
    let embedded: Vec<i64> = ledger::MIGRATOR.iter().map(|m| m.version).collect();
    let recorded = ledger::ledger_rows(conn).await?;
    let foreign = ledger::foreign_versions_in_kernel_ledger(conn).await?;
    println!("embedded:  {embedded:?}");
    println!("recorded:  {recorded:?}");
    let pending: Vec<i64> = embedded
        .iter()
        .copied()
        .filter(|v| !recorded.iter().any(|(r, ok)| r == v && *ok))
        .collect();
    println!("pending:   {pending:?}");
    println!("kernel ledger versions >= 5000 (must be empty): {foreign:?}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    /// Kills: a fallback to DATABASE_URL, or honouring the migration DSN while
    /// the runtime DSN is also loaded.
    #[test]
    fn refuses_database_url_even_alongside_the_migration_url() {
        let only_runtime = resolve_url(env(&[("DATABASE_URL", "postgres://a/b")]));
        assert!(only_runtime.unwrap_err().contains("DATABASE_URL is set"));
        let both = resolve_url(env(&[
            ("DATABASE_URL", "postgres://a/b"),
            (MIGRATION_URL_VAR, "postgres://c/d"),
        ]));
        assert!(both.is_err());
        assert_eq!(
            resolve_url(env(&[(MIGRATION_URL_VAR, "postgres://c/d")])).unwrap(),
            "postgres://c/d"
        );
        assert!(resolve_url(env(&[])).is_err());
    }

    #[test]
    fn only_the_seven_subcommands_parse() {
        let a = |s: &str| vec![s.to_string()];
        assert_eq!(parse_command(&a("run")), Ok(Command::Run(None)));
        assert_eq!(
            parse_command(&["run".into(), "--to".into(), "5034".into()]),
            Ok(Command::Run(Some(5034)))
        );
        assert!(parse_command(&["run".into(), "--to".into(), "x".into()]).is_err());
        assert!(parse_command(&["run".into(), "--from".into(), "5034".into()]).is_err());
        assert_eq!(parse_command(&a("status")), Ok(Command::Status));
        assert_eq!(
            parse_command(&a("adopt-baseline")),
            Ok(Command::AdoptBaseline)
        );
        assert_eq!(parse_command(&a("verify")), Ok(Command::Verify));
        assert_eq!(
            parse_command(&a("backfill-signature-hashes")),
            Ok(Command::BackfillSignatureHashes)
        );
        assert_eq!(
            parse_command(&a("recompute-embeddings")),
            Ok(Command::RecomputeEmbeddings { apply: false })
        );
        assert_eq!(
            parse_command(&["recompute-embeddings".into(), "--apply".into()]),
            Ok(Command::RecomputeEmbeddings { apply: true })
        );
        assert!(parse_command(&["recompute-embeddings".into(), "--all".into()]).is_err());
        assert_eq!(
            parse_command(&a("fingerprint-sql")),
            Ok(Command::FingerprintSql)
        );
        assert!(parse_command(&a("migrate")).is_err());
        assert!(parse_command(&[]).is_err());
        assert!(parse_command(&["run".into(), "extra".into()]).is_err());
    }
}
