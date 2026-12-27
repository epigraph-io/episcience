SELECT public.episcience_assert_kernel_contract(4);
SET LOCAL lock_timeout = '5s';

-- 5059_widening_inputs_locked.sql -- every table a person publishes has the
-- widening guard, and the guard locks the rows it judges by.
--
-- WHAT:
--   1. tenancy_40_widening_guard on blobs, as on syntheses, samples and
--      protocols: a change from `group` to `public` needs the interlock
--      `episcience.allow_widen = 'yes'`; a blob of a sample also needs the sample
--      to be public. The rows of a sample still follow it: its propagation runs
--      in the transaction that set the interlock;
--   2. episcience_lock_widening_inputs(kind, ids), a definer: locks syntheses,
--      samples or protocols FOR SHARE NOWAIT until the transaction ends, those the
--      CALLER may read. It returns nothing;
--   3. the guard calls it for the parent and the prerequisites of a synthesis, the
--      parent of a sample, the protocol a version supersedes and the sample of a
--      blob, before it reads whether they are public.
--
-- WHY a definer: row security applies the UPDATE policy to a locking read, so a
-- session's own FOR SHARE misses a public parent of another group (as in 5051).
--
-- WHY NOWAIT: the guard runs while its own row is locked. The maintenance sweep and
-- the propagation of a sample lock a parent first and its children after it, so a
-- guard that waited could close a circle with them. It never waits: a parent that is
-- being changed refuses the widening with 55P03 (the REST route answers 503, try
-- again), and the caller repeats it.
--
-- EFFECT: no row changes. An open widening makes an UPDATE of its inputs wait until
-- it ends; a narrowing that waited then proceeds, and the next maintenance tick
-- carries it on, as after an insert (5052). A member claim is read, not locked: the
-- same tick narrows a row whose claim is narrowed later. Undo, on operator request
-- only: docs/runbooks/5059-undo.sql.

-- ─── 1. The lock ────────────────────────────────────────────────────────────

-- The rows episcience_lock_readable (5051) would lock; any other id, existing or
-- not, takes no lock and says nothing.
CREATE FUNCTION public.episcience_lock_widening_inputs(p_kind text, p_ids uuid[])
RETURNS void
LANGUAGE plpgsql VOLATILE SECURITY DEFINER
SET search_path = public, pg_temp AS $fn$
DECLARE
    v_all    boolean := (SELECT public.epigraph_bypass());
    v_groups uuid[]  := (SELECT public.epigraph_session_groups())::uuid[];
BEGIN
    IF p_kind = 'synthesis' THEN
        PERFORM 1 FROM syntheses p
          WHERE p.id = ANY (p_ids) AND (v_all OR p.visibility = 'public' OR p.owner_group_id = ANY (v_groups))
            FOR SHARE NOWAIT;
    ELSIF p_kind = 'sample' THEN
        PERFORM 1 FROM samples p
          WHERE p.id = ANY (p_ids) AND (v_all OR p.visibility = 'public' OR p.owner_group_id = ANY (v_groups))
            FOR SHARE NOWAIT;
    ELSIF p_kind = 'protocol' THEN
        PERFORM 1 FROM protocols p
          WHERE p.id = ANY (p_ids) AND (v_all OR p.visibility = 'public' OR p.owner_group_id = ANY (v_groups))
            FOR SHARE NOWAIT;
    ELSE
        RAISE EXCEPTION 'episcience lock: unknown kind %', p_kind USING ERRCODE = '22023';
    END IF;
END $fn$;

ALTER FUNCTION public.episcience_lock_widening_inputs(text, uuid[]) OWNER TO epigraph_maintenance;
REVOKE ALL ON FUNCTION public.episcience_lock_widening_inputs(text, uuid[]) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.episcience_lock_widening_inputs(text, uuid[]) TO episcience_rw;

-- ─── 2. The guard ───────────────────────────────────────────────────────────

-- As 5058, with the inputs locked and a branch for blobs. Each check is a
-- statement after the lock, so it sees what a change that ended before left.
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
        PERFORM public.episcience_lock_widening_inputs(
            'synthesis', array_append(NEW.prereq_synthesis_ids, NEW.parent_synthesis_id));
        IF NOT public.episcience_synthesis_is_publishable(NEW.id, NEW.parent_synthesis_id, NEW.prereq_synthesis_ids) THEN
            RAISE EXCEPTION 'synthesis % cannot be public: a member claim, its parent or a prerequisite is not public', NEW.id
                USING ERRCODE = '42501';
        END IF;
    ELSIF TG_TABLE_NAME = 'protocols' THEN
        PERFORM public.episcience_lock_widening_inputs('protocol', ARRAY[NEW.supersedes]);
        IF NEW.supersedes IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM protocols p
                            WHERE p.id = NEW.supersedes AND p.visibility = 'public') THEN
            RAISE EXCEPTION 'protocol % cannot be public: the protocol it supersedes is not public', NEW.id
                USING ERRCODE = '42501';
        END IF;
    ELSIF TG_TABLE_NAME = 'blobs' THEN
        -- The claims it is linked to are judged by tenancy_90_propagate (5045),
        -- which also sees a link the session cannot read.
        PERFORM public.episcience_lock_widening_inputs('sample', ARRAY[NEW.sample_id]);
        IF NEW.sample_id IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM samples s
                            WHERE s.id = NEW.sample_id AND s.visibility = 'public') THEN
            RAISE EXCEPTION 'blob % cannot be public: its sample is not public', NEW.id
                USING ERRCODE = '42501';
        END IF;
    ELSE
        PERFORM public.episcience_lock_widening_inputs('sample', ARRAY[NEW.parent_sample_id]);
        IF NOT public.episcience_sample_is_publishable(NEW.id, NEW.parent_sample_id) THEN
            RAISE EXCEPTION 'sample % cannot be public: an attached claim or its parent is not public', NEW.id
                USING ERRCODE = '42501';
        END IF;
    END IF;
    RETURN NEW;
END $fn$;

CREATE TRIGGER tenancy_40_widening_guard BEFORE UPDATE OF visibility ON public.blobs
    FOR EACH ROW WHEN (OLD.visibility = 'group' AND NEW.visibility = 'public')
    EXECUTE FUNCTION public.episcience_block_widening();
