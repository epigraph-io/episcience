-- docs/runbooks/5046-undo.sql -- compensating SQL for migration 5046: drops
-- the queue definer `episcience_queue_defer`.
--
-- NOT a migration (the ledger is forward-only), and run ONLY on the
-- operator's request. Run by the operator, as the migration owner, in ONE
-- transaction:
--
--   psql -X -v ON_ERROR_STOP=1 --single-transaction -f docs/runbooks/5046-undo.sql
--
-- PRECONDITION: install the pre-5046 worker and restart it first. A 5046+
-- worker without the function keeps running, but a job that meets a usage limit
-- then uses its attempts again.
--
-- No row changes. It deletes the 5046 ledger row, so a later
-- `episcience-migrate run` re-applies 5046. It is the step before
-- docs/runbooks/5045-undo.sql, which refuses while 5046 is recorded.

SET LOCAL lock_timeout = '5s';

DO $guard$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM episcience_meta._sqlx_migrations WHERE version = 5046) THEN
        RAISE EXCEPTION '5046 is not recorded; nothing to undo';
    END IF;
    IF EXISTS (SELECT 1 FROM episcience_meta._sqlx_migrations WHERE version > 5046) THEN
        RAISE EXCEPTION 'a later EpiScience migration is recorded; undo it first';
    END IF;
END $guard$;

DROP FUNCTION public.episcience_queue_defer(uuid, interval, text);

DELETE FROM episcience_meta._sqlx_migrations WHERE version = 5046;
