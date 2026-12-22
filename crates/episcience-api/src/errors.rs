use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

/// The whole answer to a row-security or row-guard refusal (SQLSTATE 42501
/// that is not a missing grant): 403 on REST, a caller error over MCP.
pub const TENANCY_REFUSED: &str =
    "refused by the tenancy guard: not permitted for the caller's groups";

/// The whole `Internal` text of a missing grant under SQLSTATE 42501. REST
/// answers every `Internal` with a generic 500, but MCP sends an `Internal`
/// message to the caller as its -32603 text, and the driver's own message
/// names the table ("permission denied for table ..."): it goes only to the
/// server log.
pub const MISSING_PRIVILEGE: &str =
    "missing database privilege (a deployment defect, not a tenancy refusal)";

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
/// operated or unresolvable principal, or a write by one who may write no
/// group, is 403; a session that cannot be opened is 500.
impl From<episcience_db::tenancy::RequestRefusal> for ApiError {
    fn from(r: episcience_db::tenancy::RequestRefusal) -> Self {
        use episcience_db::tenancy::RequestRefusal as R;
        match r {
            R::PrincipalRequired => ApiError::Unauthorized(r.to_string()),
            R::Operated(_) | R::Unresolvable(_) | R::NoWritableGroup => {
                ApiError::Forbidden(r.to_string())
            }
            R::Session(_) => ApiError::Internal(r.to_string()),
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

/// A kernel repository error on a request transaction (a kernel write such as
/// an observation claim, reached through `episcience_db::errors::DbError::Kernel`,
/// or a commit). A row-security or guard refusal
/// (SQLSTATE 42501) is the caller's: 403, as for EpiScience's own guards; a
/// missing grant under the same SQLSTATE is 500 ([`from_insufficient_privilege`]).
/// Everything else is 500.
impl From<epigraph_db::DbError> for ApiError {
    fn from(e: epigraph_db::DbError) -> Self {
        use epigraph_db::DbError as K;
        match &e {
            K::QueryFailed {
                source: sqlx::Error::Database(d),
            }
            | K::ConnectionFailed {
                source: sqlx::Error::Database(d),
            } if d.code().as_deref() == Some("42501") => from_insufficient_privilege(d.as_ref()),
            _ => ApiError::Internal(e.to_string()),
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
            other => ApiError::Internal(other.to_string()),
        }
    }
}
