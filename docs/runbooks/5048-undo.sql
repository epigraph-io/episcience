-- docs/runbooks/5048-undo.sql -- compensating SQL for migration 5048:
-- `syntheses_check` and `syntheses_check1` back to their 5032 form.
--
-- NOT a migration (the ledger is forward-only), and run ONLY on the
-- operator's request. Run by the operator, as the migration owner, in ONE
-- transaction:
--
--   psql -X -v ON_ERROR_STOP=1 --single-transaction -f docs/runbooks/5048-undo.sql
--
-- REFUSES while a deleted synthesis still carries its narrative or completion
-- time: the 5032 checks reject such a row. Decide what happens to those rows
-- first; this script never changes them. It also refuses a session that
-- cannot see every `syntheses` row (FORCE ROW LEVEL SECURITY), which would
-- count none.
--
-- Afterwards deleting a completed synthesis fails again, whichever binary
-- runs. It deletes the 5048 ledger row, so a later `episcience-migrate run`
-- re-applies 5048. It is the step before docs/runbooks/5047-undo.sql, which
-- refuses while 5048 is recorded.

SET LOCAL lock_timeout = '5s';

DO $guard$
BEGIN
    IF NOT (public.epigraph_bypass()
            OR EXISTS (SELECT 1 FROM pg_catalog.pg_roles r
                        WHERE r.rolname = current_user AND (r.rolsuper OR r.rolbypassrls))) THEN
        RAISE EXCEPTION 'this session cannot see every syntheses row (row security); run as the migration owner in a kernel maintenance, superuser or BYPASSRLS session';
    END IF;
    IF NOT EXISTS (SELECT 1 FROM episcience_meta._sqlx_migrations WHERE version = 5048) THEN
        RAISE EXCEPTION '5048 is not recorded; nothing to undo';
    END IF;
    IF EXISTS (SELECT 1 FROM episcience_meta._sqlx_migrations WHERE version > 5048) THEN
        RAISE EXCEPTION 'a later EpiScience migration is recorded; undo it first';
    END IF;
    IF EXISTS (SELECT 1 FROM public.syntheses
                WHERE status = 'deleted' AND (narrative IS NOT NULL OR completed_at IS NOT NULL)) THEN
        RAISE EXCEPTION 'deleted syntheses still carry their text; decide about them first (see this script''s header)';
    END IF;
END $guard$;

ALTER TABLE public.syntheses
    DROP CONSTRAINT syntheses_check,
    DROP CONSTRAINT syntheses_check1,
    ADD CONSTRAINT syntheses_check CHECK ((status = 'complete') = (narrative IS NOT NULL)),
    ADD CONSTRAINT syntheses_check1 CHECK ((status = 'complete') = (completed_at IS NOT NULL));

DELETE FROM episcience_meta._sqlx_migrations WHERE version = 5048;
