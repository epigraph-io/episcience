//! Tenancy contract v4: the EpiGraph kernel objects EpiScience depends on.
//!
//! EpiScience sits on the kernel's schema and references a fixed, versioned
//! set of kernel objects (roles, session functions, columns, grants). The set
//! is documented in `docs/tenancy-contract.md` and asserted in three places:
//!
//! 1. migration 5033's inline check (v1) and
//!    `public.episcience_assert_kernel_contract(version)`, which every later
//!    EpiScience migration calls first (v2 from migration 5054 on,
//!    v3 from 5056 on, v4 from 5057 on);
//! 2. [`probe`], which the server and the MCP binary run at boot and refuse to
//!    start on;
//! 3. the nightly canary, which runs both against kernel `main` HEAD.
//!
//! The boot probe checks what can drift WITHOUT a migration and fail silently
//! at run time: role existence, function signatures and EXECUTE grants, column
//! presence, table / column / sequence privileges (the access-token denylist's
//! included, C15, which raises the kernel the probe accepts to migration 141),
//! the vector extension's schema; and (S2) that the login it connected as
//! actually inherits the application role's privileges, since every C-item
//! names `epigraph_app` and so cannot see a login that is not its member. It
//! uses only catalog reads and the `has_*_privilege` / `pg_has_role` inquiry
//! functions, so it passes on a non-superuser application login. It does NOT
//! read table rows (the sentinel groups, the kernel ledger head, the
//! entity-type registration: C6, C7, C8); those are asserted by the migration
//! preamble, which runs as the migration owner, and [`ProbeReport::skipped`]
//! names them.

use sqlx::PgPool;

/// The contract version this build of EpiScience requires.
pub const CONTRACT_VERSION: u32 = 4;

/// Items asserted only by the migration preamble (they read table rows).
pub const PREAMBLE_ONLY: [(&str, &str); 3] = [
    ("C6", "the world and seed sentinel groups (row content)"),
    ("C7", "the kernel ledger head >= 110 (row content)"),
    ("C8", "the synthesis entity-type registration (row content)"),
];

/// One failed contract item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractFailure {
    /// The contract item, e.g. `"C11"`.
    pub item: &'static str,
    /// What was expected and is absent.
    pub detail: String,
}

/// Why [`probe`] refused.
#[derive(Debug, thiserror::Error)]
pub enum ContractError {
    #[error("tenancy contract v{CONTRACT_VERSION} probe could not run: {0}")]
    Db(#[from] sqlx::Error),
    #[error("tenancy contract v{CONTRACT_VERSION} probe failed: {}", render(.0))]
    Failed(Vec<ContractFailure>),
}

impl ContractError {
    /// The failed items, in check order (empty for [`ContractError::Db`]).
    #[must_use]
    pub fn items(&self) -> Vec<&'static str> {
        match self {
            ContractError::Failed(f) => f.iter().map(|x| x.item).collect(),
            ContractError::Db(_) => Vec::new(),
        }
    }
}

fn render(f: &[ContractFailure]) -> String {
    f.iter()
        .map(|x| format!("{}: {}", x.item, x.detail))
        .collect::<Vec<_>>()
        .join("; ")
}

/// What a passing probe checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeReport {
    /// Items checked by the probe, in order (an item appears once).
    pub checked: Vec<&'static str>,
    /// Items left to the migration preamble.
    pub skipped: Vec<&'static str>,
}

/// One boolean catalog check. `sql` returns a single boolean (NULL = false)
/// and takes up to three text binds.
struct Check {
    item: &'static str,
    detail: String,
    sql: &'static str,
    binds: Vec<String>,
}

const ROLE_EXISTS: &str = "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = $1)";

/// Signature, result type and `epigraph_app` EXECUTE of one function.
/// `to_regprocedure` returns NULL for a missing function, and the oid forms
/// of the inquiry functions are strict, so a missing function is `false`,
/// never an error.
const FN_OK: &str = "SELECT coalesce(pg_catalog.pg_get_function_result(p) = $2 \
     AND pg_catalog.has_function_privilege('epigraph_app'::name, p::oid, 'EXECUTE'), false) \
     FROM (SELECT pg_catalog.to_regprocedure($1) AS p) s";

/// Result type of one function and EXECUTE on it by a named role.
const FN_ROLE_OK: &str = "SELECT coalesce(pg_catalog.pg_get_function_result(p) = $2 \
     AND pg_catalog.has_function_privilege($3::name, p::oid, 'EXECUTE'), false) \
     FROM (SELECT pg_catalog.to_regprocedure($1) AS p) s";

const FN_EXEC_OK: &str = "SELECT coalesce(\
     pg_catalog.has_function_privilege('epigraph_app'::name, pg_catalog.to_regprocedure($1)::oid, 'EXECUTE'), \
     false)";

const COLUMN_EXISTS: &str = "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_attribute a \
     WHERE a.attrelid = pg_catalog.to_regclass($1) AND a.attname = $2 \
       AND a.attnum > 0 AND NOT a.attisdropped)";

/// The column is a `uuid` with a unique index of its own (what a foreign key
/// to it needs).
const UNIQUE_UUID: &str = "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_index i \
     JOIN pg_catalog.pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = i.indkey[0] \
     WHERE i.indrelid = pg_catalog.to_regclass($1) AND i.indisunique AND i.indisvalid \
       AND i.indimmediate AND i.indnkeyatts = 1 AND i.indpred IS NULL \
       AND a.attname = $2 AND a.atttypid = 'pg_catalog.uuid'::pg_catalog.regtype)";

const COLUMN_IS_UUID: &str = "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_attribute a \
     WHERE a.attrelid = pg_catalog.to_regclass($1) AND a.attname = $2 \
       AND a.attnum > 0 AND NOT a.attisdropped \
       AND a.atttypid = 'pg_catalog.uuid'::pg_catalog.regtype)";

const ROW_SECURITY: &str = "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_class c \
     WHERE c.oid = pg_catalog.to_regclass($1) AND c.relrowsecurity)";

const TABLE_PRIV: &str = "SELECT coalesce(\
     pg_catalog.has_table_privilege($1::name, pg_catalog.to_regclass($2)::oid, $3), false)";

/// Column SELECT. The CASE evaluates the privilege only for a column that
/// exists (by name, `has_column_privilege` errors on a missing column).
const COLUMN_PRIV: &str = "SELECT CASE WHEN EXISTS (SELECT 1 FROM pg_catalog.pg_attribute a \
       WHERE a.attrelid = pg_catalog.to_regclass($1) AND a.attname = $2 \
         AND a.attnum > 0 AND NOT a.attisdropped) \
     THEN coalesce(pg_catalog.has_column_privilege('epigraph_app'::name, \
            pg_catalog.to_regclass($1)::oid, $2, 'SELECT'), false) \
     ELSE false END";

const SEQUENCE_USAGE: &str =
    "SELECT coalesce(pg_catalog.has_sequence_privilege('epigraph_app'::name, \
     pg_catalog.to_regclass($1)::oid, 'USAGE'), false)";

const VECTOR_IN_PUBLIC: &str = "SELECT coalesce((SELECT n.nspname = 'public' \
     FROM pg_catalog.pg_extension x JOIN pg_catalog.pg_namespace n ON n.oid = x.extnamespace \
     WHERE x.extname = 'vector'), false)";

const FN_EXISTS: &str = "SELECT pg_catalog.to_regprocedure($1) IS NOT NULL";

/// S2: the connecting login inherits the application role's privileges
/// (`USAGE` = membership with INHERIT, directly or through a chain). A
/// superuser passes.
const SESSION_INHERITS_APP: &str =
    "SELECT pg_catalog.pg_has_role(session_user, 'epigraph_app', 'USAGE')";

/// S2: a table privilege of the CURRENT role (not of `epigraph_app`). A
/// missing table is a C-item's failure (C11, C15), not S2's, so it passes here.
const CURRENT_TABLE_PRIV: &str = "SELECT pg_catalog.to_regclass($1) IS NULL OR coalesce(\
     pg_catalog.has_table_privilege(current_user, pg_catalog.to_regclass($1)::oid, $2), false)";

/// S2: sequence USAGE of the CURRENT role (a missing sequence is C14's).
const CURRENT_SEQUENCE_USAGE: &str = "SELECT pg_catalog.to_regclass($1) IS NULL OR coalesce(\
     pg_catalog.has_sequence_privilege(current_user, pg_catalog.to_regclass($1)::oid, 'USAGE'), false)";

/// S2: function EXECUTE of the CURRENT role (a missing function is C12's).
const CURRENT_FN_EXEC: &str = "SELECT pg_catalog.to_regprocedure($1) IS NULL OR coalesce(\
     pg_catalog.has_function_privilege(current_user, pg_catalog.to_regprocedure($1)::oid, 'EXECUTE'), \
     false)";

fn check(item: &'static str, detail: String, sql: &'static str, binds: &[&str]) -> Check {
    Check {
        item,
        detail,
        sql,
        binds: binds.iter().map(|s| s.to_string()).collect(),
    }
}

/// The checks after C1, in contract order.
fn checks() -> Vec<Check> {
    let mut v = Vec::new();
    for (f, ret) in [
        ("epigraph_bypass", "boolean"),
        ("epigraph_definer_bypass", "boolean"),
        ("epigraph_session_groups", "uuid[]"),
        ("epigraph_writable_groups", "uuid[]"),
        ("epigraph_principal_id", "uuid"),
    ] {
        v.push(check(
            "C2",
            format!("public.{f}() returning {ret}, EXECUTE-able by epigraph_app"),
            FN_OK,
            &[&format!("public.{f}()"), ret],
        ));
    }
    for (item, table, col) in [
        ("C3", "groups", "id"),
        ("C3", "groups", "kind"),
        ("C3", "groups", "did_key"),
        ("C3", "groups", "created_by_agent_id"),
        ("C3", "group_memberships", "group_id"),
        ("C3", "group_memberships", "agent_id"),
        ("C3", "group_memberships", "role"),
        ("C3", "group_memberships", "revoked_at"),
        ("C4", "claims", "id"),
        ("C4", "claims", "visibility"),
        ("C4", "claims", "owner_group_id"),
        ("C5", "security_events", "event_type"),
        ("C5", "security_events", "agent_id"),
        ("C5", "security_events", "success"),
        ("C5", "security_events", "details"),
    ] {
        v.push(check(
            item,
            format!("column public.{table}.{col}"),
            COLUMN_EXISTS,
            &[&format!("public.{table}"), col],
        ));
    }
    v.push(check(
        "C5",
        "epigraph_maintenance INSERT on public.security_events".into(),
        TABLE_PRIV,
        &["epigraph_maintenance", "public.security_events", "INSERT"],
    ));
    v.push(check(
        "C9",
        "extension vector in schema public".into(),
        VECTOR_IN_PUBLIC,
        &[],
    ));
    for t in ["claims", "groups", "group_memberships"] {
        v.push(check(
            "C10",
            format!("epigraph_maintenance SELECT on public.{t}"),
            TABLE_PRIV,
            &["epigraph_maintenance", &format!("public.{t}"), "SELECT"],
        ));
    }
    for t in ["claims", "edges", "events"] {
        v.push(check(
            "C11",
            format!("epigraph_app INSERT on public.{t}"),
            TABLE_PRIV,
            &["epigraph_app", &format!("public.{t}"), "INSERT"],
        ));
    }
    for f in ["epigraph_live_memberships", "epigraph_operator_of_author"] {
        v.push(check(
            "C12",
            format!("public.{f}(uuid) EXECUTE-able by epigraph_app"),
            FN_EXEC_OK,
            &[&format!("public.{f}(uuid)")],
        ));
    }
    // `key_kind` is probe-only (the request-path switch added it; 5033's
    // preamble predates it and asserts the other three): the countersign
    // signer lookup on the application role reads it (only an `ed25519` key
    // verifies), and a kernel that narrows `agents` to exactly the other three
    // columns would fail every countersignature at run time.
    for col in ["id", "public_key", "display_name", "key_kind"] {
        v.push(check(
            "C13",
            format!("epigraph_app SELECT on column public.agents.{col}"),
            COLUMN_PRIV,
            &["public.agents", col],
        ));
    }
    v.push(check(
        "C14",
        "epigraph_app USAGE on public.events_graph_version_seq".into(),
        SEQUENCE_USAGE,
        &["public.events_graph_version_seq"],
    ));
    // C15 is probe-only, like C13's `key_kind`: both bearer gates read the
    // kernel's access-token denylist (kernel migration 141) on every
    // authenticated request (`EpiscienceDb::access_token_is_revoked`), and an
    // unreadable denylist fails them closed, so a kernel without it would
    // boot and then answer every request 503. 5033's preamble predates the
    // item (it asserts head 110) and is not changed. `to_regclass` is NULL
    // for a missing table, so a kernel below 141 fails here, where S2's own
    // check (which leaves a missing table to the C-item) cannot.
    v.push(check(
        "C15",
        "epigraph_app SELECT on public.revoked_access_tokens (the access-token denylist, \
         kernel migration 141)"
            .into(),
        TABLE_PRIV,
        &["epigraph_app", "public.revoked_access_tokens", "SELECT"],
    ));
    // C16 and C18 (contract v3, migration 5056; the column types, the row
    // security and the privileges on claims are v4's, 5057): the workflow a protocol
    // presents, and the run (a kernel experiment) a sample was used in. Every
    // read of `protocols` and `run_samples` goes through them.
    for (item, table, columns) in [
        ("C16", "workflows", &["owner_group_id", "visibility"][..]),
        ("C18", "experiments", &["hypothesis_id"][..]),
    ] {
        let qualified = format!("public.{table}");
        v.push(check(
            item,
            format!("{qualified}.id as a unique uuid"),
            UNIQUE_UUID,
            &[&qualified, "id"],
        ));
        for col in columns {
            v.push(check(
                item,
                format!("column {qualified}.{col}"),
                if *col == "visibility" {
                    COLUMN_EXISTS
                } else {
                    COLUMN_IS_UUID
                },
                &[&qualified, col],
            ));
        }
        for role in ["epigraph_app", "epigraph_maintenance"] {
            v.push(check(
                item,
                format!("{role} SELECT on {qualified}"),
                TABLE_PRIV,
                &[role, &qualified, "SELECT"],
            ));
        }
    }
    v.push(check(
        "C16",
        "epigraph_maintenance UPDATE on public.workflows (the row lock)".into(),
        TABLE_PRIV,
        &["epigraph_maintenance", "public.workflows", "UPDATE"],
    ));
    for (item, table) in [("C16", "public.workflows"), ("C18", "public.claims")] {
        v.push(check(
            item,
            format!("row security enabled on {table}"),
            ROW_SECURITY,
            &[table],
        ));
    }
    for (role, privilege) in [
        ("epigraph_app", "SELECT"),
        ("epigraph_maintenance", "UPDATE"),
    ] {
        v.push(check(
            "C18",
            format!("{role} {privilege} on public.claims"),
            TABLE_PRIV,
            &[role, "public.claims", privilege],
        ));
    }
    // C20 (contract v2): the owner worklist, a maintenance-owned definer, asks
    // the kernel which groups each job principal is a live member of. The
    // principal-bound form (C12) answers only for the session's principal.
    v.push(check(
        "C20",
        "public.epigraph_live_memberships_unbound(uuid) returning TABLE(group_id uuid, role text), \
         EXECUTE-able by epigraph_maintenance (kernel migration 236)"
            .into(),
        FN_ROLE_OK,
        &[
            "public.epigraph_live_memberships_unbound(uuid)",
            "TABLE(group_id uuid, role text)",
            "epigraph_maintenance",
        ],
    ));
    v.push(check(
        "L1",
        "column public.syntheses.autonomy_level (the EpiScience legacy head)".into(),
        COLUMN_EXISTS,
        &["public.syntheses", "autonomy_level"],
    ));
    v.push(check(
        "S1",
        "public.episcience_assert_kernel_contract(integer) (EpiScience migration 5033 applied)"
            .into(),
        FN_EXISTS,
        &["public.episcience_assert_kernel_contract(integer)"],
    ));
    // S2: the C-items check what the kernel grants its own roles; these check that
    // the login this process connected as actually holds it. A missing
    // `GRANT epigraph_app TO <login>` (or a NOINHERIT membership) would
    // otherwise pass every item above and fail silently at run time
    // (`publish_or_log_conn` swallows the event INSERT error).
    v.push(check(
        "S2",
        "the connecting login inherits epigraph_app (pg_has_role USAGE)".into(),
        SESSION_INHERITS_APP,
        &[],
    ));
    for t in ["claims", "edges", "events"] {
        v.push(check(
            "S2",
            format!("the connecting login's INSERT on public.{t}"),
            CURRENT_TABLE_PRIV,
            &[&format!("public.{t}"), "INSERT"],
        ));
    }
    v.push(check(
        "S2",
        "the connecting login's SELECT on public.revoked_access_tokens".into(),
        CURRENT_TABLE_PRIV,
        &["public.revoked_access_tokens", "SELECT"],
    ));
    v.push(check(
        "S2",
        "the connecting login's USAGE on public.events_graph_version_seq".into(),
        CURRENT_SEQUENCE_USAGE,
        &["public.events_graph_version_seq"],
    ));
    for f in ["epigraph_live_memberships", "epigraph_operator_of_author"] {
        v.push(check(
            "S2",
            format!("the connecting login's EXECUTE on public.{f}(uuid)"),
            CURRENT_FN_EXEC,
            &[&format!("public.{f}(uuid)")],
        ));
    }
    v
}

fn push_once(v: &mut Vec<&'static str>, item: &'static str) {
    if !v.contains(&item) {
        v.push(item);
    }
}

/// Run the contract's catalog checks on `pool`.
///
/// # Errors
/// [`ContractError::Failed`] listing every failed item (C1 alone when a kernel
/// role is missing, since every later privilege check names those roles);
/// [`ContractError::Db`] when a check cannot run at all.
pub async fn probe(pool: &PgPool) -> Result<ProbeReport, ContractError> {
    let mut checked = Vec::new();
    let mut failed = Vec::new();

    push_once(&mut checked, "C1");
    for role in ["epigraph_app", "epigraph_maintenance"] {
        let ok: bool = sqlx::query_scalar(ROLE_EXISTS)
            .bind(role)
            .fetch_one(pool)
            .await?;
        if !ok {
            failed.push(ContractFailure {
                item: "C1",
                detail: format!("role {role} is missing"),
            });
        }
    }
    if !failed.is_empty() {
        return Err(ContractError::Failed(failed));
    }

    for c in checks() {
        push_once(&mut checked, c.item);
        let mut q = sqlx::query_scalar::<_, Option<bool>>(c.sql);
        for b in &c.binds {
            q = q.bind(b);
        }
        let ok = q.fetch_one(pool).await?.unwrap_or(false);
        if !ok {
            failed.push(ContractFailure {
                item: c.item,
                detail: format!("expected {}", c.detail),
            });
        }
    }

    if failed.is_empty() {
        Ok(ProbeReport {
            checked,
            skipped: PREAMBLE_ONLY.iter().map(|(i, _)| *i).collect(),
        })
    } else {
        Err(ContractError::Failed(failed))
    }
}

/// Refuse a PRIVILEGED session for an application process (E1f's worker and
/// `episcience-maint`; the REST and MCP servers from E1g): a superuser, a
/// BYPASSRLS role or a member of the kernel maintenance role would skip every
/// row-security policy and every stamp check this process relies on, and a
/// member of the kernel seed role holds the kernel's seed arm (an undeclared
/// write the kernel admits for seeding only). No EpiScience login is ever a
/// member of either kernel role (the tenancy model's login table).
///
/// The EFFECTIVE session is judged, not the login's own `pg_roles` row alone.
/// A DSN can switch roles at connect time (`options=-c role=…`, `PGOPTIONS`,
/// or a per-role `ALTER ROLE … SET role` default), and a login may `SET ROLE`
/// to any role it is a MEMBER of whether or not it inherits that role's
/// privileges. So the session is refused when ANY of:
/// - `session_user <> current_user` (a role switch: the process would act as
///   a role other than the login the operator provisioned);
/// - a superuser, a BYPASSRLS role, `epigraph_maintenance` or `epigraph_seed`
///   is reachable from `session_user` by membership (`pg_has_role(…,
///   'MEMBER')`: direct or indirect, INHERIT or not; the login itself counts).
///
/// Together the two arms cover a superuser CURRENT role too (it is either the
/// login itself, reached by the second arm, or a switch, refused by the
/// first), so no separate `is_superuser` check is kept: it could never be the
/// only arm that refuses.
///
/// Executor-generic so a pool (the worker) and a single connection
/// (`episcience-maint`) share this one check.
///
/// # Errors
/// The refusal, naming each reason (the attribute tokens `SUPERUSER`,
/// `BYPASSRLS`, `epigraph_maintenance` and `epigraph_seed` appear verbatim),
/// or the read failure.
pub async fn refuse_privileged_session<'e, E>(executor: E) -> Result<(), String>
where
    E: sqlx::PgExecutor<'e>,
{
    let (session, current, reachable): (String, String, Vec<String>) = sqlx::query_as(
        "SELECT session_user::text, current_user::text,
                    coalesce(array_agg(
                        r.rolname::text || ' ('
                        || concat_ws(', ',
                             CASE WHEN r.rolsuper THEN 'SUPERUSER' END,
                             CASE WHEN r.rolbypassrls THEN 'BYPASSRLS' END,
                             CASE WHEN r.rolname = 'epigraph_maintenance'
                                  THEN 'epigraph_maintenance' END,
                             CASE WHEN r.rolname = 'epigraph_seed'
                                  THEN 'epigraph_seed' END)
                        || ')' ORDER BY r.rolname)
                      FILTER (WHERE r.oid IS NOT NULL), '{}')
               FROM (SELECT 1) AS one
               LEFT JOIN pg_roles r
                 ON (r.rolsuper OR r.rolbypassrls
                     OR r.rolname IN ('epigraph_maintenance', 'epigraph_seed'))
                AND pg_has_role(session_user, r.oid, 'MEMBER')
                -- a superuser login is a member of every role: name only it
                AND (r.rolname = session_user
                     OR NOT (SELECT s.rolsuper FROM pg_roles s WHERE s.rolname = session_user))",
    )
    .fetch_one(executor)
    .await
    .map_err(|e| format!("session role check failed: {e}"))?;
    let mut held = Vec::new();
    if session != current {
        held.push(format!(
            "a role switch (the login {session} runs as {current})"
        ));
    }
    if !reachable.is_empty() {
        held.push(format!(
            "membership reaching a privileged role: {}",
            reachable.join("; ")
        ));
    }
    if held.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "the session is privileged or switched: {}. An application process must run \
             as its own unprivileged login, with no role switch",
            held.join("; ")
        ))
    }
}

/// The EpiScience columns this binary reads and writes that the tenancy
/// EXPAND step (5034) adds. The contract step (5035) adds no column. (The
/// E1d binary ran on 5034 alone; from the application-login switch the
/// schema probe also requires the signature-hash guard, see
/// [`probe_schema`].)
pub const TENANCY_COLUMNS: &[(&str, &str)] = &[
    ("syntheses", "owner_group_id"),
    ("syntheses", "staleness_checked_at"),
    ("synthesis_jobs", "principal_id"),
    ("synthesis_jobs", "owner_group_id"),
    ("synthesis_provo_edges", "deferred_reason"),
    ("synthesis_claim_membership", "owner_group_id"),
    ("samples", "owner_group_id"),
    ("sample_claims", "owner_group_id"),
    ("protocols", "owner_group_id"),
    ("blobs", "owner_group_id"),
    ("countersignatures", "owner_group_id"),
    ("countersignatures", "countersigned_by"),
];

/// Refuse to serve on a database whose EpiScience schema predates what an
/// application-login writer relies on, reading only the catalog (which every
/// role can read):
/// - the tenancy columns ([`TENANCY_COLUMNS`]): the previous schema would
///   take every declared write as an error at run time. `Err` names the
///   missing columns;
/// - the insert-time signature-hash guard on `countersignatures`
///   ([`crate::catalog::signature_hash_guard_findings`]: present, enabled,
///   BEFORE INSERT FOR EACH ROW, INVOKER). An application login may never
///   write a countersignature without its chain link, and this binary is an
///   application-login writer, so it refuses to serve without the guard
///   rather than rely on the deploy order. Judged by the trigger, never by a
///   ledger version.
pub async fn probe_schema(pool: &PgPool) -> Result<(), String> {
    let (tables, columns): (Vec<&str>, Vec<&str>) = TENANCY_COLUMNS.iter().copied().unzip();
    let missing: Vec<String> = sqlx::query_scalar(
        "SELECT x.t || '.' || x.c FROM unnest($1::text[], $2::text[]) AS x(t, c) \
          WHERE NOT EXISTS (SELECT 1 FROM pg_catalog.pg_attribute a \
                              JOIN pg_catalog.pg_class k ON k.oid = a.attrelid \
                              JOIN pg_catalog.pg_namespace n ON n.oid = k.relnamespace \
                             WHERE n.nspname = 'public' AND k.relname = x.t \
                               AND a.attname = x.c AND NOT a.attisdropped) \
          ORDER BY 1",
    )
    .bind(&tables)
    .bind(&columns)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("EpiScience schema probe could not run: {e}"))?;
    if !missing.is_empty() {
        return Err(format!(
            "EpiScience schema probe failed: the tenancy columns are missing ({}); \
             run `episcience-migrate run` before installing this binary",
            missing.join(", ")
        ));
    }
    let mut conn = pool
        .acquire()
        .await
        .map_err(|e| format!("EpiScience schema probe could not run: {e}"))?;
    let guard = crate::catalog::signature_hash_guard_findings(&mut conn)
        .await
        .map_err(|e| format!("EpiScience schema probe could not run: {e}"))?;
    if guard.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "EpiScience schema probe failed: {} (tenancy_25_signature_hash); run \
             `episcience-migrate run` before installing this binary",
            guard.join("; ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every contract item is either probed at boot or explicitly left
    /// to the preamble, and no item is both. Kills: a check silently dropped
    /// from [`checks`] (its item would be neither probed nor listed skipped).
    #[test]
    fn every_item_is_probed_or_explicitly_skipped() {
        let mut probed: Vec<&str> = vec!["C1"];
        for c in checks() {
            if !probed.contains(&c.item) {
                probed.push(c.item);
            }
        }
        let skipped: Vec<&str> = PREAMBLE_ONLY.iter().map(|(i, _)| *i).collect();
        for s in &skipped {
            assert!(!probed.contains(s), "{s} is both probed and skipped");
        }
        let mut all: Vec<&str> = probed.iter().chain(skipped.iter()).copied().collect();
        all.sort_by_key(|i| {
            (
                i.chars().next().unwrap(),
                i[1..].parse::<u32>().unwrap_or(0),
            )
        });
        assert_eq!(
            all,
            vec![
                "C1", "C2", "C3", "C4", "C5", "C6", "C7", "C8", "C9", "C10", "C11", "C12", "C13",
                "C14", "C15", "C16", "C18", "C20", "L1", "S1", "S2"
            ]
        );
    }

    #[test]
    fn a_failure_renders_every_item_and_detail() {
        let e = ContractError::Failed(vec![
            ContractFailure {
                item: "C11",
                detail: "x".into(),
            },
            ContractFailure {
                item: "C14",
                detail: "y".into(),
            },
        ]);
        let s = e.to_string();
        assert!(s.contains("contract v4 probe failed"), "{s}");
        assert!(s.contains("C11: x") && s.contains("C14: y"), "{s}");
        assert_eq!(e.items(), vec!["C11", "C14"]);
    }
}
