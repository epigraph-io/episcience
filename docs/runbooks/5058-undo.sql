-- docs/runbooks/5058-undo.sql -- compensating SQL for migration 5058: drops the
-- widening guard on protocols, and puts back the widening function of 5035 and
-- the claim of 5047.
--
-- NOT a migration (the ledger is forward-only), and run ONLY on the
-- operator's request. Run by the operator, as the migration owner, in ONE
-- transaction:
--
--   psql -X -v ON_ERROR_STOP=1 --single-transaction -f docs/runbooks/5058-undo.sql
--
-- It touches no stored row, so it asks nothing of the data. It gives up both
-- parts of 5058 until 5058 is applied again.
--
-- PRECONDITION: none for the running services. Afterwards only a pre-5058
-- `episcience-migrate verify` passes.
--
-- It deletes the 5058 ledger row, so a later `episcience-migrate run`
-- re-applies 5058. It is the step before docs/runbooks/5057-undo.sql, which
-- refuses while 5058 is recorded.

SET LOCAL lock_timeout = '5s';

DO $guard$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM episcience_meta._sqlx_migrations WHERE version = 5058) THEN
        RAISE EXCEPTION '5058 is not recorded; nothing to undo';
    END IF;
    IF EXISTS (SELECT 1 FROM episcience_meta._sqlx_migrations WHERE version > 5058) THEN
        RAISE EXCEPTION 'a later EpiScience migration is recorded; undo it first';
    END IF;
END $guard$;

DROP TRIGGER tenancy_40_widening_guard ON public.protocols;

-- The body of 5035.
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
    ELSE
        IF NOT public.episcience_sample_is_publishable(NEW.id, NEW.parent_sample_id) THEN
            RAISE EXCEPTION 'sample % cannot be public: an attached claim or its parent is not public', NEW.id
                USING ERRCODE = '42501';
        END IF;
    END IF;
    RETURN NEW;
END $fn$;

-- The body of 5047.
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

    -- A job whose last attempt was cut off ends here. Its synthesis may have
    -- reached its own end first; then only the job's end was lost. One row at a
    -- time: a synthesis that cannot be updated must not stop the queue.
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
                   failure_reason = 'the job was cut off on its last attempt'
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
               last_error = 'the lease of the last attempt ran out',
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

DELETE FROM episcience_meta._sqlx_migrations WHERE version = 5058;
