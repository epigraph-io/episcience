//! The key EpiScience signs the kernel records it writes with.
//!
//! The AUTHOR of an observation is the calling principal; the SIGNER is this
//! server (`claims.signer_id`, `evidence.signer_id`, `edges.signer_id`), as
//! for the kernel's own MCP server: a caller holds an access token, not a
//! signing key this server could use.

use std::sync::Arc;

use epigraph_crypto::{AgentSigner, SignedEntity};
use epigraph_db::repos::EdgeSigningKey;
use uuid::Uuid;

/// A signing key together with the agent it is registered to.
///
/// Built only by [`crate::tenancy::EpiscienceDb::register_signer`], so
/// `agent_id` is always the agent whose stored `public_key` verifies what this
/// key signs. `Debug` never prints the private half.
#[derive(Clone)]
pub struct RecordSigner {
    signer: Arc<AgentSigner>,
    agent_id: Uuid,
}

impl std::fmt::Debug for RecordSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordSigner")
            .field("agent_id", &self.agent_id)
            .field("public_key", &hex::encode(self.public_key()))
            .finish()
    }
}

impl RecordSigner {
    pub(crate) fn new(signer: AgentSigner, agent_id: Uuid) -> Self {
        Self {
            signer: Arc::new(signer),
            agent_id,
        }
    }

    /// The agent recorded as the signer.
    #[must_use]
    pub fn agent_id(&self) -> Uuid {
        self.agent_id
    }

    #[must_use]
    pub fn public_key(&self) -> [u8; 32] {
        self.signer.public_key()
    }

    pub(crate) fn sign(&self, kind: SignedEntity, digest: &[u8; 32]) -> [u8; 64] {
        self.signer.sign_entity(kind, digest)
    }

    pub(crate) fn edge_key(&self) -> EdgeSigningKey<'_> {
        EdgeSigningKey {
            signer: &self.signer,
            signer_id: self.agent_id,
        }
    }
}
