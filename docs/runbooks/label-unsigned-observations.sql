-- docs/runbooks/label-unsigned-observations.sql -- count the observations
-- stored without a signature, and label their claims `legacy-unsigned`.
-- Backlog 52dec060. Undo: label-unsigned-observations-undo.sql.
--
-- NOT a migration, and an operator's step: run it only when the operator asks
-- for it. It is a DRY RUN unless the session sets the apply flag. Read the dry
-- run before applying what it reported:
--
--   1. psql "$DSN" -X -v ON_ERROR_STOP=1 -f docs/runbooks/label-unsigned-observations.sql
--   2. PGOPTIONS='-c observation_label.apply=on -c observation_label.census=<census from step 1>' \
--        psql "$DSN" -X -v ON_ERROR_STOP=1 -f docs/runbooks/label-unsigned-observations.sql
--
-- $DSN is the migration owner's. `claims` and `sample_claims` have FORCE ROW
-- LEVEL SECURITY, so any other session would count only the rows it may read;
-- such a session is refused. An apply is refused, with nothing written, unless
-- the census it is given is the one it computes: one without a dry run, or
-- after the set changed.
--
-- WHICH CLAIMS. Every `sample_claims` row was written by recording an
-- observation. Until observations were signed, that stored the claim with no
-- signature and no evidence row, in one transaction with the link. A claim
-- linked to a sample and unsigned is therefore one of:
--   * written by the observation: created within a minute of its first link.
--     These are labelled, retired ones included;
--   * reused: already stored, unsigned, when it was first linked (the kernel
--     keeps one claim per content). It was written by something else, so it is
--     counted and left alone.
-- An observation whose link is gone (its sample was deleted) cannot be told
-- from any other claim and is not counted.
--
-- WHAT AN APPLY WRITES, in one transaction: the label on each of those claims
-- that does not carry it (`updated_at` moves with it, as on any label change),
-- and one `security_events` row with their ids, which the undo reads. It signs
-- nothing and changes no content, truth value, author, visibility or evidence:
-- a signature made now would not show who recorded the observation then.
--
-- OUTPUT: one table of counts. No claim text, id or name is printed.

BEGIN;
SET LOCAL lock_timeout = '3s';

DO $guard$
DECLARE
    v_apply text := coalesce(nullif(current_setting('observation_label.apply', true), ''), 'off');
BEGIN
    IF NOT (public.epigraph_bypass()
            OR EXISTS (SELECT 1 FROM pg_catalog.pg_roles r
                        WHERE r.rolname = current_user AND (r.rolsuper OR r.rolbypassrls))) THEN
        RAISE EXCEPTION 'this session cannot see every claim (row security); run as the migration owner in a kernel maintenance, superuser or BYPASSRLS session'
            USING ERRCODE = '42501';
    END IF;
    IF v_apply NOT IN ('on', 'off') THEN
        RAISE EXCEPTION 'observation_label.apply must be on or off, not %', v_apply
            USING ERRCODE = '22023';
    END IF;
END $guard$;

CREATE TEMP TABLE observation_claims ON COMMIT DROP AS
SELECT c.id,
       c.agent_id,
       c.created_at,
       c.visibility::text AS visibility,
       coalesce(c.is_current, true) AS is_current,
       c.signature IS NOT NULL AS signed,
       c.created_at >= l.first_link - interval '1 minute' AS by_observation,
       'legacy-unsigned' = ANY (c.labels) AS labelled,
       EXISTS (SELECT 1 FROM public.evidence e
                WHERE e.claim_id = c.id AND e.signature IS NOT NULL) AS signed_evidence
  FROM (SELECT claim_id, min(created_at) AS first_link
          FROM public.sample_claims GROUP BY claim_id) l
  JOIN public.claims c ON c.id = l.claim_id;

CREATE TEMP TABLE observation_census ON COMMIT DROP AS
SELECT md5(coalesce(string_agg(id::text, ',' ORDER BY id), '')) AS census
  FROM observation_claims
 WHERE NOT signed AND by_observation AND NOT labelled;

DO $apply$
DECLARE
    v_given  text := coalesce(current_setting('observation_label.census', true), '');
    v_census text;
    v_ids    uuid[];
    v_done   uuid[];
BEGIN
    IF coalesce(nullif(current_setting('observation_label.apply', true), ''), 'off') <> 'on' THEN
        RETURN;
    END IF;
    SELECT census INTO v_census FROM observation_census;
    IF v_given <> v_census THEN
        RAISE EXCEPTION 'the census given is not the one computed now; nothing written. Run the dry run and read it first'
            USING ERRCODE = '55000';
    END IF;
    SELECT coalesce(array_agg(id ORDER BY id), '{}') INTO v_ids
      FROM observation_claims WHERE NOT signed AND by_observation AND NOT labelled;
    IF cardinality(v_ids) = 0 THEN
        RETURN;
    END IF;

    PERFORM 1 FROM public.claims WHERE id = ANY (v_ids) ORDER BY id FOR UPDATE;
    -- The label set as the kernel stores it: distinct and sorted.
    WITH done AS (
        UPDATE public.claims c
           SET labels = ARRAY(SELECT DISTINCT l
                                FROM unnest(c.labels || 'legacy-unsigned'::text) AS l ORDER BY l)
         WHERE c.id = ANY (v_ids)
           AND c.signature IS NULL
           AND NOT ('legacy-unsigned' = ANY (c.labels))
        RETURNING c.id)
    SELECT array_agg(id ORDER BY id) INTO v_done FROM done;
    IF v_done IS DISTINCT FROM v_ids THEN
        RAISE EXCEPTION 'a claim changed while it was being labelled; nothing written. Run the dry run again'
            USING ERRCODE = '40001';
    END IF;

    INSERT INTO public.security_events (event_type, agent_id, success, details)
    VALUES ('episcience.maint.label_unsigned_observations', NULL, true,
            jsonb_build_object('label', 'legacy-unsigned', 'census', v_census,
                               'claim_ids', to_jsonb(v_ids)));
END $apply$;

SELECT r.measure, r.value
  FROM (SELECT count(*) FILTER (WHERE signed) AS signed,
               count(*) FILTER (WHERE NOT signed) AS unsigned,
               count(*) FILTER (WHERE NOT signed AND NOT by_observation) AS reused,
               count(*) FILTER (WHERE NOT signed AND by_observation) AS old,
               count(*) FILTER (WHERE NOT signed AND by_observation AND visibility = 'public') AS old_public,
               count(*) FILTER (WHERE NOT signed AND by_observation AND visibility <> 'public') AS old_group,
               count(*) FILTER (WHERE NOT signed AND by_observation AND NOT is_current) AS old_retired,
               count(*) FILTER (WHERE NOT signed AND by_observation AND signed_evidence) AS old_evidence,
               count(DISTINCT agent_id) FILTER (WHERE NOT signed AND by_observation) AS old_authors,
               min(created_at) FILTER (WHERE NOT signed AND by_observation) AS old_first,
               max(created_at) FILTER (WHERE NOT signed AND by_observation) AS old_last,
               count(*) FILTER (WHERE NOT signed AND by_observation AND labelled) AS labelled,
               count(*) FILTER (WHERE NOT signed AND by_observation AND NOT labelled) AS pending
          FROM observation_claims) n
 CROSS JOIN observation_census f
 CROSS JOIN (SELECT coalesce(nullif(current_setting('observation_label.apply', true), ''), 'off') = 'on' AS apply) m
 CROSS JOIN LATERAL (VALUES
    (1, 'mode', CASE WHEN m.apply THEN 'applied' ELSE 'dry run' END),
    (2, 'observation links', (SELECT count(*) FROM public.sample_claims)::text),
    (3, 'claims signed', n.signed::text),
    (4, 'claims unsigned', n.unsigned::text),
    (5, 'unsigned, reused (left alone)', n.reused::text),
    (6, 'unsigned, written by an observation', n.old::text),
    (7, '  public', n.old_public::text),
    (8, '  group', n.old_group::text),
    (9, '  retired', n.old_retired::text),
    (10, '  with signed evidence added since', n.old_evidence::text),
    (11, '  authors', n.old_authors::text),
    (12, '  first recorded', coalesce(n.old_first::text, '-')),
    (13, '  last recorded', coalesce(n.old_last::text, '-')),
    (14, '  labelled before this run', n.labelled::text),
    (15, CASE WHEN m.apply THEN '  labelled by this run' ELSE '  to label' END, n.pending::text),
    (16, 'census', f.census)) AS r(ord, measure, value)
 ORDER BY r.ord;

COMMIT;
