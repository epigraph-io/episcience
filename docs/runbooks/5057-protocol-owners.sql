-- docs/runbooks/5057-protocol-owners.sql -- read-only: the protocols that name a
-- workflow of another group. Migration 5057 refuses to write one; it leaves
-- those that are stored as they are and does not fail on them. Run as the
-- migration owner, also after any workflow is given to another group:
--
--   psql -X -v ON_ERROR_STOP=1 -f docs/runbooks/5057-protocol-owners.sql
--
-- No row means there is none. It runs before and after 5056 and 5057: on a
-- database without `protocols.workflow_id` it lists nothing. A session that
-- row security keeps from seeing every row gets a row that says so.
--
-- Deleting a workflow deletes every protocol that names it, older ones of other
-- groups included. docs/deploy.md, "Contract v4", says how to detach one.
SELECT 'row security hides rows from this session' AS finding,
       NULL::uuid AS protocol_id, NULL::uuid AS protocol_group, NULL::text AS protocol_visibility,
       NULL::uuid AS workflow_id, NULL::uuid AS workflow_group, NULL::text AS workflow_visibility
 WHERE (pg_catalog.row_security_active('public.protocols') OR pg_catalog.row_security_active('public.workflows'))
   AND NOT public.epigraph_bypass()
UNION ALL
SELECT 'names a workflow of another group',
       p.id, p.owner_group_id, p.visibility::text, n.id, w.owner_group_id, w.visibility::text
  FROM public.protocols p
 CROSS JOIN LATERAL (SELECT (pg_catalog.to_jsonb(p) ->> 'workflow_id')::uuid AS id) n
  LEFT JOIN public.workflows w ON w.id = n.id
 WHERE n.id IS NOT NULL AND w.owner_group_id IS DISTINCT FROM p.owner_group_id
 ORDER BY 1, 2;
