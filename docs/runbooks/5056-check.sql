-- docs/runbooks/5056-check.sql -- read-only: what migrations 5056 and 5057 need
-- of the database they are applied to. Run as the migration owner, at 5054,
-- before `episcience-migrate run` (once 5056 is applied its last items are
-- listed, because the column is there and the key is gone):
--
--   psql -X -v ON_ERROR_STOP=1 -f docs/runbooks/5056-check.sql
--
-- It lists what is missing; no row means both can be applied. Contracts v3 and
-- v4 check the kernel's part of it again, except what needs kernel migration 426 (row
-- security on `experiments`), the table owners and the rows themselves.
WITH pk(t) AS (VALUES ('workflows'),('experiments'),('groups'),('samples'),('protocols')),
cols(t, c, ty) AS (VALUES ('workflows','owner_group_id','uuid'),('workflows','visibility',NULL),
  ('experiments','hypothesis_id','uuid'),('claims','id','uuid'),('claims','owner_group_id','uuid'),('claims','visibility',NULL),
  ('samples','owner_group_id','uuid'),('samples','visibility',NULL),('protocols','supersedes','uuid')),
privs(r, t, p) AS (VALUES ('epigraph_app','workflows','SELECT'),('epigraph_app','experiments','SELECT'),('epigraph_app','claims','SELECT'),
  ('epigraph_maintenance','workflows','SELECT'),('epigraph_maintenance','workflows','UPDATE'),('epigraph_maintenance','experiments','SELECT'),
  ('epigraph_maintenance','claims','SELECT'),('epigraph_maintenance','claims','UPDATE'),
  (current_user::text,'workflows','REFERENCES'),(current_user::text,'experiments','REFERENCES'),(current_user::text,'groups','REFERENCES')),
fns(f, r) AS (VALUES ('epigraph_bypass()','epigraph_app'),('epigraph_definer_bypass()','epigraph_app'),('epigraph_session_groups()','epigraph_app'),
  ('epigraph_writable_groups()','epigraph_app'),('epigraph_principal_id()','epigraph_app'),
  ('epigraph_live_memberships_unbound(uuid)','epigraph_maintenance')),
checks(item, ok) AS (
SELECT 'unique uuid id: '||t, EXISTS (SELECT 1 FROM pg_index i JOIN pg_attribute a ON a.attrelid=i.indrelid AND a.attnum=i.indkey[0]
   WHERE i.indrelid=to_regclass('public.'||t) AND i.indisunique AND i.indisvalid AND i.indimmediate AND i.indnkeyatts=1 AND i.indpred IS NULL
     AND a.attname='id' AND a.atttypid='uuid'::regtype) FROM pk
UNION ALL SELECT 'column: '||t||'.'||c, EXISTS (SELECT 1 FROM pg_attribute a WHERE a.attrelid=to_regclass('public.'||t) AND a.attname=c
   AND a.attnum>0 AND NOT a.attisdropped AND (ty IS NULL OR a.atttypid=ty::regtype)) FROM cols
UNION ALL SELECT 'ordinary table: '||t, coalesce((SELECT relkind='r' FROM pg_class WHERE oid=to_regclass('public.'||t)),false)
   FROM (VALUES ('workflows'),('experiments')) v(t)
UNION ALL SELECT 'row security on and forced: '||t, coalesce((SELECT relrowsecurity AND relforcerowsecurity FROM pg_class WHERE oid=to_regclass('public.'||t)),false)
   FROM (VALUES ('workflows'),('experiments'),('claims'),('protocols'),('samples')) v(t)
UNION ALL SELECT 'read policy: '||t, EXISTS (SELECT 1 FROM pg_policy WHERE polrelid=to_regclass('public.'||t) AND polpermissive AND polcmd IN ('r','*'))
   FROM (VALUES ('workflows'),('experiments'),('claims')) v(t)
UNION ALL SELECT 'grant: '||r||' '||p||' '||t, coalesce(has_table_privilege(r::name, to_regclass('public.'||t)::oid, p),false) FROM privs
UNION ALL SELECT 'function: '||f||' by '||r, coalesce(has_function_privilege(r::name, to_regprocedure('public.'||f)::oid, 'EXECUTE'),false) FROM fns
UNION ALL SELECT 'experiments row guard (kernel 426)', EXISTS (SELECT 1 FROM pg_trigger WHERE tgrelid=to_regclass('public.experiments') AND tgname='experiments_row_guard' AND tgenabled='O')
UNION ALL SELECT 'key protocols_supersedes_fkey under that name', EXISTS (SELECT 1 FROM pg_constraint WHERE conrelid=to_regclass('public.protocols') AND conname='protocols_supersedes_fkey' AND contype='f')
UNION ALL SELECT 'no workflow_id or run_samples yet', to_regclass('public.run_samples') IS NULL AND NOT EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid=to_regclass('public.protocols') AND attname='workflow_id' AND NOT attisdropped)
UNION ALL SELECT 'group visibility values', NOT EXISTS (SELECT 1 FROM public.workflows WHERE visibility IS NULL OR owner_group_id IS NULL OR visibility::text NOT IN ('public','group'))
UNION ALL SELECT 'every run has its claim', NOT EXISTS (SELECT 1 FROM public.experiments e WHERE e.hypothesis_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM public.claims c WHERE c.id=e.hypothesis_id))
UNION ALL SELECT 'table owners (protocols, samples, workflows, experiments) are this login', (SELECT count(*)=4 AND bool_and(relowner=current_user::regrole) FROM pg_class WHERE oid IN (to_regclass('public.protocols'),to_regclass('public.samples'),to_regclass('public.workflows'),to_regclass('public.experiments')))
UNION ALL SELECT 'this login sees every row', public.epigraph_bypass() OR (SELECT rolsuper OR rolbypassrls FROM pg_roles WHERE rolname=current_user)
)
SELECT item AS missing FROM checks WHERE ok IS NOT TRUE ORDER BY 1;
