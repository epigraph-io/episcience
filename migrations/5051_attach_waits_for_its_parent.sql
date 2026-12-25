SELECT public.episcience_assert_kernel_contract(1);
SET LOCAL lock_timeout = '5s';

-- 5051_attach_waits_for_its_parent.sql -- a row attached to a parent the writer
-- can read but not write is ordered with a change of that parent's pair.
--
-- WHAT:
--   1. episcience_lock_readable(kind, id), a definer: locks one synthesis,
--      sample or claim FOR SHARE until the transaction ends, if the CALLER may
--      read it. It returns nothing;
--   2. the insert guards call it before they read such a parent:
--      episcience_root_require_tenancy (a refinement's parent synthesis, a child
--      sample's parent), episcience_claim_attach_guard (sample_claims,
--      synthesis_claim_membership, countersignatures) and
--      episcience_blob_claim_guard (blob_claims).
--
-- WHY: row security applies the UPDATE policy to a locking read, so the guards'
-- own FOR SHARE (5050) finds only a parent the session can write. A public
-- synthesis, sample or claim of another group is read by every session, and the
-- lock on it has to come from a definer.
--
-- The guards still read the pair and judge it as the caller, in a statement
-- after the lock: that statement's snapshot is taken once the lock is held, so
-- it shows the pair a change that was waited for left, and a parent no longer
-- visible is refused as "not visible" (23503).
--
-- FOR SHARE, not FOR NO KEY UPDATE (which the kernel takes when an attach is
-- followed by a write of the claim): no EpiScience transaction writes a claim
-- after attaching to it, so two attaches to one claim share the lock and cannot
-- build a cycle by upgrading it. A transaction that is to write the claim as
-- well must write it first.
--
-- EFFECT: no row changes. An open attach makes an UPDATE of the claim (or of the
-- parent synthesis or sample) wait until it ends, and the reverse. A change that
-- waited then proceeds by the rules already in place: a link to a claim that is
-- no longer public is hidden from a session that cannot read the claim and the
-- next maintenance sweep narrows its synthesis or sample, and narrowing a sample
-- that another group's child hangs under is refused.
--
-- NEEDS: UPDATE on public.claims for epigraph_maintenance (a FOR SHARE read
-- needs it; the kernel grants it). Checked below. Undo, on operator request
-- only: docs/runbooks/5051-undo.sql.

DO $need$
BEGIN
    IF NOT has_table_privilege('epigraph_maintenance', 'public.claims', 'UPDATE') THEN
        RAISE EXCEPTION '5051 needs UPDATE on public.claims for epigraph_maintenance';
    END IF;
END $need$;

-- ─── 1. The lock ────────────────────────────────────────────────────────────

-- Answers for a row the CALLER may read, as episcience_members_all_public
-- (5037) does: a privileged session, a public row, or a row of one of the
-- caller's groups, read from the caller's own session settings. Any other id,
-- existing or not, takes no lock and says nothing.
CREATE FUNCTION public.episcience_lock_readable(p_kind text, p_id uuid)
RETURNS void
LANGUAGE plpgsql VOLATILE SECURITY DEFINER
SET search_path = public, pg_temp AS $fn$
DECLARE
    v_all    boolean := (SELECT public.epigraph_bypass());
    v_groups uuid[]  := (SELECT public.epigraph_session_groups())::uuid[];
BEGIN
    IF p_kind = 'synthesis' THEN
        PERFORM 1 FROM syntheses p
          WHERE p.id = p_id AND (v_all OR p.visibility = 'public' OR p.owner_group_id = ANY (v_groups))
            FOR SHARE;
    ELSIF p_kind = 'sample' THEN
        PERFORM 1 FROM samples p
          WHERE p.id = p_id AND (v_all OR p.visibility = 'public' OR p.owner_group_id = ANY (v_groups))
            FOR SHARE;
    ELSIF p_kind = 'claim' THEN
        PERFORM 1 FROM claims c
          WHERE c.id = p_id AND (v_all OR c.visibility::text = 'public' OR c.owner_group_id = ANY (v_groups))
            FOR SHARE;
    ELSE
        RAISE EXCEPTION 'episcience lock: unknown kind %', p_kind USING ERRCODE = '22023';
    END IF;
END $fn$;

ALTER FUNCTION public.episcience_lock_readable(text, uuid) OWNER TO epigraph_maintenance;
REVOKE ALL ON FUNCTION public.episcience_lock_readable(text, uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.episcience_lock_readable(text, uuid) TO episcience_rw;

-- ─── 2. The guards ──────────────────────────────────────────────────────────

-- As 5050; a parent the locking read does not find is locked by the helper and
-- read again. A blob's sample keeps the plain second read: a blob takes its
-- sample's pair, so row security refuses the row when the session cannot write
-- the sample's group. The same holds for the rows whose guard only copies a
-- parent's pair (episcience_inherit_from_synthesis, _sample and _blob).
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
                PERFORM public.episcience_lock_readable('synthesis', NEW.parent_synthesis_id);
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
                PERFORM public.episcience_lock_readable('sample', NEW.parent_sample_id);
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

-- As 5035, with the claim locked first.
CREATE OR REPLACE FUNCTION public.episcience_claim_attach_guard()
RETURNS trigger
LANGUAGE plpgsql SECURITY INVOKER
SET search_path = public, pg_temp AS $fn$
DECLARE
    v_vis   text;
    v_owner uuid;
BEGIN
    PERFORM public.episcience_lock_readable('claim', NEW.claim_id);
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

-- As 5045, with the claim locked first.
CREATE OR REPLACE FUNCTION public.episcience_blob_claim_guard()
RETURNS trigger
LANGUAGE plpgsql SECURITY INVOKER
SET search_path = public, pg_temp AS $fn$
DECLARE
    v_vis   text;
    v_owner uuid;
BEGIN
    PERFORM public.episcience_lock_readable('claim', NEW.claim_id);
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
