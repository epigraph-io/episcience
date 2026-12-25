//! Thin alias + helpers around `rmcp::model::ErrorData` mirroring the
//! `epigraph-mcp/src/errors.rs` shape. Keeps the tool handlers terse.

use std::borrow::Cow;

use rmcp::model::{ErrorCode, ErrorData};

pub type McpError = ErrorData;

pub fn invalid_params(msg: impl Into<String>) -> McpError {
    McpError {
        code: ErrorCode::INVALID_PARAMS,
        message: Cow::from(msg.into()),
        data: None,
    }
}

pub fn invalid_request(msg: impl Into<String>) -> McpError {
    McpError {
        code: ErrorCode::INVALID_REQUEST,
        message: Cow::from(msg.into()),
        data: None,
    }
}

/// The whole answer to a tool call the server failed on. Like REST's generic
/// 500 it says nothing of the failure.
pub const TOOL_FAILED: &str = "internal server error: the tool call failed; try again later";

/// A failure of the server's own: `e` goes to the log, the caller gets
/// [`TOOL_FAILED`].
pub fn internal_error(e: impl std::fmt::Display) -> McpError {
    tracing::error!(detail = %e, "a tool call failed");
    internal_text(TOOL_FAILED)
}

/// An internal error whose `text` was written for the caller.
pub fn internal_text(text: impl Into<String>) -> McpError {
    McpError {
        code: ErrorCode::INTERNAL_ERROR,
        message: Cow::from(text.into()),
        data: None,
    }
}

/// An API-layer refusal as an MCP error: a caller mistake (403 / 404 / 410 /
/// 422) is `invalid_params`, anything else is internal, with a text written for
/// the caller.
pub fn from_api(e: crate::errors::ApiError) -> McpError {
    use crate::errors::ApiError;
    match e {
        ApiError::NotFound(m)
        | ApiError::Validation(m)
        | ApiError::Forbidden(m)
        | ApiError::Gone(m)
        | ApiError::Conflict(m)
        | ApiError::RequestTimeout(m)
        | ApiError::Unauthorized(m) => invalid_params(m),
        ApiError::ServiceUnavailable(m) => internal_text(m),
        ApiError::Internal(m) if m == crate::errors::MISSING_PRIVILEGE => internal_text(m),
        ApiError::Internal(m) => internal_error(m),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::{ApiError, MISSING_PRIVILEGE, TRY_AGAIN};

    /// Kills: a failure's own text sent to the caller on either way to an
    /// internal error, and a text written for the caller lost.
    #[test]
    fn an_internal_failure_is_logged_not_told() {
        for e in [
            internal_error("PLANTED"),
            from_api(ApiError::Internal("PLANTED".into())),
        ] {
            assert_eq!(e.code, ErrorCode::INTERNAL_ERROR);
            assert_eq!(e.message, TOOL_FAILED);
        }
        for (e, said) in [
            (
                ApiError::Internal(MISSING_PRIVILEGE.into()),
                MISSING_PRIVILEGE,
            ),
            (ApiError::ServiceUnavailable(TRY_AGAIN.into()), TRY_AGAIN),
        ] {
            let e = from_api(e);
            assert_eq!(e.code, ErrorCode::INTERNAL_ERROR);
            assert_eq!(e.message, said);
        }
    }
}
