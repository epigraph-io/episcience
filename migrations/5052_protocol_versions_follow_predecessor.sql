SELECT public.episcience_assert_kernel_contract(1);
SET LOCAL lock_timeout = '5s';

-- 5052_protocol_versions_follow_predecessor.sql -- a protocol version follows
-- the visibility of the version it supersedes.
--
-- WHAT:
--   1. episcience_root_require_tenancy reads the superseded protocol FOR SHARE,
--      so a new version and a change of its predecessor's pair wait for each
--      other. A version of a `group` protocol is stored as `group`, whatever
--      the insert asked, and one that names another group is refused (42501);
--   2. episcience_maint_sweep_narrowed() also narrows a public version of a
--      `group` protocol, the whole chain of versions in one pass, each in its
--      own group with one audit row;
--      episcience_maint_unpublishable_public() lists one it could not narrow;
--   3. episcience_derived_pair_mismatches() reports a public version of a
--      `group` protocol, so `episcience-migrate verify` names it.
--
-- WHY: this is the application's rule (`auth/tenancy.rs::protocol_ownership`);
-- from here on the database keeps it too, whatever the order of the two writes.
-- 5050 says that a protocol's pair does not follow the version it supersedes:
-- that comment no longer holds.
--
-- Superseding needs write access to the predecessor, so the guard's own locking
-- read finds it; the plain read that follows keeps the answers for a session
-- without that access.
--
-- A version may still be `group` after a `public` one: that is no mismatch, and
-- nothing here widens a row or changes an owner.
--
-- EFFECT: no row changes here; the next maintenance tick narrows every public
-- version of a `group` protocol. An open insert of a version makes an UPDATE of
-- its predecessor wait until it ends, and the reverse; a narrowing that waited
-- then proceeds, and the next tick carries it to the version. Undo, on operator
-- request only: docs/runbooks/5052-undo.sql.

-- ─── 1. The guard ───────────────────────────────────────────────────────────

-- As 5051, with the superseded protocol locked and its pair followed.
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
              FROM protocols p WHERE p.id = NEW.supersedes FOR SHARE;
            IF NOT FOUND THEN
                SELECT p.owner_group_id, p.visibility INTO v_owner, v_vis
                  FROM protocols p WHERE p.id = NEW.supersedes;
            END IF;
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
            ELSIF v_vis <> 'public' AND NEW.owner_group_id IS DISTINCT FROM v_owner THEN
                RAISE EXCEPTION 'a new version of a non-public protocol must be owned by its predecessor''s group'
                    USING ERRCODE = '42501';
            END IF;
            -- Whatever the insert asked, as for a refinement.
            IF v_vis <> 'public' AND NEW.visibility = 'public' THEN
                NEW.visibility := 'group';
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

-- ─── 2. The sweep and its blocked rows ──────────────────────────────────────

-- As 5050, with a pass over the protocol versions inside the fixpoint loop.
CREATE OR REPLACE FUNCTION public.episcience_maint_sweep_narrowed()
RETURNS integer
LANGUAGE plpgsql VOLATILE SECURITY DEFINER
SET search_path = public, pg_temp AS $fn$
DECLARE
    v_total           integer := 0;
    v_n               integer;
    v_id              uuid;
    v_owner           uuid;
    v_state           text;
    v_error           text;
    v_blocked_syn     uuid[] := ARRAY[]::uuid[];
    v_blocked_samples uuid[] := ARRAY[]::uuid[];
    v_blocked_protocols uuid[] := ARRAY[]::uuid[];
    v_child           text;
    v_parent          text;
    v_vis             text;
BEGIN
    LOOP
        v_n := 0;
        FOR v_id IN
            SELECT s.id FROM syntheses s
             WHERE s.visibility = 'public'
               AND NOT (s.id = ANY (v_blocked_syn))
               AND NOT public.episcience_synthesis_is_publishable(s.id, s.parent_synthesis_id, s.prereq_synthesis_ids)
             ORDER BY s.id
        LOOP
            BEGIN
                UPDATE syntheses s
                   SET visibility = 'group',
                       stale_since = coalesce(s.stale_since, now()),
                       stale_reason = coalesce(s.stale_reason, 'input_narrowed')
                 WHERE s.id = v_id
                   AND s.visibility = 'public'
                   AND NOT public.episcience_synthesis_is_publishable(s.id, s.parent_synthesis_id, s.prereq_synthesis_ids)
                RETURNING s.owner_group_id INTO v_owner;
                IF FOUND THEN
                    INSERT INTO synthesis_staleness_events (id, synthesis_id, trigger, affected_claim_ids, detail)
                    VALUES (gen_random_uuid(), v_id, 'input_narrowed',
                            ARRAY(SELECT m.claim_id
                                    FROM synthesis_claim_membership m
                                    JOIN claims c ON c.id = m.claim_id
                                   WHERE m.synthesis_id = v_id
                                     AND c.visibility::text <> 'public'
                                     AND c.owner_group_id = v_owner
                                   ORDER BY m.claim_id),
                            jsonb_build_object('reason', 'a member claim, the parent or a prerequisite is no longer public'));
                    INSERT INTO security_events (event_type, agent_id, success, details)
                    VALUES ('episcience.maint.sweep_narrowed', NULL, true,
                            jsonb_build_object('synthesis_id', v_id, 'owner_group_id', v_owner));
                    v_n := v_n + 1;
                END IF;
            EXCEPTION WHEN OTHERS THEN
                GET STACKED DIAGNOSTICS v_state = RETURNED_SQLSTATE, v_error = MESSAGE_TEXT;
                v_blocked_syn := v_blocked_syn || v_id;
                INSERT INTO security_events (event_type, agent_id, success, details)
                VALUES ('episcience.maint.sweep_blocked', NULL, false,
                        jsonb_build_object('synthesis_id', v_id, 'sqlstate', v_state, 'error', v_error));
            END;
        END LOOP;
        FOR v_id IN
            SELECT s.id FROM samples s
             WHERE s.visibility = 'public'
               AND NOT (s.id = ANY (v_blocked_samples))
               AND NOT public.episcience_sample_is_publishable(s.id, s.parent_sample_id)
             ORDER BY s.id
        LOOP
            BEGIN
                UPDATE samples s
                   SET visibility = 'group'
                 WHERE s.id = v_id
                   AND s.visibility = 'public'
                   AND NOT public.episcience_sample_is_publishable(s.id, s.parent_sample_id)
                RETURNING s.owner_group_id INTO v_owner;
                IF FOUND THEN
                    INSERT INTO security_events (event_type, agent_id, success, details)
                    VALUES ('episcience.maint.sweep_narrowed', NULL, true,
                            jsonb_build_object('sample_id', v_id, 'owner_group_id', v_owner));
                    v_n := v_n + 1;
                END IF;
            EXCEPTION WHEN OTHERS THEN
                GET STACKED DIAGNOSTICS v_state = RETURNED_SQLSTATE, v_error = MESSAGE_TEXT;
                v_blocked_samples := v_blocked_samples || v_id;
                INSERT INTO security_events (event_type, agent_id, success, details)
                VALUES ('episcience.maint.sweep_blocked', NULL, false,
                        jsonb_build_object('sample_id', v_id, 'sqlstate', v_state, 'error', v_error));
            END;
        END LOOP;
        -- The whole chain in one pass, each version after the one it
        -- supersedes. The walk ends on a cycle too: a version supersedes one
        -- protocol, so a cycle is entered only at its `group` row and the walk
        -- ends when it is back there.
        FOR v_id IN
            WITH RECURSIVE v (id, depth) AS (
                SELECT x.id, 1 FROM protocols x
                  JOIN protocols p ON p.id = x.supersedes
                 WHERE x.visibility = 'public'
                   AND p.visibility <> 'public'
                   AND NOT (x.id = ANY (v_blocked_protocols))
                UNION ALL
                SELECT x.id, v.depth + 1 FROM protocols x
                  JOIN v ON x.supersedes = v.id
                 WHERE x.visibility = 'public'
            )
            SELECT v.id FROM v ORDER BY v.depth, v.id
        LOOP
            BEGIN
                UPDATE protocols x
                   SET visibility = 'group'
                 WHERE x.id = v_id
                   AND x.visibility = 'public'
                   AND EXISTS (SELECT 1 FROM protocols p
                                WHERE p.id = x.supersedes AND p.visibility <> 'public')
                RETURNING x.owner_group_id INTO v_owner;
                IF FOUND THEN
                    INSERT INTO security_events (event_type, agent_id, success, details)
                    VALUES ('episcience.maint.sweep_narrowed', NULL, true,
                            jsonb_build_object('protocol_id', v_id, 'owner_group_id', v_owner));
                    v_n := v_n + 1;
                END IF;
            EXCEPTION WHEN OTHERS THEN
                GET STACKED DIAGNOSTICS v_state = RETURNED_SQLSTATE, v_error = MESSAGE_TEXT;
                v_blocked_protocols := v_blocked_protocols || v_id;
                INSERT INTO security_events (event_type, agent_id, success, details)
                VALUES ('episcience.maint.sweep_blocked', NULL, false,
                        jsonb_build_object('protocol_id', v_id, 'sqlstate', v_state, 'error', v_error));
            END;
        END LOOP;
        v_total := v_total + v_n;
        EXIT WHEN v_n = 0;
    END LOOP;
    -- Derived rows still public under a group parent. Blobs come before the
    -- links, which follow them through the propagation.
    FOR v_child, v_parent, v_id IN
        SELECT m.child_table, m.parent_table, m.parent_id
          FROM public.episcience_derived_pair_mismatches() m
         WHERE m.parent_visibility = 'group' AND m.n_public > 0
           AND m.child_table <> 'protocols'  -- swept above
         ORDER BY m.child_table = 'blob_claims', m.child_table, m.parent_id
    LOOP
        BEGIN
            IF v_parent = 'syntheses' THEN
                SELECT p.owner_group_id, p.visibility INTO v_owner, v_vis
                  FROM syntheses p WHERE p.id = v_id FOR SHARE;
            ELSIF v_parent = 'samples' THEN
                SELECT p.owner_group_id, p.visibility INTO v_owner, v_vis
                  FROM samples p WHERE p.id = v_id FOR SHARE;
            ELSE
                SELECT p.owner_group_id, p.visibility INTO v_owner, v_vis
                  FROM blobs p WHERE p.id = v_id FOR SHARE;
            END IF;
            -- Gone, or made public meanwhile.
            CONTINUE WHEN v_vis IS DISTINCT FROM 'group';
            IF v_child = 'synthesis_clusters' THEN
                UPDATE synthesis_clusters x SET owner_group_id = v_owner, visibility = 'group'
                 WHERE x.synthesis_id = v_id AND x.visibility = 'public';
            ELSIF v_child = 'synthesis_embeddings' THEN
                UPDATE synthesis_embeddings x SET owner_group_id = v_owner, visibility = 'group'
                 WHERE x.synthesis_id = v_id AND x.visibility = 'public';
            ELSIF v_child = 'synthesis_staleness_events' THEN
                UPDATE synthesis_staleness_events x SET owner_group_id = v_owner, visibility = 'group'
                 WHERE x.synthesis_id = v_id AND x.visibility = 'public';
            ELSIF v_child = 'synthesis_provo_edges' THEN
                UPDATE synthesis_provo_edges x SET owner_group_id = v_owner, visibility = 'group'
                 WHERE x.synthesis_id = v_id AND x.visibility = 'public';
            ELSIF v_child = 'synthesis_claim_membership' THEN
                UPDATE synthesis_claim_membership x SET owner_group_id = v_owner, visibility = 'group'
                 WHERE x.synthesis_id = v_id AND x.visibility = 'public';
            ELSIF v_child = 'synthesis_jobs' THEN
                UPDATE synthesis_jobs x SET owner_group_id = v_owner, visibility = 'group'
                 WHERE x.id = v_id AND x.visibility = 'public';
            ELSIF v_child = 'sample_claims' THEN
                UPDATE sample_claims x SET owner_group_id = v_owner, visibility = 'group'
                 WHERE x.sample_id = v_id AND x.visibility = 'public';
            ELSIF v_child = 'blobs' THEN
                UPDATE blobs x SET owner_group_id = v_owner, visibility = 'group'
                 WHERE x.sample_id = v_id AND x.visibility = 'public';
            ELSIF v_child = 'blob_claims' THEN
                UPDATE blob_claims x SET owner_group_id = v_owner, visibility = 'group'
                 WHERE x.blob_id = v_id AND x.visibility = 'public';
            END IF;
            GET DIAGNOSTICS v_n = ROW_COUNT;
            IF v_n > 0 THEN
                INSERT INTO security_events (event_type, agent_id, success, details)
                VALUES ('episcience.maint.sweep_narrowed', NULL, true,
                        jsonb_build_object('derived_table', v_child, 'parent_id', v_id,
                                           'rows', v_n, 'owner_group_id', v_owner));
                v_total := v_total + v_n;
            END IF;
        EXCEPTION WHEN OTHERS THEN
            GET STACKED DIAGNOSTICS v_state = RETURNED_SQLSTATE, v_error = MESSAGE_TEXT;
            INSERT INTO security_events (event_type, agent_id, success, details)
            VALUES ('episcience.maint.sweep_blocked', NULL, false,
                    jsonb_build_object('derived_table', v_child, 'parent_id', v_id,
                                       'sqlstate', v_state, 'error', v_error));
        END;
    END LOOP;
    RETURN v_total;
END $fn$;

-- As 5039, with the protocol versions.
CREATE OR REPLACE FUNCTION public.episcience_maint_unpublishable_public()
RETURNS TABLE (kind text, id uuid)
LANGUAGE sql STABLE SECURITY DEFINER
SET search_path = public, pg_temp AS $fn$
    SELECT 'synthesis'::text, s.id
      FROM public.syntheses s
     WHERE s.visibility = 'public'
       AND NOT public.episcience_synthesis_is_publishable(s.id, s.parent_synthesis_id, s.prereq_synthesis_ids)
    UNION ALL
    SELECT 'sample'::text, s.id
      FROM public.samples s
     WHERE s.visibility = 'public'
       AND NOT public.episcience_sample_is_publishable(s.id, s.parent_sample_id)
    UNION ALL
    SELECT 'protocol'::text, x.id
      FROM public.protocols x
      JOIN public.protocols p ON p.id = x.supersedes
     WHERE x.visibility = 'public'
       AND p.visibility <> 'public'
     ORDER BY 1, 2
$fn$;

-- ─── 3. What `verify` reports ───────────────────────────────────────────────

-- As 5050, with the protocol versions.
CREATE OR REPLACE FUNCTION public.episcience_derived_pair_mismatches()
RETURNS TABLE (child_table text, parent_table text, parent_id uuid, parent_visibility text,
               n_rows bigint, n_public bigint)
LANGUAGE sql STABLE SECURITY INVOKER
SET search_path = public, pg_temp AS $fn$
    SELECT d.child_table, d.parent_table, d.parent_id, d.parent_visibility,
           count(*), count(*) FILTER (WHERE d.child_visibility = 'public')
      FROM (
        SELECT 'synthesis_clusters', 'syntheses', p.id, p.visibility, x.visibility
          FROM synthesis_clusters x JOIN syntheses p ON p.id = x.synthesis_id
         WHERE (x.owner_group_id, x.visibility) IS DISTINCT FROM (p.owner_group_id, p.visibility)
        UNION ALL
        SELECT 'synthesis_embeddings', 'syntheses', p.id, p.visibility, x.visibility
          FROM synthesis_embeddings x JOIN syntheses p ON p.id = x.synthesis_id
         WHERE (x.owner_group_id, x.visibility) IS DISTINCT FROM (p.owner_group_id, p.visibility)
        UNION ALL
        SELECT 'synthesis_staleness_events', 'syntheses', p.id, p.visibility, x.visibility
          FROM synthesis_staleness_events x JOIN syntheses p ON p.id = x.synthesis_id
         WHERE (x.owner_group_id, x.visibility) IS DISTINCT FROM (p.owner_group_id, p.visibility)
        UNION ALL
        SELECT 'synthesis_provo_edges', 'syntheses', p.id, p.visibility, x.visibility
          FROM synthesis_provo_edges x JOIN syntheses p ON p.id = x.synthesis_id
         WHERE (x.owner_group_id, x.visibility) IS DISTINCT FROM (p.owner_group_id, p.visibility)
        UNION ALL
        SELECT 'synthesis_claim_membership', 'syntheses', p.id, p.visibility, x.visibility
          FROM synthesis_claim_membership x JOIN syntheses p ON p.id = x.synthesis_id
         WHERE (x.owner_group_id, x.visibility) IS DISTINCT FROM (p.owner_group_id, p.visibility)
        UNION ALL
        SELECT 'synthesis_jobs', 'syntheses', p.id, p.visibility, x.visibility
          FROM synthesis_jobs x JOIN syntheses p ON p.id = x.id
         WHERE (x.owner_group_id, x.visibility) IS DISTINCT FROM (p.owner_group_id, p.visibility)
        UNION ALL
        SELECT 'sample_claims', 'samples', p.id, p.visibility, x.visibility
          FROM sample_claims x JOIN samples p ON p.id = x.sample_id
         WHERE (x.owner_group_id, x.visibility) IS DISTINCT FROM (p.owner_group_id, p.visibility)
        UNION ALL
        SELECT 'blobs', 'samples', p.id, p.visibility, x.visibility
          FROM blobs x JOIN samples p ON p.id = x.sample_id
         WHERE (x.owner_group_id, x.visibility) IS DISTINCT FROM (p.owner_group_id, p.visibility)
        UNION ALL
        SELECT 'blob_claims', 'blobs', p.id, p.visibility, x.visibility
          FROM blob_claims x JOIN blobs p ON p.id = x.blob_id
         WHERE (x.owner_group_id, x.visibility) IS DISTINCT FROM (p.owner_group_id, p.visibility)
        UNION ALL
        -- A version is no derived row: it may be `group` after a public one.
        SELECT 'protocols', 'protocols', p.id, p.visibility, x.visibility
          FROM protocols x JOIN protocols p ON p.id = x.supersedes
         WHERE p.visibility <> 'public' AND x.visibility = 'public'
      ) AS d (child_table, parent_table, parent_id, parent_visibility, child_visibility)
     GROUP BY 1, 2, 3, 4
     ORDER BY 1, 3
$fn$;
