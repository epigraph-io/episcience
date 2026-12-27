SELECT public.episcience_assert_kernel_contract(4);
SET LOCAL lock_timeout = '5s';

-- The lock timeout: the new trigger on `protocols` takes a lock that waits for
-- running writers. On a busy database the migration gives up after 5 s with
-- nothing applied (re-run it) instead of queueing every write behind it.

-- 5058_protocol_widening_guard.sql -- the widening guard on protocols, and the
-- reason of a job that left no result.
--
-- WHAT:
--   1. a `group` protocol becomes `public` under the rule samples and syntheses
--      have (5035): only with the transaction's interlock, and only when what it
--      depends on is public. For a protocol that is the protocol it supersedes;
--      its workflow is checked by tenancy_20_workflow_guard_update (5056);
--   2. the claim ends a job whose last attempt recorded no result with reasons
--      that say that, and no cause: it knows only that the claim ran out.
--
-- WHY: one rule for every table a person publishes. And a failure reason is read
-- by people and must be true: the claim also ends a job whose worker was alive
-- and could not store how the attempt ended.
--
-- EFFECT: no row changes, stored reasons included. No service makes a protocol
-- public after it is written, and the maintenance sweep only narrows; both run as
-- before. Undo, on operator request only: docs/runbooks/5058-undo.sql.

-- ─── 1. The widening guard ──────────────────────────────────────────────────

-- As 5035, with the branch for protocols. A predecessor that the session cannot
-- read, or that went with its workflow, is refused like a `group` one.
CREATE OR REPLACE FUNCTION public.episcience_block_widening()
RETURNS trigger
LANGUAGE plpgsql SECURITY INVOKER
SET search_path = public, pg_temp AS $fn$
BEGIN
    IF coalesce(current_setting('episcience.allow_widen', true), '') <> 'yes' THEN
        RAISE EXCEPTION 'widening a % row to public needs the widening interlock', TG_TABLE_NAME
            USING ERRCODE = '42501',
                  HINT = 'set episcience.allow_widen = yes for the transaction';
    END IF;
    IF TG_TABLE_NAME = 'syntheses' THEN
        IF NOT public.episcience_synthesis_is_publishable(NEW.id, NEW.parent_synthesis_id, NEW.prereq_synthesis_ids) THEN
            RAISE EXCEPTION 'synthesis % cannot be public: a member claim, its parent or a prerequisite is not public', NEW.id
                USING ERRCODE = '42501';
        END IF;
    ELSIF TG_TABLE_NAME = 'protocols' THEN
        IF NEW.supersedes IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM protocols p
                            WHERE p.id = NEW.supersedes AND p.visibility = 'public') THEN
            RAISE EXCEPTION 'protocol % cannot be public: the protocol it supersedes is not public', NEW.id
                USING ERRCODE = '42501';
        END IF;
    ELSE
        IF NOT public.episcience_sample_is_publishable(NEW.id, NEW.parent_sample_id) THEN
            RAISE EXCEPTION 'sample % cannot be public: an attached claim or its parent is not public', NEW.id
                USING ERRCODE = '42501';
        END IF;
    END IF;
    RETURN NEW;
END $fn$;

CREATE TRIGGER tenancy_40_widening_guard BEFORE UPDATE OF visibility ON public.protocols
    FOR EACH ROW WHEN (OLD.visibility = 'group' AND NEW.visibility = 'public')
    EXECUTE FUNCTION public.episcience_block_widening();

-- ─── 2. The reasons ─────────────────────────────────────────────────────────

-- As 5047, but for the two texts and the comment above them. The owner and the
-- grants stay.
CREATE OR REPLACE FUNCTION public.episcience_queue_claim(p_worker text, p_lease interval)
RETURNS TABLE (job_id uuid, synthesis_id uuid, principal_id uuid, job_type text, payload jsonb,
               attempts integer, created_at timestamp with time zone, claim_token uuid)
LANGUAGE plpgsql VOLATILE SECURITY DEFINER
SET search_path = public, pg_temp
SET lock_timeout = '1s' AS $fn$
#variable_conflict use_column
DECLARE
    v_job uuid;
    v_marked boolean;
BEGIN
    IF p_worker IS NULL OR btrim(p_worker) = '' THEN
        RAISE EXCEPTION 'episcience queue: a worker name is required' USING ERRCODE = '22004';
    END IF;
    IF p_lease IS NULL OR p_lease <= interval '0' THEN
        RAISE EXCEPTION 'episcience queue: a positive lease is required' USING ERRCODE = '22023';
    END IF;

    -- A job whose last attempt left no result ends here. Why is not known: the
    -- worker stopped, or could not record how the attempt ended. Its synthesis may
    -- have reached its own end first; then only the job's end was lost. One row at
    -- a time: a synthesis that cannot be updated must not stop the queue.
    FOR v_job IN
        SELECT j.id
          FROM synthesis_jobs j
         WHERE j.state = 'running'
           AND j.attempts >= j.max_attempts
           AND coalesce(j.lease_expires_at, coalesce(j.started_at, j.updated_at) + p_lease) <= now()
           FOR UPDATE OF j SKIP LOCKED
    LOOP
        v_marked := false;
        BEGIN
            UPDATE syntheses s
               SET status = 'failed',
                   failure_reason = 'the job''s last attempt did not record a result in time'
             WHERE s.id = v_job
               AND s.status IN ('pending', 'running', 'verifying');
            v_marked := FOUND;
        EXCEPTION
            WHEN lock_not_available OR deadlock_detected OR serialization_failure THEN
                CONTINUE; -- a later claim ends it
            WHEN OTHERS THEN
                RAISE WARNING 'episcience queue: synthesis % not marked failed: % (%)', v_job, SQLERRM, SQLSTATE;
        END;
        UPDATE synthesis_jobs j
           SET state = CASE WHEN EXISTS (SELECT 1 FROM syntheses s
                                          WHERE s.id = j.id AND s.status IN ('complete', 'rejected', 'deleted'))
                            THEN 'complete' ELSE 'failed' END,
               completed_at = now(),
               claim_token = NULL,
               lease_expires_at = NULL,
               last_error = 'the claim of the last attempt ran out with no result recorded',
               failure_unannounced = v_marked,
               updated_at = now()
         WHERE j.id = v_job;
    END LOOP;

    RETURN QUERY
    WITH next_job AS (
        SELECT j.id
          FROM synthesis_jobs j
         WHERE ((j.state IN ('queued', 'retry') AND j.scheduled_at <= now())
                OR (j.state = 'running'
                    AND j.attempts < j.max_attempts
                    AND coalesce(j.lease_expires_at, coalesce(j.started_at, j.updated_at) + p_lease) <= now()))
           -- The prerequisite's JOB decides, not its status: a synthesis is
           -- `failed` between two tries of its job. Five minutes past the age
           -- cap, so that the worker's clock agrees the job has expired.
           AND (j.created_at < now() - interval '24 hours 5 minutes'
                OR NOT EXISTS (SELECT 1
                                 FROM syntheses s
                                 JOIN synthesis_jobs p ON p.id = ANY (s.prereq_synthesis_ids)
                                WHERE s.id = j.id
                                  AND p.id <> j.id
                                  AND p.state IN ('queued', 'retry', 'running')))
         ORDER BY (SELECT max(x.last_claimed_at)
                     FROM synthesis_jobs x
                    WHERE x.principal_id = j.principal_id) NULLS FIRST,
                  j.scheduled_at, j.id
         LIMIT 1
         FOR UPDATE OF j SKIP LOCKED
    )
    UPDATE synthesis_jobs j
       SET state = 'running',
           started_at = now(),
           attempts = j.attempts + 1,
           claim_token = gen_random_uuid(),
           lease_expires_at = now() + p_lease,
           last_claimed_at = clock_timestamp(),
           updated_at = now()
      FROM next_job n
     WHERE j.id = n.id
    RETURNING j.id, j.id, j.principal_id, j.job_type, j.payload, j.attempts, j.created_at, j.claim_token;
    IF FOUND THEN
        RAISE LOG 'episcience queue: worker % claimed a job', p_worker;
    END IF;
END $fn$;
