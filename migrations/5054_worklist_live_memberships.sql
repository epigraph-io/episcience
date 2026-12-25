SELECT public.episcience_assert_kernel_contract(1);
SET LOCAL lock_timeout = '5s';

-- 5054_worklist_live_memberships.sql -- the owner worklist decides write
-- access by the kernel's live memberships.
--
-- WHAT:
--   1. kernel contract v2: v1 plus C20, the kernel function
--      `epigraph_live_memberships_unbound(uuid)` (kernel migration 236),
--      EXECUTE-able by the maintenance role. The assertion function knows both
--      versions; an earlier migration, or an earlier binary's `verify`, still
--      asserts v1;
--   2. `episcience_owner_worklist` names a synthesis when its job principal is
--      a live `admin` or `writer` of the owner group by that function: a member
--      through a role assignment counts for as long as the role does, and a
--      membership row that no longer counts for the kernel does not.
--
-- WHY: the worker resolves the principal's groups through the same rule before
-- it writes, so the list and the worker now agree.
--
-- WHY THE UNBOUND FUNCTION: `epigraph_live_memberships(uuid)` answers only for
-- the session's own principal. The worklist runs before any principal is
-- stamped and asks about many. The kernel provides the unbound form for
-- maintenance-owned definers; no application login can call it, and this
-- definer still returns ids only.
--
-- EFFECT: no row, grant, owner or signature changes. Each distinct principal is
-- looked up once per call. Undo, on operator request only:
-- docs/runbooks/5054-undo.sql.

-- ─── 1. Contract v2 ─────────────────────────────────────────────────────────

-- The v1 region is 5033's, verbatim (a test compares them).
CREATE OR REPLACE FUNCTION public.episcience_assert_kernel_contract(p_version integer)
RETURNS void
LANGUAGE plpgsql
STABLE
SECURITY INVOKER
SET search_path = public, pg_temp
AS $fn$
BEGIN
    IF p_version IS NULL OR p_version NOT IN (1, 2) THEN
        RAISE EXCEPTION 'kernel contract: unknown contract version % (this database knows v1 and v2)',
            coalesce(p_version::text, 'NULL');
    END IF;
    -- >>> contract v1 checks
    -- The EpiGraph kernel objects EpiScience SQL may reference (tenancy
    -- contract v1, docs/tenancy-contract.md), plus the legacy EpiScience head
    -- (L1). Every item is present at kernel migration head 110. The first
    -- missing item RAISEs, naming it ("kernel contract v1: C<n> ..."), so a
    -- migration never half-applies on a kernel that drifted.
    --
    -- This region appears twice, verbatim: in the DO block that opens this
    -- migration (it runs before the function exists) and in
    -- public.episcience_assert_kernel_contract. A test compares the copies.
    -- Existence is checked before any privilege: the has_*_privilege
    -- functions ERROR on a missing role or column instead of returning false.
    DECLARE
        v_role     text;
        v_name     text;
        v_col      text;
        v_rel      regclass;
        v_proc     regprocedure;
        v_head     bigint;
        v_ext_nsp  text;
        v_spec     text[];
    BEGIN
        -- C1: the kernel roles.
        FOREACH v_role IN ARRAY ARRAY['epigraph_app', 'epigraph_maintenance'] LOOP
            IF NOT EXISTS (SELECT 1 FROM pg_catalog.pg_roles r WHERE r.rolname = v_role) THEN
                RAISE EXCEPTION 'kernel contract v1: C1 failed: role % is missing', v_role
                    USING HINT = 'EpiScience needs the kernel tenancy roles (kernel migration head >= 110).';
            END IF;
        END LOOP;

        -- C2: the session functions, their result types, EXECUTE by epigraph_app.
        FOREACH v_spec SLICE 1 IN ARRAY ARRAY[
            ARRAY['epigraph_bypass',          'boolean'],
            ARRAY['epigraph_definer_bypass',  'boolean'],
            ARRAY['epigraph_session_groups',  'uuid[]'],
            ARRAY['epigraph_writable_groups', 'uuid[]'],
            ARRAY['epigraph_principal_id',    'uuid']
        ] LOOP
            v_proc := pg_catalog.to_regprocedure('public.' || v_spec[1] || '()');
            IF v_proc IS NULL THEN
                RAISE EXCEPTION 'kernel contract v1: C2 failed: function public.%() is missing', v_spec[1];
            END IF;
            IF pg_catalog.pg_get_function_result(v_proc) IS DISTINCT FROM v_spec[2] THEN
                RAISE EXCEPTION 'kernel contract v1: C2 failed: public.%() returns %, expected %',
                    v_spec[1], pg_catalog.pg_get_function_result(v_proc), v_spec[2];
            END IF;
            IF NOT pg_catalog.has_function_privilege('epigraph_app', v_proc, 'EXECUTE') THEN
                RAISE EXCEPTION 'kernel contract v1: C2 failed: epigraph_app cannot EXECUTE public.%()', v_spec[1];
            END IF;
        END LOOP;

        -- C3, C4, C5, C13: the kernel columns EpiScience reads or writes.
        FOREACH v_spec SLICE 1 IN ARRAY ARRAY[
            ARRAY['C3',  'groups',            'id'],
            ARRAY['C3',  'groups',            'kind'],
            ARRAY['C3',  'groups',            'did_key'],
            ARRAY['C3',  'groups',            'created_by_agent_id'],
            ARRAY['C3',  'group_memberships', 'group_id'],
            ARRAY['C3',  'group_memberships', 'agent_id'],
            ARRAY['C3',  'group_memberships', 'role'],
            ARRAY['C3',  'group_memberships', 'revoked_at'],
            ARRAY['C4',  'claims',            'id'],
            ARRAY['C4',  'claims',            'visibility'],
            ARRAY['C4',  'claims',            'owner_group_id'],
            ARRAY['C5',  'security_events',   'event_type'],
            ARRAY['C5',  'security_events',   'agent_id'],
            ARRAY['C5',  'security_events',   'success'],
            ARRAY['C5',  'security_events',   'details'],
            ARRAY['C13', 'agents',            'id'],
            ARRAY['C13', 'agents',            'public_key'],
            ARRAY['C13', 'agents',            'display_name']
        ] LOOP
            v_rel := pg_catalog.to_regclass('public.' || v_spec[2]);
            IF v_rel IS NULL THEN
                RAISE EXCEPTION 'kernel contract v1: % failed: table public.% is missing', v_spec[1], v_spec[2];
            END IF;
            IF NOT EXISTS (SELECT 1 FROM pg_catalog.pg_attribute a
                            WHERE a.attrelid = v_rel AND a.attname = v_spec[3]
                              AND a.attnum > 0 AND NOT a.attisdropped) THEN
                RAISE EXCEPTION 'kernel contract v1: % failed: column public.%.% is missing',
                    v_spec[1], v_spec[2], v_spec[3];
            END IF;
        END LOOP;

        -- C5: the maintenance role appends audit rows.
        IF NOT pg_catalog.has_table_privilege('epigraph_maintenance', 'public.security_events'::regclass, 'INSERT') THEN
            RAISE EXCEPTION 'kernel contract v1: C5 failed: epigraph_maintenance cannot INSERT into public.security_events';
        END IF;

        -- C6: the world and seed sentinel groups.
        IF NOT EXISTS (SELECT 1 FROM public.groups g
                        WHERE g.id = '00000000-0000-0000-0000-000000000000'::uuid AND g.kind = 'world') THEN
            RAISE EXCEPTION 'kernel contract v1: C6 failed: the world sentinel group is missing';
        END IF;
        IF NOT EXISTS (SELECT 1 FROM public.groups g
                        WHERE g.id = '00000000-0000-0000-0000-00000000dead'::uuid AND g.kind = 'seed') THEN
            RAISE EXCEPTION 'kernel contract v1: C6 failed: the seed sentinel group is missing';
        END IF;

        -- C7: the kernel ledger (read-only) is at head 110 or later. The head
        -- is taken over kernel-range versions only (below 5000, the floor of
        -- EpiScience's range), so a foreign row cannot raise it, and version
        -- 110 itself must be recorded as applied, so an out-of-range row
        -- below the floor cannot stand in for it either.
        v_rel := pg_catalog.to_regclass('public._sqlx_migrations');
        IF v_rel IS NULL THEN
            RAISE EXCEPTION 'kernel contract v1: C7 failed: the kernel ledger public._sqlx_migrations is missing';
        END IF;
        SELECT max(m.version) INTO v_head FROM public._sqlx_migrations m
         WHERE m.success AND m.version < 5000;
        IF v_head IS NULL OR v_head < 110 THEN
            RAISE EXCEPTION 'kernel contract v1: C7 failed: kernel migration head is %, contract v1 needs >= 110',
                coalesce(v_head::text, 'none')
                USING HINT = 'Run the kernel''s epigraph-migrate first.';
        END IF;
        IF NOT EXISTS (SELECT 1 FROM public._sqlx_migrations m WHERE m.version = 110 AND m.success) THEN
            RAISE EXCEPTION 'kernel contract v1: C7 failed: kernel migration 110 is not recorded as applied'
                USING HINT = 'Run the kernel''s epigraph-migrate first.';
        END IF;

        -- C8: the entity-type registration of syntheses (read-only).
        IF pg_catalog.to_regclass('public.entity_types') IS NULL
           OR NOT EXISTS (SELECT 1 FROM public.entity_types e
                           WHERE e.type_name = 'synthesis' AND e.table_name = 'syntheses') THEN
            RAISE EXCEPTION 'kernel contract v1: C8 failed: public.entity_types has no synthesis -> syntheses row';
        END IF;

        -- C9: pgvector, in schema public (5032 qualifies its types as public.vector).
        SELECT n.nspname INTO v_ext_nsp
          FROM pg_catalog.pg_extension x
          JOIN pg_catalog.pg_namespace n ON n.oid = x.extnamespace
         WHERE x.extname = 'vector';
        IF v_ext_nsp IS DISTINCT FROM 'public' THEN
            RAISE EXCEPTION 'kernel contract v1: C9 failed: extension vector is in schema %, expected public',
                coalesce(v_ext_nsp, '(not installed)');
        END IF;

        -- C10: the maintenance role reads claims and groups.
        FOREACH v_name IN ARRAY ARRAY['claims', 'groups', 'group_memberships'] LOOP
            IF NOT pg_catalog.has_table_privilege('epigraph_maintenance', ('public.' || v_name)::regclass, 'SELECT') THEN
                RAISE EXCEPTION 'kernel contract v1: C10 failed: epigraph_maintenance cannot SELECT public.%', v_name;
            END IF;
        END LOOP;

        -- C11: the application role inserts claims, edges and events.
        FOREACH v_name IN ARRAY ARRAY['claims', 'edges', 'events'] LOOP
            v_rel := pg_catalog.to_regclass('public.' || v_name);
            IF v_rel IS NULL THEN
                RAISE EXCEPTION 'kernel contract v1: C11 failed: table public.% is missing', v_name;
            END IF;
            IF NOT pg_catalog.has_table_privilege('epigraph_app', v_rel, 'INSERT') THEN
                RAISE EXCEPTION 'kernel contract v1: C11 failed: epigraph_app cannot INSERT into public.%', v_name;
            END IF;
        END LOOP;

        -- C12: the viewer-resolve and parity-refusal functions.
        FOREACH v_name IN ARRAY ARRAY['epigraph_live_memberships', 'epigraph_operator_of_author'] LOOP
            v_proc := pg_catalog.to_regprocedure('public.' || v_name || '(uuid)');
            IF v_proc IS NULL THEN
                RAISE EXCEPTION 'kernel contract v1: C12 failed: function public.%(uuid) is missing', v_name;
            END IF;
            IF NOT pg_catalog.has_function_privilege('epigraph_app', v_proc, 'EXECUTE') THEN
                RAISE EXCEPTION 'kernel contract v1: C12 failed: epigraph_app cannot EXECUTE public.%(uuid)', v_name;
            END IF;
        END LOOP;

        -- C13: the application role reads the agent columns countersign
        -- verification and export need (the columns were checked above).
        FOREACH v_col IN ARRAY ARRAY['id', 'public_key', 'display_name'] LOOP
            IF NOT pg_catalog.has_column_privilege('epigraph_app', 'public.agents'::regclass, v_col, 'SELECT') THEN
                RAISE EXCEPTION 'kernel contract v1: C13 failed: epigraph_app cannot SELECT public.agents.%', v_col;
            END IF;
        END LOOP;

        -- C14: event publishing draws from the graph-version sequence.
        v_rel := pg_catalog.to_regclass('public.events_graph_version_seq');
        IF v_rel IS NULL THEN
            RAISE EXCEPTION 'kernel contract v1: C14 failed: sequence public.events_graph_version_seq is missing';
        END IF;
        IF NOT pg_catalog.has_sequence_privilege('epigraph_app', v_rel, 'USAGE') THEN
            RAISE EXCEPTION 'kernel contract v1: C14 failed: epigraph_app has no USAGE on public.events_graph_version_seq';
        END IF;

        -- L1: the legacy EpiScience head (5032, or the adopted hand-applied files).
        v_rel := pg_catalog.to_regclass('public.syntheses');
        IF v_rel IS NULL OR NOT EXISTS (SELECT 1 FROM pg_catalog.pg_attribute a
                                         WHERE a.attrelid = v_rel AND a.attname = 'autonomy_level'
                                           AND a.attnum > 0 AND NOT a.attisdropped) THEN
            RAISE EXCEPTION 'kernel contract v1: L1 failed: public.syntheses.autonomy_level is missing (the EpiScience legacy head)'
                USING HINT = 'Adopt or run 5032 first.';
        END IF;
    END;
    -- <<< contract v1 checks
    IF p_version >= 2 THEN
        -- C20: the live-membership read for an agent that is not the session's
        -- principal, EXECUTE-able by the owner of EpiScience's definers.
        DECLARE
            v_proc regprocedure := pg_catalog.to_regprocedure('public.epigraph_live_memberships_unbound(uuid)');
        BEGIN
            IF v_proc IS NULL THEN
                RAISE EXCEPTION 'kernel contract v2: C20 failed: function public.epigraph_live_memberships_unbound(uuid) is missing'
                    USING HINT = 'EpiScience needs kernel migration 236 or later.';
            END IF;
            IF pg_catalog.pg_get_function_result(v_proc) IS DISTINCT FROM 'TABLE(group_id uuid, role text)' THEN
                RAISE EXCEPTION 'kernel contract v2: C20 failed: public.epigraph_live_memberships_unbound(uuid) returns %, expected TABLE(group_id uuid, role text)',
                    pg_catalog.pg_get_function_result(v_proc);
            END IF;
            IF NOT pg_catalog.has_function_privilege('epigraph_maintenance', v_proc, 'EXECUTE') THEN
                RAISE EXCEPTION 'kernel contract v2: C20 failed: epigraph_maintenance cannot EXECUTE public.epigraph_live_memberships_unbound(uuid)';
            END IF;
        END;
    END IF;
END
$fn$;

SELECT public.episcience_assert_kernel_contract(2);

-- ─── 2. The worklist ────────────────────────────────────────────────────────

-- As 5037, with the write test on the kernel's live memberships.
CREATE OR REPLACE FUNCTION public.episcience_owner_worklist(p_kind text, p_limit integer)
RETURNS TABLE (synthesis_id uuid, principal_id uuid)
LANGUAGE plpgsql STABLE SECURITY DEFINER
SET search_path = public, pg_temp AS $fn$
#variable_conflict use_column
BEGIN
    IF p_limit IS NULL OR p_limit < 1 OR p_limit > 1000 THEN
        RAISE EXCEPTION 'episcience worklist: the limit must be between 1 and 1000' USING ERRCODE = '22023';
    END IF;
    IF p_kind = 'stage6_pending' THEN
        RETURN QUERY
        WITH due AS MATERIALIZED (
            SELECT s.id, s.owner_group_id, s.completed_at, j.principal_id AS principal_id
              FROM syntheses s
              JOIN synthesis_jobs j ON j.id = s.id
             WHERE s.status = 'complete'
               AND s.visibility = 'public'
               AND EXISTS (SELECT 1 FROM synthesis_provo_edges pe
                            WHERE pe.synthesis_id = s.id
                              AND pe.written_at IS NULL
                              AND pe.deferred_reason IS NULL
                              AND pe.attempt_count < 10)
        ), writes AS MATERIALIZED (
            SELECT p.principal_id, gm.group_id
              FROM (SELECT DISTINCT d.principal_id FROM due d) p
             CROSS JOIN LATERAL public.epigraph_live_memberships_unbound(p.principal_id) gm
             WHERE gm.role IN ('admin', 'writer')
        )
        SELECT d.id, d.principal_id
          FROM due d
         WHERE EXISTS (SELECT 1 FROM writes w
                        WHERE w.group_id = d.owner_group_id
                          AND w.principal_id = d.principal_id)
         ORDER BY d.completed_at, d.id
         LIMIT p_limit;
    ELSIF p_kind = 'staleness_check' THEN
        RETURN QUERY
        WITH due AS MATERIALIZED (
            SELECT s.id, s.owner_group_id, s.staleness_checked_at, j.principal_id AS principal_id
              FROM syntheses s
              JOIN synthesis_jobs j ON j.id = s.id
             WHERE s.status = 'complete'
               AND s.stale_since IS NULL
               AND (s.staleness_checked_at IS NULL
                    OR s.staleness_checked_at < now() - interval '15 minutes')
        ), writes AS MATERIALIZED (
            SELECT p.principal_id, gm.group_id
              FROM (SELECT DISTINCT d.principal_id FROM due d) p
             CROSS JOIN LATERAL public.epigraph_live_memberships_unbound(p.principal_id) gm
             WHERE gm.role IN ('admin', 'writer')
        )
        SELECT d.id, d.principal_id
          FROM due d
         WHERE EXISTS (SELECT 1 FROM writes w
                        WHERE w.group_id = d.owner_group_id
                          AND w.principal_id = d.principal_id)
         ORDER BY d.staleness_checked_at NULLS FIRST, d.id
         LIMIT p_limit;
    ELSE
        RAISE EXCEPTION 'episcience worklist: unknown kind %', p_kind USING ERRCODE = '22023';
    END IF;
END $fn$;
