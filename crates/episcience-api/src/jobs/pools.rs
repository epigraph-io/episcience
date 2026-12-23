//! The worker's three pools, as `episcience-worker` opens them.
//!
//! Every session gives up on a lock after [`LOCK_TIMEOUT`]. The worker runs one
//! job at a time and renews its claim meanwhile, so a statement that waited for
//! another session's row lock without end would hold the whole queue for as long
//! as that session lives. The timeout is a transient failure: the job is
//! retried, and the next caller's job runs.

use std::str::FromStr;
use std::time::Duration;

use epigraph_db::{DbError, ScopedPool, ScopedPoolOptions, SessionGucMode};
use sqlx::postgres::PgConnectOptions;

/// The `application_name` of the worker's sessions.
pub const APPLICATION_NAME: &str = "episcience-worker";

/// The `lock_timeout` of the worker's sessions. The claim and finish definers
/// set a shorter one for themselves (5047).
pub const LOCK_TIMEOUT: &str = "10s";

/// `url` with `application_name` and [`LOCK_TIMEOUT`] set, each unless the DSN
/// already names it.
#[must_use]
pub fn worker_url(url: &str) -> String {
    let mut url = url.to_string();
    for (name, setting) in [
        (
            "application_name=",
            format!("application_name={APPLICATION_NAME}"),
        ),
        (
            "lock_timeout",
            format!("options[lock_timeout]={LOCK_TIMEOUT}"),
        ),
    ] {
        if !url.contains(name) {
            url.push(if url.contains('?') { '&' } else { '?' });
            url.push_str(&setting);
        }
    }
    url
}

/// An unstamped pool (`RESOLVE_POOL`, `ENGINE_POOL`) on `url` ([`worker_url`]).
///
/// # Errors
/// An invalid DSN, or a failed connection.
pub async fn unstamped(url: &str) -> Result<sqlx::PgPool, sqlx::Error> {
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(3)
        .acquire_timeout(Duration::from_secs(30))
        .connect_with(PgConnectOptions::from_str(url)?)
        .await
}

/// The stamped pool every stage transaction comes from, on `url`
/// ([`worker_url`]).
///
/// # Errors
/// An invalid DSN, or a failed connection.
pub async fn stamped(url: &str, mode: SessionGucMode) -> Result<ScopedPool, DbError> {
    ScopedPool::connect_with_options(
        url,
        mode,
        ScopedPoolOptions {
            max_connections: 5,
            ..ScopedPoolOptions::default()
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dsn_gains_the_settings_it_does_not_name() {
        assert_eq!(
            worker_url("postgres://h/d"),
            "postgres://h/d?application_name=episcience-worker&options[lock_timeout]=10s"
        );
        let named = "postgres://h/d?application_name=x&options=-c%20lock_timeout=3s";
        assert_eq!(worker_url(named), named);
    }
}
