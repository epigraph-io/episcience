//! `synthesis.failed` for a synthesis the queue ended.
//!
//! A run that fails publishes the event itself
//! (`SynthesisJobHandler::fail`). A job can also end with no run to do it: cut
//! off on its last attempt, expired, or refused. The queue definers (5047) mark
//! the syntheses they fail that way, and each mark is taken here once.

use epigraph_db::{ScopedPool, ScopedTx, Viewer};
use episcience_db::synthesis::publish;
use uuid::Uuid;

use crate::jobs::session::{is_retryable_db, is_transient_db};

/// The most marks one pass takes for good, and the most it keeps for later.
const ANNOUNCE_LIMIT: usize = 50;

/// What the take definer returns: the synthesis, the job's principal, the
/// workflow run and the reason on the row.
type Taken = (Uuid, Option<Uuid>, Option<String>, Option<String>);

/// What became of the first mark offered.
enum Announced {
    /// There was none.
    Nothing,
    /// The mark is cleared: the event is written, withheld or refused.
    Cleared,
    /// The event met a schema being changed and the mark is still set.
    Kept(epigraph_db::DbError),
}

/// Publish the event of each failure the queue recorded, oldest first.
///
/// A mark whose event met a schema being changed stays set for a later pass and
/// does not hold back those behind it: a second transaction takes the mark and
/// is rolled back when the pass ends, and until then the take definer
/// (`SKIP LOCKED`) offers the next one. A pass keeps [`ANNOUNCE_LIMIT`] marks
/// at most; with that many kept, one more is cleared like a refused event, so
/// a schema that stays wrong cannot stop the queue of marks.
///
/// # Errors
/// A database failure, as text; the marks not announced are still set.
pub async fn announce_failures(scoped: &ScopedPool) -> Result<(), String> {
    let mut held: Option<ScopedTx<'_>> = None;
    let (mut cleared, mut kept) = (0, 0);
    while cleared < ANNOUNCE_LIMIT {
        match announce_one(scoped, kept < ANNOUNCE_LIMIT).await? {
            Announced::Nothing => break,
            Announced::Cleared => cleared += 1,
            Announced::Kept(e) => {
                if kept == 0 {
                    tracing::warn!(error = %e, "synthesis.failed was not written; trying again later");
                }
                kept += 1;
                let tx = match &mut held {
                    Some(tx) => tx,
                    None => held.insert(begin(scoped).await?),
                };
                take(tx).await?;
            }
        }
    }
    if let Some(tx) = held {
        tx.rollback().await.map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The transaction reads as a viewer of public rows only. The job's principal
/// may have lost its authority (that can be why the job ended), and only a
/// public synthesis is announced, by the rule of
/// [`publish::try_publish_synthesis_event_conn`]; the mark of any other is just
/// cleared.
async fn begin(scoped: &ScopedPool) -> Result<ScopedTx<'_>, String> {
    scoped
        .begin_as(&Viewer::public_only())
        .await
        .map_err(|e| e.to_string())
}

/// Take the oldest mark no other transaction holds.
async fn take(conn: &mut sqlx::PgConnection) -> Result<Option<Taken>, String> {
    sqlx::query_as(
        "SELECT synthesis_id, principal_id, workflow_run_id, failure_reason \
           FROM public.episcience_queue_take_failure()",
    )
    .fetch_optional(conn)
    .await
    .map_err(|e| e.to_string())
}

/// Take one mark and publish its event, in one transaction: a failure to commit
/// leaves the mark for a later call.
///
/// An event that could not be written for a passing reason ([`is_transient_db`],
/// e.g. a lock on `events` that outlasts the lock timeout) rolls the
/// transaction back, so the mark stays, and is returned as an error. One that
/// met a schema being changed ([`is_retryable_db`]) is rolled back too, if
/// `may_keep`. An event the database refuses is logged and its mark cleared:
/// the same mark would be taken first every time.
async fn announce_one(scoped: &ScopedPool, may_keep: bool) -> Result<Announced, String> {
    let mut tx = begin(scoped).await?;
    let Some((synthesis_id, principal, workflow_run_id, failure_reason)) = take(&mut tx).await?
    else {
        return Ok(Announced::Nothing);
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
        let transient = is_transient_db(&e);
        if transient || (may_keep && is_retryable_db(&e)) {
            // An error here ends the transaction all the same.
            let _ = tx.rollback().await;
            return if transient {
                Err(e.to_string())
            } else {
                Ok(Announced::Kept(e))
            };
        }
        tracing::warn!(%synthesis_id, error = %e, "synthesis.failed was refused and is not repeated");
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(Announced::Cleared)
}
