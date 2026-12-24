-- docs/runbooks/5051-undo.sql -- compensating SQL for migration 5051: restores
-- the insert guards of 5050, 5035 and 5045, and drops the helper
-- `episcience_lock_readable`.
--
-- NOT a migration (the ledger is forward-only), and run ONLY on the
-- operator's request. Run by the operator, as the migration owner, in ONE
-- transaction:
--
--   psql -X -v ON_ERROR_STOP=1 --single-transaction -f docs/runbooks/5051-undo.sql
--
-- PRECONDITION: the running server and MCP are of a version that does not call
-- the helper: a later one locks the claims of a figure through it
-- (`figures.rs::link_all`) and answers "try again later" without it.
-- Afterwards only a pre-5051 `episcience-migrate verify` passes.
--
-- No row changes. It deletes the 5051 ledger row, so a later
-- `episcience-migrate run` re-applies 5051. It is the step before
-- docs/runbooks/5050-undo.sql, which refuses while 5051 is recorded.

SET LOCAL lock_timeout = '5s';

DO $guard$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM episcience_meta._sqlx_migrations WHERE version = 5051) THEN
        RAISE EXCEPTION '5051 is not recorded; nothing to undo';
    END IF;
    IF EXISTS (SELECT 1 FROM episcience_meta._sqlx_migrations WHERE version > 5051) THEN
        RAISE EXCEPTION 'a later EpiScience migration is recorded; undo it first';
    END IF;
END $guard$;

-- The guards first: they call the helper.
CREATE OR REPLACE FUNCTION public.episcience_root_require_tenancy()
RETURNS trigger
LANGUAGE plpgsql SECURITY INVOKER
SET search_path = public, pg_temp AS $fn$
DECLARE
    v_owner uuid;
    v_vis   text;
BEGIN
    IF TG_TABLE_NAME = 'syntheses' THEN
        IF NEW.parent_synthesis_id IS NOT NULL THEN
            SELECT p.owner_group_id, p.visibility INTO v_owner, v_vis
              FROM syntheses p WHERE p.id = NEW.parent_synthesis_id FOR SHARE;
            IF NOT FOUND THEN
                SELECT p.owner_group_id, p.visibility INTO v_owner, v_vis
                  FROM syntheses p WHERE p.id = NEW.parent_synthesis_id;
            END IF;
            IF NOT FOUND THEN
                RAISE EXCEPTION 'parent synthesis % is not visible', NEW.parent_synthesis_id
                    USING ERRCODE = '23503';
            END IF;
            IF NEW.owner_group_id IS NULL AND NEW.visibility IS NULL THEN
                NEW.owner_group_id := v_owner;
                NEW.visibility := v_vis;
            ELSIF v_vis <> 'public' AND NEW.owner_group_id IS DISTINCT FROM v_owner THEN
                RAISE EXCEPTION 'a refinement of a non-public synthesis must be owned by the parent''s group'
                    USING ERRCODE = '42501';
            END IF;
        END IF;
        -- Fail closed at birth: a synthesis whose parent or a prerequisite is
        -- not public (or not visible) is stored as `group`, whatever the
        -- insert asked (it has no member claims yet; those narrow it as they
        -- attach).
        IF NEW.visibility = 'public'
           AND NOT public.episcience_synthesis_is_publishable(NEW.id, NEW.parent_synthesis_id, NEW.prereq_synthesis_ids) THEN
            NEW.visibility := 'group';
        END IF;
    ELSIF TG_TABLE_NAME = 'samples' THEN
        IF NEW.parent_sample_id IS NOT NULL THEN
            SELECT p.owner_group_id, p.visibility INTO v_owner, v_vis
              FROM samples p WHERE p.id = NEW.parent_sample_id FOR SHARE;
            IF NOT FOUND THEN
                SELECT p.owner_group_id, p.visibility INTO v_owner, v_vis
                  FROM samples p WHERE p.id = NEW.parent_sample_id;
            END IF;
            IF NOT FOUND THEN
                RAISE EXCEPTION 'parent sample % is not visible', NEW.parent_sample_id
                    USING ERRCODE = '23503';
            END IF;
            IF NEW.owner_group_id IS NULL AND NEW.visibility IS NULL THEN
                NEW.owner_group_id := v_owner;
                NEW.visibility := v_vis;
            ELSIF v_vis = 'group'
                  AND (NEW.owner_group_id IS DISTINCT FROM v_owner OR NEW.visibility IS DISTINCT FROM 'group') THEN
                RAISE EXCEPTION 'a child of a group sample must be (group, the parent''s group)'
                    USING ERRCODE = '42501';
            END IF;
        END IF;
    ELSIF TG_TABLE_NAME = 'protocols' THEN
        IF NEW.supersedes IS NOT NULL THEN
            SELECT p.owner_group_id, p.visibility INTO v_owner, v_vis
              FROM protocols p WHERE p.id = NEW.supersedes;
            IF NOT FOUND THEN
                RAISE EXCEPTION 'superseded protocol % is not visible', NEW.supersedes
                    USING ERRCODE = '23503';
            END IF;
            IF NOT public.episcience_session_is_privileged()
               AND NOT (v_owner = ANY ((SELECT public.epigraph_writable_groups())::uuid[])) THEN
                RAISE EXCEPTION 'superseding a protocol needs write access to its owner group; publish a new protocol instead'
                    USING ERRCODE = '42501';
            END IF;
            IF NEW.owner_group_id IS NULL AND NEW.visibility IS NULL THEN
                NEW.owner_group_id := v_owner;
                NEW.visibility := v_vis;
            END IF;
        END IF;
    ELSIF TG_TABLE_NAME = 'blobs' THEN
        IF NEW.sample_id IS NOT NULL THEN
            SELECT p.owner_group_id, p.visibility INTO v_owner, v_vis
              FROM samples p WHERE p.id = NEW.sample_id FOR SHARE;
            IF NOT FOUND THEN
                SELECT p.owner_group_id, p.visibility INTO v_owner, v_vis
                  FROM samples p WHERE p.id = NEW.sample_id;
            END IF;
            IF NOT FOUND THEN
                RAISE EXCEPTION 'sample % is not visible', NEW.sample_id
                    USING ERRCODE = '23503';
            END IF;
            NEW.owner_group_id := v_owner;
            NEW.visibility := v_vis;
            RETURN NEW;
        END IF;
    END IF;
    IF NEW.owner_group_id IS NULL OR NEW.visibility IS NULL THEN
        RAISE EXCEPTION '% row declares no ownership pair', TG_TABLE_NAME
            USING ERRCODE = '23502',
                  HINT = 'a root insert declares owner_group_id and visibility';
    END IF;
    RETURN NEW;
END $fn$;

CREATE OR REPLACE FUNCTION public.episcience_claim_attach_guard()
RETURNS trigger
LANGUAGE plpgsql SECURITY INVOKER
SET search_path = public, pg_temp AS $fn$
DECLARE
    v_vis   text;
    v_owner uuid;
BEGIN
    SELECT c.visibility::text, c.owner_group_id INTO v_vis, v_owner
      FROM claims c WHERE c.id = NEW.claim_id;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'claim % is not visible', NEW.claim_id USING ERRCODE = '23503';
    END IF;
    IF v_vis = 'public' THEN
        RETURN NEW;
    END IF;
    IF NEW.owner_group_id IS DISTINCT FROM v_owner THEN
        RAISE EXCEPTION 'a group claim attaches only to a row owned by the claim''s group'
            USING ERRCODE = '42501';
    END IF;
    -- A sample has no completion step to narrow at: a public sample takes
    -- public claims only (a synthesis is narrowed instead, by
    -- tenancy_50_narrow_parent).
    IF TG_TABLE_NAME = 'sample_claims' AND NEW.visibility IS DISTINCT FROM 'group' THEN
        RAISE EXCEPTION 'a public sample attaches public claims only'
            USING ERRCODE = '42501';
    END IF;
    IF TG_TABLE_NAME = 'countersignatures' THEN
        IF NEW.visibility IS DISTINCT FROM 'group' THEN
            RAISE EXCEPTION 'a countersignature of a group claim is a group row'
                USING ERRCODE = '42501';
        END IF;
        IF NOT public.episcience_session_is_privileged()
           AND NOT (v_owner = ANY ((SELECT public.epigraph_writable_groups())::uuid[])) THEN
            RAISE EXCEPTION 'countersigning a group claim needs write access to its group'
                USING ERRCODE = '42501';
        END IF;
    END IF;
    RETURN NEW;
END $fn$;

CREATE OR REPLACE FUNCTION public.episcience_blob_claim_guard()
RETURNS trigger
LANGUAGE plpgsql SECURITY INVOKER
SET search_path = public, pg_temp AS $fn$
DECLARE
    v_vis   text;
    v_owner uuid;
BEGIN
    SELECT c.visibility::text, c.owner_group_id INTO v_vis, v_owner
      FROM claims c WHERE c.id = NEW.claim_id;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'claim % is not visible', NEW.claim_id USING ERRCODE = '23503';
    END IF;
    IF v_vis = 'public' THEN
        RETURN NEW;
    END IF;
    IF NEW.owner_group_id IS DISTINCT FROM v_owner OR NEW.visibility IS DISTINCT FROM 'group' THEN
        RAISE EXCEPTION 'a group claim takes a file only from a group blob of the claim''s own group'
            USING ERRCODE = '42501';
    END IF;
    RETURN NEW;
END $fn$;

DROP FUNCTION public.episcience_lock_readable(text, uuid);

DELETE FROM episcience_meta._sqlx_migrations WHERE version = 5051;
