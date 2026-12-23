SELECT public.episcience_assert_kernel_contract(1);
SET LOCAL lock_timeout = '5s';

-- 5047_queue_leases.sql -- a claim is a lease, the queue takes turns, and a
-- job waits for its prerequisites.
--
-- WHAT: four columns on synthesis_jobs (claim_token, lease_expires_at and
-- last_claimed_at, nullable; failure_unannounced, false) with two indexes, and
-- the queue definers replaced (EXECUTE to episcience_queue only, as before):
--   episcience_queue_claim(worker, lease)            the next job, with a token
--   episcience_queue_renew(job, token, lease)        a longer lease
--   episcience_queue_finish(job, token, state, err)  running -> complete | failed
--   episcience_queue_retry(job, token, delay, err)   running -> queued, later
--   episcience_queue_defer(job, token, delay, err)   the same, attempt returned
--   episcience_queue_hold(job, token)                lock the job, if still claimed
--   episcience_queue_take_failure()                  one failure to announce
--
-- WHY:
--   * A job cut off mid-run stayed `running` for good. A running job past its
--     lease is now claimed again (or ended, once its attempts are used), and
--     the token keeps the earlier claim from finishing the later one
--     (SQLSTATE QC001).
--   * The claim takes principals in turn, least recently claimed first; a retry
--     or a defer keeps the turn it used.
--   * A job is held while a prerequisite of its synthesis has an open job. The
--     hold ends when the job is past the worker's 24-hour age cap, so that it
--     can still expire.
--   * A job that ends `failed` marks its synthesis failed when the synthesis is
--     still pending or running: the worker may hold no authority to write it.
--     The same call sets failure_unannounced, and episcience_queue_take_failure
--     hands each such synthesis out once, for its `synthesis.failed` event.
--   * The claim and the finish write a synthesis that another session may hold
--     locked. They wait one second for a lock, not without end: the claim then
--     leaves that job to a later claim, and the finish is called again.
--   * episcience_queue_hold lets a run that is about to record its own failure
--     check, inside that transaction, that the job is still its own.
--
-- EFFECT: no row changes. A job that is `running` with no lease (claimed before
-- this migration) counts its lease from started_at. The earlier signatures are
-- dropped, so a worker from before this migration claims nothing after it.
-- Undo, on operator request only: docs/runbooks/5047-undo.sql.

ALTER TABLE public.synthesis_jobs
    ADD COLUMN claim_token uuid,
    ADD COLUMN lease_expires_at timestamp with time zone,
    ADD COLUMN last_claimed_at timestamp with time zone,
    ADD COLUMN failure_unannounced boolean NOT NULL DEFAULT false;

CREATE INDEX synthesis_jobs_principal_claimed_idx
    ON public.synthesis_jobs (principal_id, last_claimed_at);
CREATE INDEX synthesis_jobs_failure_unannounced_idx
    ON public.synthesis_jobs (completed_at) WHERE failure_unannounced;

DROP FUNCTION public.episcience_queue_claim(text);
DROP FUNCTION public.episcience_queue_finish(uuid, text, text);
DROP FUNCTION public.episcience_queue_retry(uuid, interval, text);
DROP FUNCTION public.episcience_queue_defer(uuid, interval, text);

CREATE FUNCTION public.episcience_queue_claim(p_worker text, p_lease interval)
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

ALTER FUNCTION public.episcience_queue_claim(text, interval) OWNER TO epigraph_maintenance;
REVOKE ALL ON FUNCTION public.episcience_queue_claim(text, interval) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.episcience_queue_claim(text, interval) TO episcience_queue;

CREATE FUNCTION public.episcience_queue_renew(p_job uuid, p_token uuid, p_lease interval)
RETURNS void
LANGUAGE plpgsql VOLATILE SECURITY DEFINER
SET search_path = public, pg_temp AS $fn$
DECLARE
    v_n integer;
BEGIN
    IF p_job IS NULL OR p_token IS NULL OR p_lease IS NULL OR p_lease <= interval '0' THEN
        RAISE EXCEPTION 'episcience queue: renew takes a job, its claim token and a positive lease'
            USING ERRCODE = '22023';
    END IF;
    UPDATE synthesis_jobs j
       SET lease_expires_at = now() + p_lease,
           updated_at = now()
     WHERE j.id = p_job
       AND j.claim_token = p_token
       AND j.state = 'running';
    GET DIAGNOSTICS v_n = ROW_COUNT;
    IF v_n <> 1 THEN
        RAISE EXCEPTION 'episcience queue: job % is not running under this claim', p_job USING ERRCODE = 'QC001';
    END IF;
END $fn$;

ALTER FUNCTION public.episcience_queue_renew(uuid, uuid, interval) OWNER TO epigraph_maintenance;
REVOKE ALL ON FUNCTION public.episcience_queue_renew(uuid, uuid, interval) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.episcience_queue_renew(uuid, uuid, interval) TO episcience_queue;

-- failure_reason is shown to every reader of the synthesis, and p_error can
-- carry a database message: the synthesis gets a fixed text instead.
CREATE FUNCTION public.episcience_queue_finish(p_job uuid, p_token uuid, p_state text, p_error text)
RETURNS void
LANGUAGE plpgsql VOLATILE SECURITY DEFINER
SET search_path = public, pg_temp
SET lock_timeout = '1s' AS $fn$
DECLARE
    v_n integer;
    v_marked boolean := false;
BEGIN
    IF p_job IS NULL OR p_token IS NULL OR p_state IS NULL OR p_state NOT IN ('complete', 'failed') THEN
        RAISE EXCEPTION 'episcience queue: finish takes a job, its claim token and the state complete or failed'
            USING ERRCODE = '22023';
    END IF;
    UPDATE synthesis_jobs j
       SET state = p_state,
           completed_at = now(),
           claim_token = NULL,
           lease_expires_at = NULL,
           last_error = p_error,
           updated_at = now()
     WHERE j.id = p_job
       AND j.claim_token = p_token
       AND j.state = 'running';
    GET DIAGNOSTICS v_n = ROW_COUNT;
    IF v_n <> 1 THEN
        RAISE EXCEPTION 'episcience queue: job % is not running under this claim', p_job USING ERRCODE = 'QC001';
    END IF;
    IF p_state = 'failed' THEN
        -- The job ends even when its synthesis cannot be updated.
        BEGIN
            UPDATE syntheses s
               SET status = 'failed',
                   failure_reason = CASE WHEN p_error = 'expired'
                                         THEN 'expired: the job was more than 24 hours old'
                                         ELSE 'the job ended before the synthesis was finished' END
             WHERE s.id = p_job
               AND s.status IN ('pending', 'running', 'verifying');
            v_marked := FOUND;
        EXCEPTION
            WHEN lock_not_available OR deadlock_detected OR serialization_failure THEN
                RAISE; -- transient: the worker calls again
            WHEN OTHERS THEN
                RAISE WARNING 'episcience queue: synthesis % not marked failed: % (%)', p_job, SQLERRM, SQLSTATE;
        END;
        IF v_marked THEN
            UPDATE synthesis_jobs j SET failure_unannounced = true WHERE j.id = p_job;
        END IF;
    END IF;
END $fn$;

ALTER FUNCTION public.episcience_queue_finish(uuid, uuid, text, text) OWNER TO epigraph_maintenance;
REVOKE ALL ON FUNCTION public.episcience_queue_finish(uuid, uuid, text, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.episcience_queue_finish(uuid, uuid, text, text) TO episcience_queue;

CREATE FUNCTION public.episcience_queue_retry(p_job uuid, p_token uuid, p_delay interval, p_error text)
RETURNS void
LANGUAGE plpgsql VOLATILE SECURITY DEFINER
SET search_path = public, pg_temp AS $fn$
DECLARE
    v_n integer;
BEGIN
    IF p_job IS NULL OR p_token IS NULL OR p_delay IS NULL OR p_delay < interval '0' THEN
        RAISE EXCEPTION 'episcience queue: retry takes a job, its claim token and a non-negative delay'
            USING ERRCODE = '22023';
    END IF;
    UPDATE synthesis_jobs j
       SET state = 'queued',
           scheduled_at = now() + p_delay,
           started_at = NULL,
           claim_token = NULL,
           lease_expires_at = NULL,
           last_error = p_error,
           updated_at = now()
     WHERE j.id = p_job
       AND j.claim_token = p_token
       AND j.state = 'running'
       AND j.attempts < j.max_attempts;
    GET DIAGNOSTICS v_n = ROW_COUNT;
    IF v_n <> 1 THEN
        IF EXISTS (SELECT 1 FROM synthesis_jobs j
                    WHERE j.id = p_job AND j.claim_token = p_token AND j.state = 'running') THEN
            RAISE EXCEPTION 'episcience queue: job % has used all its attempts', p_job
                USING ERRCODE = '55000',
                      HINT = 'finish it as failed';
        END IF;
        RAISE EXCEPTION 'episcience queue: job % is not running under this claim', p_job USING ERRCODE = 'QC001';
    END IF;
END $fn$;

ALTER FUNCTION public.episcience_queue_retry(uuid, uuid, interval, text) OWNER TO epigraph_maintenance;
REVOKE ALL ON FUNCTION public.episcience_queue_retry(uuid, uuid, interval, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.episcience_queue_retry(uuid, uuid, interval, text) TO episcience_queue;

CREATE FUNCTION public.episcience_queue_defer(p_job uuid, p_token uuid, p_delay interval, p_error text)
RETURNS void
LANGUAGE plpgsql VOLATILE SECURITY DEFINER
SET search_path = public, pg_temp AS $fn$
DECLARE
    v_n integer;
BEGIN
    IF p_job IS NULL OR p_token IS NULL OR p_delay IS NULL OR p_delay < interval '0' THEN
        RAISE EXCEPTION 'episcience queue: defer takes a job, its claim token and a non-negative delay'
            USING ERRCODE = '22023';
    END IF;
    UPDATE synthesis_jobs j
       SET state = 'queued',
           scheduled_at = now() + p_delay,
           started_at = NULL,
           attempts = greatest(j.attempts - 1, 0),
           claim_token = NULL,
           lease_expires_at = NULL,
           last_error = p_error,
           updated_at = now()
     WHERE j.id = p_job
       AND j.claim_token = p_token
       AND j.state = 'running';
    GET DIAGNOSTICS v_n = ROW_COUNT;
    IF v_n <> 1 THEN
        RAISE EXCEPTION 'episcience queue: job % is not running under this claim', p_job USING ERRCODE = 'QC001';
    END IF;
END $fn$;

ALTER FUNCTION public.episcience_queue_defer(uuid, uuid, interval, text) OWNER TO epigraph_maintenance;
REVOKE ALL ON FUNCTION public.episcience_queue_defer(uuid, uuid, interval, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.episcience_queue_defer(uuid, uuid, interval, text) TO episcience_queue;

-- For a run that records its own failure: the job row stays locked until the
-- caller's transaction ends, so no other claim can start in between.
CREATE FUNCTION public.episcience_queue_hold(p_job uuid, p_token uuid)
RETURNS void
LANGUAGE plpgsql VOLATILE SECURITY DEFINER
SET search_path = public, pg_temp AS $fn$
BEGIN
    IF p_job IS NULL OR p_token IS NULL THEN
        RAISE EXCEPTION 'episcience queue: hold takes a job and its claim token' USING ERRCODE = '22023';
    END IF;
    PERFORM 1
       FROM synthesis_jobs j
      WHERE j.id = p_job
        AND j.claim_token = p_token
        AND j.state = 'running'
        FOR UPDATE;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'episcience queue: job % is not running under this claim', p_job USING ERRCODE = 'QC001';
    END IF;
END $fn$;

ALTER FUNCTION public.episcience_queue_hold(uuid, uuid) OWNER TO epigraph_maintenance;
REVOKE ALL ON FUNCTION public.episcience_queue_hold(uuid, uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.episcience_queue_hold(uuid, uuid) TO episcience_queue;

-- The mark is cleared in the caller's transaction, the one that publishes the
-- event, so a transaction that does not commit leaves it. An event the database
-- refuses is logged by the worker and not repeated: the mark is cleared anyway.
CREATE FUNCTION public.episcience_queue_take_failure()
RETURNS TABLE (synthesis_id uuid, principal_id uuid, workflow_run_id text, failure_reason text)
LANGUAGE plpgsql VOLATILE SECURITY DEFINER
SET search_path = public, pg_temp AS $fn$
#variable_conflict use_column
BEGIN
    RETURN QUERY
    WITH next_failure AS (
        SELECT j.id, s.failure_reason
          FROM synthesis_jobs j
          JOIN syntheses s ON s.id = j.id
         WHERE j.failure_unannounced
           AND s.status = 'failed'
         ORDER BY j.completed_at, j.id
         LIMIT 1
         FOR UPDATE OF j SKIP LOCKED
    )
    UPDATE synthesis_jobs j
       SET failure_unannounced = false
      FROM next_failure n
     WHERE j.id = n.id
    RETURNING j.id, j.principal_id, j.payload ->> 'workflow_run_id', n.failure_reason;
END $fn$;

ALTER FUNCTION public.episcience_queue_take_failure() OWNER TO epigraph_maintenance;
REVOKE ALL ON FUNCTION public.episcience_queue_take_failure() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.episcience_queue_take_failure() TO episcience_queue;
