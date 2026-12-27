//! R10 (tenancy contract v1 to v4) and T-S1 (5033 refuses a drifted
//! kernel).
//!
//! Contract v1 is asserted in three copies: the inline DO block that opens
//! migration 5033, `public.episcience_assert_kernel_contract(1)` (which every
//! later migration calls first), and the boot probe
//! `episcience_db::tenancy_contract::probe`. Contract v2 (migration 5054) adds
//! C20 to the function and the probe, contract v3 (migration 5056) C16 and
//! C18, and contract v4 (migration 5057) the rest of those two. Every negative case below breaks
//! ONE item on a throwaway clone, proves the break took effect, and then
//! requires every copy that covers the item to refuse naming exactly that
//! item. A copy that drifts from the others (a check dropped, renumbered or
//! weakened in one place) turns a case red.
//!
//! Mutations are per-database only (drop/rename/revoke inside the clone).
//! Roles are cluster-scoped and shared with other workflows, so no case drops
//! or alters a role: C1's negative is not exercised here (see the PR body).
mod support;
use support::{TestDb, APP_LOGIN};

use episcience_db::ledger;
use episcience_db::tenancy_contract::{self, ContractError, CONTRACT_VERSION};
use sqlx::postgres::PgPoolOptions;
use sqlx::{Connection, PgConnection};

const MIGRATION_5033: &str = include_str!("../../../migrations/5033_kernel_contract_v1.sql");
const MIGRATION_5056: &str = include_str!("../../../migrations/5056_kernel_contract_v3.sql");
const MIGRATION_5057: &str = include_str!("../../../migrations/5057_kernel_contract_v4.sql");
const MIGRATION_5054: &str = include_str!("../../../migrations/5054_worklist_live_memberships.sql");

/// The migration's first statement: the inline DO block.
fn inline_do() -> &'static str {
    let end = MIGRATION_5033
        .find("\n$contract$;")
        .expect("5033 ends its inline check with $contract$;")
        + "\n$contract$;".len();
    let stmt = &MIGRATION_5033[..end];
    assert!(
        stmt.starts_with("DO $contract$"),
        "5033 must open with the inline DO"
    );
    stmt
}

/// The text between the `>>> contract v1 checks` and `<<< contract v1 checks`
/// markers, for every occurrence.
fn regions(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(a) = rest.find(">>> contract v1 checks") {
        let after = &rest[a..];
        let b = after
            .find("<<< contract v1 checks")
            .expect("every >>> marker is closed");
        out.push(&after[..b]);
        rest = &after[b..];
    }
    out
}

/// The `IF p_version >= <version>` block of a restated assertion function.
fn block(s: &str, version: u32) -> &str {
    let from = s
        .find(&format!("    IF p_version >= {version} THEN\n"))
        .expect("a block for the version");
    let len = s[from..].find("\n    END IF;\n").expect("the block ends");
    &s[from..from + len]
}

/// The DO block, the function and the restatements of the function in 5056 and
/// 5057 carry the SAME v1 checks, both carry 5054's v2 checks, and 5057 carries
/// 5056's v3 checks. Kills: editing one copy (a new item, a changed threshold, a
/// dropped check) without the others.
#[test]
fn the_inline_check_and_the_function_carry_identical_checks() {
    let r = regions(MIGRATION_5033);
    assert_eq!(r.len(), 2, "5033 must hold exactly two check regions");
    assert_eq!(r[0], r[1], "the inline DO and the function's checks differ");
    assert!(
        regions(inline_do()).len() == 1,
        "the first region must sit inside the opening DO block"
    );
    let v2 = block(MIGRATION_5054, 2);
    assert!(v2.contains("C20 failed"), "5054's v2 checks: {v2}");
    for (file, sql) in [(5056, MIGRATION_5056), (5057, MIGRATION_5057)] {
        let restated = regions(sql);
        assert_eq!(restated.len(), 1, "{file} holds the v1 region once");
        assert_eq!(restated[0], r[1], "{file} changed the v1 checks");
        assert_eq!(block(sql, 2), v2, "{file} changed the v2 checks");
    }
    let v3 = block(MIGRATION_5056, 3);
    assert!(v3.contains("contract v3: % failed"), "5056's v3 checks");
    assert_eq!(block(MIGRATION_5057, 3), v3, "5057 changed the v3 checks");
}

/// 5054 replaces the assertion function and must keep 5033's v1 checks word for
/// word. Kills: a v1 check dropped or weakened while adding v2.
#[test]
fn the_v2_function_keeps_the_v1_checks_verbatim() {
    let r = regions(MIGRATION_5054);
    assert_eq!(r.len(), 1, "5054 must hold exactly one v1 check region");
    assert_eq!(r[0], regions(MIGRATION_5033)[1]);
}

fn db_error(r: Result<sqlx::postgres::PgQueryResult, sqlx::Error>) -> String {
    match r {
        Ok(_) => String::new(),
        Err(sqlx::Error::Database(e)) => e.message().to_string(),
        Err(e) => panic!("expected a database error, got {e}"),
    }
}

async fn run_inline(pool: &sqlx::PgPool) -> String {
    db_error(sqlx::raw_sql(inline_do()).execute(pool).await)
}

async fn run_function(pool: &sqlx::PgPool) -> String {
    run_version(pool, 1).await
}

async fn run_version(pool: &sqlx::PgPool, version: i32) -> String {
    db_error(
        sqlx::query("SELECT public.episcience_assert_kernel_contract($1)")
            .bind(version)
            .execute(pool)
            .await,
    )
}

/// Positive: on the kernel the pin builds, all copies of every version pass, and the
/// probe reports every non-row item checked and exactly C6/C7/C8 skipped.
/// Kills: an item whose check is wrong on the real kernel (a false refusal
/// would stop every deploy).
#[tokio::test]
async fn the_contract_holds_on_the_pinned_kernel() {
    let db = TestDb::fresh().await;
    assert_eq!(run_inline(&db.admin).await, "", "inline DO must pass");
    assert_eq!(run_function(&db.admin).await, "", "function must pass");
    for version in [2, 3, 4] {
        assert_eq!(
            run_version(&db.admin, version).await,
            "",
            "v{version} must pass"
        );
    }
    let report = tenancy_contract::probe(&db.admin)
        .await
        .expect("probe passes");
    assert_eq!(
        report.checked,
        vec![
            "C1", "C2", "C3", "C4", "C5", "C9", "C10", "C11", "C12", "C13", "C14", "C15", "C16",
            "C18", "C20", "L1", "S1", "S2"
        ]
    );
    assert_eq!(report.skipped, vec!["C6", "C7", "C8"]);
    assert_eq!(CONTRACT_VERSION, 4);
}

/// The probe passes on the APPLICATION login too: once the runtime moves off
/// the superuser DSN it runs as `episcience_app`, and a probe that needed a
/// privilege that login lacks would refuse every boot. Kills: a probe check
/// that reads a table row or uses a name-based inquiry the login cannot make.
#[tokio::test]
async fn the_probe_passes_on_the_application_login() {
    let db = TestDb::fresh().await;
    let app = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(db.login_options(APP_LOGIN))
        .await
        .expect("connect as the app login");
    let (sup, bypass, maint): (bool, bool, bool) = sqlx::query_as(
        "SELECT r.rolsuper, r.rolbypassrls, pg_has_role(session_user, 'epigraph_maintenance', 'MEMBER') \
           FROM pg_roles r WHERE r.rolname = session_user",
    )
    .fetch_one(&app)
    .await
    .expect("role attributes");
    assert!(
        !sup && !bypass && !maint,
        "the app login must be unprivileged"
    );
    tenancy_contract::probe(&app)
        .await
        .expect("probe passes on episcience_app");
}

/// Run the probe on a one-connection pool whose session is authorised as
/// `role`: whether the session is a MEMBER of `epigraph_app` (by any
/// chain, inheriting or not) or privileged, and the S2 failure details (an
/// error if anything other than S2 failed or the probe passed).
async fn s2_failures_as(db: &TestDb, role: &str) -> Result<(bool, Vec<String>), String> {
    let auth = format!("SET SESSION AUTHORIZATION {role}");
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |conn, _| {
            let auth = auth.clone();
            Box::pin(async move {
                sqlx::query(&auth).execute(conn).await?;
                Ok(())
            })
        })
        .connect_with(db.admin_options())
        .await
        .map_err(|e| e.to_string())?;
    let (member, privileged): (bool, bool) = sqlx::query_as(
        "SELECT pg_has_role(session_user, 'epigraph_app', 'MEMBER'), \
                (SELECT rolsuper OR rolbypassrls FROM pg_roles WHERE rolname = session_user)",
    )
    .fetch_one(&pool)
    .await
    .map_err(|e| e.to_string())?;
    let probe = tenancy_contract::probe(&pool).await;
    pool.close().await;
    if privileged {
        return Err("the session must not be privileged".into());
    }
    match probe {
        Err(ContractError::Failed(f)) if f.iter().all(|x| x.item == "S2") => {
            Ok((member, f.into_iter().map(|x| x.detail).collect()))
        }
        other => Err(format!("only S2 may fail, got {other:?}")),
    }
}

/// S2: a login that does not INHERIT `epigraph_app` passes every C-item
/// (they name `epigraph_app`, whose grants are intact) and must still be
/// refused, naming S2 only. Throwaway NOLOGIN roles, each used through
/// `SET SESSION AUTHORIZATION` on a one-connection pool; no kernel role
/// gains or loses a member:
/// - a bare role: S2 names the missing membership, the missing INSERT on
///   `events` AND the missing SELECT on the token denylist (kills: checking
///   `epigraph_app`'s grants instead of the connecting role's, or dropping
///   the per-object checks, the denylist's included);
/// - a role holding every S2 object privilege directly (granted in the
///   clone): S2 names the missing membership alone (kills: dropping the
///   membership check, which covers everything not listed object by object);
/// - the same direct grants, plus a NOINHERIT path to `epigraph_app` (member
///   of the CI login `episcience_app` WITH INHERIT FALSE): a MEMBER, yet S2
///   names the membership (kills: testing MEMBER instead of USAGE, the
///   NOINHERIT gap the review named).
#[tokio::test]
async fn the_probe_refuses_a_login_that_does_not_inherit_the_application_role() {
    let db = TestDb::fresh().await;
    let tag = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let bare = format!("episcience_e1c_tmp_bare_{tag}");
    let direct = format!("episcience_e1c_tmp_direct_{tag}");
    let noinherit = format!("episcience_e1c_tmp_noinh_{tag}");
    let grants = |r: &str| {
        format!(
            "GRANT INSERT ON public.claims, public.edges, public.events TO {r}; \
             GRANT USAGE ON SEQUENCE public.events_graph_version_seq TO {r}; \
             GRANT EXECUTE ON FUNCTION public.epigraph_live_memberships(uuid), \
                   public.epigraph_operator_of_author(uuid) TO {r}; \
             GRANT SELECT ON public.revoked_access_tokens TO {r};"
        )
    };
    sqlx::raw_sql(&format!(
        "CREATE ROLE {bare} NOLOGIN NOSUPERUSER NOBYPASSRLS; \
         CREATE ROLE {direct} NOLOGIN NOSUPERUSER NOBYPASSRLS; \
         CREATE ROLE {noinherit} NOLOGIN NOSUPERUSER NOBYPASSRLS; \
         GRANT {app} TO {noinherit} WITH INHERIT FALSE; {} {}",
        grants(&direct),
        grants(&noinherit),
        app = APP_LOGIN.0,
    ))
    .execute(&db.admin)
    .await
    .expect("create the throwaway roles");

    let bare_out = s2_failures_as(&db, &bare).await;
    let direct_out = s2_failures_as(&db, &direct).await;
    let noinherit_out = s2_failures_as(&db, &noinherit).await;

    // Remove the clone-level grants, then the cluster-level roles (and with
    // them the membership in the CI login), before any assertion can panic.
    let drop_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(db.admin_options())
        .await
        .expect("admin pool");
    sqlx::raw_sql(&format!(
        "DROP OWNED BY {direct}, {noinherit}; DROP ROLE IF EXISTS {direct}; \
         DROP ROLE IF EXISTS {noinherit}; DROP ROLE IF EXISTS {bare};"
    ))
    .execute(&drop_pool)
    .await
    .expect("drop the throwaway roles");

    let (member, bare_out) = bare_out.expect("bare role");
    assert!(!member, "the bare role must not be a member");
    assert!(
        bare_out.iter().any(|d| d.contains("inherits epigraph_app"))
            && bare_out
                .iter()
                .any(|d| d.contains("INSERT on public.events"))
            && bare_out
                .iter()
                .any(|d| d.contains("SELECT on public.revoked_access_tokens")),
        "bare role: {bare_out:?}"
    );
    let (member, direct_out) = direct_out.expect("role with direct grants");
    assert!(!member, "the direct-grant role must not be a member");
    assert_eq!(direct_out.len(), 1, "direct grants: {direct_out:?}");
    assert!(
        direct_out[0].contains("inherits epigraph_app"),
        "{direct_out:?}"
    );
    let (member, noinherit_out) = noinherit_out.expect("NOINHERIT member");
    assert!(
        member,
        "the NOINHERIT role must be a MEMBER of epigraph_app through the CI login"
    );
    assert_eq!(noinherit_out.len(), 1, "NOINHERIT: {noinherit_out:?}");
    assert!(
        noinherit_out[0].contains("inherits epigraph_app"),
        "{noinherit_out:?}"
    );
}

/// `episcience_assert_kernel_contract` knows v1 to v4 only. Kills: a version
/// argument that is ignored (a v5 migration would then run against a v4
/// database unchecked).
#[tokio::test]
async fn an_unknown_contract_version_is_refused() {
    let db = TestDb::fresh().await;
    for arg in ["5", "0", "NULL"] {
        let msg = db_error(
            sqlx::query(&format!(
                "SELECT public.episcience_assert_kernel_contract({arg})"
            ))
            .execute(&db.admin)
            .await,
        );
        assert!(
            msg.contains("unknown contract version"),
            "arg {arg}: {msg:?}"
        );
    }
}

/// Both 5033 functions are SECURITY INVOKER with `search_path` pinned.
/// Kills: either becoming SECURITY DEFINER (a caller would then run the checks,
/// or the privilege test, as the owner), or losing the pinned path.
#[tokio::test]
async fn the_5033_functions_are_invoker_with_a_pinned_search_path() {
    let db = TestDb::fresh().await;
    let rows: Vec<(String, bool, Vec<String>)> = sqlx::query_as(
        "SELECT p.proname::text, p.prosecdef, coalesce(p.proconfig, ARRAY[]::text[]) \
           FROM pg_proc p WHERE p.pronamespace = 'public'::regnamespace \
            AND p.proname IN ('episcience_assert_kernel_contract', 'episcience_session_is_privileged') \
          ORDER BY 1",
    )
    .fetch_all(&db.admin)
    .await
    .expect("pg_proc");
    assert_eq!(rows.len(), 2, "{rows:?}");
    for (name, secdef, config) in rows {
        assert!(!secdef, "{name} must be SECURITY INVOKER");
        assert_eq!(
            config,
            vec!["search_path=public, pg_temp".to_string()],
            "{name}"
        );
    }
}

/// `(rolname, login, super, bypassrls, createrole, createdb, replication,
/// maintenance member)`.
type RoleRow = (String, bool, bool, bool, bool, bool, bool, bool);

/// 5033's NOLOGIN roles exist with no elevated attribute and outside the
/// maintenance role, and re-running the roles block is a no-op. Kills: a
/// LOGIN or BYPASSRLS role, or a create that fails once the role exists
/// (every second database on a cluster would then fail to migrate).
#[tokio::test]
async fn the_nologin_roles_exist_unprivileged_and_their_creation_is_idempotent() {
    let db = TestDb::fresh().await;
    let rows: Vec<RoleRow> = sqlx::query_as(
        "SELECT rolname::text, rolcanlogin, rolsuper, rolbypassrls, rolcreaterole, rolcreatedb, \
                rolreplication, pg_has_role(rolname, 'epigraph_maintenance', 'MEMBER') \
           FROM pg_roles WHERE rolname IN ('episcience_rw', 'episcience_queue', 'episcience_maint_ops') \
          ORDER BY 1",
    )
    .fetch_all(&db.admin)
    .await
    .expect("pg_roles");
    let names: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(
        names,
        vec!["episcience_maint_ops", "episcience_queue", "episcience_rw"]
    );
    for r in &rows {
        assert!(
            !(r.1 || r.2 || r.3 || r.4 || r.5 || r.6 || r.7),
            "role {} carries an attribute or membership it must not: {r:?}",
            r.0
        );
    }
    // Re-running the real block works only on a database where these roles
    // hold no privilege yet: arm (e) refuses a role that already holds one in
    // this database, and 5034 grants EXECUTE to episcience_maint_ops. So the
    // re-run happens on a kernel-only clone migrated to 5033 exactly (the
    // roles already exist cluster-wide: this is the "second database on the
    // cluster" case).
    let at_5033 = TestDb::fresh_kernel_only().await;
    let mut c = ledger::connect_with(at_5033.admin_options())
        .await
        .expect("ledger connection");
    ledger::run_to(&mut c, Some(ledger::CONTRACT_V1_VERSION))
        .await
        .expect("episcience migrations up to 5033 on a kernel-only clone");
    let start = MIGRATION_5033
        .find("DO $roles$")
        .expect("5033 has the roles block");
    let roles_block = &MIGRATION_5033[start..];
    assert_eq!(
        db_error(sqlx::raw_sql(roles_block).execute(&at_5033.admin).await),
        "",
        "re-running the roles block must succeed"
    );
}

/// One broken contract item.
struct Case {
    item: &'static str,
    /// A further substring both SQL copies' message must contain ("" = the
    /// item name is enough): pins WHICH clause of a multi-clause item fired,
    /// so each clause has its own killer.
    says: &'static str,
    /// SQL that breaks the item inside the clone (per-database objects only).
    breaks: &'static str,
    /// A boolean query that is TRUE once the break took effect.
    took_effect: &'static str,
    /// Whether the boot probe covers the item (C6/C7/C8 are preamble-only).
    probed: bool,
}

const REPLICA: &str = "SET LOCAL session_replication_role = replica;";

fn cases() -> Vec<Case> {
    vec![
        Case {
            item: "C2",
            says: "",
            breaks: "DROP FUNCTION public.epigraph_writable_groups() CASCADE;",
            took_effect: "SELECT to_regprocedure('public.epigraph_writable_groups()') IS NULL",
            probed: true,
        },
        Case {
            item: "C2",
            says: "",
            breaks: "REVOKE EXECUTE ON FUNCTION public.epigraph_principal_id() FROM PUBLIC, epigraph_app;",
            took_effect: "SELECT NOT has_function_privilege('epigraph_app', 'public.epigraph_principal_id()', 'EXECUTE')",
            probed: true,
        },
        Case {
            item: "C2",
            says: "",
            breaks: "DROP FUNCTION public.epigraph_principal_id() CASCADE; \
                     CREATE FUNCTION public.epigraph_principal_id() RETURNS text LANGUAGE sql STABLE \
                       AS $f$ SELECT NULLIF(current_setting('epigraph.principal_id', true), '') $f$; \
                     GRANT EXECUTE ON FUNCTION public.epigraph_principal_id() TO epigraph_app;",
            took_effect: "SELECT pg_get_function_result('public.epigraph_principal_id()'::regprocedure) = 'text'",
            probed: true,
        },
        Case {
            item: "C3",
            says: "",
            breaks: "ALTER TABLE public.group_memberships RENAME COLUMN revoked_at TO revoked_at_moved;",
            took_effect: "SELECT NOT EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid = 'public.group_memberships'::regclass AND attname = 'revoked_at')",
            probed: true,
        },
        Case {
            item: "C4",
            says: "",
            breaks: "ALTER TABLE public.claims RENAME COLUMN owner_group_id TO owner_group_id_moved;",
            took_effect: "SELECT NOT EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid = 'public.claims'::regclass AND attname = 'owner_group_id')",
            probed: true,
        },
        Case {
            item: "C5",
            says: "",
            breaks: "REVOKE INSERT ON public.security_events FROM epigraph_maintenance;",
            took_effect: "SELECT NOT has_table_privilege('epigraph_maintenance', 'public.security_events', 'INSERT')",
            probed: true,
        },
        Case {
            item: "C6",
            says: "",
            breaks: "DELETE FROM public.groups WHERE id = '00000000-0000-0000-0000-00000000dead';",
            took_effect: "SELECT NOT EXISTS (SELECT 1 FROM public.groups WHERE id = '00000000-0000-0000-0000-00000000dead')",
            probed: false,
        },
        Case {
            item: "C7",
            says: "kernel migration head is 109",
            breaks: "DELETE FROM public._sqlx_migrations WHERE version >= 110;",
            took_effect: "SELECT max(version) = 109 FROM public._sqlx_migrations WHERE success",
            probed: false,
        },
        // A foreign (EpiScience-range) row on a head-109 kernel must not lift
        // the head: the HEAD clause must fire (with the filter dropped, the
        // head would read 5099 and only the "110 is recorded" clause would
        // fire). Kills: dropping `version < 5000` from the head query.
        Case {
            item: "C7",
            says: "kernel migration head is 109",
            breaks: "DELETE FROM public._sqlx_migrations WHERE version >= 110; \
                     INSERT INTO public._sqlx_migrations (version, description, success, checksum, execution_time) \
                     VALUES (5099, 'planted', TRUE, '\\x00'::bytea, 0);",
            took_effect: "SELECT max(version) = 5099 AND max(version) FILTER (WHERE version < 5000) = 109 \
                          FROM public._sqlx_migrations WHERE success",
            probed: false,
        },
        // An out-of-range row BELOW the floor on a head-109 kernel lifts the
        // kernel-range head past 110; version 110 itself is still missing.
        // Kills: dropping the "110 is recorded" check.
        Case {
            item: "C7",
            says: "kernel migration 110 is not recorded",
            breaks: "DELETE FROM public._sqlx_migrations WHERE version >= 110; \
                     INSERT INTO public._sqlx_migrations (version, description, success, checksum, execution_time) \
                     VALUES (4000, 'planted', TRUE, '\\x00'::bytea, 0);",
            took_effect: "SELECT max(version) FILTER (WHERE version < 5000) = 4000 AND NOT bool_or(version = 110) \
                          FROM public._sqlx_migrations WHERE success",
            probed: false,
        },
        Case {
            item: "C8",
            says: "",
            breaks: "DELETE FROM public.entity_types WHERE type_name = 'synthesis';",
            took_effect: "SELECT NOT EXISTS (SELECT 1 FROM public.entity_types WHERE type_name = 'synthesis')",
            probed: false,
        },
        Case {
            item: "C9",
            says: "",
            breaks: "CREATE SCHEMA ext_moved; ALTER EXTENSION vector SET SCHEMA ext_moved;",
            took_effect: "SELECT extnamespace = 'ext_moved'::regnamespace FROM pg_extension WHERE extname = 'vector'",
            probed: true,
        },
        Case {
            item: "C10",
            says: "",
            breaks: "REVOKE SELECT ON public.group_memberships FROM epigraph_maintenance;",
            took_effect: "SELECT NOT has_table_privilege('epigraph_maintenance', 'public.group_memberships', 'SELECT')",
            probed: true,
        },
        Case {
            item: "C11",
            says: "",
            breaks: "REVOKE INSERT ON public.events FROM epigraph_app;",
            took_effect: "SELECT NOT has_table_privilege('epigraph_app', 'public.events', 'INSERT')",
            probed: true,
        },
        Case {
            item: "C11",
            says: "",
            breaks: "ALTER TABLE public.events RENAME TO events_moved;",
            took_effect: "SELECT to_regclass('public.events') IS NULL",
            probed: true,
        },
        Case {
            item: "C12",
            says: "",
            breaks: "REVOKE EXECUTE ON FUNCTION public.epigraph_operator_of_author(uuid) FROM PUBLIC, epigraph_app;",
            took_effect: "SELECT NOT has_function_privilege('epigraph_app', 'public.epigraph_operator_of_author(uuid)', 'EXECUTE')",
            probed: true,
        },
        Case {
            item: "C13",
            says: "",
            breaks: "REVOKE SELECT ON public.agents FROM epigraph_app;",
            took_effect: "SELECT NOT has_column_privilege('epigraph_app', 'public.agents', 'display_name', 'SELECT')",
            probed: true,
        },
        Case {
            item: "C13",
            says: "",
            breaks: "ALTER TABLE public.agents RENAME COLUMN display_name TO display_name_moved;",
            took_effect: "SELECT NOT EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid = 'public.agents'::regclass AND attname = 'display_name')",
            probed: true,
        },
        Case {
            item: "C14",
            says: "",
            breaks: "REVOKE USAGE ON SEQUENCE public.events_graph_version_seq FROM PUBLIC, epigraph_app;",
            took_effect: "SELECT NOT has_sequence_privilege('epigraph_app', 'public.events_graph_version_seq', 'USAGE')",
            probed: true,
        },
        Case {
            item: "L1",
            says: "",
            breaks: "ALTER TABLE public.syntheses DROP COLUMN autonomy_level CASCADE;",
            took_effect: "SELECT NOT EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid = 'public.syntheses'::regclass AND attname = 'autonomy_level' AND NOT attisdropped)",
            probed: true,
        },
    ]
}

async fn break_item(db: &TestDb, case: &Case) {
    let mut c = PgConnection::connect_with(&db.admin_options())
        .await
        .expect("admin connection");
    // Row deletes of kernel rows run with triggers (and so FK checks) off:
    // the point is the missing row, not the kernel's guards on removing it.
    let sql = format!("BEGIN; {REPLICA} {} COMMIT;", case.breaks);
    sqlx::raw_sql(&sql)
        .execute(&mut c)
        .await
        .unwrap_or_else(|e| panic!("{}: break the item: {e}", case.item));
    let took: Option<bool> = sqlx::query_scalar(case.took_effect)
        .fetch_one(&mut c)
        .await
        .unwrap_or_else(|e| panic!("{}: confirm the break: {e}", case.item));
    assert_eq!(
        took,
        Some(true),
        "{}: the break did not take effect",
        case.item
    );
    let _ = c.close().await;
}

/// Every item, broken alone, is refused by the inline DO, by the function and
/// (where it probes the item) by the boot probe, each naming THAT item.
/// Kills: a check removed from any one copy, an item renumbered in one copy,
/// a probe query that returns true on a missing object.
#[tokio::test]
async fn each_broken_item_is_refused_by_every_copy_naming_it() {
    for case in cases() {
        let db = TestDb::fresh().await;
        break_item(&db, &case).await;
        let want = format!("kernel contract v1: {} failed", case.item);

        let inline = run_inline(&db.admin).await;
        assert!(
            inline.contains(&want) && inline.contains(case.says),
            "{} ({:?}): inline DO said {inline:?}",
            case.item,
            case.says
        );
        let func = run_function(&db.admin).await;
        assert!(
            func.contains(&want) && func.contains(case.says),
            "{} ({:?}): function said {func:?}",
            case.item,
            case.says
        );

        let probe = tenancy_contract::probe(&db.admin).await;
        if case.probed {
            match probe {
                Err(ContractError::Failed(f)) => {
                    let items: Vec<&str> = f.iter().map(|x| x.item).collect();
                    assert!(
                        !items.is_empty() && items.iter().all(|i| *i == case.item),
                        "{}: probe failed on {items:?}",
                        case.item
                    );
                }
                other => panic!("{}: probe must refuse, got {other:?}", case.item),
            }
        } else {
            assert!(
                probe.is_ok(),
                "{}: preamble-only item must not fail the probe: {probe:?}",
                case.item
            );
        }
    }
}

/// C20 (contract v2): the live-membership read the owner worklist makes for
/// each job principal. Absent, returning another shape, or not EXECUTE-able by
/// the maintenance role: v2 and the probe refuse on C20 alone, and v1, which
/// earlier migrations and binaries assert, still passes. Kills: the C20 check
/// dropped or weakened in either copy, and C20 added to v1.
#[tokio::test]
async fn contract_v2_refuses_a_kernel_without_the_unbound_membership_read() {
    for (how, breaks, took_effect) in [
        (
            "is missing",
            "ALTER FUNCTION public.epigraph_live_memberships_unbound(uuid) RENAME TO moved_away;",
            "SELECT to_regprocedure('public.epigraph_live_memberships_unbound(uuid)') IS NULL",
        ),
        (
            "returns uuid",
            "ALTER FUNCTION public.epigraph_live_memberships_unbound(uuid) RENAME TO moved_away; \
             CREATE FUNCTION public.epigraph_live_memberships_unbound(uuid) RETURNS uuid \
               LANGUAGE sql AS 'SELECT $1';",
            "SELECT pg_get_function_result('public.epigraph_live_memberships_unbound(uuid)'::regprocedure) = 'uuid'",
        ),
        (
            "cannot EXECUTE",
            "ALTER FUNCTION public.epigraph_live_memberships_unbound(uuid) OWNER TO CURRENT_USER; \
             REVOKE EXECUTE ON FUNCTION public.epigraph_live_memberships_unbound(uuid) \
               FROM PUBLIC, epigraph_maintenance;",
            "SELECT NOT has_function_privilege('epigraph_maintenance', \
                    'public.epigraph_live_memberships_unbound(uuid)', 'EXECUTE')",
        ),
    ] {
        let db = TestDb::fresh().await;
        sqlx::raw_sql(breaks)
            .execute(&db.admin)
            .await
            .unwrap_or_else(|e| panic!("{how}: break C20: {e}"));
        let took: bool = sqlx::query_scalar(took_effect)
            .fetch_one(&db.admin)
            .await
            .expect("check the break");
        assert!(took, "{how}: the break took effect");
        let v2 = run_version(&db.admin, 2).await;
        assert!(
            v2.contains("kernel contract v2: C20 failed") && v2.contains(how),
            "{how}: {v2:?}"
        );
        for later in [3, 4] {
            let e = run_version(&db.admin, later).await;
            assert_eq!(e, v2, "{how}: v{later} holds v2");
        }
        assert_eq!(run_function(&db.admin).await, "", "{how}: v1 still passes");
        let items = tenancy_contract::probe(&db.admin)
            .await
            .expect_err("probe must refuse")
            .items();
        assert_eq!(items, vec!["C20"], "{how}");
    }
}

/// Each clause of C16 and C18, broken alone: the version that has it (v3, or v4
/// for the clauses in `V4`), every later one and the boot probe refuse it
/// naming the item and the object, and the earlier versions, which earlier
/// migrations assert, still pass. Kills: a clause removed from either copy, a
/// clause under the wrong item or version, checks that also run for an earlier
/// version.
#[tokio::test]
async fn each_broken_v3_or_v4_clause_is_refused_naming_it() {
    /// What the breaks of the v4 clauses start with or contain.
    const V4: [&str; 4] = [
        "ON public.claims FROM",
        "DISABLE ROW LEVEL SECURITY",
        "ADD COLUMN owner_group_id text",
        "ADD COLUMN hypothesis_id text",
    ];
    const PRIV: &str = "SELECT NOT has_table_privilege";
    let gone = |t: &str, c: &str| {
        format!(
            "SELECT NOT EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid = 'public.{t}'::regclass \
              AND attname = '{c}' AND NOT attisdropped)"
        )
    };
    let not_unique = |t: &str| {
        format!(
            "SELECT NOT EXISTS (SELECT 1 FROM pg_index WHERE indrelid = 'public.{t}'::regclass AND indisprimary)"
        )
    };
    let cases: Vec<(&'static str, &str, String, String)> = vec![
        (
            "C16",
            "public.workflows",
            "ALTER TABLE public.workflows RENAME TO workflows_moved".into(),
            "SELECT to_regclass('public.workflows') IS NULL".into(),
        ),
        (
            "C16",
            "public.workflows.id",
            "ALTER TABLE public.workflows DROP CONSTRAINT workflows_pkey CASCADE".into(),
            not_unique("workflows"),
        ),
        (
            "C16",
            "public.workflows.owner_group_id",
            "ALTER TABLE public.workflows RENAME COLUMN owner_group_id TO moved".into(),
            gone("workflows", "owner_group_id"),
        ),
        (
            "C16",
            "public.workflows.visibility",
            "ALTER TABLE public.workflows RENAME COLUMN visibility TO moved".into(),
            gone("workflows", "visibility"),
        ),
        (
            "C16",
            "public.workflows",
            "REVOKE SELECT ON public.workflows FROM PUBLIC, epigraph_app".into(),
            format!("{PRIV}('epigraph_app', 'public.workflows', 'SELECT')"),
        ),
        (
            "C16",
            "public.workflows",
            "REVOKE SELECT ON public.workflows FROM PUBLIC, epigraph_maintenance".into(),
            format!("{PRIV}('epigraph_maintenance', 'public.workflows', 'SELECT')"),
        ),
        (
            "C16",
            "public.workflows",
            "REVOKE UPDATE ON public.workflows FROM PUBLIC, epigraph_maintenance".into(),
            format!("{PRIV}('epigraph_maintenance', 'public.workflows', 'UPDATE')"),
        ),
        (
            "C18",
            "public.experiments",
            "ALTER TABLE public.experiments RENAME TO experiments_moved".into(),
            "SELECT to_regclass('public.experiments') IS NULL".into(),
        ),
        (
            "C18",
            "public.experiments.id",
            "ALTER TABLE public.experiments DROP CONSTRAINT experiments_pkey CASCADE".into(),
            not_unique("experiments"),
        ),
        (
            "C18",
            "public.experiments.hypothesis_id",
            "ALTER TABLE public.experiments RENAME COLUMN hypothesis_id TO moved".into(),
            gone("experiments", "hypothesis_id"),
        ),
        (
            "C18",
            "public.experiments",
            "REVOKE SELECT ON public.experiments FROM PUBLIC, epigraph_app".into(),
            format!("{PRIV}('epigraph_app', 'public.experiments', 'SELECT')"),
        ),
        (
            "C18",
            "public.experiments",
            "REVOKE SELECT ON public.experiments FROM PUBLIC, epigraph_maintenance".into(),
            format!("{PRIV}('epigraph_maintenance', 'public.experiments', 'SELECT')"),
        ),
        (
            "C18",
            "public.claims",
            "REVOKE UPDATE ON public.claims FROM PUBLIC, epigraph_maintenance".into(),
            format!("{PRIV}('epigraph_maintenance', 'public.claims', 'UPDATE')"),
        ),
        (
            "C18",
            "public.claims",
            "REVOKE SELECT ON public.claims FROM PUBLIC, epigraph_app".into(),
            format!("{PRIV}('epigraph_app', 'public.claims', 'SELECT')"),
        ),
        (
            "C16",
            "row security",
            "ALTER TABLE public.workflows DISABLE ROW LEVEL SECURITY".into(),
            "SELECT NOT relrowsecurity FROM pg_class WHERE oid = 'public.workflows'::regclass"
                .into(),
        ),
        (
            "C18",
            "row security",
            "ALTER TABLE public.claims DISABLE ROW LEVEL SECURITY".into(),
            "SELECT NOT relrowsecurity FROM pg_class WHERE oid = 'public.claims'::regclass".into(),
        ),
    ];
    // An `id` a foreign key cannot reference, or not in every state.
    let mut cases = cases;
    for (item, table) in [("C16", "workflows"), ("C18", "experiments")] {
        let id: &'static str = match table {
            "workflows" => "public.workflows.id",
            _ => "public.experiments.id",
        };
        let drop = format!("ALTER TABLE public.{table} DROP CONSTRAINT {table}_pkey CASCADE;");
        for index in [
            format!("CREATE INDEX kc_id ON public.{table} (id);"),
            format!("CREATE UNIQUE INDEX kc_id ON public.{table} (id, created_at);"),
            format!("CREATE UNIQUE INDEX kc_id ON public.{table} (id) WHERE id IS NOT NULL;"),
            format!("ALTER TABLE public.{table} ADD CONSTRAINT kc_id UNIQUE (id) DEFERRABLE;"),
            format!(
                "CREATE UNIQUE INDEX kc_id ON public.{table} (id); \
                 UPDATE pg_index SET indisvalid = false WHERE indexrelid = 'public.kc_id'::regclass;"
            ),
        ] {
            let took = format!(
                "SELECT count(*) = 1 FROM pg_index WHERE indrelid = 'public.{table}'::regclass \
                   AND indexrelid = 'public.kc_id'::regclass AND NOT EXISTS (SELECT 1 FROM pg_index p \
                        WHERE p.indrelid = 'public.{table}'::regclass AND p.indisprimary)"
            );
            cases.push((item, id, format!("{drop} {index}"), took));
        }
        cases.push((
            item,
            id,
            format!(
                "{drop} ALTER TABLE public.{table} RENAME COLUMN id TO moved; \
                 ALTER TABLE public.{table} ADD COLUMN id text UNIQUE;"
            ),
            format!(
                "SELECT atttypid = 'text'::regtype FROM pg_attribute \
                  WHERE attrelid = 'public.{table}'::regclass AND attname = 'id'"
            ),
        ));
    }
    for (item, names, table, column) in [
        (
            "C16",
            "public.workflows.owner_group_id",
            "workflows",
            "owner_group_id",
        ),
        (
            "C18",
            "public.experiments.hypothesis_id",
            "experiments",
            "hypothesis_id",
        ),
    ] {
        cases.push((
            item,
            names,
            format!(
                "ALTER TABLE public.{table} RENAME COLUMN {column} TO moved; \
                 ALTER TABLE public.{table} ADD COLUMN {column} text;"
            ),
            format!(
                "SELECT atttypid = 'text'::regtype FROM pg_attribute \
                  WHERE attrelid = 'public.{table}'::regclass AND attname = '{column}'"
            ),
        ));
    }
    let mut v4_clauses = 0;
    for (item, names, breaks, took_effect) in &cases {
        let db = TestDb::fresh().await;
        sqlx::raw_sql(breaks)
            .execute(&db.admin)
            .await
            .unwrap_or_else(|e| panic!("{breaks}: {e}"));
        let took: bool = sqlx::query_scalar(took_effect)
            .fetch_one(&db.admin)
            .await
            .unwrap_or_else(|e| panic!("{breaks}: confirm: {e}"));
        assert!(took, "{breaks}: did not take effect");

        let since = if V4.iter().any(|b| breaks.contains(b)) {
            v4_clauses += 1;
            4
        } else {
            3
        };
        for earlier in 1..since {
            let e = run_version(&db.admin, earlier).await;
            assert_eq!(e, "", "{breaks}: v{earlier} passes");
        }
        for version in since..=4 {
            let e = run_version(&db.admin, version).await;
            assert!(
                e.contains(&format!("kernel contract v{since}: {item} failed"))
                    && e.contains(names),
                "{breaks}: v{version}: {e:?}"
            );
        }
        let err = tenancy_contract::probe(&db.admin)
            .await
            .expect_err("probe must refuse");
        assert_eq!(err.items().first(), Some(item), "{breaks}: {err}");
        assert!(err.items().iter().all(|i| i == item), "{breaks}: {err}");
        assert!(err.to_string().contains(names), "{breaks}: {err}");
        if breaks.starts_with("REVOKE") || breaks.contains("RENAME COLUMN") {
            assert_eq!(err.items().len(), 1, "{breaks}: one clause: {err}");
        }
    }
    assert_eq!(v4_clauses, 6, "every v4 clause has its case");
}

/// `verify` asserts v4, the version this build needs. Kills: `verify` left on
/// an earlier version.
#[tokio::test]
async fn verify_refuses_a_kernel_that_only_satisfies_v3() {
    let db = TestDb::fresh().await;
    sqlx::query("REVOKE UPDATE ON public.claims FROM PUBLIC, epigraph_maintenance")
        .execute(&db.admin)
        .await
        .expect("revoke");
    assert_eq!(run_version(&db.admin, 3).await, "", "v3 passes");
    let mut conn = ledger::connect_with(db.admin_options()).await.unwrap();
    let e = ledger::verify(&mut conn)
        .await
        .expect_err("C18")
        .to_string();
    assert!(e.contains("kernel contract v4: C18 failed"), "{e}");
}

/// S1: a binary refuses a database 5033 never reached.
/// Kills: dropping the S1 check (a binary deployed before its migration would
/// serve against a schema without the contract function).
#[tokio::test]
async fn the_probe_refuses_a_database_without_5033() {
    let db = TestDb::fresh().await;
    sqlx::query("DROP FUNCTION public.episcience_assert_kernel_contract(integer)")
        .execute(&db.admin)
        .await
        .expect("drop");
    let items = tenancy_contract::probe(&db.admin)
        .await
        .expect_err("probe must refuse")
        .items();
    assert_eq!(items, vec!["S1"]);
}

/// C13's probe-only column (the request-path switch): an application role
/// narrowed to column SELECT on exactly the three columns 5033 asserts (the
/// shape a kernel lockdown takes) fails the probe on C13, naming `key_kind`,
/// which the countersign signer lookup reads. Kills: `key_kind` dropped from
/// the probe (the application-role switch would then serve, and fail every
/// countersignature at run time).
#[tokio::test]
async fn the_probe_refuses_an_application_role_without_key_kind() {
    let db = TestDb::fresh().await;
    sqlx::raw_sql(
        "REVOKE SELECT ON public.agents FROM epigraph_app; \
         GRANT SELECT (id, public_key, display_name) ON public.agents TO epigraph_app;",
    )
    .execute(&db.admin)
    .await
    .expect("narrow agents");
    let (kind, name): (bool, bool) = sqlx::query_as(
        "SELECT has_column_privilege('epigraph_app', 'public.agents', 'key_kind', 'SELECT'), \
                has_column_privilege('epigraph_app', 'public.agents', 'display_name', 'SELECT')",
    )
    .fetch_one(&db.admin)
    .await
    .expect("check");
    assert!(!kind && name, "the narrowing took effect");
    let err = tenancy_contract::probe(&db.admin)
        .await
        .expect_err("probe must refuse");
    assert_eq!(err.items(), vec!["C13"]);
    assert!(err.to_string().contains("agents.key_kind"), "{err}");
}

/// C15 (probe only): the access-token denylist both bearer gates read on
/// every request (`revoked_access_tokens`, kernel migration 141). Broken two
/// ways, each on its own clone and each confirmed before the probe runs:
/// - the table is absent (a kernel below 141): S2's own-SELECT check passes on
///   a missing table by design, so only C15 can refuse it;
/// - the table is there but `epigraph_app` (and PUBLIC) cannot read it.
///
/// Either way the probe refuses on C15 alone, naming the table, where before
/// the process booted and then answered every authenticated request with 503.
/// Not in [`cases`]: 5033's preamble predates the item and never names it.
/// Kills: dropping the C15 check, or a C15 query that is true on a missing
/// table (a `to_regclass` NULL read as a pass).
#[tokio::test]
async fn the_probe_refuses_a_kernel_without_a_readable_token_denylist() {
    for (how, breaks, took_effect) in [
        (
            "dropped",
            "DROP TABLE public.revoked_access_tokens CASCADE;",
            "SELECT to_regclass('public.revoked_access_tokens') IS NULL",
        ),
        (
            "unreadable",
            "REVOKE SELECT ON public.revoked_access_tokens FROM PUBLIC, epigraph_app;",
            "SELECT NOT has_table_privilege('epigraph_app', 'public.revoked_access_tokens', 'SELECT')",
        ),
    ] {
        let db = TestDb::fresh().await;
        let before: bool =
            sqlx::query_scalar("SELECT to_regclass('public.revoked_access_tokens') IS NOT NULL")
                .fetch_one(&db.admin)
                .await
                .expect("check");
        assert!(before, "{how}: the pinned kernel has the denylist");
        sqlx::raw_sql(breaks)
            .execute(&db.admin)
            .await
            .unwrap_or_else(|e| panic!("{how}: break: {e}"));
        let took: bool = sqlx::query_scalar(took_effect)
            .fetch_one(&db.admin)
            .await
            .unwrap_or_else(|e| panic!("{how}: confirm: {e}"));
        assert!(took, "{how}: the break did not take effect");
        let err = tenancy_contract::probe(&db.admin)
            .await
            .expect_err("probe must refuse");
        assert_eq!(err.items(), vec!["C15"], "{how}: {err}");
        assert!(
            err.to_string().contains("public.revoked_access_tokens"),
            "{how}: {err}"
        );
    }
}

async fn ledger_versions(pool: &sqlx::PgPool) -> Vec<i64> {
    sqlx::query_scalar("SELECT version FROM episcience_meta._sqlx_migrations ORDER BY version")
        .fetch_all(pool)
        .await
        .expect("ledger")
}

/// T-S1, end to end through `episcience-migrate run`: on a kernel whose
/// ledger stops at 109 (alone, or with a planted successful row below the
/// EpiScience range), and on one without `epigraph_writable_groups`, 5033
/// refuses naming the item, records nothing, and leaves none of its objects
/// behind (5032, which asserts nothing, is applied). Kills: the preamble
/// dropped or moved after the first DDL (5033's functions would then exist on
/// a drifted kernel); a C7 head that a planted row can satisfy.
#[tokio::test]
async fn t_s1_5033_refuses_a_kernel_below_head_110_or_missing_a_function() {
    for (item, breaks) in [
        (
            "C7",
            "DELETE FROM public._sqlx_migrations WHERE version >= 110",
        ),
        (
            "C7",
            "DELETE FROM public._sqlx_migrations WHERE version >= 110; \
             INSERT INTO public._sqlx_migrations (version, description, success, checksum, execution_time) \
             VALUES (4000, 'planted', TRUE, '\\x00'::bytea, 0)",
        ),
        (
            "C2",
            "DROP FUNCTION public.epigraph_writable_groups() CASCADE",
        ),
    ] {
        let db = TestDb::fresh_kernel_only().await;
        sqlx::raw_sql(breaks)
            .execute(&db.admin)
            .await
            .expect("break the kernel");
        let mut conn = ledger::connect_with(db.admin_options())
            .await
            .expect("connect");
        let err = ledger::run(&mut conn)
            .await
            .expect_err("run must refuse at 5033")
            .to_string();
        assert!(
            err.contains(&format!("kernel contract v1: {item} failed")),
            "{item} ({breaks}): {err}"
        );
        assert_eq!(
            ledger_versions(&db.admin).await,
            vec![ledger::BASELINE_VERSION],
            "{item}: only 5032 may be recorded"
        );
        assert_eq!(contract_functions(&db.admin).await, 0, "{item}: 5033 left objects behind");
    }
}

const HIDE_C20: &str =
    "ALTER FUNCTION public.epigraph_live_memberships_unbound(uuid) RENAME TO moved_away";

/// On a kernel without the C20 function, `run` refuses at 5054 naming it and
/// applies nothing of it: the ledger, the worklist and the assertion function
/// stay as they were. With the function back, `run` completes and `verify`
/// passes. Kills: 5054 without its version 2 assertion, and a 5054 that keeps
/// part of its work when it refuses.
#[tokio::test]
async fn run_refuses_5054_without_c20_and_applies_it_once_c20_is_back() {
    async fn state(pool: &sqlx::PgPool) -> (Vec<i64>, Vec<String>) {
        let functions = sqlx::query_scalar(
            "SELECT pg_get_functiondef(oid) FROM pg_proc \
              WHERE pronamespace = 'public'::regnamespace \
                AND proname IN ('episcience_owner_worklist', 'episcience_assert_kernel_contract') \
              ORDER BY proname",
        )
        .fetch_all(pool)
        .await
        .expect("functions");
        (ledger_versions(pool).await, functions)
    }
    let db = TestDb::fresh_kernel_only().await;
    let mut conn = ledger::connect_with(db.admin_options())
        .await
        .expect("connect");
    let before_5054 = ledger::MIGRATOR
        .iter()
        .map(|m| m.version)
        .filter(|n| *n < ledger::LIVE_WORKLIST_VERSION)
        .max();
    ledger::run_to(&mut conn, before_5054)
        .await
        .expect("everything before 5054");
    let before = state(&db.admin).await;
    assert_eq!((before.0.last().copied(), before.1.len()), (before_5054, 2));

    sqlx::raw_sql(HIDE_C20).execute(&db.admin).await.unwrap();
    let e = ledger::run(&mut conn)
        .await
        .expect_err("run must refuse")
        .to_string();
    assert!(e.contains("kernel contract v2: C20 failed"), "{e}");
    assert_eq!(state(&db.admin).await, before, "nothing of 5054 is applied");

    sqlx::raw_sql(
        "ALTER FUNCTION public.moved_away(uuid) RENAME TO epigraph_live_memberships_unbound",
    )
    .execute(&db.admin)
    .await
    .unwrap();
    ledger::run(&mut conn).await.expect("run completes");
    ledger::verify(&mut conn).await.expect("verify passes");
}

async fn contract_functions(pool: &sqlx::PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_proc WHERE pronamespace = 'public'::regnamespace \
           AND proname IN ('episcience_assert_kernel_contract', 'episcience_session_is_privileged')",
    )
    .fetch_one(pool)
    .await
    .expect("pg_proc")
}

/// `episcience-migrate run` refuses BEFORE applying anything when the kernel
/// ledger already holds an EpiScience-range version (here on a head-109
/// kernel, where the old order applied and committed 5032 and 5033 first and
/// only then complained). Kills: moving the foreign-version check back after
/// the migrator.
#[tokio::test]
async fn run_refuses_a_foreign_kernel_ledger_row_before_applying_anything() {
    let db = TestDb::fresh_kernel_only().await;
    sqlx::raw_sql(
        "DELETE FROM public._sqlx_migrations WHERE version >= 110; \
         INSERT INTO public._sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES (5099, 'planted', TRUE, '\\x00'::bytea, 0)",
    )
    .execute(&db.admin)
    .await
    .expect("plant");
    let mut conn = ledger::connect_with(db.admin_options())
        .await
        .expect("connect");
    let err = ledger::run(&mut conn)
        .await
        .expect_err("run must refuse")
        .to_string();
    assert!(err.contains("before run") && err.contains("5099"), "{err}");
    let ledger_exists: bool =
        sqlx::query_scalar("SELECT to_regclass('episcience_meta._sqlx_migrations') IS NOT NULL")
            .fetch_one(&db.admin)
            .await
            .expect("to_regclass");
    assert!(
        !ledger_exists,
        "nothing may be applied, not even the ledger"
    );
    assert_eq!(contract_functions(&db.admin).await, 0);
}

/// `episcience-migrate verify` passes on the template and refuses a database
/// with a broken item, a pending, failed, re-checksummed or unknown ledger
/// version, or a foreign kernel-ledger row.
/// Kills: a verify that only prints (the deploy guard would always pass), and
/// one that asserts contract version 1 (C20 would go unnoticed).
#[tokio::test]
async fn verify_passes_on_the_template_and_refuses_each_failure_class() {
    let db = TestDb::fresh().await;
    let mut conn = ledger::connect_with(db.admin_options())
        .await
        .expect("connect");
    ledger::verify(&mut conn).await.expect("verify passes");

    sqlx::query("REVOKE INSERT ON public.events FROM epigraph_app")
        .execute(&db.admin)
        .await
        .expect("revoke");
    let e = ledger::verify(&mut conn)
        .await
        .expect_err("C11 broken")
        .to_string();
    assert!(e.contains("kernel contract v1: C11 failed"), "{e}");

    let db = TestDb::fresh().await;
    let mut conn = ledger::connect_with(db.admin_options())
        .await
        .expect("connect");
    sqlx::raw_sql(HIDE_C20).execute(&db.admin).await.unwrap();
    let e = ledger::verify(&mut conn)
        .await
        .expect_err("C20 broken")
        .to_string();
    assert!(e.contains("kernel contract v2: C20 failed"), "{e}");

    let db = TestDb::fresh().await;
    let mut conn = ledger::connect_with(db.admin_options())
        .await
        .expect("connect");
    sqlx::query("DELETE FROM episcience_meta._sqlx_migrations WHERE version = 5033")
        .execute(&db.admin)
        .await
        .expect("delete");
    let e = ledger::verify(&mut conn)
        .await
        .expect_err("pending")
        .to_string();
    assert!(e.contains("5033") && e.contains("not recorded"), "{e}");

    let db = TestDb::fresh().await;
    let mut conn = ledger::connect_with(db.admin_options())
        .await
        .expect("connect");
    sqlx::query(
        "UPDATE episcience_meta._sqlx_migrations SET checksum = '\\x00'::bytea WHERE version = 5033",
    )
    .execute(&db.admin)
    .await
    .expect("corrupt checksum");
    let e = ledger::verify(&mut conn)
        .await
        .expect_err("checksum")
        .to_string();
    assert!(e.contains("5033") && e.contains("checksum"), "{e}");

    for (tamper, want) in [
        (
            "UPDATE episcience_meta._sqlx_migrations SET success = FALSE WHERE version = 5033",
            "recorded as failed",
        ),
        (
            "INSERT INTO episcience_meta._sqlx_migrations \
             (version, description, success, checksum, execution_time) \
             VALUES (5098, 'planted', TRUE, '\\x00'::bytea, 0)",
            "not embedded",
        ),
    ] {
        let db = TestDb::fresh().await;
        let mut conn = ledger::connect_with(db.admin_options())
            .await
            .expect("connect");
        sqlx::query(tamper)
            .execute(&db.admin)
            .await
            .expect("tamper with the ledger");
        let e = ledger::verify(&mut conn).await.expect_err(want).to_string();
        assert!(e.contains(want), "{e}");
    }

    let db = TestDb::fresh().await;
    let mut conn = ledger::connect_with(db.admin_options())
        .await
        .expect("connect");
    sqlx::query(
        "INSERT INTO public._sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES (5099, 'planted', TRUE, '\\x00'::bytea, 0)",
    )
    .execute(&db.admin)
    .await
    .expect("plant");
    let e = ledger::verify(&mut conn)
        .await
        .expect_err("foreign")
        .to_string();
    assert!(e.contains("5099"), "{e}");
}
