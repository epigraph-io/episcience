SELECT public.episcience_assert_kernel_contract(1);
SET LOCAL lock_timeout = '5s';

-- The lock timeout: the new trigger on `blobs` and the foreign keys to
-- `blobs`, `claims`, `agents` and `groups` take locks that wait for running
-- writers. On a busy database the migration gives up after 5 s with nothing
-- applied (re-run it) instead of queueing every write behind it.

-- 5045_blob_claims.sql -- typed links from a stored file to an existing claim.
--
-- WHAT: one table, `public.blob_claims`: a blob (a figure image, a data file)
-- illustrates a claim, is the figure a claim describes, or holds the data
-- behind it. A link carries the figure label, the page and bounding box or the
-- URL the file was taken from, and the SHA-256 of the source bytes (the blob
-- itself keeps the BLAKE3 content hash). No claim is created or changed.
--
-- WHY: a blob could be tied to a sample only, so a figure of an ingested paper
-- could not be attached to the caption claim or paragraph it belongs to.
--
-- TENANCY: a link is derived from its blob and guarded by its claim, as
-- `sample_claims` is by its sample and its claim:
--   * the pair (owner_group_id, visibility) is always the blob's;
--   * a public claim takes a link from any blob its writer may write;
--   * a group claim takes a link only from a group blob of the claim's own
--     group, so a link never tells anyone outside the group that it exists;
--   * a link is readable only while both the link's pair and the claim are;
--   * a later change of the blob's pair is propagated to its links, and a
--     group blob linked to a claim that is not public is not made public.
--
-- EFFECT: no existing row changes. Undo, on operator request only:
-- docs/runbooks/5045-undo.sql (refuses while a link exists).
CREATE TABLE public.blob_claims (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    blob_id uuid NOT NULL REFERENCES public.blobs(id) ON DELETE CASCADE,
    claim_id uuid NOT NULL REFERENCES public.claims(id) ON DELETE CASCADE,
    relation text NOT NULL,
    figure_label text,
    source_page integer,
    bounding_box double precision[],
    source_url text,
    source_sha256 bytea,
    attached_by uuid NOT NULL REFERENCES public.agents(id) ON DELETE RESTRICT,
    created_at timestamp with time zone NOT NULL DEFAULT now(),
    owner_group_id uuid NOT NULL REFERENCES public.groups(id) ON DELETE RESTRICT,
    visibility character varying(16) NOT NULL,
    CONSTRAINT blob_claims_one_link_per_relation UNIQUE (blob_id, claim_id, relation),
    CONSTRAINT blob_claims_relation_known
        CHECK (relation IN ('illustrates', 'is_figure_for', 'data_for')),
    CONSTRAINT blob_claims_figure_label_shape
        CHECK (figure_label IS NULL OR length(figure_label) BETWEEN 1 AND 200),
    CONSTRAINT blob_claims_source_page_positive
        CHECK (source_page IS NULL OR source_page > 0),
    CONSTRAINT blob_claims_bounding_box_shape
        CHECK (bounding_box IS NULL
               OR (array_ndims(bounding_box) = 1
                   AND cardinality(bounding_box) = 4
                   AND array_position(bounding_box, NULL) IS NULL)),
    CONSTRAINT blob_claims_source_url_shape
        CHECK (source_url IS NULL
               OR (length(source_url) <= 2048
                   AND source_url ~ '^https?://[^[:space:][:cntrl:]]+$')),
    CONSTRAINT blob_claims_source_sha256_length
        CHECK (source_sha256 IS NULL OR octet_length(source_sha256) = 32),
    CONSTRAINT blob_claims_visibility_check
        CHECK (visibility IN ('public', 'group')),
    CONSTRAINT blob_claims_group_needs_real_group
        CHECK (owner_group_id <> ALL (ARRAY['00000000-0000-0000-0000-000000000000',
                                            '00000000-0000-0000-0000-00000000dead']::uuid[]))
);

CREATE INDEX blob_claims_claim_idx ON public.blob_claims USING btree (claim_id);
CREATE INDEX blob_claims_owner_group_idx ON public.blob_claims USING btree (owner_group_id);

-- ─── Privileges ─────────────────────────────────────────────────────────────
-- The kernel's default privileges give a new table to its application role;
-- start from nothing, as 5036 does.

REVOKE ALL ON public.blob_claims FROM PUBLIC;
REVOKE ALL ON public.blob_claims FROM epigraph_app;
REVOKE ALL ON public.blob_claims FROM episcience_rw, episcience_queue, episcience_maint_ops;
GRANT SELECT, INSERT, UPDATE, DELETE ON public.blob_claims TO episcience_rw;
GRANT SELECT, INSERT, UPDATE, DELETE ON public.blob_claims TO epigraph_maintenance;

-- ─── Row security (the T-PUB class, plus claim visibility) ──────────────────

ALTER TABLE public.blob_claims ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.blob_claims FORCE ROW LEVEL SECURITY;

CREATE POLICY blob_claims_tenancy ON public.blob_claims AS PERMISSIVE FOR ALL TO PUBLIC
    USING (
        (SELECT public.epigraph_bypass())
        OR (SELECT public.epigraph_definer_bypass())
        OR visibility = 'public'
        OR owner_group_id = ANY ((SELECT public.epigraph_session_groups())::uuid[]))
    WITH CHECK (
        (SELECT public.epigraph_bypass())
        OR (SELECT public.epigraph_definer_bypass())
        OR owner_group_id = ANY ((SELECT public.epigraph_writable_groups())::uuid[]));
CREATE POLICY blob_claims_update_owner ON public.blob_claims AS RESTRICTIVE FOR UPDATE TO PUBLIC
    USING (
        (SELECT public.epigraph_bypass())
        OR (SELECT public.epigraph_definer_bypass())
        OR owner_group_id = ANY ((SELECT public.epigraph_writable_groups())::uuid[]))
    WITH CHECK (
        (SELECT public.epigraph_bypass())
        OR (SELECT public.epigraph_definer_bypass())
        OR owner_group_id = ANY ((SELECT public.epigraph_writable_groups())::uuid[]));
CREATE POLICY blob_claims_delete_owner ON public.blob_claims AS RESTRICTIVE FOR DELETE TO PUBLIC
    USING (
        (SELECT public.epigraph_bypass())
        OR (SELECT public.epigraph_definer_bypass())
        OR owner_group_id = ANY ((SELECT public.epigraph_writable_groups())::uuid[]));
CREATE POLICY blob_claims_claim_visible ON public.blob_claims AS RESTRICTIVE FOR ALL TO PUBLIC
    USING (
        (SELECT public.epigraph_bypass())
        OR (SELECT public.epigraph_definer_bypass())
        OR EXISTS (SELECT 1 FROM public.claims c WHERE c.id = blob_claims.claim_id))
    WITH CHECK (
        (SELECT public.epigraph_bypass())
        OR (SELECT public.epigraph_definer_bypass())
        OR EXISTS (SELECT 1 FROM public.claims c WHERE c.id = blob_claims.claim_id));

-- ─── Row guards ─────────────────────────────────────────────────────────────

-- A link's pair is its blob's, whatever the statement declared. FOR SHARE: a
-- change of the blob's pair that is under way is waited for, and none starts
-- until the link commits, when the propagation below sees it. A plain read
-- could copy a pair that is about to change, and leave a public blob on a
-- group claim. The lock needs what linking needs, write access to the blob.
CREATE FUNCTION public.episcience_inherit_from_blob()
RETURNS trigger
LANGUAGE plpgsql SECURITY INVOKER
SET search_path = public, pg_temp AS $fn$
DECLARE
    v_owner uuid;
    v_vis   text;
BEGIN
    SELECT p.owner_group_id, p.visibility INTO v_owner, v_vis
      FROM blobs p WHERE p.id = NEW.blob_id FOR SHARE;
    IF NOT FOUND THEN
        -- Missing, or visible but not writable. For the second, copy the pair
        -- unlocked: the policy above then refuses the row.
        SELECT p.owner_group_id, p.visibility INTO v_owner, v_vis
          FROM blobs p WHERE p.id = NEW.blob_id;
    END IF;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'blob % is not visible', NEW.blob_id USING ERRCODE = '23503';
    END IF;
    NEW.owner_group_id := v_owner;
    NEW.visibility := v_vis;
    RETURN NEW;
END $fn$;

-- A group claim takes a link only from a group blob of its own group. Both
-- refusals carry one message, so neither tells a caller more than the other.
CREATE FUNCTION public.episcience_blob_claim_guard()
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

CREATE TRIGGER tenancy_05_principal BEFORE INSERT OR UPDATE OR DELETE ON public.blob_claims
    FOR EACH STATEMENT EXECUTE FUNCTION public.episcience_require_principal();
CREATE TRIGGER tenancy_10_inherit BEFORE INSERT ON public.blob_claims
    FOR EACH ROW EXECUTE FUNCTION public.episcience_inherit_from_blob();
CREATE TRIGGER tenancy_12_parent_pinned BEFORE UPDATE OF blob_id, claim_id ON public.blob_claims
    FOR EACH ROW WHEN (OLD.blob_id IS DISTINCT FROM NEW.blob_id OR OLD.claim_id IS DISTINCT FROM NEW.claim_id)
    EXECUTE FUNCTION public.episcience_parent_pinned();
CREATE TRIGGER tenancy_15_author BEFORE INSERT OR UPDATE OF attached_by ON public.blob_claims
    FOR EACH ROW EXECUTE FUNCTION public.episcience_author_is_principal('attached_by');
CREATE TRIGGER tenancy_20_claim_guard BEFORE INSERT ON public.blob_claims
    FOR EACH ROW EXECUTE FUNCTION public.episcience_blob_claim_guard();
CREATE TRIGGER tenancy_30_derived_pinned BEFORE UPDATE OF owner_group_id, visibility ON public.blob_claims
    FOR EACH ROW EXECUTE FUNCTION public.episcience_derived_pinned();
CREATE TRIGGER tenancy_30_owner_immutable BEFORE UPDATE OF owner_group_id ON public.blob_claims
    FOR EACH ROW EXECUTE FUNCTION public.episcience_owner_immutable();

-- ─── Propagation ────────────────────────────────────────────────────────────

-- Links follow their blob's pair (also when the blob followed its sample's).
-- A definer, so a link whose claim the caller cannot read is not left behind.
-- No column list on the trigger: a transition table does not allow one.
CREATE FUNCTION public.episcience_propagate_blob_tenancy()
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

    IF EXISTS (SELECT 1 FROM blob_claims x
                 JOIN changed c ON c.id = x.blob_id JOIN prev p ON p.id = c.id
                WHERE p.visibility = 'group' AND c.visibility = 'public'
                  AND NOT EXISTS (SELECT 1 FROM claims k
                                   WHERE k.id = x.claim_id AND k.visibility = 'public')) THEN
        RAISE EXCEPTION 'a blob linked to a claim that is not public cannot be made public'
            USING ERRCODE = '42501';
    END IF;

    SELECT count(*) INTO v_expected FROM blob_claims x
      JOIN changed c ON c.id = x.blob_id JOIN prev p ON p.id = c.id
     WHERE (c.owner_group_id, c.visibility) IS DISTINCT FROM (p.owner_group_id, p.visibility)
       AND (x.owner_group_id, x.visibility) IS DISTINCT FROM (c.owner_group_id, c.visibility);
    UPDATE blob_claims x SET owner_group_id = c.owner_group_id, visibility = c.visibility
      FROM changed c JOIN prev p ON p.id = c.id
     WHERE x.blob_id = c.id
       AND (c.owner_group_id, c.visibility) IS DISTINCT FROM (p.owner_group_id, p.visibility)
       AND (x.owner_group_id, x.visibility) IS DISTINCT FROM (c.owner_group_id, c.visibility);
    GET DIAGNOSTICS v_actual = ROW_COUNT;
    IF v_actual <> v_expected THEN
        RAISE EXCEPTION 'propagation to blob_claims: % expected, % updated', v_expected, v_actual;
    END IF;
    RETURN NULL;
END $fn$;
ALTER FUNCTION public.episcience_propagate_blob_tenancy() OWNER TO epigraph_maintenance;
REVOKE ALL ON FUNCTION public.episcience_propagate_blob_tenancy() FROM PUBLIC;

CREATE TRIGGER tenancy_90_propagate AFTER UPDATE ON public.blobs
    REFERENCING OLD TABLE AS prev NEW TABLE AS changed
    FOR EACH STATEMENT EXECUTE FUNCTION public.episcience_propagate_blob_tenancy();
