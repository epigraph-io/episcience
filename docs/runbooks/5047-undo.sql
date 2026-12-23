-- docs/runbooks/5047-undo.sql -- compensating SQL for migration 5047: puts the
-- queue definers of 5037 and 5046 back (verbatim), sends the jobs left
-- `running` back to the queue, and drops 5047's columns of `synthesis_jobs`.
--
-- NOT a migration (the ledger is forward-only), and run ONLY on the
-- operator's request. Run by the operator, as the migration owner, in ONE
-- transaction:
--
--   psql -X -v ON_ERROR_STOP=1 --single-transaction -f docs/runbooks/5047-undo.sql
--
-- PRECONDITION: stop the worker first, and start the pre-5047 worker after:
-- neither worker can use the other's queue definers. With no worker, a job that
-- is still `running` was cut off: it becomes `retry`, due at once, since the
-- 5037 claim never takes a `running` job. The attempt it used stays used; one
-- that used its last gets one more run. A failure not announced yet is not
-- announced any more.
--
-- It refuses a session that row security keeps from seeing every job.
--
-- It deletes the 5047 ledger row, so a later `episcience-migrate run`
-- re-applies 5047. It is the step before docs/runbooks/5046-undo.sql, which
-- refuses while 5047 is recorded.

SET LOCAL lock_timeout = '5s';

DO $guard$
BEGIN
    IF NOT (public.epigraph_bypass()
            OR EXISTS (SELECT 1 FROM pg_catalog.pg_roles r
                        WHERE r.rolname = current_user AND (r.rolsuper OR r.rolbypassrls))) THEN
        RAISE EXCEPTION 'this session cannot see every synthesis_jobs row (row security); run as the migration owner in a kernel maintenance, superuser or BYPASSRLS session';
    END IF;
    IF NOT EXISTS (SELECT 1 FROM episcience_meta._sqlx_migrations WHERE version = 5047) THEN
        RAISE EXCEPTION '5047 is not recorded; nothing to undo';
    END IF;
    IF EXISTS (SELECT 1 FROM episcience_meta._sqlx_migrations WHERE version > 5047) THEN
        RAISE EXCEPTION 'a later EpiScience migration is recorded; undo it first';
    END IF;
END $guard$;

DROP FUNCTION public.episcience_queue_claim(text, interval);
DROP FUNCTION public.episcience_queue_renew(uuid, uuid, interval);
DROP FUNCTION public.episcience_queue_finish(uuid, uuid, text, text);
DROP FUNCTION public.episcience_queue_retry(uuid, uuid, interval, text);
DROP FUNCTION public.episcience_queue_defer(uuid, uuid, interval, text);
DROP FUNCTION public.episcience_queue_hold(uuid, uuid);
DROP FUNCTION public.episcience_queue_take_failure();

UPDATE public.synthesis_jobs
   SET state = 'retry',
       started_at = NULL,
       scheduled_at = now(),
       updated_at = now()
 WHERE state = 'running';

DROP INDEX public.synthesis_jobs_principal_claimed_idx;
DROP INDEX public.synthesis_jobs_failure_unannounced_idx;
ALTER TABLE public.synthesis_jobs
    DROP COLUMN claim_token,
    DROP COLUMN lease_expires_at,
    DROP COLUMN last_claimed_at,
    DROP COLUMN failure_unannounced;

CREATE FUNCTION public.episcience_queue_claim(p_worker text)
RETURNS TABLE (job_id uuid, synthesis_id uuid, principal_id uuid, job_type text, payload jsonb,
               attempts integer, created_at timestamp with time zone)
LANGUAGE plpgsql VOLATILE SECURITY DEFINER
SET search_path = public, pg_temp AS $fn$
#variable_conflict use_column
BEGIN
    IF p_worker IS NULL OR btrim(p_worker) = '' THEN
        RAISE EXCEPTION 'episcience queue: a worker name is required' USING ERRCODE = '22004';
    END IF;
    RETURN QUERY
    WITH next_job AS (
        SELECT j.id
          FROM synthesis_jobs j
         WHERE j.state IN ('queued', 'retry')
           AND j.scheduled_at <= now()
         ORDER BY j.scheduled_at, j.id
         LIMIT 1
         FOR UPDATE SKIP LOCKED
    )
    UPDATE synthesis_jobs j
       SET state = 'running',
           started_at = now(),
           attempts = j.attempts + 1,
           updated_at = now()
      FROM next_job n
     WHERE j.id = n.id
    RETURNING j.id, j.id, j.principal_id, j.job_type, j.payload, j.attempts, j.created_at;
    IF FOUND THEN
        RAISE LOG 'episcience queue: worker % claimed a job', p_worker;
    END IF;
END $fn$;

ALTER FUNCTION public.episcience_queue_claim(text) OWNER TO epigraph_maintenance;
REVOKE ALL ON FUNCTION public.episcience_queue_claim(text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.episcience_queue_claim(text) TO episcience_queue;

CREATE FUNCTION public.episcience_queue_finish(p_job uuid, p_state text, p_error text)
RETURNS void
LANGUAGE plpgsql VOLATILE SECURITY DEFINER
SET search_path = public, pg_temp AS $fn$
DECLARE
    v_n integer;
BEGIN
    IF p_job IS NULL OR p_state IS NULL OR p_state NOT IN ('complete', 'failed') THEN
        RAISE EXCEPTION 'episcience queue: finish takes a job and the state complete or failed'
            USING ERRCODE = '22023';
    END IF;
    UPDATE synthesis_jobs j
       SET state = p_state,
           completed_at = now(),
           last_error = p_error,
           updated_at = now()
     WHERE j.id = p_job
       AND j.state = 'running';
    GET DIAGNOSTICS v_n = ROW_COUNT;
    IF v_n <> 1 THEN
        RAISE EXCEPTION 'episcience queue: job % is not running', p_job USING ERRCODE = '55000';
    END IF;
END $fn$;

ALTER FUNCTION public.episcience_queue_finish(uuid, text, text) OWNER TO epigraph_maintenance;
REVOKE ALL ON FUNCTION public.episcience_queue_finish(uuid, text, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.episcience_queue_finish(uuid, text, text) TO episcience_queue;

CREATE FUNCTION public.episcience_queue_retry(p_job uuid, p_delay interval, p_error text)
RETURNS void
LANGUAGE plpgsql VOLATILE SECURITY DEFINER
SET search_path = public, pg_temp AS $fn$
DECLARE
    v_n integer;
BEGIN
    IF p_job IS NULL OR p_delay IS NULL OR p_delay < interval '0' THEN
        RAISE EXCEPTION 'episcience queue: retry takes a job and a non-negative delay'
            USING ERRCODE = '22023';
    END IF;
    UPDATE synthesis_jobs j
       SET state = 'queued',
           scheduled_at = now() + p_delay,
           started_at = NULL,
           last_error = p_error,
           updated_at = now()
     WHERE j.id = p_job
       AND j.state = 'running'
       AND j.attempts < j.max_attempts;
    GET DIAGNOSTICS v_n = ROW_COUNT;
    IF v_n <> 1 THEN
        IF EXISTS (SELECT 1 FROM synthesis_jobs j WHERE j.id = p_job AND j.state = 'running') THEN
            RAISE EXCEPTION 'episcience queue: job % has used all its attempts', p_job
                USING ERRCODE = '55000',
                      HINT = 'finish it as failed';
        END IF;
        RAISE EXCEPTION 'episcience queue: job % is not running', p_job USING ERRCODE = '55000';
    END IF;
END $fn$;

ALTER FUNCTION public.episcience_queue_retry(uuid, interval, text) OWNER TO epigraph_maintenance;
REVOKE ALL ON FUNCTION public.episcience_queue_retry(uuid, interval, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.episcience_queue_retry(uuid, interval, text) TO episcience_queue;

CREATE FUNCTION public.episcience_queue_defer(p_job uuid, p_delay interval, p_error text)
RETURNS void
LANGUAGE plpgsql VOLATILE SECURITY DEFINER
SET search_path = public, pg_temp AS $fn$
DECLARE
    v_n integer;
BEGIN
    IF p_job IS NULL OR p_delay IS NULL OR p_delay < interval '0' THEN
        RAISE EXCEPTION 'episcience queue: defer takes a job and a non-negative delay'
            USING ERRCODE = '22023';
    END IF;
    UPDATE synthesis_jobs j
       SET state = 'queued',
           scheduled_at = now() + p_delay,
           started_at = NULL,
           attempts = greatest(j.attempts - 1, 0),
           last_error = p_error,
           updated_at = now()
     WHERE j.id = p_job
       AND j.state = 'running';
    GET DIAGNOSTICS v_n = ROW_COUNT;
    IF v_n <> 1 THEN
        RAISE EXCEPTION 'episcience queue: job % is not running', p_job USING ERRCODE = '55000';
    END IF;
END $fn$;

ALTER FUNCTION public.episcience_queue_defer(uuid, interval, text) OWNER TO epigraph_maintenance;
REVOKE ALL ON FUNCTION public.episcience_queue_defer(uuid, interval, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.episcience_queue_defer(uuid, interval, text) TO episcience_queue;

DELETE FROM episcience_meta._sqlx_migrations WHERE version = 5047;
