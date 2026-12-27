-- docs/runbooks/label-unsigned-observations-undo.sql -- takes back the
-- `legacy-unsigned` labels that label-unsigned-observations.sql wrote.
--
-- NOT a migration, and run ONLY on the operator's request, as the migration
-- owner:
--
--   psql "$DSN" -X -v ON_ERROR_STOP=1 -f docs/runbooks/label-unsigned-observations-undo.sql
--
-- It reads the claim ids from the `security_events` rows the applies wrote,
-- and removes the label from exactly those claims. A claim that carried the
-- label before an apply is not in them and keeps it. The undo writes a
-- `security_events` row of its own naming the applies it took back, so a
-- second run finds nothing to undo. Label changes made since by anyone else
-- are kept.

BEGIN;
SET LOCAL lock_timeout = '3s';

DO $undo$
DECLARE
    v_events uuid[];
    v_ids    uuid[];
    v_n      bigint;
BEGIN
    IF NOT (public.epigraph_bypass()
            OR EXISTS (SELECT 1 FROM pg_catalog.pg_roles r
                        WHERE r.rolname = current_user AND (r.rolsuper OR r.rolbypassrls))) THEN
        RAISE EXCEPTION 'this session cannot see every claim (row security); run as the migration owner in a kernel maintenance, superuser or BYPASSRLS session'
            USING ERRCODE = '42501';
    END IF;

    SELECT array_agg(a.id ORDER BY a.id) INTO v_events
      FROM public.security_events a
     WHERE a.event_type = 'episcience.maint.label_unsigned_observations'
       AND NOT EXISTS (SELECT 1 FROM public.security_events u
                        WHERE u.event_type = 'episcience.maint.unlabel_unsigned_observations'
                          AND u.details -> 'undoes' ? a.id::text);
    IF v_events IS NULL THEN
        RAISE NOTICE 'no apply to undo';
        RETURN;
    END IF;
    SELECT array_agg(DISTINCT x.id::uuid) INTO v_ids
      FROM public.security_events a
     CROSS JOIN LATERAL jsonb_array_elements_text(a.details -> 'claim_ids') AS x(id)
     WHERE a.id = ANY (v_events);

    PERFORM 1 FROM public.claims WHERE id = ANY (v_ids) ORDER BY id FOR UPDATE;
    UPDATE public.claims c
       SET labels = array_remove(c.labels, 'legacy-unsigned')
     WHERE c.id = ANY (v_ids) AND 'legacy-unsigned' = ANY (c.labels);
    GET DIAGNOSTICS v_n = ROW_COUNT;

    INSERT INTO public.security_events (event_type, agent_id, success, details)
    VALUES ('episcience.maint.unlabel_unsigned_observations', NULL, true,
            jsonb_build_object('label', 'legacy-unsigned', 'undoes', to_jsonb(v_events),
                               'claims', v_n));
    RAISE NOTICE 'label removed from % claims', v_n;
END $undo$;

COMMIT;
