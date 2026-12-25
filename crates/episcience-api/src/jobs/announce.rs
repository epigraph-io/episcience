//! `synthesis.failed` for a synthesis the queue ended.
//!
//! A run that fails publishes the event itself
//! (`SynthesisJobHandler::fail`). A job can also end with no run to do it: cut
//! off on its last attempt, expired, or refused. The queue definers (5047) mark
//! the syntheses they fail that way, and each mark is taken here once.

use epigraph_db::{ScopedPool, Viewer};
use episcience_db::synthesis::publish;
use uuid::Uuid;

use crate::jobs::session::is_retryable_db;

/// The most failures one pass announces; the rest wait for the next pass.
const ANNOUNCE_LIMIT: usize = 50;

/// What the take definer returns: the synthesis, the job's principal, the
/// workflow run and the reason on the row.
type Taken = (Uuid, Option<Uuid>, Option<String>, Option<String>);

/// Publish the event of each failure the queue recorded, oldest first.
///
/// # Errors
/// A database failure, as text; the pass ends there and the marks not
/// announced are still set.
pub async fn announce_failures(scoped: &ScopedPool) -> Result<(), String> {
    for _ in 0..ANNOUNCE_LIMIT {
        if !announce_one(scoped).await? {
            break;
        }
    }
    Ok(())
}

/// Take one mark and publish its event, in one transaction: a failure to commit
/// leaves the mark for a later call. `false` when there was no mark.
///
/// An event that could not be written for a reason that may pass
/// ([`is_retryable_db`]: e.g. a lock on `events` that outlasts the lock timeout,
/// or a schema being changed) rolls the transaction back, so the mark stays, and
/// is returned as an error. An event the database refuses is logged and its mark
/// cleared: the same mark would be taken first every time.
///
/// The transaction reads as a viewer of public rows only. The job's principal
/// may have lost its authority (that can be why the job ended), and only a
/// public synthesis is announced, by the rule of
/// [`publish::try_publish_synthesis_event_conn`]; the mark of any other is just
/// cleared.
async fn announce_one(scoped: &ScopedPool) -> Result<bool, String> {
    let mut tx = scoped
        .begin_as(&Viewer::public_only())
        .await
        .map_err(|e| e.to_string())?;
    let taken: Option<Taken> = sqlx::query_as(
        "SELECT synthesis_id, principal_id, workflow_run_id, failure_reason \
           FROM public.episcience_queue_take_failure()",
    )
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let Some((synthesis_id, principal, workflow_run_id, failure_reason)) = taken else {
        return Ok(false);
    };
    let published = publish::try_publish_synthesis_event_conn(
        &mut tx,
        synthesis_id,
        "synthesis.failed",
        principal,
        &serde_json::json!({
            "synthesis_id": synthesis_id,
            "workflow_run_id": workflow_run_id,
            "failure_reason": failure_reason,
        }),
    )
    .await;
    if let Err(e) = published {
        if is_retryable_db(&e) {
            // An error here ends the transaction all the same.
            let _ = tx.rollback().await;
            return Err(e.to_string());
        }
        tracing::warn!(%synthesis_id, error = %e, "synthesis.failed was refused and is not repeated");
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(true)
}
