-- docs/runbooks/5045-undo.sql -- compensating SQL for migration 5045: drops
-- the `blob_claims` table (the typed links from a stored file to a claim),
-- its guards, and the propagation trigger on `blobs`.
--
-- NOT a migration (the ledger is forward-only), and run ONLY on the
-- operator's request. Run by the operator, as the migration owner, in ONE
-- transaction:
--
--   psql -X -v ON_ERROR_STOP=1 --single-transaction -f docs/runbooks/5045-undo.sql
--
-- REFUSES while any link exists: the links are user data that nothing else
-- holds. Export and delete them first, deliberately; this script never does.
-- The blobs themselves are not touched.
--
-- PRECONDITION: run only after the pre-5045 binaries are installed (MCP
-- server and server restarted on them): with a 5045+ binary still running,
-- `attach_figure`, `list_figures` and the figure upload route fail on the
-- missing table.
--
-- It deletes the 5045 ledger row, so a later `episcience-migrate run`
-- re-applies 5045. It is the step before docs/runbooks/5043-undo.sql, which
-- refuses while 5045 is recorded.
--
-- FIRST it refuses a session that cannot see every `blob_claims` row (FORCE
-- ROW LEVEL SECURITY), for the reason 5043-undo.sql gives: its count of the
-- remaining links would miss another group's.

SET LOCAL lock_timeout = '5s';

DO $guard$
BEGIN
    IF NOT (public.epigraph_bypass()
            OR EXISTS (SELECT 1 FROM pg_catalog.pg_roles r
                        WHERE r.rolname = current_user AND (r.rolsuper OR r.rolbypassrls))) THEN
        RAISE EXCEPTION 'this session cannot see every blob_claims row (row security); run as the migration owner in a kernel maintenance, superuser or BYPASSRLS session';
    END IF;
    IF NOT EXISTS (SELECT 1 FROM episcience_meta._sqlx_migrations WHERE version = 5045) THEN
        RAISE EXCEPTION '5045 is not recorded; nothing to undo';
    END IF;
    IF EXISTS (SELECT 1 FROM episcience_meta._sqlx_migrations WHERE version > 5045) THEN
        RAISE EXCEPTION 'a later EpiScience migration is recorded; undo it first';
    END IF;
    IF EXISTS (SELECT 1 FROM public.blob_claims) THEN
        RAISE EXCEPTION 'blob links exist; export and delete them deliberately first (see this script''s header)';
    END IF;
END $guard$;

DROP TRIGGER tenancy_90_propagate ON public.blobs;
DROP FUNCTION public.episcience_propagate_blob_tenancy();
DROP TABLE public.blob_claims;
DROP FUNCTION public.episcience_blob_claim_guard();
DROP FUNCTION public.episcience_inherit_from_blob();

DELETE FROM episcience_meta._sqlx_migrations WHERE version = 5045;
