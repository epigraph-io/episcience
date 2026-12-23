//! The synthesis runtime's model providers, chosen from the environment.
//! Used by `episcience-worker` (the LLM and the embedder) and by the REST
//! server (the embedder its synthesis search embeds queries with), so both
//! pick the same models from the same variables.

use std::sync::Arc;
use std::time::Duration;

use epigraph_embeddings::{EmbeddingConfig, EmbeddingService, MockProvider, OpenAiProvider};
use epigraph_interfaces::LlmProvider;
use epigraph_service::llm::{AnthropicClient, MockLlmClient};

use crate::clients::claude_cli::ClaudeCliProvider;
use crate::clients::time_limit::TimeLimited;

/// Embedding dimension used by the synthesis pipeline.
///
/// `synthesis_embeddings.embedding` is `vector(1536)` (migration 5013), and the
/// upstream EpiGraph claim embeddings are also 1536 (text-embedding-3-small).
/// Both providers configured here must produce 1536-dim vectors.
pub const SYNTHESIS_EMBEDDING_DIM: usize = 1536;

/// Embedding model name written to `synthesis_embeddings.embedding_model`.
pub const DEFAULT_EMBEDDING_MODEL: &str = "text-embedding-3-small";

/// The name mock vectors are stored under, whatever
/// `EPISCIENCE_EMBEDDING_MODEL` says, so they can be told apart.
pub const MOCK_EMBEDDING_MODEL: &str = "mock";

/// The model both real LLM modes run on when their variable
/// (`EPISCIENCE_LLM_MODEL` for `claude_cli`, `ANTHROPIC_MODEL` for
/// `anthropic`) is unset or empty.
pub const DEFAULT_LLM_MODEL: &str = "claude-sonnet-5-6";

/// `anthropic` mode: the time limit of one call, in seconds, unless
/// `EPISCIENCE_ANTHROPIC_TIMEOUT_SECS` sets another.
const DEFAULT_ANTHROPIC_TIMEOUT_SECS: u64 = 180;

/// `configured`, else [`DEFAULT_LLM_MODEL`]; an empty value counts as unset.
pub(crate) fn model_or_default(configured: Option<String>) -> String {
    configured
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_LLM_MODEL.to_string())
}

/// The synthesis LLM: `EPISCIENCE_LLM_MODE` (`claude_cli`, or `anthropic`
/// with `ANTHROPIC_API_KEY`), else the deterministic mock. Both real modes
/// default to [`DEFAULT_LLM_MODEL`].
pub fn llm_from_env() -> Arc<dyn LlmProvider> {
    llm_from_lookup(|name| std::env::var(name).ok())
}

/// [`llm_from_env`] over any variable source, so tests need not change the
/// process environment other tests share.
fn llm_from_lookup(var: impl Fn(&str) -> Option<String>) -> Arc<dyn LlmProvider> {
    // ─── LLM client ───────────────────────────────────────────────────────────
    //
    // Default to MockLlmClient unless explicitly opted into a real mode whose
    // CLI (`claude_cli`) or API key (`anthropic`) is present. Mock errors are loud and deterministic, which beats
    // a misconfigured production client silently rotating retries.
    let llm_mode = var("EPISCIENCE_LLM_MODE").unwrap_or_default();
    let anthropic_key = var("ANTHROPIC_API_KEY").unwrap_or_default();
    match (llm_mode.as_str(), anthropic_key.as_str()) {
        // Preferred real-LLM path: the `claude -p` CLI (OAuth, prepaid Max/Pro,
        // self-refreshing token) — no ANTHROPIC_API_KEY needed. Mirrors the
        // epiclaw-host convention; see `clients::claude_cli`.
        ("claude_cli", _) => {
            let provider = ClaudeCliProvider::from_lookup(&var);
            if provider.is_active() {
                tracing::info!(
                    model = %provider.model_name(),
                    "Using ClaudeCliProvider (claude -p) for synthesis LLM",
                );
                Arc::new(provider)
            } else {
                tracing::warn!(
                    "EPISCIENCE_LLM_MODE=claude_cli but the `claude` binary is not on PATH; \
                 falling back to MockLlmClient",
                );
                Arc::new(MockLlmClient::new())
            }
        }
        ("anthropic", key) if !key.is_empty() => {
            // Always an explicit model: with `None` the kernel client falls
            // back to `ENRICHMENT_MODEL`, then to a default of its own.
            let model = model_or_default(var("ANTHROPIC_MODEL"));
            let limit = var("EPISCIENCE_ANTHROPIC_TIMEOUT_SECS")
                .and_then(|s| s.parse().ok())
                .filter(|s| *s > 0)
                .unwrap_or(DEFAULT_ANTHROPIC_TIMEOUT_SECS);
            match AnthropicClient::new(key.to_string(), Some(model)) {
                Ok(c) => {
                    tracing::info!(
                        model = %c.model_name(),
                        timeout_secs = limit,
                        "Using AnthropicClient for synthesis LLM",
                    );
                    Arc::new(TimeLimited::new(c, Duration::from_secs(limit)))
                }
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "AnthropicClient init failed; falling back to MockLlmClient",
                    );
                    Arc::new(MockLlmClient::new())
                }
            }
        }
        _ => {
            tracing::info!(
                "Using MockLlmClient for synthesis LLM \
             (set EPISCIENCE_LLM_MODE=claude_cli for a real LLM)"
            );
            Arc::new(MockLlmClient::new())
        }
    }
}

/// The synthesis embedder and the model name its vectors are stored under.
pub struct SynthesisEmbedder {
    /// The provider.
    pub service: Arc<dyn EmbeddingService>,
    /// What `synthesis_embeddings.embedding_model` records:
    /// `EPISCIENCE_EMBEDDING_MODEL` (default [`DEFAULT_EMBEDDING_MODEL`]) for
    /// the real provider, always [`MOCK_EMBEDDING_MODEL`] for the mock.
    pub model: String,
}

impl SynthesisEmbedder {
    fn mock() -> Self {
        Self {
            service: Arc::new(MockProvider::new(EmbeddingConfig::openai(
                SYNTHESIS_EMBEDDING_DIM,
            ))),
            model: MOCK_EMBEDDING_MODEL.to_string(),
        }
    }

    /// Whether the vectors are the mock's (hashes, not meanings).
    pub fn is_mock(&self) -> bool {
        self.model == MOCK_EMBEDDING_MODEL
    }
}

/// The synthesis embedder: `EPISCIENCE_EMBED_MODE=openai` with
/// `OPENAI_API_KEY`, else the mock provider.
pub fn embedder_from_env() -> SynthesisEmbedder {
    embedder_from_lookup(|name| std::env::var(name).ok())
}

/// [`embedder_from_env`] over any variable source (see [`llm_from_lookup`]).
fn embedder_from_lookup(var: impl Fn(&str) -> Option<String>) -> SynthesisEmbedder {
    // ─── Embedder ─────────────────────────────────────────────────────────────
    //
    // OpenAiProvider only does live API calls when the `openai` feature is
    // enabled in epigraph-embeddings. With the feature off, `generate_query`
    // returns ConfigError on the first call. The handler tolerates that
    // (Stage 2 prunes all neighbours), but for a dev smoke run it's noisy —
    // default to MockProvider unless explicitly opted in AND an API key is
    // present.
    let embed_mode = var("EPISCIENCE_EMBED_MODE").unwrap_or_default();
    let openai_key = var("OPENAI_API_KEY").unwrap_or_default();
    match (embed_mode.as_str(), openai_key.as_str()) {
        ("openai", key) if !key.is_empty() => {
            let cfg = EmbeddingConfig::openai(SYNTHESIS_EMBEDDING_DIM);
            match OpenAiProvider::new(cfg, key.to_string()) {
                Ok(p) => {
                    tracing::info!(
                        dim = SYNTHESIS_EMBEDDING_DIM,
                        "Using OpenAiProvider for synthesis embeddings",
                    );
                    SynthesisEmbedder {
                        service: Arc::new(p),
                        model: var("EPISCIENCE_EMBEDDING_MODEL")
                            .unwrap_or_else(|| DEFAULT_EMBEDDING_MODEL.to_string()),
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "OpenAiProvider init failed; falling back to MockProvider",
                    );
                    SynthesisEmbedder::mock()
                }
            }
        }
        _ => {
            tracing::warn!(
                dim = SYNTHESIS_EMBEDDING_DIM,
                "Using MockProvider for synthesis embeddings: search ranks on hashes, not meaning \
             (set EPISCIENCE_EMBED_MODE=openai + OPENAI_API_KEY for real embeddings)"
            );
            SynthesisEmbedder::mock()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// The provider `llm_from_lookup` builds from `vars`, and what it logged.
    fn llm_and_log(vars: &[(&str, &str)]) -> (Arc<dyn LlmProvider>, String) {
        #[derive(Clone, Default)]
        struct Log(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let llm = tracing::subscriber::with_default(subscriber, || {
            llm_from_lookup(|name| {
                vars.iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| (*v).to_string())
            })
        });
        let text = String::from_utf8(log.0.lock().unwrap().clone()).expect("utf8 log");
        (llm, text)
    }

    /// Each real mode, with its model variable unset, empty and explicit,
    /// builds the real provider (not the mock) on the expected model, and the
    /// startup line names that model. The other mode's variable must not leak
    /// in. The id is spelled out so that changing the default is a decision
    /// this test sees.
    #[test]
    fn both_modes_use_and_log_the_default_model_unless_one_is_configured() {
        // `claude_cli` falls back to the mock when its binary does not exist;
        // any existing path will do, since nothing is spawned here.
        let bin = std::env::current_exe().expect("test binary");
        let bin = bin.to_str().expect("utf8 path");
        for (mode, model_var, other_var) in [
            ("claude_cli", "EPISCIENCE_LLM_MODEL", "ANTHROPIC_MODEL"),
            ("anthropic", "ANTHROPIC_MODEL", "EPISCIENCE_LLM_MODEL"),
        ] {
            for (configured, expected) in [
                (None, "claude-sonnet-5-6"),
                (Some(""), "claude-sonnet-5-6"),
                (Some("claude-opus-4-8"), "claude-opus-4-8"),
            ] {
                let mut vars = vec![
                    ("EPISCIENCE_LLM_MODE", mode),
                    ("EPISCIENCE_CLAUDE_BIN", bin),
                    ("ANTHROPIC_API_KEY", "not-a-key"),
                    (other_var, "the-other-modes-model"),
                ];
                vars.extend(configured.map(|m| (model_var, m)));
                let (llm, log) = llm_and_log(&vars);
                assert_eq!(llm.name(), mode, "{model_var}={configured:?}");
                assert_eq!(llm.model_name(), expected, "{mode}: {configured:?}");
                assert!(
                    log.contains(&format!("model={expected}")),
                    "{mode}, {model_var}={configured:?}: the startup line names the model: {log}"
                );
            }
        }
    }

    /// Mock vectors are always labelled `mock`: with the mode unset, with the
    /// key missing or empty, and with a model name configured. The real
    /// provider keeps the configured name or the default. Kills: a label read
    /// from the environment alone.
    #[test]
    fn mock_vectors_are_never_labelled_with_a_real_model() {
        let embedder = |vars: &[(&str, &str)]| {
            embedder_from_lookup(|name| {
                vars.iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| (*v).to_string())
            })
        };
        let named = ("EPISCIENCE_EMBEDDING_MODEL", "text-embedding-3-small");
        for vars in [
            vec![],
            vec![named],
            vec![("EPISCIENCE_EMBED_MODE", "openai"), named],
            vec![
                ("EPISCIENCE_EMBED_MODE", "openai"),
                ("OPENAI_API_KEY", ""),
                named,
            ],
            vec![("OPENAI_API_KEY", "not-a-key"), named],
        ] {
            let e = embedder(&vars);
            assert_eq!(e.model, "mock", "{vars:?}");
            assert!(e.is_mock());
        }
        let real = [
            ("EPISCIENCE_EMBED_MODE", "openai"),
            ("OPENAI_API_KEY", "not-a-key"),
        ];
        assert_eq!(embedder(&real).model, "text-embedding-3-small");
        let configured = [real[0], real[1], ("EPISCIENCE_EMBEDDING_MODEL", "other")];
        assert_eq!(embedder(&configured).model, "other");
        assert!(!embedder(&configured).is_mock());
    }
}
