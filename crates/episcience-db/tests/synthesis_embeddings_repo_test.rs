mod support;
use epigraph_embeddings::{EmbeddingError, EmbeddingService, TokenUsage};
use episcience_core::synthesis::Visibility;
use episcience_db::SynthesisEmbeddingsRepository;
use sqlx::PgPool;
use support::TestDb;
use uuid::Uuid;

async fn create_synthesis(pool: &PgPool) -> (Uuid, Uuid) {
    let author = support::principal(pool, "author").await;
    let id = support::pending_synthesis(pool, &author, Visibility::Public).await;
    (id, author.agent)
}

fn test_embedding() -> Vec<f32> {
    let mut v = vec![0.0f32; 1536];
    v[0] = 1.0;
    v
}

#[tokio::test]
async fn upsert_and_exists() {
    let db = TestDb::fresh().await;
    let pool = db.admin.clone();
    let (synthesis_id, _) = create_synthesis(&pool).await;
    let emb = test_embedding();

    assert!(!SynthesisEmbeddingsRepository::exists(&pool, synthesis_id)
        .await
        .unwrap());

    SynthesisEmbeddingsRepository::upsert(
        &pool,
        synthesis_id,
        &emb,
        "text-embedding-3-small",
        "narrative_head",
    )
    .await
    .unwrap();

    assert!(SynthesisEmbeddingsRepository::exists(&pool, synthesis_id)
        .await
        .unwrap());
}

#[tokio::test]
async fn upsert_is_idempotent() {
    let db = TestDb::fresh().await;
    let pool = db.admin.clone();
    let (synthesis_id, _) = create_synthesis(&pool).await;
    let emb = test_embedding();

    SynthesisEmbeddingsRepository::upsert(
        &pool,
        synthesis_id,
        &emb,
        "text-embedding-3-small",
        "narrative_head",
    )
    .await
    .unwrap();
    // Second upsert should succeed (ON CONFLICT DO UPDATE)
    SynthesisEmbeddingsRepository::upsert(
        &pool,
        synthesis_id,
        &emb,
        "text-embedding-3-small",
        "narrative_head",
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn search_finds_similar() {
    let db = TestDb::fresh().await;
    let pool = db.admin.clone();
    let (synthesis_id, agent_id) = create_synthesis(&pool).await;
    let emb = test_embedding();

    SynthesisEmbeddingsRepository::upsert(
        &pool,
        synthesis_id,
        &emb,
        "text-embedding-3-small",
        "narrative_head",
    )
    .await
    .unwrap();

    let viewer = support::viewer_of(&pool, agent_id).await;
    let results = SynthesisEmbeddingsRepository::search(&pool, &emb, 10, 0.0, &viewer, true)
        .await
        .unwrap();

    assert!(!results.is_empty());
    assert_eq!(results[0].0, synthesis_id);
}

#[tokio::test]
async fn upsert_nonexistent_synthesis_fails() {
    let db = TestDb::fresh().await;
    let pool = db.admin.clone();
    let emb = test_embedding();
    let result = SynthesisEmbeddingsRepository::upsert(
        &pool,
        Uuid::now_v7(),
        &emb,
        "text-embedding-3-small",
        "narrative_head",
    )
    .await;
    assert!(result.is_err(), "should fail FK violation");
}

/// A row that reached `deleted`, `failed` or `rejected` keeps the vector it
/// had, and search never returns it; the others stay searchable, stale ones on
/// request. Kills: any one status dropped from the filter, and a filter that
/// also hides live rows.
#[tokio::test]
async fn search_skips_deleted_failed_and_rejected_rows() {
    let db = TestDb::fresh().await;
    let pool = db.admin.clone();
    let viewer = support::viewer_of(&pool, support::principal(&pool, "reader").await.agent).await;
    let mut live = Vec::new();
    for status in [
        "pending", "running", "complete", "deleted", "failed", "rejected",
    ] {
        let (id, _) = create_synthesis(&pool).await;
        SynthesisEmbeddingsRepository::upsert(
            &pool,
            id,
            &test_embedding(),
            "mock",
            "narrative_head",
        )
        .await
        .unwrap();
        let done = status == "complete";
        sqlx::query(
            "UPDATE syntheses SET status = $2, narrative = CASE WHEN $3 THEN 'text' END,
                    completed_at = CASE WHEN $3 THEN now() END WHERE id = $1",
        )
        .bind(id)
        .bind(status)
        .bind(done)
        .execute(&pool)
        .await
        .unwrap_or_else(|e| panic!("{status}: {e}"));
        if ["pending", "running", "complete"].contains(&status) {
            live.push(id);
        }
    }
    let hits =
        SynthesisEmbeddingsRepository::search(&pool, &test_embedding(), 50, 0.5, &viewer, true)
            .await
            .unwrap();
    let mut found: Vec<Uuid> = hits.iter().map(|h| h.0).collect();
    found.sort();
    live.sort();
    assert_eq!(found, live);
}

/// 4912537e. `recompute-embeddings`: a dry run counts and writes nothing; with
/// `apply` every complete synthesis (a stale one too) gets the vector of its
/// text past the title, under the given model name, and a failed synthesis'
/// vector is left alone; a session row security filters is refused. Kills:
/// embedding the title, keeping the old label, writing on a dry run, and
/// reporting success over the rows a filtered session happens to see.
#[tokio::test]
async fn recompute_replaces_the_vectors_of_complete_syntheses() {
    use epigraph_embeddings::{EmbeddingConfig, MockProvider};
    use episcience_db::synthesis::reembed::recompute;

    let db = TestDb::fresh().await;
    let pool = db.admin.clone();
    let mut ids = Vec::new();
    for (status, stale) in [("complete", false), ("complete", true), ("failed", false)] {
        let (id, _) = create_synthesis(&pool).await;
        SynthesisEmbeddingsRepository::upsert(
            &pool,
            id,
            &test_embedding(),
            "text-embedding-3-small",
            "narrative_head",
        )
        .await
        .unwrap();
        sqlx::query(
            "UPDATE syntheses SET status = $2,
                    narrative = CASE WHEN $2 = 'complete' THEN E'# The title\n\nThe finding.' END,
                    completed_at = CASE WHEN $2 = 'complete' THEN now() END,
                    stale_since = CASE WHEN $3 THEN now() END,
                    stale_reason = CASE WHEN $3 THEN 'belief_drift' END
              WHERE id = $1",
        )
        .bind(id)
        .bind(status)
        .bind(stale)
        .execute(&pool)
        .await
        .unwrap();
        ids.push(id);
    }
    let embedder = MockProvider::new(EmbeddingConfig::openai(1536));
    // (label, holds the vector of the finding) per synthesis.
    let want = embedder.generate("The finding.").await.unwrap();
    let stored = || async {
        let mut out = Vec::new();
        for id in &ids {
            let row: (String, bool) = sqlx::query_as(
                "SELECT embedding_model, (embedding <=> $2::real[]::vector) < 0.0001
                   FROM synthesis_embeddings WHERE synthesis_id = $1",
            )
            .bind(id)
            .bind(&want)
            .fetch_one(&pool)
            .await
            .unwrap();
            out.push(row);
        }
        out
    };
    let old = ("text-embedding-3-small".to_string(), false);
    let new = ("a-model".to_string(), true);
    let mut admin = episcience_db::ledger::connect_with(db.admin_options())
        .await
        .unwrap();

    let dry = recompute(&mut admin, &embedder, "a-model", false)
        .await
        .unwrap();
    assert_eq!((dry.found, dry.written), (2, 0));
    assert_eq!(
        dry.by_model,
        vec![("text-embedding-3-small".to_string(), 2)]
    );
    assert_eq!(stored().await, vec![old.clone(); 3]);

    let mut narrow = episcience_db::ledger::connect_with(db.login_options(support::APP_LOGIN))
        .await
        .unwrap();
    let e = recompute(&mut narrow, &embedder, "a-model", true)
        .await
        .expect_err("a filtered session")
        .to_string();
    assert!(e.contains("cannot see every synthesis"), "{e}");
    assert_eq!(stored().await, vec![old.clone(); 3]);

    let done = recompute(&mut admin, &embedder, "a-model", true)
        .await
        .unwrap();
    assert_eq!((done.found, done.written), (2, 2));
    assert_eq!(stored().await, vec![new.clone(), new, old]);
}

/// An embedder that refuses, quoting the text it was given.
struct Quoting;

#[async_trait::async_trait]
impl EmbeddingService for Quoting {
    async fn generate(&self, text: &str) -> Result<Vec<f32>, EmbeddingError> {
        Err(EmbeddingError::ApiError {
            message: format!("cannot embed {text:?}"),
            status_code: Some(400),
        })
    }
    async fn batch_generate(&self, _texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbeddingError> {
        unreachable!("one text at a time")
    }
    fn dimension(&self) -> usize {
        1536
    }
    fn token_usage(&self) -> TokenUsage {
        TokenUsage::default()
    }
    fn reset_token_usage(&self) {}
    async fn health_check(&self) -> Result<(), EmbeddingError> {
        Ok(())
    }
}

/// When the provider refuses, the operator reads which synthesis, the status and how
/// long the answer was. Kills: the provider's words, which can quote the synthesis,
/// printed.
#[tokio::test]
async fn a_refused_recompute_names_the_status_and_not_the_providers_words() {
    let db = TestDb::fresh().await;
    let (id, _) = create_synthesis(&db.admin).await;
    sqlx::query(
        "UPDATE syntheses SET status = 'complete', narrative = E'# T\n\nThe finding.', \
                completed_at = now() WHERE id = $1",
    )
    .bind(id)
    .execute(&db.admin)
    .await
    .unwrap();
    let mut admin = episcience_db::ledger::connect_with(db.admin_options())
        .await
        .unwrap();
    let e = episcience_db::synthesis::reembed::recompute(&mut admin, &Quoting, "a-model", true)
        .await
        .expect_err("the provider refuses")
        .to_string();
    assert!(e.contains(&id.to_string()), "{e}");
    assert!(
        e.contains("embedding: HTTP status 400 (a message of 27 bytes)"),
        "{e}"
    );
    assert!(!e.contains("finding"), "{e}");
}
