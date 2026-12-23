-- docs/runbooks/5040-undo.sql -- the ledger step for undoing E1h's migration
-- 5040, so that the runbooks of the versions below it can run
-- (docs/runbooks/e1f-undo.sql refuses while 5040 is recorded).
--
-- NOT a migration (the ledger is forward-only), and run ONLY on the
-- operator's request. Run by the operator, as the migration owner, in ONE
-- transaction:
--
--   psql -X -v ON_ERROR_STOP=1 --single-transaction -f docs/runbooks/5040-undo.sql
--
-- It does NOT put the legacy `edges_shared_evidence` trigger back; that part
-- is retired. The trigger inserts into `public.factors` as the session that
-- writes the edge, and since Epigraph migration 217 the application role
-- holds no INSERT there. With it in place, the second
-- `analysis --provides_evidence--> claim` edge from one analysis fails with
-- "permission denied for table factors". If the factors are wanted again,
-- Epigraph has to derive them (docs/tenancy-contract.md, residuals register).
--
-- It deletes the 5040 ledger row and nothing else. A later
-- `episcience-migrate run` applies 5040 again, a no-op where neither object
-- exists.
--
-- Refuses unless 5040 is recorded, and while a later EpiScience migration is
-- recorded.

DO $guard$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM episcience_meta._sqlx_migrations WHERE version = 5040) THEN
        RAISE EXCEPTION '5040 is not recorded; nothing to undo';
    END IF;
    IF EXISTS (SELECT 1 FROM episcience_meta._sqlx_migrations WHERE version > 5040) THEN
        RAISE EXCEPTION 'a later EpiScience migration is recorded; undo it first';
    END IF;
END $guard$;

DELETE FROM episcience_meta._sqlx_migrations WHERE version = 5040;
