SELECT public.episcience_assert_kernel_contract(2);
SET LOCAL lock_timeout = '5s';

-- The lock timeout: the new column and trigger on `protocols`, the new trigger
-- on `samples`, and the foreign keys to `workflows` and `experiments` take locks
-- that wait for running writers. On a busy database the migration gives up after
-- 5 s with nothing applied (re-run it) instead of queueing every write behind it.

-- 5056_kernel_contract_v3.sql -- kernel contract v3, first slice: a protocol
-- names the workflow it presents, and a run names the samples it used.
--
-- WHAT:
--   1. the contract assertion knows v3 as well: v2 (C20 included), plus C16 (the
--      kernel's workflows) and C18 (its experiments, which are the runs);
--   2. C16: protocols.workflow_id -> workflows, ON DELETE CASCADE. A protocol is
--      never shown more widely than its workflow: a group workflow takes only a
--      group protocol of its own group, and a protocol is readable only while
--      its workflow is;
--   3. C18: run_samples, the samples a run consumed, produced or measured,
--      ON DELETE CASCADE from both sides. The pair is the sample's; the link is
--      readable only while the run's hypothesis claim is.
--
-- WHY: no EpiScience row may stop the kernel from deleting its own row, so both
-- foreign keys cascade. A protocol of a deleted workflow can have a later
-- version under another workflow. That version stays, so `supersedes` no longer
-- has a foreign key: the later version's content hash covers the id, and
-- clearing it would make the hash false. What the key held is held by triggers:
-- a version names an existing protocol when it is written (5052's guard), a
-- superseded protocol goes only together with its workflow, and no protocol
-- changes its id or takes one that a version still names.
--
-- NOT NULL is not set on workflow_id: the protocols already stored, and those
-- the application writes today, name no workflow. NULL means "not recorded".
--
-- EFFECT: no existing row changes and no application path writes the new column
-- or table yet. Undo, on operator request only: docs/runbooks/5056-undo.sql.

-- ─── 1. The contract ────────────────────────────────────────────────────────

-- As 5054, whose v1 and v2 checks are repeated verbatim (a test compares the
-- copies). Versions 1 and 2 stay callable: earlier migrations and binaries
-- assert them.
CREATE OR REPLACE FUNCTION public.episcience_assert_kernel_contract(p_version integer)
RETURNS void
LANGUAGE plpgsql
STABLE
SECURITY INVOKER
SET search_path = public, pg_temp
AS $fn$
BEGIN
    IF p_version IS NULL OR p_version NOT IN (1, 2, 3) THEN
        RAISE EXCEPTION 'kernel contract: unknown contract version % (this database knows v1, v2 and v3)',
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
    IF p_version >= 3 THEN
        -- >>> contract v3 checks
        -- What v3 adds to v2. A missing table is reported before any of its
        -- columns or privileges, which the inquiry functions need to exist.
        DECLARE
            v_rel  regclass;
            v_spec text[];
        BEGIN
            FOREACH v_spec SLICE 1 IN ARRAY ARRAY[
                ARRAY['C16', 'workflows'],
                ARRAY['C18', 'experiments']
            ] LOOP
                v_rel := pg_catalog.to_regclass('public.' || v_spec[2]);
                IF v_rel IS NULL THEN
                    RAISE EXCEPTION 'kernel contract v3: % failed: table public.% is missing', v_spec[1], v_spec[2];
                END IF;
                -- The foreign keys need a uuid id with a unique index of its own.
                IF NOT EXISTS (
                    SELECT 1 FROM pg_catalog.pg_index i
                      JOIN pg_catalog.pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = i.indkey[0]
                     WHERE i.indrelid = v_rel AND i.indisunique AND i.indisvalid AND i.indimmediate
                       AND i.indnkeyatts = 1 AND i.indpred IS NULL
                       AND a.attname = 'id' AND a.atttypid = 'pg_catalog.uuid'::pg_catalog.regtype) THEN
                    RAISE EXCEPTION 'kernel contract v3: % failed: public.%.id is not a unique uuid', v_spec[1], v_spec[2];
                END IF;
            END LOOP;

            -- What the read-through policies ask is answered by the kernel's own
            -- row security on the workflow and on the hypothesis claim.
            FOREACH v_spec SLICE 1 IN ARRAY ARRAY[
                ARRAY['C16', 'workflows'],
                ARRAY['C18', 'claims']
            ] LOOP
                IF NOT EXISTS (SELECT 1 FROM pg_catalog.pg_class c
                                WHERE c.oid = pg_catalog.to_regclass('public.' || v_spec[2]) AND c.relrowsecurity) THEN
                    RAISE EXCEPTION 'kernel contract v3: % failed: row security is not enabled on public.%',
                        v_spec[1], v_spec[2];
                END IF;
            END LOOP;

            FOREACH v_spec SLICE 1 IN ARRAY ARRAY[
                ARRAY['C16', 'workflows',   'owner_group_id', 'uuid'],
                ARRAY['C16', 'workflows',   'visibility',     NULL],
                ARRAY['C18', 'experiments', 'hypothesis_id',  'uuid']
            ] LOOP
                IF NOT EXISTS (
                    SELECT 1 FROM pg_catalog.pg_attribute a
                     WHERE a.attrelid = pg_catalog.to_regclass('public.' || v_spec[2]) AND a.attname = v_spec[3]
                       AND a.attnum > 0 AND NOT a.attisdropped
                       AND (v_spec[4] IS NULL OR a.atttypid = pg_catalog.to_regtype('pg_catalog.' || v_spec[4]))) THEN
                    RAISE EXCEPTION 'kernel contract v3: % failed: column public.%.% is missing%',
                        v_spec[1], v_spec[2], v_spec[3], coalesce(' or is not a ' || v_spec[4], '');
                END IF;
            END LOOP;

            -- SELECT for the policies and guards; UPDATE for the row locks
            -- episcience_lock_readable takes on a workflow and on a claim.
            FOREACH v_spec SLICE 1 IN ARRAY ARRAY[
                ARRAY['C16', 'epigraph_app',         'SELECT', 'workflows'],
                ARRAY['C16', 'epigraph_maintenance', 'SELECT', 'workflows'],
                ARRAY['C16', 'epigraph_maintenance', 'UPDATE', 'workflows'],
                ARRAY['C18', 'epigraph_app',         'SELECT', 'experiments'],
                ARRAY['C18', 'epigraph_maintenance', 'SELECT', 'experiments'],
                ARRAY['C18', 'epigraph_app',         'SELECT', 'claims'],
                ARRAY['C18', 'epigraph_maintenance', 'UPDATE', 'claims']
            ] LOOP
                IF NOT pg_catalog.has_table_privilege(v_spec[2]::name, 'public.' || v_spec[4], v_spec[3]) THEN
                    RAISE EXCEPTION 'kernel contract v3: % failed: % cannot % public.%',
                        v_spec[1], v_spec[2], v_spec[3], v_spec[4];
                END IF;
            END LOOP;
        END;
        -- <<< contract v3 checks
    END IF;
END
$fn$;

SELECT public.episcience_assert_kernel_contract(3);

-- ─── 2. C16: the workflow a protocol presents ───────────────────────────────

ALTER TABLE public.protocols
    ADD COLUMN workflow_id uuid REFERENCES public.workflows(id) ON DELETE CASCADE;
CREATE INDEX protocols_workflow_idx ON public.protocols USING btree (workflow_id)
    WHERE workflow_id IS NOT NULL;

-- As 5051, with the workflow. The owner and the EXECUTE grants are kept.
CREATE OR REPLACE FUNCTION public.episcience_lock_readable(p_kind text, p_id uuid)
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
    ELSIF p_kind = 'workflow' THEN
        PERFORM 1 FROM workflows w
          WHERE w.id = p_id AND (v_all OR w.visibility::text = 'public' OR w.owner_group_id = ANY (v_groups))
            FOR SHARE;
    ELSE
        RAISE EXCEPTION 'episcience lock: unknown kind %', p_kind USING ERRCODE = '22023';
    END IF;
END $fn$;

-- A group workflow takes only a group protocol of its own group. The lock makes
-- a change of the workflow's pair that is under way end first; the read after it
-- sees what that change left. The two refusals carry one message.
CREATE FUNCTION public.episcience_protocol_workflow_guard()
RETURNS trigger
LANGUAGE plpgsql SECURITY INVOKER
SET search_path = public, pg_temp AS $fn$
DECLARE
    v_vis   text;
    v_owner uuid;
BEGIN
    PERFORM public.episcience_lock_readable('workflow', NEW.workflow_id);
    SELECT w.visibility::text, w.owner_group_id INTO v_vis, v_owner
      FROM workflows w WHERE w.id = NEW.workflow_id;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'workflow % is not visible', NEW.workflow_id USING ERRCODE = '23503';
    END IF;
    IF v_vis = 'public' THEN
        RETURN NEW;
    END IF;
    IF NEW.owner_group_id IS DISTINCT FROM v_owner OR NEW.visibility IS DISTINCT FROM 'group' THEN
        RAISE EXCEPTION 'a group workflow takes only a group protocol of the workflow''s own group'
            USING ERRCODE = '42501';
    END IF;
    RETURN NEW;
END $fn$;

-- After tenancy_10_require, which settles the pair of a new version.
CREATE TRIGGER tenancy_20_workflow_guard BEFORE INSERT ON public.protocols
    FOR EACH ROW WHEN (NEW.workflow_id IS NOT NULL)
    EXECUTE FUNCTION public.episcience_protocol_workflow_guard();
-- Making a protocol narrower never runs the guard, so the maintenance sweep can
-- always do it, whatever the workflow's pair is by then.
CREATE TRIGGER tenancy_20_workflow_guard_update
    BEFORE UPDATE OF workflow_id, owner_group_id, visibility ON public.protocols
    FOR EACH ROW WHEN (NEW.workflow_id IS NOT NULL
                       AND (OLD.workflow_id IS DISTINCT FROM NEW.workflow_id
                            OR OLD.owner_group_id IS DISTINCT FROM NEW.owner_group_id
                            OR (OLD.visibility IS DISTINCT FROM NEW.visibility AND NEW.visibility = 'public')))
    EXECUTE FUNCTION public.episcience_protocol_workflow_guard();
-- The workflow is named at insert. The content hash does not cover it, so a
-- later change would not show; recording it on a stored row is maintenance work.
CREATE TRIGGER tenancy_12_workflow_pinned BEFORE UPDATE OF workflow_id ON public.protocols
    FOR EACH ROW WHEN (OLD.workflow_id IS DISTINCT FROM NEW.workflow_id)
    EXECUTE FUNCTION public.episcience_parent_pinned();

-- A workflow made narrower after the protocol was written hides the protocol at
-- once from everyone who can no longer read the workflow.
CREATE POLICY protocols_workflow_visible ON public.protocols AS RESTRICTIVE FOR ALL TO PUBLIC
    USING (
        (SELECT public.epigraph_bypass())
        OR (SELECT public.epigraph_definer_bypass())
        OR workflow_id IS NULL
        OR EXISTS (SELECT 1 FROM public.workflows w WHERE w.id = protocols.workflow_id))
    WITH CHECK (
        (SELECT public.epigraph_bypass())
        OR (SELECT public.epigraph_definer_bypass())
        OR workflow_id IS NULL
        OR EXISTS (SELECT 1 FROM public.workflows w WHERE w.id = protocols.workflow_id));

-- What the foreign key on `supersedes` held, except that a protocol may go with
-- its workflow while a later version stays: a superseded protocol is not
-- deleted by itself, a protocol's id never changes, and the id of a protocol
-- that is gone is not given to another while a version names it. The first and
-- the last are definers, because a later version can belong to a group the
-- caller does not read; the refusals name nothing.
--
-- Both read what is committed now. Above READ COMMITTED a transaction reads what
-- was committed when it began, and could miss a version, so there they refuse
-- (a foreign key reads past the snapshot; a trigger cannot). A delete that goes
-- with its workflow needs no such read and is never refused.
ALTER TABLE public.protocols DROP CONSTRAINT protocols_supersedes_fkey;

CREATE FUNCTION public.episcience_protocol_predecessor_kept()
RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER
SET search_path = public, pg_temp AS $fn$
BEGIN
    IF current_setting('transaction_isolation') IN ('repeatable read', 'serializable')
       AND EXISTS (SELECT 1 FROM gone g
                    WHERE g.workflow_id IS NULL
                       OR EXISTS (SELECT 1 FROM workflows w WHERE w.id = g.workflow_id)) THEN
        RAISE EXCEPTION 'a protocol is deleted by itself only in a READ COMMITTED transaction'
            USING ERRCODE = '0A000';
    END IF;
    IF EXISTS (SELECT 1 FROM gone g
                 JOIN protocols x ON x.supersedes = g.id
                WHERE g.workflow_id IS NULL
                   OR EXISTS (SELECT 1 FROM workflows w WHERE w.id = g.workflow_id)) THEN
        RAISE EXCEPTION 'a superseded protocol is deleted only with its workflow'
            USING ERRCODE = '23503';
    END IF;
    RETURN NULL;
END $fn$;
ALTER FUNCTION public.episcience_protocol_predecessor_kept() OWNER TO epigraph_maintenance;
REVOKE ALL ON FUNCTION public.episcience_protocol_predecessor_kept() FROM PUBLIC;

CREATE TRIGGER tenancy_80_predecessor_kept AFTER DELETE ON public.protocols
    REFERENCING OLD TABLE AS gone
    FOR EACH STATEMENT EXECUTE FUNCTION public.episcience_protocol_predecessor_kept();

-- One statement may write a protocol and its next version together.
CREATE FUNCTION public.episcience_protocol_id_unused()
RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER
SET search_path = public, pg_temp AS $fn$
BEGIN
    IF current_setting('transaction_isolation') IN ('repeatable read', 'serializable')
       AND EXISTS (SELECT 1 FROM fresh) THEN
        RAISE EXCEPTION 'a protocol is written only in a READ COMMITTED transaction'
            USING ERRCODE = '0A000';
    END IF;
    IF EXISTS (SELECT 1 FROM fresh n
                 JOIN protocols x ON x.supersedes = n.id
                WHERE NOT EXISTS (SELECT 1 FROM fresh f WHERE f.id = x.id)) THEN
        RAISE EXCEPTION 'this protocol id was used before' USING ERRCODE = '23505';
    END IF;
    RETURN NULL;
END $fn$;
ALTER FUNCTION public.episcience_protocol_id_unused() OWNER TO epigraph_maintenance;
REVOKE ALL ON FUNCTION public.episcience_protocol_id_unused() FROM PUBLIC;

CREATE TRIGGER tenancy_80_id_unused AFTER INSERT ON public.protocols
    REFERENCING NEW TABLE AS fresh
    FOR EACH STATEMENT EXECUTE FUNCTION public.episcience_protocol_id_unused();

CREATE FUNCTION public.episcience_protocol_id_fixed()
RETURNS trigger
LANGUAGE plpgsql SECURITY INVOKER
SET search_path = public, pg_temp AS $fn$
BEGIN
    RAISE EXCEPTION 'the id of a protocol does not change' USING ERRCODE = '23503';
END $fn$;
CREATE TRIGGER tenancy_12_id_fixed BEFORE UPDATE ON public.protocols
    FOR EACH ROW WHEN (OLD.id IS DISTINCT FROM NEW.id)
    EXECUTE FUNCTION public.episcience_protocol_id_fixed();

-- An insert is held by episcience_root_require_tenancy, which reads the
-- predecessor FOR SHARE and refuses a missing one. Only a privileged session may
-- change `supersedes` later (tenancy_12_parent_pinned), and it sees every row.
CREATE FUNCTION public.episcience_protocol_predecessor_exists()
RETURNS trigger
LANGUAGE plpgsql SECURITY INVOKER
SET search_path = public, pg_temp AS $fn$
BEGIN
    PERFORM 1 FROM protocols p WHERE p.id = NEW.supersedes FOR KEY SHARE;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'the superseded protocol does not exist' USING ERRCODE = '23503';
    END IF;
    RETURN NEW;
END $fn$;
CREATE TRIGGER tenancy_20_predecessor_exists BEFORE UPDATE OF supersedes ON public.protocols
    FOR EACH ROW WHEN (NEW.supersedes IS NOT NULL AND OLD.supersedes IS DISTINCT FROM NEW.supersedes)
    EXECUTE FUNCTION public.episcience_protocol_predecessor_exists();

-- ─── 3. C18: the samples of a run ───────────────────────────────────────────

-- One sample can have more than one role in a run. The owner's foreign key
-- cascades: the link has its sample's owner, and the sample's own key decides
-- whether that group can go.
CREATE TABLE public.run_samples (
    run_id uuid NOT NULL REFERENCES public.experiments(id) ON DELETE CASCADE,
    sample_id uuid NOT NULL REFERENCES public.samples(id) ON DELETE CASCADE,
    role text NOT NULL,
    created_at timestamp with time zone NOT NULL DEFAULT now(),
    owner_group_id uuid NOT NULL REFERENCES public.groups(id) ON DELETE CASCADE,
    visibility character varying(16) NOT NULL,
    CONSTRAINT run_samples_pkey PRIMARY KEY (run_id, sample_id, role),
    CONSTRAINT run_samples_role_known
        CHECK (role IN ('consumed', 'produced', 'measured')),
    CONSTRAINT run_samples_visibility_check
        CHECK (visibility IN ('public', 'group')),
    CONSTRAINT run_samples_group_needs_real_group
        CHECK (owner_group_id <> ALL (ARRAY['00000000-0000-0000-0000-000000000000',
                                            '00000000-0000-0000-0000-00000000dead']::uuid[]))
);

CREATE INDEX run_samples_sample_idx ON public.run_samples USING btree (sample_id);
CREATE INDEX run_samples_owner_group_idx ON public.run_samples USING btree (owner_group_id);

-- The kernel's default privileges give a new table to its application role;
-- start from nothing, as 5036 does.
REVOKE ALL ON public.run_samples FROM PUBLIC;
REVOKE ALL ON public.run_samples FROM epigraph_app;
REVOKE ALL ON public.run_samples FROM episcience_rw, episcience_queue, episcience_maint_ops;
GRANT SELECT, INSERT, UPDATE, DELETE ON public.run_samples TO episcience_rw;
GRANT SELECT, INSERT, UPDATE, DELETE ON public.run_samples TO epigraph_maintenance;

-- ─── Row security (the T-PUB class, plus run visibility) ────────────────────

ALTER TABLE public.run_samples ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.run_samples FORCE ROW LEVEL SECURITY;

CREATE POLICY run_samples_tenancy ON public.run_samples AS PERMISSIVE FOR ALL TO PUBLIC
    USING (
        (SELECT public.epigraph_bypass())
        OR (SELECT public.epigraph_definer_bypass())
        OR visibility = 'public'
        OR owner_group_id = ANY ((SELECT public.epigraph_session_groups())::uuid[]))
    WITH CHECK (
        (SELECT public.epigraph_bypass())
        OR (SELECT public.epigraph_definer_bypass())
        OR owner_group_id = ANY ((SELECT public.epigraph_writable_groups())::uuid[]));
CREATE POLICY run_samples_update_owner ON public.run_samples AS RESTRICTIVE FOR UPDATE TO PUBLIC
    USING (
        (SELECT public.epigraph_bypass())
        OR (SELECT public.epigraph_definer_bypass())
        OR owner_group_id = ANY ((SELECT public.epigraph_writable_groups())::uuid[]))
    WITH CHECK (
        (SELECT public.epigraph_bypass())
        OR (SELECT public.epigraph_definer_bypass())
        OR owner_group_id = ANY ((SELECT public.epigraph_writable_groups())::uuid[]));
CREATE POLICY run_samples_delete_owner ON public.run_samples AS RESTRICTIVE FOR DELETE TO PUBLIC
    USING (
        (SELECT public.epigraph_bypass())
        OR (SELECT public.epigraph_definer_bypass())
        OR owner_group_id = ANY ((SELECT public.epigraph_writable_groups())::uuid[]));
-- A run is as visible as the hypothesis claim it tests; from kernel migration
-- 426 on the run has its own pair, which is that claim's. A run without a
-- readable hypothesis shows no sample.
CREATE POLICY run_samples_run_visible ON public.run_samples AS RESTRICTIVE FOR ALL TO PUBLIC
    USING (
        (SELECT public.epigraph_bypass())
        OR (SELECT public.epigraph_definer_bypass())
        OR EXISTS (SELECT 1 FROM public.experiments e JOIN public.claims c ON c.id = e.hypothesis_id
                    WHERE e.id = run_samples.run_id))
    WITH CHECK (
        (SELECT public.epigraph_bypass())
        OR (SELECT public.epigraph_definer_bypass())
        OR EXISTS (SELECT 1 FROM public.experiments e JOIN public.claims c ON c.id = e.hypothesis_id
                    WHERE e.id = run_samples.run_id));

-- A run whose hypothesis is a group claim takes only a group sample of that
-- claim's own group. The claim is locked and then read, as in 5051.
CREATE FUNCTION public.episcience_run_sample_guard()
RETURNS trigger
LANGUAGE plpgsql SECURITY INVOKER
SET search_path = public, pg_temp AS $fn$
DECLARE
    v_claim uuid;
    v_vis   text;
    v_owner uuid;
BEGIN
    SELECT e.hypothesis_id INTO v_claim FROM experiments e WHERE e.id = NEW.run_id;
    PERFORM public.episcience_lock_readable('claim', v_claim);
    SELECT c.visibility::text, c.owner_group_id INTO v_vis, v_owner
      FROM claims c WHERE c.id = v_claim;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'run % is not visible', NEW.run_id USING ERRCODE = '23503';
    END IF;
    IF v_vis = 'public' THEN
        RETURN NEW;
    END IF;
    IF NEW.owner_group_id IS DISTINCT FROM v_owner OR NEW.visibility IS DISTINCT FROM 'group' THEN
        RAISE EXCEPTION 'a run of a group hypothesis takes only a group sample of the hypothesis''s own group'
            USING ERRCODE = '42501';
    END IF;
    RETURN NEW;
END $fn$;

CREATE TRIGGER tenancy_05_principal BEFORE INSERT OR UPDATE OR DELETE ON public.run_samples
    FOR EACH STATEMENT EXECUTE FUNCTION public.episcience_require_principal();
CREATE TRIGGER tenancy_10_inherit BEFORE INSERT ON public.run_samples
    FOR EACH ROW EXECUTE FUNCTION public.episcience_inherit_from_sample('sample_id');
CREATE TRIGGER tenancy_12_parent_pinned BEFORE UPDATE OF run_id, sample_id ON public.run_samples
    FOR EACH ROW WHEN (OLD.run_id IS DISTINCT FROM NEW.run_id OR OLD.sample_id IS DISTINCT FROM NEW.sample_id)
    EXECUTE FUNCTION public.episcience_parent_pinned();
CREATE TRIGGER tenancy_20_run_guard BEFORE INSERT ON public.run_samples
    FOR EACH ROW EXECUTE FUNCTION public.episcience_run_sample_guard();
CREATE TRIGGER tenancy_30_derived_pinned BEFORE UPDATE OF owner_group_id, visibility ON public.run_samples
    FOR EACH ROW EXECUTE FUNCTION public.episcience_derived_pinned();
CREATE TRIGGER tenancy_30_owner_immutable BEFORE UPDATE OF owner_group_id ON public.run_samples
    FOR EACH ROW EXECUTE FUNCTION public.episcience_owner_immutable();

-- The links follow their sample's pair, and a group sample linked to a run whose
-- hypothesis is not public is not made public: 5045's rule for blob links. A
-- definer, so a link whose run the caller cannot read is not left behind.
CREATE FUNCTION public.episcience_propagate_run_sample_tenancy()
RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER
SET search_path = public, pg_temp AS $fn$
DECLARE
    v_expected bigint;
    v_actual   bigint;
BEGIN
    IF NOT EXISTS (SELECT 1 FROM prev p JOIN changed c ON c.id = p.id
                    WHERE (c.owner_group_id, c.visibility) IS DISTINCT FROM (p.owner_group_id, p.visibility)) THEN
        RETURN NULL;
    END IF;

    IF EXISTS (SELECT 1 FROM run_samples x
                 JOIN changed c ON c.id = x.sample_id JOIN prev p ON p.id = c.id
                WHERE p.visibility = 'group' AND c.visibility = 'public'
                  AND NOT EXISTS (SELECT 1 FROM experiments e JOIN claims k ON k.id = e.hypothesis_id
                                   WHERE e.id = x.run_id AND k.visibility = 'public')) THEN
        RAISE EXCEPTION 'a sample linked to a run whose hypothesis is not public cannot be made public'
            USING ERRCODE = '42501';
    END IF;

    SELECT count(*) INTO v_expected FROM run_samples x
      JOIN changed c ON c.id = x.sample_id JOIN prev p ON p.id = c.id
     WHERE (c.owner_group_id, c.visibility) IS DISTINCT FROM (p.owner_group_id, p.visibility)
       AND (x.owner_group_id, x.visibility) IS DISTINCT FROM (c.owner_group_id, c.visibility);
    UPDATE run_samples x SET owner_group_id = c.owner_group_id, visibility = c.visibility
      FROM changed c JOIN prev p ON p.id = c.id
     WHERE x.sample_id = c.id
       AND (c.owner_group_id, c.visibility) IS DISTINCT FROM (p.owner_group_id, p.visibility)
       AND (x.owner_group_id, x.visibility) IS DISTINCT FROM (c.owner_group_id, c.visibility);
    GET DIAGNOSTICS v_actual = ROW_COUNT;
    IF v_actual <> v_expected THEN
        RAISE EXCEPTION 'propagation to run_samples: % expected, % updated', v_expected, v_actual;
    END IF;
    RETURN NULL;
END $fn$;
ALTER FUNCTION public.episcience_propagate_run_sample_tenancy() OWNER TO epigraph_maintenance;
REVOKE ALL ON FUNCTION public.episcience_propagate_run_sample_tenancy() FROM PUBLIC;

CREATE TRIGGER tenancy_91_propagate_runs AFTER UPDATE ON public.samples
    REFERENCING OLD TABLE AS prev NEW TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION public.episcience_propagate_run_sample_tenancy();
