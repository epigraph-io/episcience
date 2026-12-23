//! `episcience-worker`: the synthesis worker on its own application login
//! (E1f).
//!
//! Reads ONLY `EPISCIENCE_WORKER_DATABASE_URL` (the `episcience_worker`
//! login: a member of `epigraph_app`, `episcience_rw` and `episcience_queue`)
//! and refuses to start when a retired service-client variable
//! (`config::RETIRED_SERVICE_VARS`) or a privileged or another login's DSN
//! variable (`config::WORKER_FORBIDDEN_VARS`, `DATABASE_URL` included) is
//! set. It never loads a `.env` file (the checkout's holds the superuser
//! DSN).
//!
//! Three pools on that one DSN (`episcience_api::jobs::pools`), all tagged
//! `application_name=episcience-worker` and with a lock timeout:
//! - the stamped `ScopedPool` every stage transaction comes from;
//! - `RESOLVE_POOL` (unstamped): `Viewer::resolve`, the operator-link parity
//!   check and the queue/worklist definers;
//! - `ENGINE_POOL` (unstamped): the kernel engine's recall and belief lookups
//!   (`V1-engine-takes-pool`, until KE-1). The novelty reads run on the
//!   stamped stage transaction, not here.
//!
//! Boot, in order: the variable refusals (`EPISCIENCE_CLAUDE_WORKDIR` among
//! them, when it names no safe directory); connect; refuse a privileged or
//! switched session (a role switch, or a superuser, BYPASSRLS or
//! kernel-maintenance role reachable from the login); the session-GUC probe;
//! the tenancy contract probe and the schema probe; then the loop.

use std::sync::Arc;
use std::time::Duration;

use epigraph_db::SessionGucMode;
use episcience_api::clients::workdir;
use episcience_api::jobs::pools::{self, APPLICATION_NAME};
use episcience_api::jobs::worker::Worker;
use episcience_api::jobs::{EmptyEdgeProvider, SynthesisJobHandler};
use tracing_subscriber::EnvFilter;

fn refuse(msg: impl std::fmt::Display) -> ! {
    eprintln!("ERROR: {msg}");
    std::process::exit(2);
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive("info".parse().unwrap()))
        .init();

    // ─── Boot refusals (before any database I/O) ────────────────────────────
    if let Err(e) = episcience_api::config::refuse_retired_service_vars(
        "episcience-worker",
        episcience_api::config::env_value,
    ) {
        refuse(e);
    }
    let url = match episcience_api::config::worker_database_url(episcience_api::config::env_value) {
        Ok(u) => pools::worker_url(&u),
        Err(e) => refuse(e),
    };
    let mode =
        SessionGucMode::from_env(&std::env::var("EPIGRAPH_SESSION_GUC_MODE").unwrap_or_default());
    if let Err(e) = url.parse::<sqlx::postgres::PgConnectOptions>() {
        refuse(format!(
            "{} is not a valid DSN: {e}",
            episcience_api::config::WORKER_DATABASE_URL_VAR
        ));
    }
    if let Err(e) = workdir::check_at_start(episcience_api::config::env_value(workdir::WORKDIR_VAR))
    {
        refuse(e);
    }

    tracing::info!("Connecting to PostgreSQL (worker login)...");
    let resolve_pool = pools::unstamped(&url)
        .await
        .unwrap_or_else(|e| refuse(format!("connect RESOLVE_POOL: {e}")));
    if let Err(e) = episcience_db::tenancy_contract::refuse_privileged_session(&resolve_pool).await
    {
        refuse(e);
    }
    let engine_pool = pools::unstamped(&url)
        .await
        .unwrap_or_else(|e| refuse(format!("connect ENGINE_POOL: {e}")));
    let scoped = pools::stamped(&url, mode)
        .await
        .unwrap_or_else(|e| refuse(format!("connect the stamped pool: {e}")));
    if let Err(e) = scoped.probe_session_gucs().await {
        refuse(e);
    }

    match episcience_db::tenancy_contract::probe(&resolve_pool).await {
        Ok(report) => tracing::info!(
            checked = ?report.checked,
            asserted_by_migrations = ?report.skipped,
            "tenancy contract v{} probe OK",
            episcience_db::tenancy_contract::CONTRACT_VERSION
        ),
        Err(e) => refuse(e),
    }
    if let Err(e) = episcience_db::tenancy_contract::probe_schema(&resolve_pool).await {
        refuse(e);
    }
    tracing::info!("EpiScience schema probe OK (tenancy columns present)");

    // ─── The handler (engine reads on ENGINE_POOL) ──────────────────────────
    let cost_budget: u32 = std::env::var("EPISCIENCE_COST_BUDGET")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);
    let embedder = episcience_api::providers::embedder_from_env();
    let handler = SynthesisJobHandler::new(
        engine_pool,
        embedder.service,
        episcience_api::providers::llm_from_env(),
        Arc::new(EmptyEdgeProvider),
        cost_budget,
        embedder.model,
        true,
    );
    let host = std::env::var("HOSTNAME").unwrap_or_else(|_| "host".into());
    let worker = Worker::new(
        format!("{APPLICATION_NAME}@{host}/{}", std::process::id()),
        Arc::new(scoped),
        resolve_pool,
        handler,
        Duration::from_secs(30),
    );
    tracing::info!(name = %worker.name, cost_budget, "episcience-worker started");

    // Stop BETWEEN jobs on SIGTERM (systemd's stop) or SIGINT: a job in
    // flight runs to one of its ends first (the unit's TimeoutStopSec must
    // cover one synthesis).
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        let mut term =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(s) => s,
                Err(e) => refuse(format!("install the SIGTERM handler: {e}")),
            };
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
        tracing::info!("stop requested; finishing the job in flight");
        let _ = stop_tx.send(true);
    });
    worker.run_until(Duration::from_secs(2), stop_rx).await;
}
