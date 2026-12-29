use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

/// The whole answer to a row-security or row-guard refusal (SQLSTATE 42501
/// that is not a missing grant): 403 on REST, a caller error over MCP.
pub const TENANCY_REFUSED: &str =
    "refused by the tenancy guard: not permitted for the caller's groups";

/// The whole answer when the kernel refuses a claim because its author is not
/// linked to a human operator (`OPL01`, `OperatorLinkRequired`). The kernel's
/// own words name the agent: they go only to the server log.
pub const OPERATOR_LINK_REQUIRED: &str =
    "refused by the kernel: this deployment accepts claims only from a human operator or from an \
     agent bound to one, and the caller is neither; an operator must bind the agent first";

/// The whole answer when the kernel refuses a claim because the caller's human
/// operator may not write the group that would own it (`OPL02`,
/// `OperatorScopeRefused`). The kernel's own words name the agent, the
/// operator and the group: they go only to the server log.
pub const OPERATOR_SCOPE_REFUSED: &str =
    "refused by the kernel: the group that would own this record is not one the caller's human \
     operator may write; use a record owned by a team that both may write";

/// The whole answer when the kernel refuses a claim because the author is
/// attached to a role that its human operator does not hold (`ROL01`,
/// `RoleHolderRequired`). The kernel's own words name the role and the agent:
/// they go only to the server log.
pub const ROLE_HOLDER_REQUIRED: &str =
    "refused by the kernel: the caller is attached to a role that its human operator does not \
     hold; an operator must assign the role or detach the caller first";

/// The whole answer to any other refusal of the caller's authority that the
/// kernel gives a type of its own. The kernel's words go only to the server
/// log.
pub const AUTHORITY_REFUSED: &str =
    "refused by the kernel: the caller does not have the authority for this write";

/// The whole `Internal` text of a missing grant under SQLSTATE 42501, the one
/// `Internal` text MCP sends to the caller as it is (REST answers a generic
/// 500). The driver's own message names the table ("permission denied for
/// table ..."): it goes only to the server log.
pub const MISSING_PRIVILEGE: &str =
    "missing database privilege (a deployment defect, not a tenancy refusal)";

/// The whole answer to a request the database could not serve at that moment
/// (503 on REST, an internal error over MCP): the same request may succeed
/// later. The database's own words go only to the server log.
pub const TRY_AGAIN: &str = "the database could not serve this request now; try again later";

/// The whole answer when the kernel refuses a write because of what is stored
/// (a refusal of its kind `State` that no repeat will change), e.g. because the
/// claim it would reuse waits for review. The kernel's words can name a record:
/// they go only to the server log.
pub const STATE_REFUSED: &str =
    "refused by the kernel: the stored records do not allow this write in their present state; \
     nothing was written";

pub enum ApiError {
    NotFound(String),
    Validation(String),
    Internal(String),
    Unauthorized(String),
    Forbidden(String),
    ServiceUnavailable(String),
    /// 410: a retired surface (synthesis shares).
    Gone(String),
    /// 409: the request contradicts itself or the stored state (an upload
    /// whose bytes do not match its declared hash).
    Conflict(String),
    /// 408: the request's body did not arrive in time.
    RequestTimeout(String),
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            ApiError::NotFound(msg) => (StatusCode::NOT_FOUND, msg),
            ApiError::Validation(msg) => (StatusCode::UNPROCESSABLE_ENTITY, msg),
            ApiError::Internal(msg) => {
                tracing::error!(detail = %msg, "internal server error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal server error".to_string(),
                )
            }
            ApiError::Unauthorized(msg) => (StatusCode::UNAUTHORIZED, msg),
            ApiError::Forbidden(msg) => (StatusCode::FORBIDDEN, msg),
            ApiError::ServiceUnavailable(msg) => (StatusCode::SERVICE_UNAVAILABLE, msg),
            ApiError::Gone(msg) => (StatusCode::GONE, msg),
            ApiError::Conflict(msg) => (StatusCode::CONFLICT, msg),
            ApiError::RequestTimeout(msg) => (StatusCode::REQUEST_TIMEOUT, msg),
        };
        let body = axum::Json(json!({ "error": message }));
        (status, body).into_response()
    }
}

/// The request path's refusals (`EpiscienceDb`): no principal is 401; an
/// operated principal, or a write by one who may write no group, is 403; an
/// authority that could not be read, or a session that could not be opened, is
/// 503 with a fixed text, the failure itself logged.
impl From<episcience_db::tenancy::RequestRefusal> for ApiError {
    fn from(r: episcience_db::tenancy::RequestRefusal) -> Self {
        use episcience_db::tenancy::RequestRefusal as R;
        match r {
            R::PrincipalRequired => ApiError::Unauthorized(r.to_string()),
            R::Operated(_) | R::NoWritableGroup => ApiError::Forbidden(r.to_string()),
            R::Unresolvable(ref detail) | R::Session(ref detail) => {
                tracing::error!(%detail, "{r}");
                ApiError::ServiceUnavailable(r.to_string())
            }
        }
    }
}

/// SQLSTATE 42501 on a request, which covers two different things:
///
/// * a MISSING GRANT (the privilege check itself refused: "permission denied
///   for table ..."), e.g. a kernel lockdown applied while EpiScience runs,
///   which the boot probe sees only at the next restart. A deployment defect,
///   not the caller's: 500 with the fixed [`MISSING_PRIVILEGE`] text (MCP
///   sends `Internal` text to the caller), the driver's message logged at
///   error;
/// * everything else under 42501 (row security, an EpiScience or kernel row
///   guard): the caller's refusal, 403 with the fixed [`TENANCY_REFUSED`]
///   text. The driver's message names the row-security policy and the table
///   ("new row violates row-level security policy ... for table ..."), so it
///   goes only to the server log (warn, so a burst of refusals is visible
///   there), never to the caller.
///
/// The privilege check is recognised by the server's routine name
/// (`aclcheck_error`, independent of `lc_messages`) or, failing that, by its
/// English message prefix. No guard of either schema raises that prefix.
fn from_insufficient_privilege(d: &dyn sqlx::error::DatabaseError) -> ApiError {
    let routine = d
        .try_downcast_ref::<sqlx::postgres::PgDatabaseError>()
        .and_then(|p| p.routine());
    if routine == Some("aclcheck_error") || d.message().starts_with("permission denied for ") {
        tracing::error!(
            detail = %d.message(),
            "request refused by a missing database privilege (SQLSTATE 42501, a deployment defect)"
        );
        return ApiError::Internal(MISSING_PRIVILEGE.to_string());
    }
    tracing::warn!(detail = %d.message(), "request refused by a tenancy guard (SQLSTATE 42501)");
    ApiError::Forbidden(TENANCY_REFUSED.to_string())
}

/// A database error that is not the caller's: [`TRY_AGAIN`] when the same
/// request may succeed later (a transient failure, or a schema that is being
/// changed), otherwise `Internal`.
fn from_database_failure(source: &sqlx::Error, detail: String) -> ApiError {
    if crate::jobs::session::is_retryable_sqlx(source) {
        tracing::error!(%detail, "the database could not serve a request");
        ApiError::ServiceUnavailable(TRY_AGAIN.to_string())
    } else {
        ApiError::Internal(detail)
    }
}

/// The fixed text for a kernel error that refuses the caller's authority by its
/// own type; `None` for every other error.
fn typed_authority_refusal(e: &epigraph_db::DbError) -> Option<&'static str> {
    use epigraph_db::{DbError as K, RefusalKind};
    match e {
        K::OperatorLinkRequired { .. } => Some(OPERATOR_LINK_REQUIRED),
        K::OperatorScopeRefused { .. } => Some(OPERATOR_SCOPE_REFUSED),
        K::RoleHolderRequired { .. } => Some(ROLE_HOLDER_REQUIRED),
        K::WriteRefused { .. }
        | K::Refused {
            kind: RefusalKind::Authority,
            ..
        } => Some(AUTHORITY_REFUSED),
        _ if e.is_write_authority_refusal() => Some(AUTHORITY_REFUSED),
        _ => None,
    }
}

/// A kernel repository error on a request transaction (a kernel write such as
/// an observation claim, reached through `episcience_db::errors::DbError::Kernel`,
/// or a commit). A row-security or guard refusal
/// (SQLSTATE 42501) is the caller's: 403, as for EpiScience's own guards; a
/// missing grant under the same SQLSTATE is 500 ([`from_insufficient_privilege`]).
/// A refusal of the caller's authority that the kernel gives a type of its own
/// (its operator binding, a role without a holder, ...) is 403 with a fixed
/// text, the kernel's words logged ([`typed_authority_refusal`]).
/// A write that gave up waiting for another writer's lock is 503 with
/// [`TRY_AGAIN`], like a lock timeout of the database; any other refusal over
/// the stored state is 409 with [`STATE_REFUSED`].
/// Everything else is 503 or 500 ([`from_database_failure`]).
impl From<epigraph_db::DbError> for ApiError {
    fn from(e: epigraph_db::DbError) -> Self {
        use epigraph_db::{DbError as K, RefusalKind};
        match &e {
            K::QueryFailed {
                source: sqlx::Error::Database(d),
            }
            | K::ConnectionFailed {
                source: sqlx::Error::Database(d),
            } if d.code().as_deref() == Some("42501") => from_insufficient_privilege(d.as_ref()),
            K::QueryFailed { source } | K::ConnectionFailed { source } => {
                from_database_failure(source, e.to_string())
            }
            _ if crate::jobs::session::is_retryable_db(&e) => {
                tracing::warn!(detail = %e, "a write gave up waiting for a lock");
                ApiError::ServiceUnavailable(TRY_AGAIN.to_string())
            }
            K::Refused {
                kind: RefusalKind::State,
                ..
            } => {
                tracing::warn!(detail = %e, "request refused by the kernel");
                ApiError::Conflict(STATE_REFUSED.to_string())
            }
            _ => match typed_authority_refusal(&e) {
                Some(text) => {
                    tracing::warn!(detail = %e, "request refused by the kernel");
                    ApiError::Forbidden(text.to_string())
                }
                None => ApiError::Internal(e.to_string()),
            },
        }
    }
}

impl From<episcience_db::errors::DbError> for ApiError {
    fn from(e: episcience_db::errors::DbError) -> Self {
        match e {
            episcience_db::errors::DbError::NotFound { entity, id } => {
                ApiError::NotFound(format!("{entity} {id} not found"))
            }
            episcience_db::errors::DbError::Conflict(msg) => ApiError::Conflict(msg),
            episcience_db::errors::DbError::Io(msg) => ApiError::Internal(msg),
            episcience_db::errors::DbError::Serialization(msg) => ApiError::Internal(msg),
            episcience_db::errors::DbError::TenancyRefused(msg) => {
                ApiError::Forbidden(format!("refused by the tenancy guard: {msg}"))
            }
            // A kernel write inside an EpiScience repository (the observation
            // claim): the kernel mapping decides, so a kernel refusal is 403
            // here exactly as on a direct kernel call.
            episcience_db::errors::DbError::Kernel(k) => ApiError::from(k),
            // The tenancy row guards (migration 5035) refuse with SQLSTATE:
            // 42501 = not the caller's to write (a missing grant under the
            // same SQLSTATE is 500: `from_insufficient_privilege`), 23503 = a
            // parent the caller cannot see (reported like a missing one).
            episcience_db::errors::DbError::Sqlx(sqlx::Error::Database(d))
                if d.code().as_deref() == Some("42501") =>
            {
                from_insufficient_privilege(d.as_ref())
            }
            episcience_db::errors::DbError::Sqlx(sqlx::Error::Database(d))
                if d.code().as_deref() == Some("23503") =>
            {
                ApiError::NotFound("a referenced row was not found".into())
            }
            episcience_db::errors::DbError::Sqlx(e) => from_database_failure(&e, e.to_string()),
            other => ApiError::Internal(other.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use epigraph_db::{DbError as K, RefusalKind};

    /// Kills: an authority refusal the kernel types answered as a server
    /// failure, its own words sent to the caller, and a refusal of another
    /// kind answered as one of authority.
    #[test]
    fn a_typed_authority_refusal_is_403_without_the_kernels_words() {
        let message = || "PLANTED".to_string();
        let refused = |kind| K::Refused {
            kind,
            message: message(),
        };
        for (e, text) in [
            (
                K::OperatorLinkRequired { message: message() },
                OPERATOR_LINK_REQUIRED,
            ),
            (
                K::OperatorScopeRefused { message: message() },
                OPERATOR_SCOPE_REFUSED,
            ),
            (
                K::RoleHolderRequired { message: message() },
                ROLE_HOLDER_REQUIRED,
            ),
            (
                K::MembershipRevoked { message: message() },
                AUTHORITY_REFUSED,
            ),
            (
                K::PersonalGroupNotOwned { message: message() },
                AUTHORITY_REFUSED,
            ),
            (K::ElevatedReadOnly, AUTHORITY_REFUSED),
            (
                K::WriteRefused {
                    entity: message(),
                    id: uuid::Uuid::nil(),
                    action: message(),
                },
                AUTHORITY_REFUSED,
            ),
            (refused(RefusalKind::Authority), AUTHORITY_REFUSED),
        ] {
            let kernel = e.to_string();
            assert!(
                matches!(ApiError::from(e), ApiError::Forbidden(m) if m == text),
                "{kernel}"
            );
        }
        assert!(matches!(
            ApiError::from(refused(RefusalKind::Input)),
            ApiError::Internal(_)
        ));
    }

    /// A lost wait for a lock may be repeated: 503. Any other refusal over the
    /// stored state is 409. Neither sends the kernel's words, and the worker's
    /// retry rule agrees on which is which. Kills: either answered as a server
    /// failure, one answered as the other, the kernel's words sent.
    #[test]
    fn a_state_refusal_is_409_and_a_lost_lock_wait_503() {
        use crate::jobs::session::is_retryable_db;
        for e in [
            epigraph_db::lock_conflict_refusal(),
            epigraph_db::bulk_claims_refusal(),
        ] {
            assert!(is_retryable_db(&e), "{e}");
            let kernel = e.to_string();
            assert!(
                matches!(ApiError::from(e), ApiError::ServiceUnavailable(m) if m == TRY_AGAIN),
                "{kernel}"
            );
        }
        for e in [
            K::waiting_candidate("claim", uuid::Uuid::nil()),
            K::Refused {
                kind: RefusalKind::State,
                message: format!("PLANTED {}", epigraph_db::LOCK_CONFLICT_RETRY),
            },
        ] {
            assert!(!is_retryable_db(&e), "{e}");
            let kernel = e.to_string();
            assert!(
                matches!(ApiError::from(e), ApiError::Conflict(m) if m == STATE_REFUSED),
                "{kernel}"
            );
        }
    }
}
