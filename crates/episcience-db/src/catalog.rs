//! The tenancy catalog checks that `episcience-migrate verify` runs as the
//! deploy guard after the row-security migrations (and that the ratchet
//! tests share): each returns a list of findings, empty when the database
//! holds exactly what the tenancy model says.
//!
//! - [`definer_findings`] (ratchet R5): the SECURITY DEFINER `episcience_*`
//!   functions are exactly [`DEFINERS`], each owned by the kernel maintenance
//!   role, with `search_path` pinned and EXECUTE held by exactly its one
//!   EpiScience role; no trigger on an EpiScience table runs a definer other
//!   than the statement-level ones of [`STATEMENT_DEFINERS`] (R5b: row guards are INVOKER).
//! - [`row_security_findings`]: row security is enabled AND forced on all 16
//!   tables.
//! - [`grant_findings`]: the table ACLs are exactly the grant matrix (only
//!   the owner, the kernel application role on the kept-SELECT set,
//!   `episcience_rw` and the kernel maintenance role hold anything), and the
//!   ledger schema grants nothing beyond its owner.
//! - [`sentinel_findings`]: no EpiScience row is owned by the kernel's world
//!   or seed sentinel group.
//! - [`policy_findings`]: the policies are exactly the set of 5036, 5045 and 5056 (table, name,
//!   command, permissive or RESTRICTIVE, for PUBLIC), every expression opens
//!   with the two bypass arms, carries no world arm and calls no function
//!   outside the contract-v1 session helpers, and EVERY policy's USING and
//!   WITH CHECK equal, as rendered, the expressions of its class
//!   ([`expected_policy_expressions`]: T-PUB, owner, T-PRIV, T-APPEND,
//!   bypass-only, claim-visibility), so a loosened arm that the heuristics
//!   above cannot name (`OR (1 = 1)`, a public arm on the queue, a
//!   claim-visibility EXISTS without its correlation) is still refused; the
//!   bypass-only policies are bypass-only, and every owner policy is scoped
//!   to the writable groups. (The ratchets R1-R3
//!   hold the same on the template; this holds them on a LIVE database,
//!   where a hand fix or a later script could drop or loosen a policy.)
//! - [`principal_guard_findings`]: each of the 14 tenancy tables carries the
//!   enabled statement-level principal guard of 5036.
//! - [`signature_hash_guard_findings`]: countersignatures carries 5038's
//!   enabled, row-level, INVOKER insert-time signature-hash guard.
//! - [`trigger_findings`]: every `tenancy_*` trigger is enabled and defined as the
//!   migrations define it.
//! - [`function_findings`]: every `episcience_*` function is what the migrations
//!   define: body, language, volatility, invoker or definer, settings.
//! - [`kernel_link_findings`]: the keys of 5056 cascade.
//!
//! Every query is schema-qualified: the migrator's session runs with
//! `search_path = episcience_meta`. The reads need a session that row
//! security does not filter (the migration owner).
use std::collections::{BTreeMap, BTreeSet};

use sqlx::{PgConnection, Row};

use crate::ledger::{parse_fingerprint, EPISCIENCE_TABLES, LEDGER_SCHEMA, MIGRATOR};

/// One maintenance-owned definer: its signature (as `regprocedure` renders
/// it without the schema) and the one EpiScience role that may EXECUTE it
/// (`None`: a trigger function nobody calls directly), and the lock timeout it
/// sets for itself, as `proconfig` spells it (`None`: the caller's).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Definer {
    pub signature: &'static str,
    pub execute: Option<&'static str>,
    pub lock_timeout: Option<&'static str>,
}

/// The closed definer set (brief 7.4, plus `episcience_members_all_public`:
/// the member half of publishability counted over rows the session cannot
/// see). Adding a definer means adding it here in the same change, where
/// review sees it.
pub const DEFINERS: [Definer; 21] = [
    Definer {
        signature: "episcience_lock_readable(text,uuid)",
        execute: Some("episcience_rw"),
        lock_timeout: None,
    },
    Definer {
        signature: "episcience_lock_widening_inputs(text,uuid[])",
        execute: Some("episcience_rw"),
        lock_timeout: None,
    },
    Definer {
        signature: "episcience_members_all_public(text,uuid)",
        execute: Some("episcience_rw"),
        lock_timeout: None,
    },
    Definer {
        signature: "episcience_maint_backfill_owners(uuid,boolean)",
        execute: Some("episcience_maint_ops"),
        lock_timeout: None,
    },
    Definer {
        signature: "episcience_maint_backfill_reverse(jsonb)",
        execute: Some("episcience_maint_ops"),
        lock_timeout: None,
    },
    Definer {
        signature: "episcience_propagate_parent_tenancy()",
        execute: None,
        lock_timeout: None,
    },
    Definer {
        signature: "episcience_propagate_blob_tenancy()",
        execute: None,
        lock_timeout: None,
    },
    Definer {
        signature: "episcience_propagate_run_sample_tenancy()",
        execute: None,
        lock_timeout: None,
    },
    Definer {
        signature: "episcience_protocol_id_unused()",
        execute: None,
        lock_timeout: None,
    },
    Definer {
        signature: "episcience_protocol_predecessor_kept()",
        execute: None,
        lock_timeout: None,
    },
    Definer {
        signature: "episcience_queue_claim(text,interval)",
        execute: Some("episcience_queue"),
        lock_timeout: Some("lock_timeout=1s"),
    },
    Definer {
        signature: "episcience_queue_defer(uuid,uuid,interval,text)",
        execute: Some("episcience_queue"),
        lock_timeout: None,
    },
    Definer {
        signature: "episcience_queue_finish(uuid,uuid,text,text)",
        execute: Some("episcience_queue"),
        lock_timeout: Some("lock_timeout=1s"),
    },
    Definer {
        signature: "episcience_queue_hold(uuid,uuid)",
        execute: Some("episcience_queue"),
        lock_timeout: None,
    },
    Definer {
        signature: "episcience_queue_renew(uuid,uuid,interval)",
        execute: Some("episcience_queue"),
        lock_timeout: None,
    },
    Definer {
        signature: "episcience_queue_retry(uuid,uuid,interval,text)",
        execute: Some("episcience_queue"),
        lock_timeout: None,
    },
    Definer {
        signature: "episcience_queue_take_failure()",
        execute: Some("episcience_queue"),
        lock_timeout: None,
    },
    Definer {
        signature: "episcience_owner_worklist(text,integer)",
        execute: Some("episcience_queue"),
        lock_timeout: None,
    },
    Definer {
        signature: "episcience_countersign_chain_head(uuid)",
        execute: Some("episcience_rw"),
        lock_timeout: None,
    },
    Definer {
        signature: "episcience_maint_sweep_narrowed()",
        execute: Some("episcience_maint_ops"),
        lock_timeout: None,
    },
    Definer {
        signature: "episcience_maint_unpublishable_public()",
        execute: Some("episcience_maint_ops"),
        lock_timeout: None,
    },
];

/// The trigger functions that are the only definers a trigger may run, and
/// only from an AFTER ... FOR EACH STATEMENT trigger: a synthesis' or sample's
/// pair to its children (5035), a blob's pair to its claim links (5045), a
/// sample's pair to its run links and the refusal to delete a superseded
/// protocol without its workflow (5056), and the refusal to give the id of a
/// protocol that is gone to another (5057).
pub const STATEMENT_DEFINERS: [&str; 5] = [
    "episcience_propagate_parent_tenancy",
    "episcience_propagate_blob_tenancy",
    "episcience_propagate_run_sample_tenancy",
    "episcience_protocol_id_unused",
    "episcience_protocol_predecessor_kept",
];

/// The role every definer is owned by.
pub const DEFINER_OWNER: &str = "epigraph_maintenance";

/// The one `search_path` every EpiScience function pins.
pub const PINNED_SEARCH_PATH: &str = "search_path=public, pg_temp";

/// The ownership tables whose rows the application reads and writes in full.
pub const OWNERSHIP_TABLES: [&str; 12] = [
    "syntheses",
    "synthesis_clusters",
    "synthesis_embeddings",
    "synthesis_staleness_events",
    "synthesis_provo_edges",
    "synthesis_claim_membership",
    "samples",
    "sample_claims",
    "protocols",
    "blobs",
    "blob_claims",
    "run_samples",
];

/// Read and append only for the application (their updates are definers').
pub const APPEND_TABLES: [&str; 2] = ["synthesis_jobs", "countersignatures"];

/// Frozen: no application privilege at all.
pub const FROZEN_TABLES: [&str; 2] = ["synthesis_shares", "episcience_worker_state"];

/// The kernel's world and seed sentinel groups (contract item C6).
pub const SENTINEL_GROUPS: [&str; 2] = [
    "00000000-0000-0000-0000-000000000000",
    "00000000-0000-0000-0000-00000000dead",
];

const S: &str = "SELECT";
const I: &str = "INSERT";
const U: &str = "UPDATE";
const D: &str = "DELETE";

/// The EpiScience tables the kernel's entity registry names: the kept-SELECT
/// set, readable by the kernel application role (computed exactly as 5036
/// computes it).
pub async fn kept_select_tables(conn: &mut PgConnection) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT e.table_name::text FROM public.entity_types e \
          WHERE e.schema_name = 'public' AND e.table_name = ANY($1) ORDER BY 1",
    )
    .bind(EPISCIENCE_TABLES.to_vec())
    .fetch_all(conn)
    .await
}

/// The grant matrix of brief 7.5: table -> grantee -> privileges, for every
/// grantee other than the table's owner. Everything absent is expected to be
/// absent.
pub fn expected_grants(kept: &[String]) -> BTreeMap<String, BTreeMap<String, BTreeSet<String>>> {
    let set = |xs: &[&str]| xs.iter().map(|x| x.to_string()).collect::<BTreeSet<_>>();
    let mut out = BTreeMap::new();
    for t in EPISCIENCE_TABLES {
        let mut g: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        g.insert(DEFINER_OWNER.to_string(), set(&[S, I, U, D]));
        if OWNERSHIP_TABLES.contains(&t) {
            g.insert("episcience_rw".to_string(), set(&[S, I, U, D]));
        } else if APPEND_TABLES.contains(&t) {
            g.insert("episcience_rw".to_string(), set(&[S, I]));
        }
        if kept.iter().any(|k| k == t) {
            g.insert("epigraph_app".to_string(), set(&[S]));
        }
        out.insert(t.to_string(), g);
    }
    out
}

/// R5 + R5b. See the module doc.
pub async fn definer_findings(conn: &mut PgConnection) -> Result<Vec<String>, sqlx::Error> {
    let mut out = Vec::new();
    let rows = sqlx::query(
        "SELECT regexp_replace(p.oid::pg_catalog.regprocedure::text, '^public\\.', '') AS sig, \
                pg_catalog.pg_get_userbyid(p.proowner) AS owner, \
                coalesce(p.proconfig, ARRAY[]::text[]) AS config, \
                p.proacl IS NULL AS default_acl, \
                coalesce((SELECT array_agg(CASE WHEN a.grantee = 0 THEN 'PUBLIC' \
                                                ELSE pg_catalog.pg_get_userbyid(a.grantee) END ORDER BY 1) \
                            FROM pg_catalog.aclexplode(p.proacl) a \
                           WHERE a.privilege_type = 'EXECUTE' AND a.grantee <> p.proowner), \
                         ARRAY[]::text[]) AS executors \
           FROM pg_catalog.pg_proc p \
          WHERE p.pronamespace = 'public'::pg_catalog.regnamespace \
            AND p.proname LIKE 'episcience\\_%' AND p.prosecdef \
          ORDER BY 1",
    )
    .fetch_all(&mut *conn)
    .await?;
    let expected: BTreeMap<&str, &Definer> = DEFINERS.iter().map(|d| (d.signature, d)).collect();
    let mut seen = BTreeSet::new();
    for r in &rows {
        let sig: String = r.get("sig");
        let owner: String = r.get("owner");
        let config: Vec<String> = r.get("config");
        let default_acl: bool = r.get("default_acl");
        let executors: Vec<String> = r.get("executors");
        let Some(want) = expected.get(sig.as_str()) else {
            out.push(format!(
                "R5: {sig} is SECURITY DEFINER but not in the definer set"
            ));
            continue;
        };
        seen.insert(sig.clone());
        if owner != DEFINER_OWNER {
            out.push(format!(
                "R5: {sig} is owned by {owner}, not {DEFINER_OWNER}"
            ));
        }
        let want_config: Vec<&str> = std::iter::once(PINNED_SEARCH_PATH)
            .chain(want.lock_timeout)
            .collect();
        if config != want_config {
            out.push(format!("R5: {sig} pins {config:?}, not {want_config:?}"));
        }
        let want_exec: Vec<String> = want.execute.iter().map(|w| w.to_string()).collect();
        if default_acl {
            out.push(format!(
                "R5: {sig} keeps the default EXECUTE for PUBLIC (never revoked)"
            ));
        } else if executors != want_exec {
            out.push(format!(
                "R5: {sig} is executable by {executors:?}, expected exactly {want_exec:?}"
            ));
        }
    }
    for d in DEFINERS {
        if !seen.contains(d.signature) {
            out.push(format!(
                "R5: {} is missing or not SECURITY DEFINER",
                d.signature
            ));
        }
    }

    // R5b: a trigger on an EpiScience table runs a definer only as the
    // statement-level AFTER propagation. `tgtype`: bit 0 = FOR EACH ROW,
    // bit 1 = BEFORE, bit 6 = INSTEAD OF.
    let trig = sqlx::query(
        "SELECT c.relname::text AS rel, t.tgname::text AS tg, p.proname::text AS fn, \
                (t.tgtype & 1) = 1 AS per_row, (t.tgtype & 66) <> 0 AS before \
           FROM pg_catalog.pg_trigger t \
           JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid \
           JOIN pg_catalog.pg_proc p ON p.oid = t.tgfoid \
          WHERE NOT t.tgisinternal AND p.prosecdef \
            AND c.relnamespace = 'public'::pg_catalog.regnamespace \
            AND c.relname = ANY($1) \
          ORDER BY 1, 2",
    )
    .bind(EPISCIENCE_TABLES.to_vec())
    .fetch_all(&mut *conn)
    .await?;
    for r in &trig {
        let (rel, tg, f): (String, String, String) = (r.get("rel"), r.get("tg"), r.get("fn"));
        let (per_row, before): (bool, bool) = (r.get("per_row"), r.get("before"));
        if !STATEMENT_DEFINERS.contains(&f.as_str()) || per_row || before {
            out.push(format!(
                "R5b: trigger {tg} on {rel} runs the SECURITY DEFINER {f} (only a statement-level AFTER definer of the closed set may)"
            ));
        }
    }
    Ok(out)
}

/// Row security enabled and forced on all 16 tables.
pub async fn row_security_findings(conn: &mut PgConnection) -> Result<Vec<String>, sqlx::Error> {
    let rows: Vec<(String, bool, bool)> = sqlx::query_as(
        "SELECT c.relname::text, c.relrowsecurity, c.relforcerowsecurity \
           FROM pg_catalog.pg_class c \
          WHERE c.relnamespace = 'public'::pg_catalog.regnamespace AND c.relname = ANY($1) \
          ORDER BY 1",
    )
    .bind(EPISCIENCE_TABLES.to_vec())
    .fetch_all(&mut *conn)
    .await?;
    let mut out = Vec::new();
    for t in EPISCIENCE_TABLES {
        match rows.iter().find(|r| r.0 == t) {
            None => out.push(format!("rls: table {t} does not exist")),
            Some((_, enabled, forced)) => {
                if !enabled {
                    out.push(format!("rls: row security is not enabled on {t}"));
                }
                if !forced {
                    out.push(format!("rls: row security is not forced on {t}"));
                }
            }
        }
    }
    Ok(out)
}

/// The table ACLs equal the grant matrix, and the ledger schema grants
/// nothing beyond its owner.
pub async fn grant_findings(conn: &mut PgConnection) -> Result<Vec<String>, sqlx::Error> {
    let kept = kept_select_tables(conn).await?;
    let expected = expected_grants(&kept);
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT c.relname::text, \
                CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(a.grantee) END, \
                a.privilege_type \
           FROM pg_catalog.pg_class c \
           CROSS JOIN LATERAL pg_catalog.aclexplode(c.relacl) a \
          WHERE c.relnamespace = 'public'::pg_catalog.regnamespace AND c.relname = ANY($1) \
            AND a.grantee <> c.relowner",
    )
    .bind(EPISCIENCE_TABLES.to_vec())
    .fetch_all(&mut *conn)
    .await?;
    let mut actual: BTreeMap<String, BTreeMap<String, BTreeSet<String>>> = BTreeMap::new();
    for (t, g, p) in rows {
        actual.entry(t).or_default().entry(g).or_default().insert(p);
    }
    let mut out = Vec::new();
    for (t, want) in &expected {
        let empty = BTreeMap::new();
        let have = actual.get(t).unwrap_or(&empty);
        let grantees: BTreeSet<&String> = want.keys().chain(have.keys()).collect();
        for g in grantees {
            let w = want.get(g).cloned().unwrap_or_default();
            let h = have.get(g).cloned().unwrap_or_default();
            if w != h {
                out.push(format!(
                    "grants: {g} holds {h:?} on {t}, the matrix says {w:?}"
                ));
            }
        }
    }
    let schema: Vec<String> = sqlx::query_scalar(
        "SELECT CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(a.grantee) END \
                || ' ' || a.privilege_type \
           FROM pg_catalog.pg_namespace n \
           CROSS JOIN LATERAL pg_catalog.aclexplode(n.nspacl) a \
          WHERE n.nspname = $1 AND a.grantee <> n.nspowner \
          ORDER BY 1",
    )
    .bind(LEDGER_SCHEMA)
    .fetch_all(&mut *conn)
    .await?;
    for s in schema {
        out.push(format!(
            "grants: schema {LEDGER_SCHEMA} grants {s} beyond its owner"
        ));
    }
    Ok(out)
}

/// The 14 tables that carry the ownership pair.
pub const TENANCY_TABLES: [&str; 14] = [
    "syntheses",
    "synthesis_clusters",
    "synthesis_embeddings",
    "synthesis_staleness_events",
    "synthesis_provo_edges",
    "synthesis_claim_membership",
    "synthesis_jobs",
    "samples",
    "sample_claims",
    "protocols",
    "blobs",
    "blob_claims",
    "run_samples",
    "countersignatures",
];

/// No EpiScience row owned by the world or seed sentinel.
pub async fn sentinel_findings(conn: &mut PgConnection) -> Result<Vec<String>, sqlx::Error> {
    let mut out = Vec::new();
    for t in TENANCY_TABLES {
        // `t` is one of the fixed names above, never input.
        let n: i64 = sqlx::query_scalar(&format!(
            "SELECT count(*) FROM public.{t} WHERE owner_group_id = ANY($1::uuid[])"
        ))
        .bind(SENTINEL_GROUPS.to_vec())
        .fetch_one(&mut *conn)
        .await?;
        if n > 0 {
            out.push(format!(
                "sentinel: {n} {t} rows are owned by the world or seed group"
            ));
        }
    }
    Ok(out)
}

/// Every derived row carries its parent's ownership pair (5050's
/// `episcience_derived_pair_mismatches`): one finding per child table and
/// parent that has rows in another pair, and one per group protocol with a
/// public version (5052). `run_samples` (5056) is read here and not in the
/// helper, whose rows the maintenance sweep acts on table by table. The helper counts what the session can
/// see, so a session that does not see every row is itself a finding.
pub async fn derived_pair_findings(conn: &mut PgConnection) -> Result<Vec<String>, sqlx::Error> {
    let sees_every_row: bool =
        sqlx::query_scalar("SELECT public.episcience_session_is_privileged()")
            .fetch_one(&mut *conn)
            .await?;
    if !sees_every_row {
        return Ok(vec![
            "derived rows: this session does not see every row (connect as the migration owner)"
                .into(),
        ]);
    }
    let rows: Vec<(String, String, uuid::Uuid, String, i64, i64)> = sqlx::query_as(
        "SELECT child_table, parent_table, parent_id, parent_visibility, n_rows, n_public
           FROM public.episcience_derived_pair_mismatches()
         UNION ALL
         SELECT 'run_samples', 'samples', p.id, p.visibility::text,
                count(*), count(*) FILTER (WHERE x.visibility = 'public')
           FROM public.run_samples x JOIN public.samples p ON p.id = x.sample_id
          WHERE (x.owner_group_id, x.visibility) IS DISTINCT FROM (p.owner_group_id, p.visibility)
          GROUP BY p.id, p.visibility",
    )
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(child, parent, id, visibility, n, public)| {
            format!(
                "derived rows: {n} {child} rows ({public} public) differ from the pair of \
                 their {visibility} parent {parent} {id}"
            )
        })
        .collect())
}

/// The two bypass arms every policy expression opens with, as Postgres 16
/// renders them (`pg_get_expr`).
pub const BYPASS_ARMS: &str = "(( SELECT epigraph_bypass() AS epigraph_bypass) OR ( SELECT epigraph_definer_bypass() AS epigraph_definer_bypass)";

/// The contract-v1 session helpers (C2): the only functions a policy calls.
pub const POLICY_HELPERS: [&str; 5] = [
    "epigraph_bypass",
    "epigraph_definer_bypass",
    "epigraph_session_groups",
    "epigraph_writable_groups",
    "epigraph_principal_id",
];

/// The tables whose rows cite a claim: each carries a RESTRICTIVE
/// `<t>_claim_visible` policy.
pub const CLAIM_VISIBLE_TABLES: [&str; 5] = [
    "synthesis_claim_membership",
    "sample_claims",
    "blob_claims",
    "countersignatures",
    "synthesis_provo_edges",
];

/// One expected policy: table, name, `polcmd` (`r` `a` `w` `d` `*`),
/// permissive.
pub type ExpectedPolicy = (String, String, char, bool);

/// The policy set of 5036, 5045 and 5056, derived from the table classes.
pub fn expected_policies() -> BTreeSet<ExpectedPolicy> {
    let mut out = BTreeSet::new();
    let mut add = |t: &str, suffix: &str, cmd: char, permissive: bool| {
        out.insert((t.to_string(), format!("{t}_{suffix}"), cmd, permissive));
    };
    for t in OWNERSHIP_TABLES {
        add(t, "tenancy", '*', true);
        add(t, "update_owner", 'w', false);
        add(t, "delete_owner", 'd', false);
    }
    for t in APPEND_TABLES {
        add(t, "read", 'r', true);
        add(t, "insert", 'a', true);
        add(t, "bypass_update", 'w', true);
        add(t, "bypass_delete", 'd', true);
    }
    for t in FROZEN_TABLES {
        add(t, "bypass_all", '*', true);
    }
    for t in CLAIM_VISIBLE_TABLES {
        add(t, "claim_visible", '*', false);
    }
    add("protocols", "workflow_visible", '*', false);
    add("run_samples", "run_visible", '*', false);
    out
}

/// The T-PUB read expression (`<t>_tenancy` USING), as rendered.
pub fn tenancy_read_shape() -> String {
    format!(
        "{BYPASS_ARMS} OR ((visibility)::text = 'public'::text) OR (owner_group_id = ANY (( SELECT epigraph_session_groups() AS epigraph_session_groups)::uuid[])))"
    )
}

/// The T-PUB write expression (`<t>_tenancy` WITH CHECK), as rendered.
pub fn tenancy_write_shape() -> String {
    format!(
        "{BYPASS_ARMS} OR (owner_group_id = ANY (( SELECT epigraph_writable_groups() AS epigraph_writable_groups)::uuid[])))"
    )
}

/// The T-PRIV read expression (`synthesis_jobs_read` USING): the session's
/// groups, no public arm.
pub fn session_groups_read_shape() -> String {
    format!(
        "{BYPASS_ARMS} OR (owner_group_id = ANY (( SELECT epigraph_session_groups() AS epigraph_session_groups)::uuid[])))"
    )
}

/// The T-PRIV insert expression (`synthesis_jobs_insert` WITH CHECK): a
/// writable group AND the session's own principal.
pub fn job_insert_shape() -> String {
    format!(
        "{BYPASS_ARMS} OR ((owner_group_id = ANY (( SELECT epigraph_writable_groups() AS epigraph_writable_groups)::uuid[])) AND (principal_id = ( SELECT epigraph_principal_id() AS epigraph_principal_id))))"
    )
}

/// The bypass-only expression (the queue's and the ledger's UPDATE/DELETE,
/// the frozen tables).
pub fn bypass_only_shape() -> String {
    format!("{BYPASS_ARMS})")
}

/// The claim-visibility read-through (`<t>_claim_visible`, both sides): the
/// cited claim readable on the session's own claims row security, correlated
/// on the row's claim column; on `synthesis_provo_edges` only for a claim
/// target.
pub fn claim_visible_shape(table: &str) -> String {
    let (kind_arm, column) = if table == "synthesis_provo_edges" {
        (" OR (target_kind <> 'claim'::text)", "target_id")
    } else {
        ("", "claim_id")
    };
    format!(
        "{BYPASS_ARMS}{kind_arm} OR (EXISTS ( SELECT 1\n   FROM claims c\n  WHERE (c.id = {table}.{column}))))"
    )
}

/// The workflow read-through (`protocols_workflow_visible`, both sides): a
/// protocol that names a workflow is readable only while that workflow is, on
/// the session's own row security.
pub fn workflow_visible_shape() -> String {
    format!(
        "{BYPASS_ARMS} OR (workflow_id IS NULL) OR (EXISTS ( SELECT 1\n   FROM workflows w\n  WHERE (w.id = protocols.workflow_id))))"
    )
}

/// The run read-through (`run_samples_run_visible`, both sides): the run's
/// hypothesis claim readable on the session's own row security.
pub fn run_visible_shape() -> String {
    format!(
        "{BYPASS_ARMS} OR (EXISTS ( SELECT 1\n   FROM (experiments e\n     JOIN claims c ON ((c.id = e.hypothesis_id)))\n  WHERE (e.id = run_samples.run_id))))"
    )
}

/// One policy's expected (USING, WITH CHECK), as `pg_get_expr` renders them
/// on Postgres 16 with `public.` stripped (`None`: the side the command has
/// no expression for).
pub type PolicyExprs = (Option<String>, Option<String>);

/// Every policy of [`expected_policies`], keyed by (table, name), with the
/// exact expressions of its class (brief 7.2).
pub fn expected_policy_expressions() -> BTreeMap<(String, String), PolicyExprs> {
    let mut out = BTreeMap::new();
    let mut add = |t: &str, suffix: &str, using: Option<String>, check: Option<String>| {
        out.insert((t.to_string(), format!("{t}_{suffix}")), (using, check));
    };
    let (read, write, bypass) = (
        tenancy_read_shape(),
        tenancy_write_shape(),
        bypass_only_shape(),
    );
    for t in OWNERSHIP_TABLES {
        add(t, "tenancy", Some(read.clone()), Some(write.clone()));
        add(t, "update_owner", Some(write.clone()), Some(write.clone()));
        add(t, "delete_owner", Some(write.clone()), None);
    }
    for t in APPEND_TABLES {
        let (r, i) = if t == "synthesis_jobs" {
            (session_groups_read_shape(), job_insert_shape())
        } else {
            (read.clone(), write.clone())
        };
        add(t, "read", Some(r), None);
        add(t, "insert", None, Some(i));
        add(
            t,
            "bypass_update",
            Some(bypass.clone()),
            Some(bypass.clone()),
        );
        add(t, "bypass_delete", Some(bypass.clone()), None);
    }
    for t in FROZEN_TABLES {
        add(t, "bypass_all", Some(bypass.clone()), Some(bypass.clone()));
    }
    for t in CLAIM_VISIBLE_TABLES {
        let e = claim_visible_shape(t);
        add(t, "claim_visible", Some(e.clone()), Some(e));
    }
    for (t, suffix, e) in [
        ("protocols", "workflow_visible", workflow_visible_shape()),
        ("run_samples", "run_visible", run_visible_shape()),
    ] {
        add(t, suffix, Some(e.clone()), Some(e));
    }
    out
}

/// The functions an expression calls: every identifier immediately followed
/// by `(` (the renderer writes a call with no space; `ANY (`, `EXISTS (` and
/// casts carry one).
fn called_functions(e: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut ident = String::new();
    for ch in e.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' {
            ident.push(ch);
        } else {
            if ch == '(' && !ident.is_empty() && !ident.starts_with(|c: char| c.is_ascii_digit()) {
                out.push(ident.trim_start_matches("public.").to_string());
            }
            ident.clear();
        }
    }
    out
}

/// A world arm: a `true` disjunct or a sentinel group literal.
fn has_world_arm(e: &str) -> bool {
    let lower = e.to_ascii_lowercase();
    let word_true = lower.match_indices("true").any(|(i, _)| {
        let before = lower[..i].chars().last();
        let after = lower[i + 4..].chars().next();
        let boundary =
            |c: Option<char>| !matches!(c, Some(c) if c.is_ascii_alphanumeric() || c == '_');
        boundary(before) && boundary(after)
    });
    word_true || SENTINEL_GROUPS.iter().any(|g| e.contains(g))
}

/// A policy as the catalog holds it: table, name, command, permissive,
/// for PUBLIC, USING, WITH CHECK.
type PolicyRow = (
    String,
    String,
    String,
    bool,
    bool,
    Option<String>,
    Option<String>,
);

/// See the module doc.
pub async fn policy_findings(conn: &mut PgConnection) -> Result<Vec<String>, sqlx::Error> {
    let rows: Vec<PolicyRow> = sqlx::query_as(
        "SELECT c.relname::text, p.polname::text, p.polcmd::text, p.polpermissive, \
                    p.polroles = ARRAY[0::oid], \
                    pg_catalog.pg_get_expr(p.polqual, p.polrelid), \
                    pg_catalog.pg_get_expr(p.polwithcheck, p.polrelid) \
               FROM pg_catalog.pg_policy p JOIN pg_catalog.pg_class c ON c.oid = p.polrelid \
              WHERE c.relnamespace = 'public'::pg_catalog.regnamespace AND c.relname = ANY($1) \
              ORDER BY 1, 2",
    )
    .bind(EPISCIENCE_TABLES.to_vec())
    .fetch_all(&mut *conn)
    .await?;
    let expected = expected_policies();
    let shapes = expected_policy_expressions();
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    // `pg_get_expr` qualifies a name that is not on the session's
    // `search_path` (the migrator's is `episcience_meta`): read every
    // expression as it renders under `public`, the form the shapes use.
    let unqualify = |e: &Option<String>| e.as_ref().map(|e| e.replace("public.", ""));
    for (table, name, cmd, permissive, for_public, using, check) in &rows {
        let (using, check) = (&unqualify(using), &unqualify(check));
        let who = format!("{table}.{name}");
        let key = (
            table.clone(),
            name.clone(),
            cmd.chars().next().unwrap_or('?'),
            *permissive,
        );
        if !expected.contains(&key) {
            out.push(format!(
                "policies: {who} ({cmd}, {}) is not in the model",
                if *permissive {
                    "permissive"
                } else {
                    "RESTRICTIVE"
                }
            ));
        }
        seen.insert(key);
        if !for_public {
            out.push(format!("policies: {who} is not for PUBLIC"));
        }
        let exprs: Vec<&String> = using.iter().chain(check.iter()).collect();
        if exprs.is_empty() {
            out.push(format!("policies: {who} has no expression"));
        }
        for e in &exprs {
            if !(e.as_str() == format!("{BYPASS_ARMS})")
                || e.starts_with(&format!("{BYPASS_ARMS} OR ")))
            {
                out.push(format!(
                    "policies: {who} does not open with the bypass arms"
                ));
            }
            if has_world_arm(e) {
                out.push(format!("policies: {who} carries a world arm: {e}"));
            }
            for f in called_functions(e) {
                if !POLICY_HELPERS.contains(&f.as_str()) {
                    out.push(format!(
                        "policies: {who} calls {f}, which is not a contract-v1 helper"
                    ));
                }
            }
        }
        let bypass_only = bypass_only_shape();
        if let Some((want_using, want_check)) = shapes.get(&(table.clone(), name.clone())) {
            if using != want_using {
                out.push(format!(
                    "policies: {who}: the read shape differs from the model (USING)"
                ));
            }
            if check != want_check {
                out.push(format!(
                    "policies: {who}: the write shape differs from the model (WITH CHECK)"
                ));
            }
        }
        if name.contains("_bypass_") && exprs.iter().any(|e| **e != bypass_only) {
            out.push(format!("policies: {who} is not bypass-only"));
        }
        if (name.ends_with("_update_owner") || name.ends_with("_delete_owner"))
            && exprs
                .iter()
                .any(|e| !e.contains("epigraph_writable_groups()"))
        {
            out.push(format!(
                "policies: {who} is not scoped to the writable groups"
            ));
        }
    }
    for (table, name, cmd, permissive) in expected.difference(&seen) {
        out.push(format!(
            "policies: {table}.{name} ({cmd}, {}) is missing",
            if *permissive {
                "permissive"
            } else {
                "RESTRICTIVE"
            }
        ));
    }
    Ok(out)
}

/// The statement-level principal guard of 5036 on each tenancy table:
/// enabled, BEFORE, FOR EACH STATEMENT, on INSERT, UPDATE and DELETE,
/// running `episcience_require_principal`.
pub async fn principal_guard_findings(conn: &mut PgConnection) -> Result<Vec<String>, sqlx::Error> {
    // `tgtype`: bit 0 FOR EACH ROW, bit 1 BEFORE, bits 2/3/4 INSERT/DELETE/UPDATE.
    let ok: Vec<String> = sqlx::query_scalar(
        "SELECT c.relname::text \
           FROM pg_catalog.pg_trigger t \
           JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid \
           JOIN pg_catalog.pg_proc p ON p.oid = t.tgfoid \
          WHERE c.relnamespace = 'public'::pg_catalog.regnamespace AND c.relname = ANY($1) \
            AND t.tgname = 'tenancy_05_principal' AND NOT t.tgisinternal \
            AND t.tgenabled = 'O' AND p.proname = 'episcience_require_principal' \
            AND (t.tgtype & 1) = 0 AND (t.tgtype & 2) = 2 AND (t.tgtype & 28) = 28",
    )
    .bind(TENANCY_TABLES.to_vec())
    .fetch_all(&mut *conn)
    .await?;
    Ok(TENANCY_TABLES
        .iter()
        .filter(|t| !ok.iter().any(|o| o == *t))
        .map(|t| format!("guards: {t} lacks the enabled statement-level principal guard"))
        .collect())
}

/// The signature-hash guard of 5038 on countersignatures: enabled, BEFORE,
/// FOR EACH ROW, on INSERT, running the INVOKER
/// `episcience_require_signature_hash`. From the first application login on
/// (the worker, E1f) a row without its chain link must be refused at insert,
/// not only found later by the link check.
pub async fn signature_hash_guard_findings(
    conn: &mut PgConnection,
) -> Result<Vec<String>, sqlx::Error> {
    // `tgtype`: bit 0 FOR EACH ROW, bit 1 BEFORE, bit 2 INSERT.
    let ok: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 \
           FROM pg_catalog.pg_trigger t \
           JOIN pg_catalog.pg_proc p ON p.oid = t.tgfoid \
          WHERE t.tgrelid = 'public.countersignatures'::pg_catalog.regclass \
            AND t.tgname = 'tenancy_25_signature_hash' AND NOT t.tgisinternal \
            AND t.tgenabled = 'O' AND p.proname = 'episcience_require_signature_hash' \
            AND p.pronamespace = 'public'::pg_catalog.regnamespace AND NOT p.prosecdef \
            AND (t.tgtype & 1) = 1 AND (t.tgtype & 2) = 2 AND (t.tgtype & 4) = 4)",
    )
    .fetch_one(&mut *conn)
    .await?;
    Ok(if ok {
        Vec::new()
    } else {
        vec!["guards: countersignatures lacks the enabled insert-time signature-hash guard".into()]
    })
}

/// Every trigger on the EpiScience tables as the migrations leave it, one line each: the table and
/// the full `pg_get_triggerdef`, every name outside `pg_catalog` qualified.
pub const TENANCY_TRIGGERS: &str = include_str!("../../../migrations/tenancy_triggers.fingerprint");

/// The lines of [`TENANCY_TRIGGERS`] as (table, trigger, definition).
#[must_use]
pub fn expected_triggers() -> Vec<(String, String, String)> {
    parse_fingerprint(TENANCY_TRIGGERS)
        .iter()
        .filter_map(|line| {
            let (table, definition) = line.split_once(' ')?;
            let trigger = definition
                .strip_prefix("CREATE TRIGGER ")?
                .split(' ')
                .next()?;
            Some((table.into(), trigger.into(), definition.into()))
        })
        .collect()
}

/// Each trigger of [`expected_triggers`] is there, enabled and defined as the
/// migrations define it: timing, events, columns, level, condition and function. The
/// definitions are read with only `pg_catalog` on the search path: Postgres leaves the
/// schema out of a name the path finds, and the migrator's own path would hide that a
/// function is one of another schema. A trigger on an EpiScience table that no
/// migration creates is named too, unless it is disabled.
pub async fn trigger_findings(conn: &mut PgConnection) -> Result<Vec<String>, sqlx::Error> {
    const SET_PATH: &str = "SELECT pg_catalog.set_config('search_path', $1, false)";
    let path: String = sqlx::query_scalar("SELECT pg_catalog.current_setting('search_path')")
        .fetch_one(&mut *conn)
        .await?;
    sqlx::query(SET_PATH)
        .bind("pg_catalog")
        .execute(&mut *conn)
        .await?;
    let found: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT c.relname::text, t.tgname::text, pg_catalog.pg_get_triggerdef(t.oid), t.tgenabled::text \
           FROM pg_catalog.pg_trigger t \
           JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid \
          WHERE c.relnamespace = 'public'::pg_catalog.regnamespace AND c.relname = ANY($1) \
            AND NOT t.tgisinternal AND t.tgenabled <> 'D' ORDER BY 1, 2",
    )
    .bind(EPISCIENCE_TABLES.to_vec())
    .fetch_all(&mut *conn)
    .await?;
    sqlx::query(SET_PATH).bind(path).execute(&mut *conn).await?;
    let mut out = Vec::new();
    let expected = expected_triggers();
    for (table, trigger, definition) in &expected {
        match found
            .iter()
            .find(|f| f.0 == *table && f.1 == *trigger && f.3 == "O")
        {
            None => out.push(format!("guards: {table} lacks the enabled {trigger}")),
            Some(f) if f.2 != *definition => out.push(format!(
                "guards: {table}.{trigger} is not as the migrations create it"
            )),
            Some(_) => {}
        }
    }
    for (table, trigger, ..) in &found {
        if !expected.iter().any(|e| e.0 == *table && e.1 == *trigger) {
            out.push(format!(
                "guards: {table} has the trigger {trigger}, which no migration creates"
            ));
        }
    }
    Ok(out)
}

/// What a migration's `CREATE FUNCTION` says of an `episcience_*` function, in the
/// catalog's terms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionDefinition {
    pub language: String,
    /// `pg_proc.provolatile`: `v`, `s` or `i`.
    pub volatility: String,
    pub definer: bool,
    /// `pg_proc.proisstrict`: a NULL argument answers NULL without a call.
    pub strict: bool,
    /// `pg_proc.proconfig`, in the order written.
    pub settings: Vec<String>,
    pub body: String,
}

/// The `episcience_*` functions these migrations (in order) leave: for each, its last
/// `CREATE FUNCTION public.<name>(...) ... AS $fn$...$fn$;`.
#[must_use]
pub fn defined_functions<'a>(
    migrations: impl IntoIterator<Item = &'a str>,
) -> BTreeMap<String, FunctionDefinition> {
    let create = regex::Regex::new(
        r"(?ms)^CREATE (?:OR REPLACE )?FUNCTION public\.(episcience_\w+)\(.*?LANGUAGE (\w+)(.*?)\bAS \$fn\$(.*?)\$fn\$;",
    )
    .expect("static regex");
    let setting = regex::Regex::new(r"(?m)\bSET (\w+) = (.+?)\s*$").expect("static regex");
    let mut out = BTreeMap::new();
    for sql in migrations {
        for c in create.captures_iter(sql) {
            let attributes = &c[3];
            let volatility = if attributes.contains("IMMUTABLE") {
                "i"
            } else if attributes.contains("STABLE") {
                "s"
            } else {
                "v"
            };
            out.insert(
                c[1].to_string(),
                FunctionDefinition {
                    language: c[2].to_string(),
                    volatility: volatility.into(),
                    definer: attributes.contains("SECURITY DEFINER"),
                    strict: attributes.contains("STRICT")
                        || attributes.contains("RETURNS NULL ON NULL INPUT"),
                    settings: setting
                        .captures_iter(attributes)
                        .map(|s| format!("{}={}", &s[1], s[2].trim_matches('\'')))
                        .collect(),
                    body: c[4].to_string(),
                },
            );
        }
    }
    out
}

/// Every `episcience_*` function of the embedded migrations exists once and is what
/// its last definition says: the guards, and the helpers they decide by. One that is
/// not a definer belongs to this session's role (the migration owner) or a superuser;
/// the definers' owner is [`definer_findings`]'.
pub async fn function_findings(conn: &mut PgConnection) -> Result<Vec<String>, sqlx::Error> {
    let want = defined_functions(MIGRATOR.iter().map(|m| &*m.sql));
    let names: Vec<&str> = want.keys().map(String::as_str).collect();
    let rows = sqlx::query(
        "SELECT p.proname::text, l.lanname::text, p.provolatile::text, p.prosecdef, \
                coalesce(p.proconfig, '{}'), p.prosrc, p.proisstrict, \
                p.prosecdef OR o.rolsuper OR o.rolname = current_user, o.rolname::text \
           FROM pg_catalog.pg_proc p \
           JOIN pg_catalog.pg_language l ON l.oid = p.prolang \
           JOIN pg_catalog.pg_roles o ON o.oid = p.proowner \
          WHERE p.pronamespace = 'public'::pg_catalog.regnamespace AND p.proname = ANY($1)",
    )
    .bind(&names)
    .fetch_all(&mut *conn)
    .await?;
    let mut out = Vec::new();
    let mut found: BTreeMap<String, Vec<FunctionDefinition>> = BTreeMap::new();
    for r in &rows {
        if !r.get::<bool, _>(7) {
            let (name, owner): (String, String) = (r.get(0), r.get(8));
            out.push(format!(
                "functions: {name} is owned by {owner}, not by the migration owner"
            ));
        }
        found.entry(r.get(0)).or_default().push(FunctionDefinition {
            language: r.get(1),
            volatility: r.get(2),
            definer: r.get(3),
            settings: r.get(4),
            body: r.get(5),
            strict: r.get(6),
        });
    }
    for (name, want) in &want {
        match found.get(name).map(Vec::as_slice) {
            None => out.push(format!("functions: {name} is missing")),
            Some([one]) if one == want => {}
            Some([_]) => out.push(format!(
                "functions: {name} is not as the migrations create it"
            )),
            Some(more) => out.push(format!(
                "functions: {name} exists {} times, the migrations create one",
                more.len()
            )),
        }
    }
    Ok(out)
}

/// The keys 5056 adds, as (table, column, referenced table). Each cascades.
pub const KERNEL_LINK_KEYS: [(&str, &str, &str); 4] = [
    ("protocols", "workflow_id", "workflows"),
    ("run_samples", "owner_group_id", "groups"),
    ("run_samples", "run_id", "experiments"),
    ("run_samples", "sample_id", "samples"),
];

/// The keys of 5056: each one validated and ON DELETE CASCADE.
pub async fn kernel_link_findings(conn: &mut PgConnection) -> Result<Vec<String>, sqlx::Error> {
    let mut out = Vec::new();
    for (table, column, parent) in KERNEL_LINK_KEYS {
        // A key's own triggers can be disabled too.
        let ok: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_constraint k \
               JOIN pg_catalog.pg_attribute a ON a.attrelid = k.conrelid AND k.conkey = ARRAY[a.attnum] \
              WHERE k.contype = 'f' AND k.convalidated AND k.confdeltype = 'c' \
                AND k.conrelid = pg_catalog.to_regclass('public.' || $1) AND a.attname = $2 \
                AND k.confrelid = pg_catalog.to_regclass('public.' || $3) \
                AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_trigger t \
                                 WHERE t.tgconstraint = k.oid AND t.tgenabled <> 'O'))",
        )
        .bind(table)
        .bind(column)
        .bind(parent)
        .fetch_one(&mut *conn)
        .await?;
        if !ok {
            out.push(format!(
                "keys: {table}.{column} lacks its cascading foreign key to {parent}"
            ));
        }
    }
    Ok(out)
}

/// Every check above, in order.
pub async fn findings(conn: &mut PgConnection) -> Result<Vec<String>, sqlx::Error> {
    let mut out = definer_findings(conn).await?;
    out.extend(row_security_findings(conn).await?);
    out.extend(grant_findings(conn).await?);
    out.extend(sentinel_findings(conn).await?);
    out.extend(policy_findings(conn).await?);
    out.extend(principal_guard_findings(conn).await?);
    out.extend(signature_hash_guard_findings(conn).await?);
    out.extend(trigger_findings(conn).await?);
    out.extend(function_findings(conn).await?);
    out.extend(kernel_link_findings(conn).await?);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The three privilege classes partition the 16 tables. Kills: a table
    /// dropped from (or listed twice in) the matrix.
    #[test]
    fn the_privilege_classes_partition_the_sixteen_tables() {
        let mut all: Vec<&str> = OWNERSHIP_TABLES
            .iter()
            .chain(APPEND_TABLES.iter())
            .chain(FROZEN_TABLES.iter())
            .copied()
            .collect();
        all.sort_unstable();
        let mut want = EPISCIENCE_TABLES.to_vec();
        want.sort_unstable();
        assert_eq!(all, want);
        let tenancy: BTreeSet<&str> = TENANCY_TABLES.iter().copied().collect();
        let frozen: BTreeSet<&str> = FROZEN_TABLES.iter().copied().collect();
        assert!(tenancy.is_disjoint(&frozen));
        assert_eq!(tenancy.len() + frozen.len(), EPISCIENCE_TABLES.len());
    }

    /// 53 policies (brief 7.2, plus `blob_claims`, `run_samples` and the workflow
    /// arm of `protocols`): three per ownership table, four per append
    /// table, one per frozen table, one claim-visibility per citing table,
    /// one per link to a kernel workflow or run.
    /// Kills: a class dropped from or duplicated in the expected set.
    #[test]
    fn the_expected_policy_set_is_the_fifty_three() {
        let p = expected_policies();
        assert_eq!(p.len(), 53);
        assert!(p.contains(&(
            "synthesis_jobs".into(),
            "synthesis_jobs_bypass_update".into(),
            'w',
            true
        )));
        assert!(p.contains(&(
            "sample_claims".into(),
            "sample_claims_claim_visible".into(),
            '*',
            false
        )));
    }

    /// Every expected policy has exact expressions, and nothing else does;
    /// the queue's read has no public arm, its insert binds the principal,
    /// each claim-visibility shape correlates on its own table's claim
    /// column, and the one-sided commands have no expression on the other
    /// side. Kills: a class left without a pinned shape (the heuristic path
    /// again), the queue given the T-PUB shapes, an uncorrelated EXISTS.
    #[test]
    fn every_expected_policy_has_exact_expressions() {
        let set: BTreeSet<(String, String)> = expected_policies()
            .into_iter()
            .map(|(t, n, _, _)| (t, n))
            .collect();
        let shapes = expected_policy_expressions();
        let keys: BTreeSet<(String, String)> = shapes.keys().cloned().collect();
        assert_eq!(keys, set);
        let get = |t: &str, n: &str| shapes[&(t.to_string(), format!("{t}_{n}"))].clone();
        let (jr, _) = get("synthesis_jobs", "read");
        assert!(!jr.unwrap().contains("'public'"));
        let (_, ji) = get("synthesis_jobs", "insert");
        assert!(ji
            .unwrap()
            .contains("principal_id = ( SELECT epigraph_principal_id()"));
        let (cv, _) = get("sample_claims", "claim_visible");
        assert!(cv
            .unwrap()
            .ends_with("WHERE (c.id = sample_claims.claim_id))))"));
        let (pv, _) = get("synthesis_provo_edges", "claim_visible");
        assert!(pv
            .unwrap()
            .contains("(target_kind <> 'claim'::text) OR (EXISTS"));
        assert_eq!(get("syntheses", "delete_owner").1, None);
        assert_eq!(get("countersignatures", "read").1, None);
        assert_eq!(get("countersignatures", "insert").0, None);
    }

    /// The expression scanners: calls are identifiers glued to `(`; `true`
    /// counts only as a word. Kills: `ANY (` read as a call, `trueish` or a
    /// column named `is_true` read as a world arm.
    #[test]
    fn the_expression_scanners_read_calls_and_world_arms() {
        assert_eq!(
            called_functions(&tenancy_read_shape()),
            vec![
                "epigraph_bypass",
                "epigraph_definer_bypass",
                "epigraph_session_groups"
            ]
        );
        assert!(has_world_arm("(x OR true)"));
        assert!(has_world_arm(
            "owner_group_id = '00000000-0000-0000-0000-000000000000'"
        ));
        assert!(!has_world_arm("(is_true OR trueish)"));
        assert!(!has_world_arm(&tenancy_write_shape()));
    }

    /// The matrix: maintenance everywhere; the application roles on the
    /// ownership (S/I/U/D) and append (S/I) tables only; the kernel
    /// application role on the kept set only. Kills: a frozen table given to
    /// the application, UPDATE on the queue, the kept set ignored.
    #[test]
    fn the_expected_matrix_follows_the_classes() {
        let m = expected_grants(&["syntheses".to_string()]);
        assert_eq!(m["synthesis_shares"].len(), 1);
        assert_eq!(
            m["synthesis_jobs"]["episcience_rw"],
            ["INSERT", "SELECT"].iter().map(|s| s.to_string()).collect()
        );
        assert_eq!(m["syntheses"]["episcience_rw"].len(), 4);
        assert!(m["syntheses"].contains_key("epigraph_app"));
        assert!(!m["samples"].contains_key("epigraph_app"));
    }
}
