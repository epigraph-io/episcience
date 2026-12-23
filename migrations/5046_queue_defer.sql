SELECT public.episcience_assert_kernel_contract(1);
SET LOCAL lock_timeout = '5s';

-- 5046_queue_defer.sql -- a job that met an unavailable model keeps its attempt.
--
-- WHAT: one SECURITY DEFINER function, EXECUTE to episcience_queue only:
--   episcience_queue_defer(job, delay, err)   running -> queued, later, with the
--                                             attempt its claim counted returned
--
-- WHY: `episcience_queue_retry` spends an attempt, and a job has three. During a
-- usage limit or an outage no job can succeed, so every queued job would use its
-- three attempts within minutes and end `failed`. The worker calls this instead
-- when the model could serve no request at all. The worker's age cap (24 hours
-- from the job's creation) still ends a job that is only ever deferred.
--
-- EFFECT: no existing row or function changes. Undo, on operator request only:
-- docs/runbooks/5046-undo.sql.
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
