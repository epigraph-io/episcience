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
    #[error("LLM error: {0}")]
    Llm(String),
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

impl SynthesisError {
    /// The reason stored on the synthesis and its job and sent in
    /// `synthesis.failed`. A database failure gives a fixed text: the
    /// database's own words (the `Display` text) are for the server log.
    #[must_use]
    pub fn recorded_reason(&self) -> String {
        match self {
            Self::Db(_) => REASON_DATABASE.to_string(),
            Self::EdgeWrite(_) => REASON_EDGES.to_string(),
            Self::WriteRefused(_) => REASON_WRITE_REFUSED.to_string(),
            other => other.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kills: a database's own words in a stored reason, one reason for a
    /// failure and a refusal, and a fixed text over an error whose words are
    /// this code's.
    #[test]
    fn the_recorded_reason_never_quotes_the_database() {
        let planted = || "PLANTED".to_string();
        for (e, reason) in [
            (SynthesisError::Db(planted()), REASON_DATABASE),
            (SynthesisError::EdgeWrite(planted()), REASON_EDGES),
            (
                SynthesisError::WriteRefused(planted()),
                REASON_WRITE_REFUSED,
            ),
        ] {
            assert_eq!(e.recorded_reason(), reason);
            assert!(e.to_string().contains("PLANTED"), "the log keeps it: {e}");
        }
        let own = SynthesisError::Validation("no title".into());
        assert_eq!(own.recorded_reason(), "validation: no title");
    }
}
