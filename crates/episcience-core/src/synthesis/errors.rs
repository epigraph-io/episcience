use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum SynthesisError {
    #[error("seed recall returned no claims for query")]
    EmptyResult,
    #[error("traversal subgraph exceeded max_subgraph_size")]
    SubgraphTooLarge,
    #[error("LLM hallucinated claim id not in cluster: {0}")]
    HallucinatedClaimId(Uuid),
    #[error("narration left a cluster member uncited by its full id: {0}")]
    UncitedMember(Uuid),
    #[error("narration cited cluster member {claim_id} by the abbreviated id [{token}]")]
    AbbreviatedCitation { token: String, claim_id: Uuid },
    /// A citation rule broken in a way that names no member of the cluster.
    #[error("citation check: {0}")]
    Citation(String),
    #[error("compose stage violated cluster anchor: {cluster_id}")]
    ComposeAnchorViolation { cluster_id: Uuid },
    #[error("LLM call budget exceeded: limit {limit}")]
    CostBudgetExceeded { limit: u32 },
    /// The calls left of the budget cannot finish this attempt, so it stops
    /// before the first of them.
    #[error(
        "LLM call budget exceeded: limit {limit}, {spent} calls already made and at least {needed} more needed"
    )]
    BudgetTooSmall { limit: u32, spent: u32, needed: u32 },
    /// A model call that failed, in the provider's words.
    #[error("LLM error: {0}")]
    Llm(String),
    /// A model or embedding call that failed or gave no usable answer, in this
    /// code's words: a kind, a status, a length. Never the provider's text.
    #[error("provider call failed: {0}")]
    ProviderCall(String),
    /// The job's own input can never run (a query over
    /// [`crate::synthesis::MAX_STORED_QUERY_BYTES`], a public synthesis naming a
    /// workflow its principal cannot link to): terminal, decided before any model
    /// call. Submission refuses the same input; this covers a job queued
    /// before it did, or whose workflow has gone since.
    #[error("the synthesis cannot run: {0}")]
    InvalidRequest(String),
    /// The provider cannot serve ANY request now: a usage or rate limit
    /// (`retry_after_secs` is `Some`) or an outage (`None`). It says nothing
    /// about the request, so the worker puts the job back without using one of
    /// its attempts. Kept apart from [`Self::Llm`], a failure of this one call.
    #[error("LLM error: {message}")]
    Unavailable {
        message: String,
        retry_after_secs: Option<u64>,
    },
    /// The model (or a safety classifier in front of it) declined to answer:
    /// the provider's `LlmError::Refusal`, carrying its message. A refusal
    /// depends on the prompt's content, so it is terminal for the whole job,
    /// not only for the prompt: re-running the job re-sends the same prompts
    /// and pays for the same answer. Kept apart from [`Self::Llm`] (transport
    /// or parse failures, which a later attempt can get past) so the job
    /// layer can tell the two apart without parsing a message.
    #[error("LLM refused the request: {0}")]
    Refused(String),
    /// A stage panicked: a defect in this code, not in the request. Terminal
    /// for the job, since the same input reaches the same defect. Carries no
    /// panic message (it can quote claim text); the process log has it.
    #[error("internal error: a synthesis stage panicked")]
    Panicked,
    #[error("epigraph edge write failed: {0}")]
    EdgeWrite(String),
    #[error("database error: {0}")]
    Db(String),
    /// The database refused a write to the acting principal (SQLSTATE 42501):
    /// its write access changed while the job ran. The next attempt checks the
    /// access before it does anything else.
    #[error("write refused by the database: {0}")]
    WriteRefused(String),
    #[error("validation: {0}")]
    Validation(String),
}

/// [`SynthesisError::recorded_reason`] of a database failure.
pub const REASON_DATABASE: &str =
    "the database could not complete this step; it can be tried again";
/// [`SynthesisError::recorded_reason`] of edges that were not written.
pub const REASON_EDGES: &str =
    "the synthesis' provenance links could not be written; it can be tried again";
/// [`SynthesisError::recorded_reason`] of a refused write.
pub const REASON_WRITE_REFUSED: &str =
    "the principal the job runs as may no longer write this synthesis or its provenance links";
/// [`SynthesisError::recorded_reason`] of a failed call to a model or
/// embedding provider.
pub const REASON_PROVIDER: &str =
    "a call to a model provider failed or gave no usable answer; it can be tried again";
/// [`SynthesisError::recorded_reason`] of a usage or rate limit.
pub const REASON_LIMITED: &str = "the model provider's usage limit is reached";
/// [`SynthesisError::recorded_reason`] of a provider outage.
pub const REASON_OUTAGE: &str = "the model provider is unavailable";
/// [`SynthesisError::recorded_reason`] of a refused prompt.
pub const REASON_REFUSED: &str = "LLM refused the request";
/// [`SynthesisError::recorded_reason`] of a citation that is not a claim's full
/// id.
pub const REASON_CITATION: &str = "the text cites a claim by something other than its full id";

impl SynthesisError {
    /// The reason stored on the synthesis and its job and sent in
    /// `synthesis.failed`. A database or provider failure gives a fixed text:
    /// the database's own words are for the server log, a provider's or the
    /// model's for neither ([`Self::log_text`]).
    ///
    /// Every variant is named, so a new one does not compile until its stored
    /// text is chosen. A reason can be the job's last word: none promises a
    /// later attempt.
    #[must_use]
    #[deny(clippy::wildcard_enum_match_arm)]
    pub fn recorded_reason(&self) -> String {
        match self {
            Self::Db(_) => REASON_DATABASE.to_string(),
            Self::EdgeWrite(_) => REASON_EDGES.to_string(),
            Self::WriteRefused(_) => REASON_WRITE_REFUSED.to_string(),
            Self::Llm(_) | Self::ProviderCall(_) => REASON_PROVIDER.to_string(),
            Self::Unavailable {
                retry_after_secs: Some(_),
                ..
            } => REASON_LIMITED.to_string(),
            Self::Unavailable { .. } => REASON_OUTAGE.to_string(),
            Self::Refused(_) => REASON_REFUSED.to_string(),
            Self::AbbreviatedCitation { .. } | Self::Citation(_) => REASON_CITATION.to_string(),
            // This code's own words, numbers and ids.
            Self::EmptyResult
            | Self::SubgraphTooLarge
            | Self::HallucinatedClaimId(_)
            | Self::UncitedMember(_)
            | Self::ComposeAnchorViolation { .. }
            | Self::CostBudgetExceeded { .. }
            | Self::BudgetTooSmall { .. }
            | Self::InvalidRequest(_)
            | Self::Panicked
            | Self::Validation(_) => self.to_string(),
        }
    }

    /// What the server log says of this error. A provider's message can hold its
    /// answer, the prompt or a path, and a citation holds the model's words: such
    /// an error is logged as its recorded reason and the length of what it
    /// carries. Every other one is logged whole.
    ///
    /// Every variant is named, so a new one does not compile until its text is
    /// chosen.
    #[must_use]
    #[deny(clippy::wildcard_enum_match_arm)]
    pub fn log_text(&self) -> String {
        let withheld = match self {
            Self::Llm(text) | Self::Refused(text) | Self::Citation(text) => text,
            Self::Unavailable { message, .. } => message,
            Self::AbbreviatedCitation { token, .. } => token,
            // This code's own words, numbers and ids, or the database's.
            Self::EmptyResult
            | Self::SubgraphTooLarge
            | Self::HallucinatedClaimId(_)
            | Self::UncitedMember(_)
            | Self::ComposeAnchorViolation { .. }
            | Self::CostBudgetExceeded { .. }
            | Self::BudgetTooSmall { .. }
            | Self::ProviderCall(_)
            | Self::InvalidRequest(_)
            | Self::Panicked
            | Self::EdgeWrite(_)
            | Self::Db(_)
            | Self::WriteRefused(_)
            | Self::Validation(_) => return self.to_string(),
        };
        format!(
            "{} (a message of {} bytes)",
            self.recorded_reason(),
            withheld.len()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kills: a database's, provider's or model's own words in a stored reason,
    /// a reason that promises another attempt (it may be the last), one
    /// reason for a failure and a refusal or for a limit and an outage, a
    /// fixed text over an error whose words are this code's, and a provider's or
    /// the model's words in the log, or the database's left out of it.
    #[test]
    fn the_recorded_reason_never_quotes_the_database_or_a_provider() {
        let planted = || "PLANTED".to_string();
        let unavailable = |retry_after_secs| SynthesisError::Unavailable {
            message: planted(),
            retry_after_secs,
        };
        for (e, reason) in [
            (SynthesisError::Db(planted()), REASON_DATABASE),
            (SynthesisError::EdgeWrite(planted()), REASON_EDGES),
            (
                SynthesisError::WriteRefused(planted()),
                REASON_WRITE_REFUSED,
            ),
            (SynthesisError::Llm(planted()), REASON_PROVIDER),
            (unavailable(Some(5)), REASON_LIMITED),
            (unavailable(None), REASON_OUTAGE),
            (SynthesisError::Refused(planted()), REASON_REFUSED),
            (SynthesisError::Citation(planted()), REASON_CITATION),
            (
                SynthesisError::AbbreviatedCitation {
                    token: planted(),
                    claim_id: Uuid::nil(),
                },
                REASON_CITATION,
            ),
        ] {
            assert_eq!(e.recorded_reason(), reason);
            assert!(!reason.contains("later"), "no promise: {reason}");
            let logged = match e {
                SynthesisError::Db(_)
                | SynthesisError::EdgeWrite(_)
                | SynthesisError::WriteRefused(_) => e.to_string(),
                _ => format!("{reason} (a message of 7 bytes)"),
            };
            assert_eq!(e.log_text(), logged);
        }
        let own = SynthesisError::Validation("no title".into());
        assert_eq!(own.recorded_reason(), "validation: no title");
        assert_eq!(own.log_text(), "validation: no title");
        let call = SynthesisError::ProviderCall("HTTP status 418".into());
        assert_eq!(call.recorded_reason(), REASON_PROVIDER);
        assert_eq!(call.log_text(), "provider call failed: HTTP status 418");
    }
}
