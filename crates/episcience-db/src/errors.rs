use epigraph_embeddings::EmbeddingError;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum DbError {
    #[error("Database error: {0}")]
    Sqlx(#[from] sqlx::Error),

    #[error("Not found: {entity} {id}")]
    NotFound { entity: String, id: String },

    #[error("Constraint violation: {0}")]
    Constraint(String),

    /// The request is well formed but what is already stored rules it out. The
    /// text reaches the caller.
    #[error("{0}")]
    Conflict(String),

    #[error("IO error: {0}")]
    Io(String),

    #[error("Serialization error: {0}")]
    Serialization(String),

    /// A write the tenancy rules refuse, detected by the application before
    /// the database's row guard would (the same rule and the same words as
    /// that guard, so the caller sees one answer either way).
    #[error("refused by the tenancy guard: {0}")]
    TenancyRefused(String),

    /// A kernel repository error on an EpiScience path (the observation
    /// claim), kept TYPED so the API layer can still tell a row-security or
    /// guard refusal (SQLSTATE 42501) from a fault. A string wrap here would
    /// turn every kernel refusal into a 500.
    #[error("kernel: {0}")]
    Kernel(epigraph_db::DbError),
}

/// A failed embedding call for a log or an operator: its kind, with the HTTP status when there
/// is one. A provider's answer can quote the text it was given, so it is left out.
#[deny(clippy::wildcard_enum_match_arm)]
#[must_use]
pub fn embedding_failure(e: &EmbeddingError) -> String {
    let withheld =
        |kind: &str, text: &str| format!("embedding: {kind} (a message of {} bytes)", text.len());
    match e {
        EmbeddingError::ApiError {
            message,
            status_code,
        } => match status_code {
            Some(status) => withheld(&format!("HTTP status {status}"), message),
            None => withheld("the answer holds no embedding", message),
        },
        EmbeddingError::NetworkError(m) => withheld("network error", m),
        EmbeddingError::DatabaseError(m) => withheld("database error", m),
        EmbeddingError::ConfigError(m) => withheld("invalid configuration", m),
        EmbeddingError::CacheError(m) => withheld("cache error", m),
        EmbeddingError::ProviderUnavailable { provider } => {
            withheld("provider not available", provider)
        }
        EmbeddingError::InvalidImageData { reason } => withheld("invalid image data", reason),
        // Fixed words and numbers.
        EmbeddingError::EmptyText
        | EmbeddingError::TextTooLong { .. }
        | EmbeddingError::DimensionMismatch { .. }
        | EmbeddingError::RateLimitExceeded { .. }
        | EmbeddingError::NormalizationError
        | EmbeddingError::PartialBatchFailure { .. } => format!("embedding: {e}"),
    }
}
