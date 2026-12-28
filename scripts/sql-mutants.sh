#!/usr/bin/env bash
# scripts/sql-mutants.sh -- the SQL half of the batch mutation pass (brief 6.4).
#
#   scripts/e1-test-db.sh <batch> -- scripts/sql-mutants.sh
#
# Runs UNDER scripts/e1-test-db.sh (which exports E1_TEST_ADMIN_URL,
# E1_TEMPLATE_DB and E1_RUN_PREFIX). For each mutation below it clones the
# template, applies the mutation to the clone, points the test harness at the
# MUTATED clone (E1_TEMPLATE_DB), runs the guard tests, and requires at least
# one of them to FAIL. A mutation the tests do not notice ("SURVIVED") makes
# the script exit non-zero. Every clone carries this run's prefix, so the
# wrapper's EXIT trap drops it whatever happens; the script drops each one as
# it goes too. DSNs are never printed.
#
# Mutations (the ones that exist once the tenancy columns are in: the policy
# and grant mutations of the list join when row security does):
#   drop one trigger (each guard kind), make a guard function DEFINER,
#   remove the principal_id forcing, drop the real-group CHECK, remove the
#   widening interlock, remove the claim guard's owner comparison, make the
#   inherit honour a declaration, weaken publishability, let a refinement
#   name any group, and each child block of the propagation made a no-op
#   (its count check compares a table with itself, so only the tests see it).
#   Review round: every row guard on every table it is installed on (author,
#   owner, derived pin, claim guard, widening guard, parent pin), each arm of
#   both publishability helpers, the insert-time and attach-time narrowing,
#   the publish rule on any status change, the declared-pair arms of blobs and
#   sample links, and the child-sample filter and orphan refusal of the
#   propagation.
#   Row security (E1e): each policy kind dropped, a RESTRICTIVE owner policy
#   made PERMISSIVE, `OR true` in a read policy, the writable set swapped for
#   the session set in a WITH CHECK, a public arm on the queue, FORCE dropped,
#   row security disabled, every claim-visibility policy dropped, EXECUTE of a
#   definer granted to the wrong role, table grants widened or the kept SELECT
#   lost, and one behaviour of each 5037 definer removed.
#   Review round (E1e): the member half of either helper restored to a count
#   over the session's rows, the member definer answering for rows the caller
#   cannot read (or by its own bypass, or false for everything), the
#   principal guard dropped from a table or admitting a session with groups,
#   the chain head handing out a signature, the worklist's write-authority
#   filter (whole, role, stored rows or the principal-bound read in place of
#   the kernel's live memberships), the sweep's event naming hidden claims
#   or skipping samples, countersignature uniqueness without the recorder.
#   Delta round (E1e): the sweep's per-row isolation removed, a blocked
#   sample counted or retried within the call, the blocked row unaudited.
#   E1f (5038/5039): the insert-time signature-hash guard dropped, admitting
#   a missing hash, refusing the privileged repair path, or made DEFINER; the
#   blocked-row detector reporting nothing or skipping samples, or callable
#   by the application role. The detector's two behaviour mutants are killed
#   by the tick test in the api crate: run that slice with
#   SQL_MUTANTS_CARGO_ARGS naming `-p episcience-api --test maint_tick_test`
#   as well.
#   5050: the lock removed from each insert guard that copies a pair; the
#   sweep skipping derived rows.
#   5051: the lock on a parent of another group removed from each guard; the
#   lock helper exclusive, or answering for rows the caller cannot read.
#   5052: the lock on a superseded protocol, and the pair a version of a
#   group protocol gets; the sweep, the pair check and the blocked-row detector
#   without the protocol versions; the sweep changing a version's owner, or
#   going past a version it could not narrow (this one, the detector and the
#   retry are killed by the tick test in the api crate, as above).
#   5056: the two kernel keys without their cascade, `supersedes` a foreign key
#   again, each guard, pin and policy of `protocols.workflow_id` and
#   `run_samples`, both halves of each pair rule, the locks, the predecessor
#   rule's three clauses, and the propagation with its refusal.
#   5057: the two id rules, and the isolation rule of the predecessor and the id
#   rule.
#   5058: the widening guard on protocols, its interlock and its predecessor rule.
#   5059: the same on blobs with the sample rule, the lock on each kind of input of a
#   widening, and the lock helper waiting, too weak, or answering for rows the
#   caller cannot read.
#   A no-mutation control runs first and must pass.
#   The data steps of 5034/5035 run from the migration FILES (not the
#   template), so their mutants are applied to the source and rebuilt; that
#   pass is scripted per batch outside this file (see the E1d runbook).
set -euo pipefail

: "${E1_TEST_ADMIN_URL:?run under scripts/e1-test-db.sh}"
: "${E1_TEMPLATE_DB:?run under scripts/e1-test-db.sh}"
: "${E1_RUN_PREFIX:?run under scripts/e1-test-db.sh}"
REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
BASE=${E1_TEST_ADMIN_URL%/*}
TESTS=${SQL_MUTANTS_CARGO_ARGS:-"-p episcience-db --test tenancy_guards_test --test rls_policies_test --test queue_definers_test --test countersign_chain_test --test publishability_test --test signature_hash_guard_test --test tenancy_coverage --test owner_scoped_writes --test policy_arms --test privilege_matrix --test definers --test derived_rows_test --test kernel_links_test"}
# The two tests that run docs/runbooks/5035-undo.sql fail on ANY dropped
# trigger (its DROP TRIGGER errors), which is a structural failure, not a
# behavioural one: they are skipped so that a mutant counts as killed only
# when a behavioural test notices it.
SKIPS="--skip the_5035_undo_script_reverts_and_5035_reapplies --skip the_rollback_leaves_values_the_previous_binary_decodes"
# The ratchets' drift-naming tests apply their own drift to a clone of the
# template; on a mutated template that drift may no longer apply (the mutant
# already made it), a structural failure. They are skipped for the same reason.
SKIPS="$SKIPS --skip the_coverage_predicate_names_each_drift --skip the_owner_scope_predicate_names_each_drift"
SKIPS="$SKIPS --skip the_policy_shape_predicate_names_each_drift --skip the_privilege_predicate_names_each_drift"
SKIPS="$SKIPS --skip verify_refuses_each_catalog_drift_and_names_it --skip verify_refuses_each_policy_or_guard_drift_and_names_it"
# Likewise for 5056 to 5059: their undo and redo compare the whole catalog.
SKIPS="$SKIPS --skip verify_names_a_disabled_guard_and_a_missing_key --skip the_5056_undo_refuses_links_and_run_reapplies_it --skip a_v2_or_v3_database_upgrades_to_v4_and_goes_back --skip the_5058_undo_restores_the_two_functions_and_run_reapplies_it --skip the_5059_undo_restores_the_guard_of_5058_and_run_reapplies_it"

# name | SQL applied to the clone (one line).
MUTANTS=$(cat <<'EOF'
drop the author trigger on syntheses|DROP TRIGGER tenancy_15_author ON public.syntheses;
drop the inherit trigger on synthesis_clusters|DROP TRIGGER tenancy_10_inherit ON public.synthesis_clusters;
drop the claim guard on synthesis_claim_membership|DROP TRIGGER tenancy_20_claim_guard ON public.synthesis_claim_membership;
drop the job principal trigger|DROP TRIGGER tenancy_20_principal ON public.synthesis_jobs;
drop the owner-immutable trigger on syntheses|DROP TRIGGER tenancy_30_owner_immutable ON public.syntheses;
drop the derived pin on synthesis_clusters|DROP TRIGGER tenancy_30_derived_pinned ON public.synthesis_clusters;
drop the widening guard on syntheses|DROP TRIGGER tenancy_40_widening_guard ON public.syntheses;
drop the publish rule|DROP TRIGGER tenancy_45_publish_rule ON public.syntheses;
drop the propagation on syntheses|DROP TRIGGER tenancy_90_propagate ON public.syntheses;
drop the root require trigger on syntheses|DROP TRIGGER tenancy_10_require ON public.syntheses;
drop the root require trigger on protocols|DROP TRIGGER tenancy_10_require ON public.protocols;
drop the countersignature claim guard|DROP TRIGGER tenancy_20_claim_guard ON public.countersignatures;
make the author guard a DEFINER owned by maintenance|ALTER FUNCTION public.episcience_author_is_principal() SECURITY DEFINER; ALTER FUNCTION public.episcience_author_is_principal() OWNER TO epigraph_maintenance;
make the job principal guard a DEFINER owned by maintenance|ALTER FUNCTION public.episcience_job_principal() SECURITY DEFINER; ALTER FUNCTION public.episcience_job_principal() OWNER TO epigraph_maintenance;
drop the real-group CHECK on syntheses|ALTER TABLE public.syntheses DROP CONSTRAINT syntheses_group_needs_real_group;
remove the principal_id forcing|CREATE OR REPLACE FUNCTION public.episcience_job_principal() RETURNS trigger LANGUAGE plpgsql SET search_path = public, pg_temp AS $f$ BEGIN RETURN NEW; END $f$;
remove the widening interlock|CREATE OR REPLACE FUNCTION public.episcience_block_widening() RETURNS trigger LANGUAGE plpgsql SET search_path = public, pg_temp AS $f$ BEGIN IF TG_TABLE_NAME = 'syntheses' AND NOT public.episcience_synthesis_is_publishable(NEW.id, NEW.parent_synthesis_id, NEW.prereq_synthesis_ids) THEN RAISE EXCEPTION 'x' USING ERRCODE = '42501'; END IF; RETURN NEW; END $f$;
publishability ignores member claims|CREATE OR REPLACE FUNCTION public.episcience_synthesis_is_publishable(p_id uuid, p_parent uuid, p_prereqs uuid[]) RETURNS boolean LANGUAGE sql STABLE SET search_path = public, pg_temp AS $f$ SELECT (p_parent IS NULL OR EXISTS (SELECT 1 FROM syntheses p WHERE p.id = p_parent AND p.visibility = 'public')) AND NOT EXISTS (SELECT 1 FROM unnest(coalesce(p_prereqs, ARRAY[]::uuid[])) x(id) LEFT JOIN syntheses p ON p.id = x.id WHERE p.id IS NULL OR p.visibility <> 'public') $f$;
publishability ignores prerequisites|CREATE OR REPLACE FUNCTION public.episcience_synthesis_is_publishable(p_id uuid, p_parent uuid, p_prereqs uuid[]) RETURNS boolean LANGUAGE sql STABLE SET search_path = public, pg_temp AS $f$ SELECT public.episcience_members_all_public('synthesis', p_id) AND (p_parent IS NULL OR EXISTS (SELECT 1 FROM syntheses p WHERE p.id = p_parent AND p.visibility = 'public')) $f$;
the claim guard ignores the owner|CREATE OR REPLACE FUNCTION public.episcience_claim_attach_guard() RETURNS trigger LANGUAGE plpgsql SET search_path = public, pg_temp AS $f$ BEGIN PERFORM 1 FROM claims c WHERE c.id = NEW.claim_id; IF NOT FOUND THEN RAISE EXCEPTION 'x' USING ERRCODE = '23503'; END IF; RETURN NEW; END $f$;
the inherit honours a declaration|CREATE OR REPLACE FUNCTION public.episcience_inherit_from_synthesis() RETURNS trigger LANGUAGE plpgsql SET search_path = public, pg_temp AS $f$ DECLARE v_owner uuid; v_vis text; BEGIN SELECT p.owner_group_id, p.visibility INTO v_owner, v_vis FROM syntheses p WHERE p.id = (to_jsonb(NEW) ->> TG_ARGV[0])::uuid; IF NOT FOUND THEN RAISE EXCEPTION 'x' USING ERRCODE = '23503'; END IF; NEW.owner_group_id := coalesce(NEW.owner_group_id, v_owner); NEW.visibility := coalesce(NEW.visibility, v_vis); RETURN NEW; END $f$;
the propagation skips synthesis_clusters|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_propagate_parent_tenancy()'::regprocedure) INTO d; m := replace(d, 'UPDATE synthesis_clusters x SET owner_group_id = c.owner_group_id, visibility = c.visibility', 'UPDATE synthesis_clusters x SET owner_group_id = x.owner_group_id, visibility = x.visibility'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the propagation skips synthesis_embeddings|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_propagate_parent_tenancy()'::regprocedure) INTO d; m := replace(d, 'UPDATE synthesis_embeddings x SET owner_group_id = c.owner_group_id, visibility = c.visibility', 'UPDATE synthesis_embeddings x SET owner_group_id = x.owner_group_id, visibility = x.visibility'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the propagation skips synthesis_staleness_events|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_propagate_parent_tenancy()'::regprocedure) INTO d; m := replace(d, 'UPDATE synthesis_staleness_events x SET owner_group_id = c.owner_group_id, visibility = c.visibility', 'UPDATE synthesis_staleness_events x SET owner_group_id = x.owner_group_id, visibility = x.visibility'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the propagation skips synthesis_provo_edges|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_propagate_parent_tenancy()'::regprocedure) INTO d; m := replace(d, 'UPDATE synthesis_provo_edges x SET owner_group_id = c.owner_group_id, visibility = c.visibility', 'UPDATE synthesis_provo_edges x SET owner_group_id = x.owner_group_id, visibility = x.visibility'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the propagation skips synthesis_claim_membership|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_propagate_parent_tenancy()'::regprocedure) INTO d; m := replace(d, 'UPDATE synthesis_claim_membership x SET owner_group_id = c.owner_group_id, visibility = c.visibility', 'UPDATE synthesis_claim_membership x SET owner_group_id = x.owner_group_id, visibility = x.visibility'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the propagation skips synthesis_jobs|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_propagate_parent_tenancy()'::regprocedure) INTO d; m := replace(d, 'UPDATE synthesis_jobs x SET owner_group_id = c.owner_group_id, visibility = c.visibility', 'UPDATE synthesis_jobs x SET owner_group_id = x.owner_group_id, visibility = x.visibility'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the propagation skips sample_claims|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_propagate_parent_tenancy()'::regprocedure) INTO d; m := replace(d, 'UPDATE sample_claims x SET owner_group_id = c.owner_group_id, visibility = c.visibility', 'UPDATE sample_claims x SET owner_group_id = x.owner_group_id, visibility = x.visibility'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the propagation skips blobs|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_propagate_parent_tenancy()'::regprocedure) INTO d; m := replace(d, 'UPDATE blobs x SET owner_group_id = c.owner_group_id, visibility = c.visibility', 'UPDATE blobs x SET owner_group_id = x.owner_group_id, visibility = x.visibility'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the propagation skips child samples|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_propagate_parent_tenancy()'::regprocedure) INTO d; m := replace(d, 'UPDATE samples x SET owner_group_id = c.owner_group_id, visibility = c.visibility', 'UPDATE samples x SET owner_group_id = x.owner_group_id, visibility = x.visibility'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a refinement may name any group|CREATE OR REPLACE FUNCTION public.episcience_root_require_tenancy() RETURNS trigger LANGUAGE plpgsql SET search_path = public, pg_temp AS $f$ BEGIN IF NEW.owner_group_id IS NULL OR NEW.visibility IS NULL THEN RAISE EXCEPTION 'x' USING ERRCODE = '23502'; END IF; RETURN NEW; END $f$;
drop the widening guard on samples|DROP TRIGGER tenancy_40_widening_guard ON public.samples;
drop the author trigger on samples|DROP TRIGGER tenancy_15_author ON public.samples;
drop the author trigger on protocols|DROP TRIGGER tenancy_15_author ON public.protocols;
drop the author trigger on blobs|DROP TRIGGER tenancy_15_author ON public.blobs;
drop the author trigger on countersignatures|DROP TRIGGER tenancy_15_author ON public.countersignatures;
drop the claim guard on sample_claims|DROP TRIGGER tenancy_20_claim_guard ON public.sample_claims;
drop the owner-immutable trigger on samples|DROP TRIGGER tenancy_30_owner_immutable ON public.samples;
drop the owner-immutable trigger on protocols|DROP TRIGGER tenancy_30_owner_immutable ON public.protocols;
drop the owner-immutable trigger on blobs|DROP TRIGGER tenancy_30_owner_immutable ON public.blobs;
drop the owner-immutable trigger on countersignatures|DROP TRIGGER tenancy_30_owner_immutable ON public.countersignatures;
drop the derived pin on sample_claims|DROP TRIGGER tenancy_30_derived_pinned ON public.sample_claims;
drop the derived pin on synthesis_jobs|DROP TRIGGER tenancy_30_derived_pinned ON public.synthesis_jobs;
drop the derived pin on blobs|DROP TRIGGER tenancy_30_derived_pinned ON public.blobs;
drop the derived pin on synthesis_claim_membership|DROP TRIGGER tenancy_30_derived_pinned ON public.synthesis_claim_membership;
drop the derived pin on synthesis_embeddings|DROP TRIGGER tenancy_30_derived_pinned ON public.synthesis_embeddings;
drop the derived pin on synthesis_staleness_events|DROP TRIGGER tenancy_30_derived_pinned ON public.synthesis_staleness_events;
drop the derived pin on synthesis_provo_edges|DROP TRIGGER tenancy_30_derived_pinned ON public.synthesis_provo_edges;
drop the parent pin on syntheses|DROP TRIGGER tenancy_12_parent_pinned ON public.syntheses;
drop the parent pin on synthesis_clusters|DROP TRIGGER tenancy_12_parent_pinned ON public.synthesis_clusters;
drop the parent pin on synthesis_embeddings|DROP TRIGGER tenancy_12_parent_pinned ON public.synthesis_embeddings;
drop the parent pin on synthesis_staleness_events|DROP TRIGGER tenancy_12_parent_pinned ON public.synthesis_staleness_events;
drop the parent pin on synthesis_provo_edges|DROP TRIGGER tenancy_12_parent_pinned ON public.synthesis_provo_edges;
drop the parent pin on synthesis_claim_membership|DROP TRIGGER tenancy_12_parent_pinned ON public.synthesis_claim_membership;
drop the parent pin on synthesis_jobs|DROP TRIGGER tenancy_12_parent_pinned ON public.synthesis_jobs;
drop the parent pin on samples|DROP TRIGGER tenancy_12_parent_pinned ON public.samples;
drop the parent pin on sample_claims|DROP TRIGGER tenancy_12_parent_pinned ON public.sample_claims;
drop the parent pin on protocols|DROP TRIGGER tenancy_12_parent_pinned ON public.protocols;
drop the parent pin on blobs|DROP TRIGGER tenancy_12_parent_pinned ON public.blobs;
drop the parent pin on countersignatures|DROP TRIGGER tenancy_12_parent_pinned ON public.countersignatures;
drop the narrowing on a non-public member|DROP TRIGGER tenancy_50_narrow_parent ON public.synthesis_claim_membership;
the publish rule fires only on completion|DROP TRIGGER tenancy_45_publish_rule ON public.syntheses; CREATE TRIGGER tenancy_45_publish_rule BEFORE UPDATE OF status ON public.syntheses FOR EACH ROW WHEN (NEW.status = 'complete' AND OLD.status IS DISTINCT FROM 'complete' AND NEW.visibility = 'public') EXECUTE FUNCTION public.episcience_publish_rule();
synthesis publishability ignores the parent|CREATE OR REPLACE FUNCTION public.episcience_synthesis_is_publishable(p_id uuid, p_parent uuid, p_prereqs uuid[]) RETURNS boolean LANGUAGE sql STABLE SET search_path = public, pg_temp AS $f$ SELECT public.episcience_members_all_public('synthesis', p_id) AND NOT EXISTS (SELECT 1 FROM unnest(coalesce(p_prereqs, ARRAY[]::uuid[])) x(id) LEFT JOIN syntheses p ON p.id = x.id WHERE p.id IS NULL OR p.visibility <> 'public') $f$;
sample publishability ignores its claims|CREATE OR REPLACE FUNCTION public.episcience_sample_is_publishable(p_id uuid, p_parent uuid) RETURNS boolean LANGUAGE sql STABLE SET search_path = public, pg_temp AS $f$ SELECT (p_parent IS NULL OR EXISTS (SELECT 1 FROM samples p WHERE p.id = p_parent AND p.visibility = 'public')) $f$;
sample publishability ignores its parent|CREATE OR REPLACE FUNCTION public.episcience_sample_is_publishable(p_id uuid, p_parent uuid) RETURNS boolean LANGUAGE sql STABLE SET search_path = public, pg_temp AS $f$ SELECT public.episcience_members_all_public('sample', p_id) $f$;
the insert-time narrowing is removed|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_root_require_tenancy()'::regprocedure) INTO d; m := replace(d, 'NEW.visibility := ''group'';', 'NULL;'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a blob on a sample honours its declared pair|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_root_require_tenancy()'::regprocedure) INTO d; m := replace(d, E'NEW.owner_group_id := v_owner;\n            NEW.visibility := v_vis;\n            RETURN NEW;', E'NEW.owner_group_id := coalesce(NEW.owner_group_id, v_owner);\n            NEW.visibility := coalesce(NEW.visibility, v_vis);\n            RETURN NEW;'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the sample inherit honours a declaration|CREATE OR REPLACE FUNCTION public.episcience_inherit_from_sample() RETURNS trigger LANGUAGE plpgsql SET search_path = public, pg_temp AS $f$ DECLARE v_owner uuid; v_vis text; BEGIN SELECT p.owner_group_id, p.visibility INTO v_owner, v_vis FROM samples p WHERE p.id = (to_jsonb(NEW) ->> TG_ARGV[0])::uuid; IF NOT FOUND THEN RAISE EXCEPTION 'x' USING ERRCODE = '23503'; END IF; NEW.owner_group_id := coalesce(NEW.owner_group_id, v_owner); NEW.visibility := coalesce(NEW.visibility, v_vis); RETURN NEW; END $f$;
the claim guard admits a group claim on a public sample|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_claim_attach_guard()'::regprocedure) INTO d; m := replace(d, 'RAISE EXCEPTION ''a public sample attaches public claims only''', 'RAISE NOTICE ''a public sample attaches public claims only'''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the propagation re-owns every child sample|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_propagate_parent_tenancy()'::regprocedure) INTO d; m := replace(d, 'AND (x.owner_group_id, x.visibility) IS NOT DISTINCT FROM (p.owner_group_id, p.visibility)', 'AND (x.owner_group_id, x.visibility) IS DISTINCT FROM (c.owner_group_id, c.visibility)'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the propagation strands another owner's child under a group sample|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_propagate_parent_tenancy()'::regprocedure) INTO d; m := replace(d, 'RAISE EXCEPTION ''a child sample owned by another group would sit under a group sample''', 'RAISE NOTICE ''a child sample owned by another group would sit under a group sample'''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
drop the tenancy policy on syntheses|DROP POLICY syntheses_tenancy ON public.syntheses;
drop the tenancy policy on synthesis_clusters|DROP POLICY synthesis_clusters_tenancy ON public.synthesis_clusters;
drop the queue's bypass-only UPDATE policy|DROP POLICY synthesis_jobs_bypass_update ON public.synthesis_jobs;
drop the update-owner policy on syntheses|DROP POLICY syntheses_update_owner ON public.syntheses;
drop the delete-owner policy on protocols|DROP POLICY protocols_delete_owner ON public.protocols;
flip the samples update-owner policy to PERMISSIVE|DROP POLICY samples_update_owner ON public.samples; CREATE POLICY samples_update_owner ON public.samples AS PERMISSIVE FOR UPDATE USING ((SELECT public.epigraph_bypass()) OR (SELECT public.epigraph_definer_bypass()) OR owner_group_id = ANY ((SELECT public.epigraph_writable_groups())::uuid[])) WITH CHECK ((SELECT public.epigraph_bypass()) OR (SELECT public.epigraph_definer_bypass()) OR owner_group_id = ANY ((SELECT public.epigraph_writable_groups())::uuid[]));
add OR true to the protocols read policy|ALTER POLICY protocols_tenancy ON public.protocols USING ((SELECT public.epigraph_bypass()) OR (SELECT public.epigraph_definer_bypass()) OR visibility = 'public' OR owner_group_id = ANY ((SELECT public.epigraph_session_groups())::uuid[]) OR true);
the clusters WITH CHECK uses the session (read) groups|ALTER POLICY synthesis_clusters_tenancy ON public.synthesis_clusters WITH CHECK ((SELECT public.epigraph_bypass()) OR (SELECT public.epigraph_definer_bypass()) OR owner_group_id = ANY ((SELECT public.epigraph_session_groups())::uuid[]));
the syntheses WITH CHECK uses the session (read) groups|ALTER POLICY syntheses_tenancy ON public.syntheses WITH CHECK ((SELECT public.epigraph_bypass()) OR (SELECT public.epigraph_definer_bypass()) OR owner_group_id = ANY ((SELECT public.epigraph_session_groups())::uuid[]));
the queue read policy gains a public arm|ALTER POLICY synthesis_jobs_read ON public.synthesis_jobs USING ((SELECT public.epigraph_bypass()) OR (SELECT public.epigraph_definer_bypass()) OR visibility = 'public' OR owner_group_id = ANY ((SELECT public.epigraph_session_groups())::uuid[]));
drop the countersignatures read policy|DROP POLICY countersignatures_read ON public.countersignatures;
drop FORCE on countersignatures|ALTER TABLE public.countersignatures NO FORCE ROW LEVEL SECURITY;
disable row security on blobs|ALTER TABLE public.blobs DISABLE ROW LEVEL SECURITY;
drop the claim-visibility policy on sample_claims|DROP POLICY sample_claims_claim_visible ON public.sample_claims;
drop the claim-visibility policy on synthesis_claim_membership|DROP POLICY synthesis_claim_membership_claim_visible ON public.synthesis_claim_membership;
drop the claim-visibility policy on countersignatures|DROP POLICY countersignatures_claim_visible ON public.countersignatures;
drop the claim-visibility policy on synthesis_provo_edges|DROP POLICY synthesis_provo_edges_claim_visible ON public.synthesis_provo_edges;
the provo claim policy ignores the target kind|ALTER POLICY synthesis_provo_edges_claim_visible ON public.synthesis_provo_edges USING ((SELECT public.epigraph_bypass()) OR (SELECT public.epigraph_definer_bypass()) OR EXISTS (SELECT 1 FROM public.claims c WHERE c.id = synthesis_provo_edges.target_id)) WITH CHECK ((SELECT public.epigraph_bypass()) OR (SELECT public.epigraph_definer_bypass()) OR EXISTS (SELECT 1 FROM public.claims c WHERE c.id = synthesis_provo_edges.target_id));
GRANT EXECUTE a queue definer to episcience_rw|GRANT EXECUTE ON FUNCTION public.episcience_queue_claim(text,interval) TO episcience_rw;
GRANT EXECUTE the sweep to episcience_queue|GRANT EXECUTE ON FUNCTION public.episcience_maint_sweep_narrowed() TO episcience_queue;
the application may UPDATE the queue|GRANT UPDATE ON public.synthesis_jobs TO episcience_rw;
the kernel app role keeps INSERT on samples|GRANT INSERT ON public.samples TO epigraph_app;
the kept SELECT is lost|REVOKE SELECT ON public.syntheses FROM epigraph_app;
the chain head is INVOKER|ALTER FUNCTION public.episcience_countersign_chain_head(uuid) SECURITY INVOKER;
the chain head skips the visibility check|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_countersign_chain_head(uuid)'::regprocedure) INTO d; m := replace(d, 'IF NOT FOUND OR NOT (v_bypass', 'IF NOT FOUND AND NOT (v_bypass'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the chain head takes no lock|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_countersign_chain_head(uuid)'::regprocedure) INTO d; m := replace(d, 'PERFORM pg_advisory_xact_lock(hashtext(p_claim::text));', 'NULL;'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the claim waits instead of skipping locked jobs|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_queue_claim(text,interval)'::regprocedure) INTO d; m := replace(d, 'FOR UPDATE OF j SKIP LOCKED', 'FOR UPDATE OF j'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the claim ignores the due time|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_queue_claim(text,interval)'::regprocedure) INTO d; m := replace(d, 'AND j.scheduled_at <= now()', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the claim takes jobs in due order only|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_queue_claim(text,interval)'::regprocedure) INTO d; m := replace(d, 'WHERE x.principal_id = j.principal_id', 'WHERE false'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the claim never takes a job past its lease|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_queue_claim(text,interval)'::regprocedure) INTO d; m := replace(d, 'OR (j.state = ''running''', 'OR (false'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the claim ignores open prerequisites|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_queue_claim(text,interval)'::regprocedure) INTO d; m := replace(d, 'AND p.state IN (', 'AND false AND p.state IN ('); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the claim leaves a job cut off on its last attempt|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_queue_claim(text,interval)'::regprocedure) INTO d; m := replace(d, 'AND j.attempts >= j.max_attempts', 'AND false'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
finish leaves the synthesis unfinished|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_queue_finish(uuid,uuid,text,text)'::regprocedure) INTO d; m := replace(d, 'IF p_state = ''failed'' THEN', 'IF false THEN'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
finish ignores the claim token|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_queue_finish(uuid,uuid,text,text)'::regprocedure) INTO d; m := replace(d, 'AND j.claim_token = p_token', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
renew ignores the claim token|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_queue_renew(uuid,uuid,interval)'::regprocedure) INTO d; m := replace(d, 'AND j.claim_token = p_token', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
retry ignores the claim token|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_queue_retry(uuid,uuid,interval,text)'::regprocedure) INTO d; m := replace(d, 'AND j.claim_token = p_token', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
defer ignores the claim token|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_queue_defer(uuid,uuid,interval,text)'::regprocedure) INTO d; m := replace(d, 'AND j.claim_token = p_token', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a synthesis that cannot be marked failed stops the claim|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_queue_claim(text,interval)'::regprocedure) INTO d; m := replace(d, 'WHEN OTHERS THEN', 'WHEN division_by_zero THEN'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a synthesis that cannot be marked failed stops the finish|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_queue_finish(uuid,uuid,text,text)'::regprocedure) INTO d; m := replace(d, 'WHEN OTHERS THEN', 'WHEN division_by_zero THEN'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the claim waits for a lock without end|ALTER FUNCTION public.episcience_queue_claim(text, interval) RESET lock_timeout;
the finish waits for a lock without end|ALTER FUNCTION public.episcience_queue_finish(uuid, uuid, text, text) RESET lock_timeout;
hold ignores the claim token|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_queue_hold(uuid,uuid)'::regprocedure) INTO d; m := replace(d, 'AND j.claim_token = p_token', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
hold does not lock the job|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_queue_hold(uuid,uuid)'::regprocedure) INTO d; m := replace(d, 'FOR UPDATE;', ';'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a failure recorded by the finish is not marked|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_queue_finish(uuid,uuid,text,text)'::regprocedure) INTO d; m := replace(d, 'v_marked := FOUND;', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the finish marks a synthesis that had already ended|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_queue_finish(uuid,uuid,text,text)'::regprocedure) INTO d; m := replace(d, 'v_marked := FOUND;', 'v_marked := true;'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a failure recorded by the claim is not marked|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_queue_claim(text,interval)'::regprocedure) INTO d; m := replace(d, 'v_marked := FOUND;', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a failure is handed out again and again|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_queue_take_failure()'::regprocedure) INTO d; m := replace(d, 'SET failure_unannounced = false', 'SET failure_unannounced = true'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the claim leaves a synthesis in verification|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_queue_claim(text,interval)'::regprocedure) INTO d; m := replace(d, ', ''verifying''', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the finish leaves a synthesis in verification|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_queue_finish(uuid,uuid,text,text)'::regprocedure) INTO d; m := replace(d, ', ''verifying''', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
retry ignores the attempt limit|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_queue_retry(uuid,uuid,interval,text)'::regprocedure) INTO d; m := replace(d, 'AND j.attempts < j.max_attempts;', ';'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the worklist names the author, not the job principal|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_owner_worklist(text,integer)'::regprocedure) INTO d; m := replace(d, 'j.principal_id AS principal_id', 's.agent_id AS principal_id'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the worklist ignores deferred outbox rows|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_owner_worklist(text,integer)'::regprocedure) INTO d; m := replace(d, 'AND pe.deferred_reason IS NULL', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the worklist ignores the retry cap|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_owner_worklist(text,integer)'::regprocedure) INTO d; m := replace(d, 'AND pe.attempt_count < 10', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the worklist's staleness window is zero|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_owner_worklist(text,integer)'::regprocedure) INTO d; m := replace(d, 'interval ''15 minutes''', 'interval ''0 minutes'''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the worklist lists group syntheses for stage 6|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_owner_worklist(text,integer)'::regprocedure) INTO d; m := replace(d, 'AND s.visibility = ''public''', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the sweep stops after one pass|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_maint_sweep_narrowed()'::regprocedure) INTO d; m := replace(d, 'EXIT WHEN v_n = 0;', 'EXIT;'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the sweep's audit row is not the sweep's|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_maint_sweep_narrowed()'::regprocedure) INTO d; m := replace(d, '''episcience.maint.sweep_narrowed''', '''episcience.maint.other'''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the synthesis member half counts only the session's rows (5035's body)|CREATE OR REPLACE FUNCTION public.episcience_synthesis_is_publishable(p_id uuid, p_parent uuid, p_prereqs uuid[]) RETURNS boolean LANGUAGE sql STABLE SET search_path = public, pg_temp AS $f$ SELECT NOT EXISTS (SELECT 1 FROM synthesis_claim_membership m LEFT JOIN claims c ON c.id = m.claim_id WHERE m.synthesis_id = p_id AND (c.id IS NULL OR c.visibility::text <> 'public')) AND (p_parent IS NULL OR EXISTS (SELECT 1 FROM syntheses p WHERE p.id = p_parent AND p.visibility = 'public')) AND NOT EXISTS (SELECT 1 FROM unnest(coalesce(p_prereqs, ARRAY[]::uuid[])) x(id) LEFT JOIN syntheses p ON p.id = x.id WHERE p.id IS NULL OR p.visibility <> 'public') $f$;
the sample member half counts only the session's rows (5035's body)|CREATE OR REPLACE FUNCTION public.episcience_sample_is_publishable(p_id uuid, p_parent uuid) RETURNS boolean LANGUAGE sql STABLE SET search_path = public, pg_temp AS $f$ SELECT NOT EXISTS (SELECT 1 FROM sample_claims sc LEFT JOIN claims c ON c.id = sc.claim_id WHERE sc.sample_id = p_id AND (c.id IS NULL OR c.visibility::text <> 'public')) AND (p_parent IS NULL OR EXISTS (SELECT 1 FROM samples p WHERE p.id = p_parent AND p.visibility = 'public')) $f$;
the member definer answers for rows the caller cannot read|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_members_all_public(text,uuid)'::regprocedure) INTO d; m := replace(d, E'OR v_vis = ''public''', E'OR true'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the member definer accepts its own maintenance bypass|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_members_all_public(text,uuid)'::regprocedure) INTO d; m := replace(d, E'OR NOT ((SELECT public.epigraph_bypass())', E'OR NOT ((SELECT public.epigraph_definer_bypass())'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the member definer answers false for everything|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_members_all_public(text,uuid)'::regprocedure) INTO d; m := replace(d, 'RETURN NOT EXISTS (SELECT 1 FROM synthesis_claim_membership m', 'RETURN false AND NOT EXISTS (SELECT 1 FROM synthesis_claim_membership m'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
drop the principal guard on syntheses|DROP TRIGGER tenancy_05_principal ON public.syntheses;
drop the principal guard on synthesis_clusters|DROP TRIGGER tenancy_05_principal ON public.synthesis_clusters;
drop the principal guard on sample_claims|DROP TRIGGER tenancy_05_principal ON public.sample_claims;
the principal guard admits a session holding groups|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_require_principal()'::regprocedure) INTO d; m := replace(d, E'IF public.epigraph_principal_id() IS NULL THEN', E'IF public.epigraph_principal_id() IS NULL AND cardinality(public.epigraph_session_groups()) = 0 THEN'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the chain head hands out the raw signature of a hashed head|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_countersign_chain_head(uuid)'::regprocedure) INTO d; m := replace(d, E'head_hash := v_hash;\n        head_signature := NULL;', E'head_hash := v_hash;\n        head_signature := v_sig;'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the chain head's older-head arm skips the row check|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_countersign_chain_head(uuid)'::regprocedure) INTO d; m := replace(d, E'ELSIF v_bypass OR v_hvis = ''public'' OR v_howner = ANY (v_groups) THEN', E'ELSIF true THEN'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the worklist ignores write authority|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_owner_worklist(text,integer)'::regprocedure) INTO d; m := replace(d, E'WHERE w.group_id = d.owner_group_id', E'WHERE true OR w.group_id = d.owner_group_id'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the worklist admits a reader|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_owner_worklist(text,integer)'::regprocedure) INTO d; m := replace(d, E'WHERE gm.role IN (''admin'', ''writer'')', E''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the worklist reads the stored membership rows|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_owner_worklist(text,integer)'::regprocedure) INTO d; m := replace(d, 'public.epigraph_live_memberships_unbound(p.principal_id) gm', '(SELECT m.group_id, m.role::text AS role FROM public.group_memberships m WHERE m.agent_id = p.principal_id AND m.revoked_at IS NULL) gm'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the worklist asks the principal-bound membership read|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_owner_worklist(text,integer)'::regprocedure) INTO d; m := replace(d, 'epigraph_live_memberships_unbound(p.principal_id)', 'epigraph_live_memberships(p.principal_id)'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the sweep event names claims hidden from the readers|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_maint_sweep_narrowed()'::regprocedure) INTO d; m := replace(d, E'AND c.owner_group_id = v_owner', E''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the sweep skips samples|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_maint_sweep_narrowed()'::regprocedure) INTO d; m := replace(d, E'AND NOT public.episcience_sample_is_publishable(s.id, s.parent_sample_id)', E'AND false'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the sweep isolates no row|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_maint_sweep_narrowed()'::regprocedure) INTO d; m := replace(d, 'EXCEPTION WHEN OTHERS THEN', 'EXCEPTION WHEN division_by_zero THEN'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a blocked sample counts as narrowed|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_maint_sweep_narrowed()'::regprocedure) INTO d; m := replace(d, 'v_blocked_samples := v_blocked_samples || v_id;', 'v_blocked_samples := v_blocked_samples || v_id; v_n := v_n + 1;'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a blocked sample is retried within the call|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_maint_sweep_narrowed()'::regprocedure) INTO d; m := replace(d, 'AND NOT (s.id = ANY (v_blocked_samples))', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a blocked row is not audited|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_maint_sweep_narrowed()'::regprocedure) INTO d; m := replace(d, '''episcience.maint.sweep_blocked''', '''episcience.maint.other'''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
countersignature uniqueness ignores the recorder|ALTER TABLE public.countersignatures DROP CONSTRAINT cs_unique_signer_claim_recorder; ALTER TABLE public.countersignatures ADD CONSTRAINT cs_unique_signer_claim UNIQUE (claim_id, signer_id, signature_meaning);
drop the signature-hash guard|DROP TRIGGER tenancy_25_signature_hash ON public.countersignatures;
the signature-hash guard admits a missing hash|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_require_signature_hash()'::regprocedure) INTO d; m := replace(d, 'IF NEW.signature_hash IS NULL AND', 'IF false AND NEW.signature_hash IS NULL AND'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the signature-hash guard refuses the privileged repair path|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_require_signature_hash()'::regprocedure) INTO d; m := replace(d, ' AND NOT public.episcience_session_is_privileged()', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
make the signature-hash guard DEFINER|ALTER FUNCTION public.episcience_require_signature_hash() SECURITY DEFINER;
the blocked-row detector reports nothing|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_maint_unpublishable_public()'::regprocedure) INTO d; m := replace(d, 'ORDER BY 1, 2', 'ORDER BY 1, 2 LIMIT 0'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the blocked-row detector skips samples|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_maint_unpublishable_public()'::regprocedure) INTO d; m := replace(d, 'NOT public.episcience_sample_is_publishable(s.id, s.parent_sample_id)', 'false'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
EXECUTE of the blocked-row detector granted to the application role|GRANT EXECUTE ON FUNCTION public.episcience_maint_unpublishable_public() TO episcience_rw;
a root insert reads its parent unlocked|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_root_require_tenancy()'::regprocedure) INTO d; m := replace(d, ' FOR SHARE', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a synthesis child reads its parent unlocked|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_inherit_from_synthesis()'::regprocedure) INTO d; m := replace(d, ' FOR SHARE', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a sample claim reads its sample unlocked|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_inherit_from_sample()'::regprocedure) INTO d; m := replace(d, ' FOR SHARE', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the sweep skips derived rows|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_maint_sweep_narrowed()'::regprocedure) INTO d; m := replace(d, 'AND m.n_public > 0', 'AND false'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a refinement does not lock another group's parent|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_root_require_tenancy()'::regprocedure) INTO d; m := replace(d, 'PERFORM public.episcience_lock_readable(''synthesis'', NEW.parent_synthesis_id);', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a child sample does not lock another group's parent|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_root_require_tenancy()'::regprocedure) INTO d; m := replace(d, 'PERFORM public.episcience_lock_readable(''sample'', NEW.parent_sample_id);', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
an attach does not lock its claim|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_claim_attach_guard()'::regprocedure) INTO d; m := replace(d, 'PERFORM public.episcience_lock_readable(''claim'', NEW.claim_id);', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a file's link does not lock its claim|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_blob_claim_guard()'::regprocedure) INTO d; m := replace(d, 'PERFORM public.episcience_lock_readable(''claim'', NEW.claim_id);', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the lock helper excludes other attaches|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_lock_readable(text,uuid)'::regprocedure) INTO d; m := replace(d, 'FOR SHARE', 'FOR NO KEY UPDATE'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the lock helper locks rows the caller cannot read|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_lock_readable(text,uuid)'::regprocedure) INTO d; m := replace(d, '(v_all OR ', '(true OR '); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the lock helper accepts its own maintenance bypass|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_lock_readable(text,uuid)'::regprocedure) INTO d; m := replace(d, 'public.epigraph_bypass()', 'public.epigraph_definer_bypass()'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a protocol version reads its predecessor unlocked|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_root_require_tenancy()'::regprocedure) INTO d; m := replace(d, 'p.id = NEW.supersedes FOR SHARE', 'p.id = NEW.supersedes'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a version of a group protocol keeps the visibility it asks|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_root_require_tenancy()'::regprocedure) INTO d; m := replace(d, 'IF v_vis <> ''public'' AND NEW.visibility = ''public'' THEN', 'IF false THEN'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a version of a group protocol may name another group|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_root_require_tenancy()'::regprocedure) INTO d; m := replace(d, 'RAISE EXCEPTION ''a new version', 'RAISE WARNING ''a new version'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the sweep skips protocol versions|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_maint_sweep_narrowed()'::regprocedure) INTO d; m := replace(d, 'SELECT x.id, 1 FROM protocols x', 'SELECT x.id, 1 FROM (SELECT * FROM protocols LIMIT 0) x'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the pair check skips protocol versions|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_derived_pair_mismatches()'::regprocedure) INTO d; m := replace(d, 'FROM protocols x JOIN', 'FROM (SELECT * FROM protocols LIMIT 0) x JOIN'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the blocked-row detector skips protocol versions|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_maint_unpublishable_public()'::regprocedure) INTO d; m := replace(d, 'FROM public.protocols x', 'FROM (SELECT * FROM public.protocols LIMIT 0) x'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a blocked protocol version is retried within the call|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_maint_sweep_narrowed()'::regprocedure) INTO d; m := replace(d, 'AND NOT (x.id = ANY (v_blocked_protocols))', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a protocol version excludes other versions of its predecessor|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_root_require_tenancy()'::regprocedure) INTO d; m := replace(d, 'p.id = NEW.supersedes FOR SHARE', 'p.id = NEW.supersedes FOR UPDATE'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the sweep gives a version its predecessor's owner|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_maint_sweep_narrowed()'::regprocedure) INTO d; m := regexp_replace(d, '(UPDATE protocols x\s+SET visibility = ''group'')', '\1, owner_group_id = (SELECT p.owner_group_id FROM protocols p WHERE p.id = x.supersedes)'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the sweep narrows a version whose predecessor stayed public|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_maint_sweep_narrowed()'::regprocedure) INTO d; m := replace(d, 'p.id = x.supersedes AND p.visibility <> ''public''', 'p.id = x.supersedes'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a protocol blocks its workflow's delete|ALTER TABLE public.protocols DROP CONSTRAINT protocols_workflow_id_fkey, ADD CONSTRAINT protocols_workflow_id_fkey FOREIGN KEY (workflow_id) REFERENCES public.workflows(id);
a protocol outlives its workflow|ALTER TABLE public.protocols DROP CONSTRAINT protocols_workflow_id_fkey, ADD CONSTRAINT protocols_workflow_id_fkey FOREIGN KEY (workflow_id) REFERENCES public.workflows(id) ON DELETE SET NULL;
a link blocks its run's delete|ALTER TABLE public.run_samples DROP CONSTRAINT run_samples_run_id_fkey, ADD CONSTRAINT run_samples_run_id_fkey FOREIGN KEY (run_id) REFERENCES public.experiments(id) ON DELETE RESTRICT;
supersedes is a foreign key again|ALTER TABLE public.protocols ADD CONSTRAINT protocols_supersedes_fkey FOREIGN KEY (supersedes) REFERENCES public.protocols(id);
a deleted predecessor clears supersedes|ALTER TABLE public.protocols ADD CONSTRAINT protocols_supersedes_fkey FOREIGN KEY (supersedes) REFERENCES public.protocols(id) ON DELETE SET NULL;
no guard on a protocol's workflow at insert|DROP TRIGGER tenancy_20_workflow_guard ON public.protocols;
no guard on a protocol's workflow at update|DROP TRIGGER tenancy_20_workflow_guard_update ON public.protocols;
a session changes a protocol's workflow|DROP TRIGGER tenancy_12_workflow_pinned ON public.protocols;
a superseded protocol can be deleted|DROP TRIGGER tenancy_80_predecessor_kept ON public.protocols;
supersedes can name nothing|DROP TRIGGER tenancy_20_predecessor_exists ON public.protocols;
a protocol outlives its workflow's audience|DROP POLICY protocols_workflow_visible ON public.protocols;
the workflow guard does not lock|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_protocol_workflow_guard()'::regprocedure) INTO d; m := replace(d, 'PERFORM public.episcience_lock_readable(''workflow'', NEW.workflow_id);', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the workflow guard ignores the owner|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_protocol_workflow_guard()'::regprocedure) INTO d; m := replace(d, 'NEW.owner_group_id IS DISTINCT FROM v_owner', 'false'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the workflow guard lets any group name a public workflow|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_protocol_workflow_guard()'::regprocedure) INTO d; m := replace(d, 'NEW.owner_group_id IS DISTINCT FROM v_owner', 'v_vis <> ''public'' AND NEW.owner_group_id IS DISTINCT FROM v_owner'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the workflow guard lets a new version name any workflow|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_protocol_workflow_guard()'::regprocedure) INTO d; m := replace(d, 'NEW.owner_group_id IS DISTINCT FROM v_owner', 'NEW.supersedes IS NULL AND NEW.owner_group_id IS DISTINCT FROM v_owner'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the workflow guard reads the owner before the lock|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_protocol_workflow_guard()'::regprocedure) INTO d; m := replace(d, 'SELECT w.visibility::text, w.owner_group_id INTO v_vis, v_owner', 'SELECT w.visibility::text INTO v_vis'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; d := m; m := replace(d, 'PERFORM public.episcience_lock_readable(''workflow'', NEW.workflow_id);', 'SELECT w.owner_group_id INTO v_owner FROM workflows w WHERE w.id = NEW.workflow_id; PERFORM public.episcience_lock_readable(''workflow'', NEW.workflow_id);'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the workflow guard ignores the visibility|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_protocol_workflow_guard()'::regprocedure) INTO d; m := replace(d, 'NEW.visibility IS DISTINCT FROM ''group''', 'false'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the workflow guard admits an unreadable workflow|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_protocol_workflow_guard()'::regprocedure) INTO d; m := replace(d, 'RAISE EXCEPTION ''workflow %', 'RAISE WARNING ''workflow %'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the lock helper does not know workflows|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_lock_readable(text,uuid)'::regprocedure) INTO d; m := replace(d, 'p_kind = ''workflow''', 'p_kind = ''none'''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the predecessor rule refuses a workflow's delete|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_protocol_predecessor_kept()'::regprocedure) INTO d; m := replace(d, 'g.workflow_id IS NULL', 'true'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the predecessor rule skips protocols of a workflow|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_protocol_predecessor_kept()'::regprocedure) INTO d; m := replace(d, 'OR EXISTS (SELECT 1 FROM workflows w WHERE w.id = g.workflow_id)', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the predecessor rule reads as the caller|ALTER FUNCTION public.episcience_protocol_predecessor_kept() SECURITY INVOKER; GRANT EXECUTE ON FUNCTION public.episcience_protocol_predecessor_kept() TO PUBLIC;
the predecessor rule holds in a stale snapshot|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_protocol_predecessor_kept()'::regprocedure) INTO d; m := replace(d, '''repeatable read''', '''x'''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the predecessor rule holds in a serializable snapshot|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_protocol_predecessor_kept()'::regprocedure) INTO d; m := replace(d, '''serializable''', '''x'''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a gone protocol's id is given to another|DROP TRIGGER tenancy_80_id_unused ON public.protocols;
the id rule reads as the caller|ALTER FUNCTION public.episcience_protocol_id_unused() SECURITY INVOKER; GRANT EXECUTE ON FUNCTION public.episcience_protocol_id_unused() TO PUBLIC;
the id rule refuses versions written in one statement|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_protocol_id_unused()'::regprocedure) INTO d; m := replace(d, 'WHERE f.id = x.id', 'WHERE false'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the id rule holds in a stale snapshot|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_protocol_id_unused()'::regprocedure) INTO d; m := replace(d, '''repeatable read''', '''x'''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the id rule holds in a serializable snapshot|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_protocol_id_unused()'::regprocedure) INTO d; m := replace(d, '''serializable''', '''x'''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a protocol changes its id|DROP TRIGGER tenancy_12_id_fixed ON public.protocols;
no guard on a link's run|DROP TRIGGER tenancy_20_run_guard ON public.run_samples;
a link keeps the pair it declares|DROP TRIGGER tenancy_10_inherit ON public.run_samples;
a session moves a link|DROP TRIGGER tenancy_12_parent_pinned ON public.run_samples;
a link's pair is not pinned|DROP TRIGGER tenancy_30_derived_pinned ON public.run_samples;
a link needs no principal|DROP TRIGGER tenancy_05_principal ON public.run_samples;
links do not follow their sample|DROP TRIGGER tenancy_91_propagate_runs ON public.samples;
a link outlives its run's audience|DROP POLICY run_samples_run_visible ON public.run_samples;
links have no row security|ALTER TABLE public.run_samples DISABLE ROW LEVEL SECURITY;
the application role reads links directly|GRANT SELECT ON public.run_samples TO epigraph_app;
the run guard ignores the owner|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_run_sample_guard()'::regprocedure) INTO d; m := replace(d, 'NEW.owner_group_id IS DISTINCT FROM v_owner OR ', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the run guard ignores the visibility|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_run_sample_guard()'::regprocedure) INTO d; m := replace(d, ' OR NEW.visibility IS DISTINCT FROM ''group''', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the run guard admits an unreadable run|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_run_sample_guard()'::regprocedure) INTO d; m := replace(d, 'RAISE EXCEPTION ''run %', 'RAISE WARNING ''run %'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the run guard does not lock the hypothesis|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_run_sample_guard()'::regprocedure) INTO d; m := replace(d, 'PERFORM public.episcience_lock_readable(''claim'', v_claim);', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a sample on a group run is made public|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_propagate_run_sample_tenancy()'::regprocedure) INTO d; m := replace(d, 'RAISE EXCEPTION ''a sample linked', 'RAISE WARNING ''a sample linked'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a sample on a public run stays group|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_propagate_run_sample_tenancy()'::regprocedure) INTO d; m := replace(d, 'k.id = e.hypothesis_id' || chr(10) || '                                   WHERE e.id = x.run_id AND k.visibility = ''public''', 'false' || chr(10) || '                                   WHERE true'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
drop the widening guard on protocols|DROP TRIGGER tenancy_40_widening_guard ON public.protocols;
a protocol is widened without the interlock|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_block_widening()'::regprocedure) INTO d; m := replace(d, '    IF coalesce(current_setting(''episcience.allow_widen'', true), '''') <> ''yes'' THEN', '    IF TG_TABLE_NAME <> ''protocols'' AND coalesce(current_setting(''episcience.allow_widen'', true), '''') <> ''yes'' THEN'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a protocol is widened over a group predecessor|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_block_widening()'::regprocedure) INTO d; m := replace(d, 'AND p.visibility = ''public''', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a protocol is widened over a predecessor that is gone|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_block_widening()'::regprocedure) INTO d; m := replace(d, 'AND NOT EXISTS (SELECT 1 FROM protocols p', 'AND EXISTS (SELECT 1 FROM protocols p WHERE p.id = NEW.supersedes) AND NOT EXISTS (SELECT 1 FROM protocols p'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
drop the widening guard on blobs|DROP TRIGGER tenancy_40_widening_guard ON public.blobs;
a blob is widened without the interlock|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_block_widening()'::regprocedure) INTO d; m := replace(d, '    IF coalesce(current_setting(''episcience.allow_widen'', true), '''') <> ''yes'' THEN', '    IF TG_TABLE_NAME <> ''blobs'' AND coalesce(current_setting(''episcience.allow_widen'', true), '''') <> ''yes'' THEN'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a blob is widened over a group sample|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_block_widening()'::regprocedure) INTO d; m := replace(d, ' AND s.visibility = ''public''', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a synthesis is widened without locking its parent|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_block_widening()'::regprocedure) INTO d; m := replace(d, 'array_append(NEW.prereq_synthesis_ids, NEW.parent_synthesis_id)', 'NEW.prereq_synthesis_ids'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a synthesis is widened without locking its prerequisites|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_block_widening()'::regprocedure) INTO d; m := replace(d, 'array_append(NEW.prereq_synthesis_ids, NEW.parent_synthesis_id)', 'ARRAY[NEW.parent_synthesis_id]'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a protocol is widened without locking its predecessor|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_block_widening()'::regprocedure) INTO d; m := replace(d, 'ARRAY[NEW.supersedes]', 'ARRAY[NULL]::uuid[]'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a blob is widened without locking its sample|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_block_widening()'::regprocedure) INTO d; m := replace(d, 'ARRAY[NEW.sample_id]', 'ARRAY[NULL]::uuid[]'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a sample is widened without locking its parent|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_block_widening()'::regprocedure) INTO d; m := replace(d, 'ARRAY[NEW.parent_sample_id]', 'ARRAY[NULL]::uuid[]'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the widening lock waits|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_lock_widening_inputs(text,uuid[])'::regprocedure) INTO d; m := replace(d, ' NOWAIT', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the widening lock does not meet an update|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_lock_widening_inputs(text,uuid[])'::regprocedure) INTO d; m := replace(d, 'FOR SHARE NOWAIT', 'FOR KEY SHARE NOWAIT'); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the widening lock answers for rows the caller cannot read|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_lock_widening_inputs(text,uuid[])'::regprocedure) INTO d; m := replace(d, '(v_all OR ', '(true OR '); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
the widening lock runs under the caller's row security|ALTER FUNCTION public.episcience_lock_widening_inputs(text,uuid[]) SECURITY INVOKER;
a protocol is judged before its input is locked|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_block_widening()'::regprocedure) INTO d; m := replace(replace(d, 'PERFORM public.episcience_lock_widening_inputs(''protocol'', ARRAY[NEW.supersedes]);', ''), '    RETURN NEW;', '    IF TG_TABLE_NAME = ''protocols'' THEN PERFORM public.episcience_lock_widening_inputs(''protocol'', ARRAY[NEW.supersedes]); END IF; RETURN NEW;'); IF m = d OR strpos(d, 'PERFORM public.episcience_lock_widening_inputs(''protocol'', ARRAY[NEW.supersedes]);') = 0 THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a sample is judged before its input is locked|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_block_widening()'::regprocedure) INTO d; m := replace(replace(d, 'PERFORM public.episcience_lock_widening_inputs(''sample'', ARRAY[NEW.parent_sample_id]);', ''), '    RETURN NEW;', '    IF TG_TABLE_NAME = ''samples'' THEN PERFORM public.episcience_lock_widening_inputs(''sample'', ARRAY[NEW.parent_sample_id]); END IF; RETURN NEW;'); IF m = d OR strpos(d, 'PERFORM public.episcience_lock_widening_inputs(''sample'', ARRAY[NEW.parent_sample_id]);') = 0 THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a blob is judged before its input is locked|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_block_widening()'::regprocedure) INTO d; m := replace(replace(d, 'PERFORM public.episcience_lock_widening_inputs(''sample'', ARRAY[NEW.sample_id]);', ''), '    RETURN NEW;', '    IF TG_TABLE_NAME = ''blobs'' THEN PERFORM public.episcience_lock_widening_inputs(''sample'', ARRAY[NEW.sample_id]); END IF; RETURN NEW;'); IF m = d OR strpos(d, 'PERFORM public.episcience_lock_widening_inputs(''sample'', ARRAY[NEW.sample_id]);') = 0 THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE m; END $m$;
a synthesis is judged before its inputs are locked|DO $m$ DECLARE d text; m text; BEGIN SELECT pg_get_functiondef('public.episcience_block_widening()'::regprocedure) INTO d; m := regexp_replace(d, 'PERFORM public.episcience_lock_widening_inputs\(\s+''synthesis'', array_append\(NEW.prereq_synthesis_ids, NEW.parent_synthesis_id\)\);', ''); IF m = d THEN RAISE EXCEPTION 'mutation not applied'; END IF; EXECUTE replace(m, '    RETURN NEW;', '    IF TG_TABLE_NAME = ''syntheses'' THEN PERFORM public.episcience_lock_widening_inputs(''synthesis'', array_append(NEW.prereq_synthesis_ids, NEW.parent_synthesis_id)); END IF; RETURN NEW;'); END $m$;
EOF
)

# Control: an unmutated clone must PASS, or every "killed" below would be
# vacuous (a broken clone fails every test for the wrong reason).
ctl="${E1_RUN_PREFIX}_mut0_test"
psql "$E1_TEST_ADMIN_URL" -X -q -v ON_ERROR_STOP=1 -c "CREATE DATABASE \"$ctl\" TEMPLATE \"$E1_TEMPLATE_DB\";" >/dev/null
if ( cd "$REPO" && E1_TEMPLATE_DB="$ctl" cargo test -q $TESTS -- --test-threads=4 $SKIPS >/dev/null 2>&1 ); then
  echo "[sql-mutants] control (no mutation): passes"
else
  echo "[sql-mutants] control (no mutation) FAILED: the mutation results would be meaningless" >&2
  psql "$E1_TEST_ADMIN_URL" -X -q -c "DROP DATABASE IF EXISTS \"$ctl\" WITH (FORCE);" >/dev/null 2>&1 || true
  exit 3
fi
psql "$E1_TEST_ADMIN_URL" -X -q -c "DROP DATABASE IF EXISTS \"$ctl\" WITH (FORCE);" >/dev/null 2>&1 || true

survived=0
killed=0
i=0
while IFS='|' read -r name sql; do
  [ -n "$name" ] || continue
  i=$((i + 1))
  # SQL_MUTANTS_RANGE=<first>-<last> runs a slice (1-based, inclusive), so a
  # long pass can be split into foreground runs; the control always runs.
  if [ -n "${SQL_MUTANTS_RANGE:-}" ]; then
    lo=${SQL_MUTANTS_RANGE%-*}; hi=${SQL_MUTANTS_RANGE#*-}
    { [ "$i" -ge "$lo" ] && [ "$i" -le "$hi" ]; } || continue
  fi
  db="${E1_RUN_PREFIX}_mut${i}_test"
  psql "$E1_TEST_ADMIN_URL" -X -q -v ON_ERROR_STOP=1 -c "CREATE DATABASE \"$db\" TEMPLATE \"$E1_TEMPLATE_DB\";" >/dev/null
  if ! psql "$BASE/$db" -X -q -v ON_ERROR_STOP=1 -c "$sql" >/dev/null 2>&1; then
    echo "[sql-mutants] M$i $name: MUTATION NOT APPLIED"
    survived=$((survived + 1))
  elif ( cd "$REPO" && E1_TEMPLATE_DB="$db" cargo test -q $TESTS -- --test-threads=4 $SKIPS >/dev/null 2>&1 ); then
    echo "[sql-mutants] M$i $name: SURVIVED"
    survived=$((survived + 1))
  else
    echo "[sql-mutants] M$i $name: killed"
    killed=$((killed + 1))
  fi
  psql "$E1_TEST_ADMIN_URL" -X -q -c "DROP DATABASE IF EXISTS \"$db\" WITH (FORCE);" >/dev/null 2>&1 || true
done <<< "$MUTANTS"

echo "[sql-mutants] killed $killed, survived or not applied $survived"
[ "$survived" -eq 0 ]
