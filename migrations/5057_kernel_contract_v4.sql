SELECT public.episcience_assert_kernel_contract(3);
SET LOCAL lock_timeout = '5s';

-- The lock timeout: the two new triggers on `protocols` take a lock that waits
-- for running writers. On a busy database the migration gives up after 5 s with
-- nothing applied (re-run it) instead of queueing every write behind it.

-- 5057_kernel_contract_v4.sql -- kernel contract v4, and the rest of what the
-- foreign key on `protocols.supersedes` held.
--
-- WHAT:
--   1. the contract assertion knows v4 as well: v3, plus what the workflow link
--      and the run links (5056) ask of the kernel and v3 does not name: row
--      security on `workflows` and `claims`, the type of the two columns the
--      guards compare, and the privileges on `claims`;
--   2. a protocol's id never changes, and the id of a protocol that is gone is
--      not given to another while a version still names it;
--   3. a protocol is written, and deleted by itself, only in a READ COMMITTED
--      transaction;
--   4. a protocol names only a workflow of its own group, a public one too.
--
-- WHY: 5056 dropped the foreign key, so that a protocol can go with its workflow
-- while a later version stays. The later version keeps the id of the one that is
-- gone, and its content hash covers that id; another protocol under the id would
-- be read as the predecessor.
--
-- EFFECT: no existing row changes or is checked. The services write protocols in
-- READ COMMITTED transactions and never change an id. Undo, on operator request
-- only: docs/runbooks/5057-undo.sql.

-- ─── 1. The contract ────────────────────────────────────────────────────────

-- As 5056, whose v1, v2 and v3 checks are repeated verbatim (a test compares the
-- copies). Versions 1, 2 and 3 stay callable: earlier migrations and binaries
-- assert them.
CREATE OR REPLACE FUNCTION public.episcience_assert_kernel_contract(p_version integer)
RETURNS void
LANGUAGE plpgsql
STABLE
SECURITY INVOKER
SET search_path = public, pg_temp
AS $fn$
BEGIN
    IF p_version IS NULL OR p_version NOT IN (1, 2, 3, 4) THEN
        RAISE EXCEPTION 'kernel contract: unknown contract version % (this database knows v1, v2, v3 and v4)',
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

            FOREACH v_spec SLICE 1 IN ARRAY ARRAY[
                ARRAY['C16', 'workflows',   'owner_group_id'],
                ARRAY['C16', 'workflows',   'visibility'],
                ARRAY['C18', 'experiments', 'hypothesis_id']
            ] LOOP
                IF NOT EXISTS (
                    SELECT 1 FROM pg_catalog.pg_attribute a
                     WHERE a.attrelid = pg_catalog.to_regclass('public.' || v_spec[2]) AND a.attname = v_spec[3]
                       AND a.attnum > 0 AND NOT a.attisdropped) THEN
                    RAISE EXCEPTION 'kernel contract v3: % failed: column public.%.% is missing',
                        v_spec[1], v_spec[2], v_spec[3];
                END IF;
            END LOOP;

            -- SELECT for the policies and guards; UPDATE for the row lock
            -- episcience_lock_readable takes on a workflow.
            FOREACH v_spec SLICE 1 IN ARRAY ARRAY[
                ARRAY['C16', 'epigraph_app',         'SELECT', 'workflows'],
                ARRAY['C16', 'epigraph_maintenance', 'SELECT', 'workflows'],
                ARRAY['C16', 'epigraph_maintenance', 'UPDATE', 'workflows'],
                ARRAY['C18', 'epigraph_app',         'SELECT', 'experiments'],
                ARRAY['C18', 'epigraph_maintenance', 'SELECT', 'experiments']
            ] LOOP
                IF NOT pg_catalog.has_table_privilege(v_spec[2]::name, 'public.' || v_spec[4], v_spec[3]) THEN
                    RAISE EXCEPTION 'kernel contract v3: % failed: % cannot % public.%',
                        v_spec[1], v_spec[2], v_spec[3], v_spec[4];
                END IF;
            END LOOP;
        END;
        -- <<< contract v3 checks
    END IF;
    IF p_version >= 4 THEN
        -- >>> contract v4 checks
        -- What v4 adds to v3, on the same two tables and on claims.
        DECLARE
            v_spec text[];
        BEGIN
            -- What the read-through policies ask is answered by the kernel's own
            -- row security on the workflow and on the hypothesis claim.
            FOREACH v_spec SLICE 1 IN ARRAY ARRAY[
                ARRAY['C16', 'workflows'],
                ARRAY['C18', 'claims']
            ] LOOP
                IF NOT EXISTS (SELECT 1 FROM pg_catalog.pg_class c
                                WHERE c.oid = pg_catalog.to_regclass('public.' || v_spec[2]) AND c.relrowsecurity) THEN
                    RAISE EXCEPTION 'kernel contract v4: % failed: row security is not enabled on public.%',
                        v_spec[1], v_spec[2];
                END IF;
            END LOOP;

            -- v3 checks that the two columns exist.
            FOREACH v_spec SLICE 1 IN ARRAY ARRAY[
                ARRAY['C16', 'workflows',   'owner_group_id'],
                ARRAY['C18', 'experiments', 'hypothesis_id']
            ] LOOP
                IF NOT EXISTS (
                    SELECT 1 FROM pg_catalog.pg_attribute a
                     WHERE a.attrelid = pg_catalog.to_regclass('public.' || v_spec[2]) AND a.attname = v_spec[3]
                       AND a.attnum > 0 AND NOT a.attisdropped
                       AND a.atttypid = 'pg_catalog.uuid'::pg_catalog.regtype) THEN
                    RAISE EXCEPTION 'kernel contract v4: % failed: column public.%.% is not a uuid',
                        v_spec[1], v_spec[2], v_spec[3];
                END IF;
            END LOOP;

            -- SELECT for the read-through policy; UPDATE for the row lock
            -- episcience_lock_readable takes on a claim.
            FOREACH v_spec SLICE 1 IN ARRAY ARRAY[
                ARRAY['C18', 'epigraph_app',         'SELECT', 'claims'],
                ARRAY['C18', 'epigraph_maintenance', 'UPDATE', 'claims']
            ] LOOP
                IF NOT pg_catalog.has_table_privilege(v_spec[2]::name, 'public.' || v_spec[4], v_spec[3]) THEN
                    RAISE EXCEPTION 'kernel contract v4: % failed: % cannot % public.%',
                        v_spec[1], v_spec[2], v_spec[3], v_spec[4];
                END IF;
            END LOOP;
        END;
        -- <<< contract v4 checks
    END IF;
END
$fn$;

SELECT public.episcience_assert_kernel_contract(4);

-- ─── 2. The predecessor of a protocol ───────────────────────────────────────

-- The guard of 5056 on a delete and the new one on an insert are definers,
-- because a later version can belong to a group the caller does not read; the
-- refusals name nothing.
--
-- Both read what is committed now. Above READ COMMITTED a transaction reads what
-- was committed when it began, and could miss a version, so there they refuse
-- (a foreign key reads past the snapshot; a trigger cannot). A delete that goes
-- with its workflow needs no such read and is never refused.

-- As 5056, with the refusal above READ COMMITTED. The owner and the revoked
-- EXECUTE are kept.
CREATE OR REPLACE FUNCTION public.episcience_protocol_predecessor_kept()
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

-- ─── 3. The workflow of a protocol ──────────────────────────────────────────

-- As 5056, but a public workflow too is named only by its own group's protocols.
-- A workflow the writer cannot read is still refused first, as one that does not
-- exist. The triggers of 5056 run it, so a protocol stored before keeps the
-- workflow it names; docs/runbooks/5057-protocol-owners.sql lists those of
-- another group.
CREATE OR REPLACE FUNCTION public.episcience_protocol_workflow_guard()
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
    IF NEW.owner_group_id IS DISTINCT FROM v_owner THEN
        RAISE EXCEPTION 'a protocol names only a workflow of its own group' USING ERRCODE = '42501';
    END IF;
    IF v_vis IS DISTINCT FROM 'public' AND NEW.visibility IS DISTINCT FROM 'group' THEN
        RAISE EXCEPTION 'a group workflow takes only a group protocol' USING ERRCODE = '42501';
    END IF;
    RETURN NEW;
END $fn$;
