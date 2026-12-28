-- docs/runbooks/5059-undo.sql -- compensating SQL for migration 5059: drops the
-- widening guard on blobs and the lock on a widening's inputs, and puts back the
-- widening function of 5058.
--
-- NOT a migration (the ledger is forward-only), and run ONLY on the
-- operator's request. Run by the operator, as the migration owner, in ONE
-- transaction:
--
--   psql -X -v ON_ERROR_STOP=1 --single-transaction -f docs/runbooks/5059-undo.sql
--
-- It touches no stored row, so it asks nothing of the data. It gives up both
-- parts of 5059 until 5059 is applied again.
--
-- PRECONDITION: none for the running services. Afterwards only a pre-5059
-- `episcience-migrate verify` passes.
--
-- It deletes the 5059 ledger row, so a later `episcience-migrate run`
-- re-applies 5059. It is the step before docs/runbooks/5058-undo.sql, which
-- refuses while 5059 is recorded.

SET LOCAL lock_timeout = '5s';

DO $guard$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM episcience_meta._sqlx_migrations WHERE version = 5059) THEN
        RAISE EXCEPTION '5059 is not recorded; nothing to undo';
    END IF;
    IF EXISTS (SELECT 1 FROM episcience_meta._sqlx_migrations WHERE version > 5059) THEN
        RAISE EXCEPTION 'a later EpiScience migration is recorded; undo it first';
    END IF;
END $guard$;

DROP TRIGGER tenancy_40_widening_guard ON public.blobs;

-- The body of 5058.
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

DROP FUNCTION public.episcience_lock_widening_inputs(text, uuid[]);

DELETE FROM episcience_meta._sqlx_migrations WHERE version = 5059;
