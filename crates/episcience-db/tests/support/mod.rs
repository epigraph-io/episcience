//! Test database harness (shared by `episcience-db` and, via `#[path]`,
//! `episcience-api` integration tests).
//!
//! `scripts/e1-test-db.sh` builds, once per run, a TEMPLATE database whose
//! kernel schema comes from the kernel's own `epigraph-migrate` at the pinned
//! rev and whose EpiScience schema comes from `episcience-migrate run`. Every
//! [`TestDb::fresh`] is a `CREATE DATABASE … TEMPLATE` clone of it: a real,
//! kernel-shaped schema per test, in milliseconds.
//!
//! Environment (exported by the script; never printed):
//! - `E1_TEST_ADMIN_URL` — superuser DSN of the TEST cluster's admin database;
//! - `E1_TEMPLATE_DB` / `E1_KERNEL_TEMPLATE_DB` — the two templates;
//! - `E1_RUN_PREFIX` — this run's unique database-name prefix. Every clone is
//!   named `<prefix>_<8 hex>_test`, so the script's EXIT trap drops it even if
//!   the test process dies before `Drop` runs.
//!
//! Refusals (no override, see [`check_test_url`]): a DSN on port 5432
//! (explicit or defaulted) or whose database name does not end in `_test`.
#![allow(dead_code)]

use std::str::FromStr;

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{Connection, PgConnection, PgPool};

/// The one port a test DSN may never use (the port the harness never uses).
pub const FORBIDDEN_PORT: u16 = 5432;

/// Advisory-lock key serialising clones of the template (a `CREATE DATABASE
/// … TEMPLATE` fails when another session touches the template).
const CLONE_LOCK_KEY: i64 = 0x6570_6973_6369_e1b0;

/// Advisory-lock key (on the cluster's shared admin database, so it spans
/// every test binary and every concurrent run on the cluster) guarding the
/// memberships of the CLUSTER-scoped EpiScience roles. Migration 5033 refuses
/// to adopt `episcience_rw` / `episcience_queue` / `episcience_maint_ops` while
/// any non-EpiScience login is a member, and [`TestDb::seed_member_login`]
/// makes a throwaway login exactly such a member. So a seed-member login holds
/// this lock EXCLUSIVE until its role is dropped, and a test that runs 5033
/// on a kernel-only clone IN A TEST BINARY THAT ALSO CREATES SEED LOGINS holds
/// it SHARED around that ledger run only ([`role_membership_lock_shared`]).
/// Without it the two race (observed in CI: 5033 on a kernel-only clone
/// refused while a sibling test's seed login existed). Other binaries need
/// nothing: test binaries run one at a time, and concurrent E1 runs on the
/// shared cluster are serialised by the gate lock. Never take the shared lock
/// while holding a seed login in the same test (it would wait on itself;
/// `lock_timeout` turns that into a failure).
const ROLE_MEMBERSHIP_LOCK_KEY: i64 = 0x6570_6973_6369_e1a7;

/// A dedicated admin connection holding [`ROLE_MEMBERSHIP_LOCK_KEY`] (shared
/// or exclusive). The lock is session-level: it is released when the
/// connection closes, i.e. when the holder is dropped.
pub async fn role_membership_lock_shared() -> PgConnection {
    role_membership_lock(&admin_options(), false).await
}

/// See [`role_membership_lock_shared`].
async fn role_membership_lock(admin_opts: &PgConnectOptions, exclusive: bool) -> PgConnection {
    let mut c = PgConnection::connect_with(admin_opts)
        .await
        .expect("connect to the test cluster admin database (role-membership lock)");
    sqlx::query("SET lock_timeout = '600s'")
        .execute(&mut c)
        .await
        .expect("lock_timeout");
    let q = if exclusive {
        "SELECT pg_advisory_lock($1)"
    } else {
        "SELECT pg_advisory_lock_shared($1)"
    };
    sqlx::query(q)
        .bind(ROLE_MEMBERSHIP_LOCK_KEY)
        .execute(&mut c)
        .await
        .expect("role-membership advisory lock (a test holding both a kernel-only clone and a seed login waits on itself)");
    c
}

/// CI-only login passwords (scripts/ci-roles.sql). Test clusters only.
pub const APP_LOGIN: (&str, &str) = ("episcience_app", "episcience_app_ci_only");
pub const WORKER_LOGIN: (&str, &str) = ("episcience_worker", "episcience_worker_ci_only");
pub const MAINT_LOGIN: (&str, &str) = ("episcience_maint", "episcience_maint_ci_only");

/// Refuse a DSN on port 5432 or naming a database that does not end in
/// `_test`. The port is read AFTER libpq-style defaulting, so a URL with no
/// port (which means 5432) is refused too.
pub fn check_test_url(url: &str) -> Result<PgConnectOptions, String> {
    let opts = PgConnectOptions::from_str(url).map_err(|e| format!("unparseable test DSN: {e}"))?;
    check_test_options(&opts)?;
    Ok(opts)
}

/// [`check_test_url`] on already-parsed options.
pub fn check_test_options(opts: &PgConnectOptions) -> Result<(), String> {
    if opts.get_port() == FORBIDDEN_PORT {
        return Err(format!(
            "REFUSED: test DSN on port {FORBIDDEN_PORT} (tests run on the TEST cluster only)"
        ));
    }
    let db = opts.get_database().unwrap_or("");
    check_test_db_name(db)
}

/// A test database name: `[a-z0-9_]`, at most 63 bytes (Postgres truncates
/// longer identifiers, which could cut the suffix off), ending in `_test`.
pub fn check_test_db_name(db: &str) -> Result<(), String> {
    if db.is_empty()
        || !db
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err("REFUSED: test database name must be non-empty [a-z0-9_]".into());
    }
    if db.len() > 63 {
        return Err("REFUSED: test database name longer than 63 bytes".into());
    }
    if !db.ends_with("_test") {
        return Err("REFUSED: test database name does not end in _test".into());
    }
    Ok(())
}

fn admin_options() -> PgConnectOptions {
    let url = std::env::var("E1_TEST_ADMIN_URL")
        .expect("E1_TEST_ADMIN_URL must be set (run the suite through scripts/e1-test-db.sh)");
    let opts = PgConnectOptions::from_str(&url).expect("E1_TEST_ADMIN_URL parses");
    assert_ne!(
        opts.get_port(),
        FORBIDDEN_PORT,
        "REFUSED: E1_TEST_ADMIN_URL on port {FORBIDDEN_PORT}"
    );
    opts
}

fn env_db(var: &str) -> String {
    let v = std::env::var(var).unwrap_or_else(|_| {
        panic!("{var} must be set (run the suite through scripts/e1-test-db.sh)")
    });
    check_test_db_name(&v).unwrap_or_else(|e| panic!("{var}: {e}"));
    v
}

/// A shared, script-provided database (`DATABASE_URL` or
/// `EPISCIENCE_DATABASE_URL`), checked by [`check_test_url`]. For the suites
/// that share one clone rather than taking a fresh one per test.
pub async fn shared_pool(var: &str) -> PgPool {
    let url = std::env::var(var).unwrap_or_else(|_| {
        panic!("{var} must name a *_test database on the TEST cluster (no default)")
    });
    let opts = check_test_url(&url).unwrap_or_else(|e| panic!("{var}: {e}"));
    PgPoolOptions::new()
        .max_connections(5)
        .connect_with(opts)
        .await
        .unwrap_or_else(|e| panic!("connect {var}: {e}"))
}

/// A URL for the database `pool` is connected to, as one of the CI logins
/// (for the suites on the script's shared clone; `TestDb::login_url` is the
/// per-test form), checked by [`check_test_url`]. The CI passwords are
/// `[a-z_]` only, so nothing needs percent-encoding. Never print it.
pub fn login_url_for(pool: &PgPool, login: (&str, &str)) -> String {
    let o = pool.connect_options();
    let url = format!(
        "postgres://{}:{}@{}:{}/{}",
        login.0,
        login.1,
        o.get_host(),
        o.get_port(),
        o.get_database().expect("the test pool names a database")
    );
    check_test_url(&url).unwrap_or_else(|e| panic!("{e}"));
    url
}

/// The request path's database handle (`EpiscienceDb`, E1g) on the SAME
/// database as `pool`, connected as the `episcience_app` application login
/// through the production constructor (every boot refusal runs). What a
/// test's REST or MCP server runs on; fixtures stay on the admin pool.
pub async fn app_db_for(pool: &PgPool) -> episcience_db::tenancy::EpiscienceDb {
    let url = login_url_for(pool, APP_LOGIN);
    episcience_db::tenancy::EpiscienceDb::connect(
        &url,
        episcience_db::tenancy::EpiscienceDbOptions {
            application_name: "episcience-test",
            max_connections: 5,
            mode: epigraph_db::SessionGucMode::Session,
        },
    )
    .await
    .unwrap_or_else(|e| panic!("the application login passes every boot refusal: {e}"))
}

/// The servers' signing key in tests, registered through the production boot
/// step. One fixed key: suites that share a database share its agent.
#[allow(dead_code)]
pub async fn record_signer(
    db: &episcience_db::tenancy::EpiscienceDb,
) -> Option<episcience_db::RecordSigner> {
    let key = epigraph_crypto::AgentSigner::from_bytes(&[0x5e; 32]).expect("a fixed test seed");
    Some(
        db.register_signer(key)
            .await
            .unwrap_or_else(|e| panic!("register the test signing key: {e}")),
    )
}

/// One throwaway clone of the template.
pub struct TestDb {
    /// Superuser pool on the clone. Fixtures and catalog reads, and (until the
    /// runtime moves to an application login) the code under test.
    pub admin: PgPool,
    pub name: String,
    admin_opts: PgConnectOptions,
}

impl TestDb {
    /// Clone the EpiScience template (kernel schema + `episcience-migrate run`
    /// + CI roles + seed).
    pub async fn fresh() -> TestDb {
        Self::clone_of(&env_db("E1_TEMPLATE_DB")).await
    }

    /// Clone the KERNEL-ONLY template (no EpiScience schema, no ledger).
    pub async fn fresh_kernel_only() -> TestDb {
        Self::clone_of(&env_db("E1_KERNEL_TEMPLATE_DB")).await
    }

    async fn clone_of(template: &str) -> TestDb {
        let admin_opts = admin_options();
        let prefix = std::env::var("E1_RUN_PREFIX")
            .expect("E1_RUN_PREFIX must be set (run the suite through scripts/e1-test-db.sh)");
        let suffix = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let name = format!("{prefix}_{suffix}_test");
        check_test_db_name(&name).unwrap_or_else(|e| panic!("{e}"));

        let mut c = PgConnection::connect_with(&admin_opts)
            .await
            .expect("connect to the test cluster admin database");
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(CLONE_LOCK_KEY)
            .execute(&mut c)
            .await
            .expect("advisory lock");
        let created = sqlx::query(&format!(
            "CREATE DATABASE \"{name}\" TEMPLATE \"{template}\""
        ))
        .execute(&mut c)
        .await;
        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(CLONE_LOCK_KEY)
            .execute(&mut c)
            .await
            .expect("advisory unlock");
        created.unwrap_or_else(|e| panic!("CREATE DATABASE {name} TEMPLATE {template}: {e}"));
        let _ = c.close().await;

        let db_opts = admin_opts.clone().database(&name);
        let admin = PgPoolOptions::new()
            .max_connections(5)
            .connect_with(db_opts)
            .await
            .expect("connect to the fresh test database");
        TestDb {
            admin,
            name,
            admin_opts,
        }
    }

    /// The clone's superuser DSN, for handing to a child process (the kernel's
    /// `epigraph-migrate`). Never print it.
    pub fn url(&self) -> String {
        let admin = std::env::var("E1_TEST_ADMIN_URL").expect("E1_TEST_ADMIN_URL");
        let base = admin
            .rsplit_once('/')
            .expect("admin URL names a database")
            .0;
        format!("{base}/{}", self.name)
    }

    /// Connect options for the clone as the superuser.
    pub fn admin_options(&self) -> PgConnectOptions {
        self.admin_opts.clone().database(&self.name)
    }

    /// A URL for the clone as one of the CI logins, for constructors that take
    /// a URL (the kernel's `ScopedPool`). The CI passwords are `[a-z_]` only,
    /// so nothing needs percent-encoding. Never print it.
    pub fn login_url(&self, login: (&str, &str)) -> String {
        format!(
            "postgres://{}:{}@{}:{}/{}",
            login.0,
            login.1,
            self.admin_opts.get_host(),
            self.admin_opts.get_port(),
            self.name
        )
    }

    /// Connect options for the clone as one of the CI logins.
    pub fn login_options(&self, login: (&str, &str)) -> PgConnectOptions {
        self.admin_opts
            .clone()
            .database(&self.name)
            .username(login.0)
            .password(login.1)
    }
}

impl TestDb {
    /// A URL for the clone as `user`/`password`, optionally with a role switch
    /// at connect time (`options=-c role=<role>`, the libpq way a DSN changes
    /// `current_user` without the process ever issuing `SET ROLE`). Never
    /// print it.
    pub fn url_as(&self, user: &str, password: &str, role: Option<&str>) -> String {
        let base = format!(
            "postgres://{user}:{password}@{}:{}/{}",
            self.admin_opts.get_host(),
            self.admin_opts.get_port(),
            self.name
        );
        match role {
            None => base,
            Some(r) => format!("{base}?options=-c%20role%3D{r}"),
        }
    }

    /// Throwaway CLUSTER roles for the privileged-session refusal tests: a
    /// NOLOGIN BYPASSRLS role holding the application memberships (so a
    /// process switched onto it passes every grant probe and only the
    /// privilege check can refuse it), and a LOGIN that is a member of that
    /// role and of the same application roles. Run-unique names, a random
    /// password, cluster-level memberships only (no per-database grant, so
    /// `DROP ROLE` always succeeds); dropped when the value is dropped. No
    /// existing role is altered.
    ///
    /// Roles are cluster-scoped, so a test binary killed before `Drop` would
    /// leave them on the shared cluster. Their names therefore start with this
    /// run's `E1_RUN_PREFIX` (`<prefix>_<8 hex>_{bypass,login}`), and
    /// `scripts/e1-test-db.sh`'s EXIT trap drops every role of the run after
    /// its databases.
    pub async fn privileged_roles(&self) -> PrivilegedRoles {
        let prefix = std::env::var("E1_RUN_PREFIX")
            .expect("E1_RUN_PREFIX must be set (run the suite through scripts/e1-test-db.sh)");
        let tag = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let roles = PrivilegedRoles {
            bypass: format!("{prefix}_{tag}_bypass"),
            login: format!("{prefix}_{tag}_login"),
            password: uuid::Uuid::new_v4().simple().to_string(),
            admin_opts: self.admin_opts.clone(),
        };
        for n in [&roles.bypass, &roles.login] {
            assert!(
                n.len() <= 63
                    && n.bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "throwaway role name {n:?} is not a plain identifier of at most 63 bytes"
            );
        }
        let app_roles = [
            "epigraph_app",
            "episcience_rw",
            "episcience_queue",
            "episcience_maint_ops",
        ];
        let mut stmts = vec![
            format!(
                "CREATE ROLE {} NOLOGIN BYPASSRLS NOSUPERUSER NOCREATEROLE NOCREATEDB INHERIT",
                roles.bypass
            ),
            format!(
                "CREATE ROLE {} LOGIN NOSUPERUSER NOBYPASSRLS NOCREATEROLE NOCREATEDB INHERIT \
                 PASSWORD '{}'",
                roles.login, roles.password
            ),
            format!("GRANT {} TO {}", roles.bypass, roles.login),
        ];
        for r in app_roles {
            stmts.push(format!("GRANT {r} TO {}", roles.bypass));
            stmts.push(format!("GRANT {r} TO {}", roles.login));
        }
        for q in stmts {
            sqlx::query(&q)
                .execute(&self.admin)
                .await
                .unwrap_or_else(|e| panic!("throwaway role fixture ({q}): {e}"));
        }
        roles
    }
}

/// See [`TestDb::privileged_roles`].
pub struct PrivilegedRoles {
    /// NOLOGIN, BYPASSRLS, a member of the application roles.
    pub bypass: String,
    /// LOGIN, NOBYPASSRLS, a member of `bypass` and of the application roles.
    pub login: String,
    pub password: String,
    admin_opts: PgConnectOptions,
}

impl Drop for PrivilegedRoles {
    fn drop(&mut self) {
        drop_throwaway_roles(
            self.admin_opts.clone(),
            vec![self.login.clone(), self.bypass.clone()],
        );
    }
}

/// A throwaway LOGIN that holds the application memberships AND the kernel
/// seed role (brief 7.6: no EpiScience login is ever a member of
/// `epigraph_seed`). See [`TestDb::seed_member_login`]. Only the login is
/// dropped: the kernel role is never altered.
pub struct SeedMemberLogin {
    pub login: String,
    pub password: String,
    admin_opts: PgConnectOptions,
    /// The EXCLUSIVE role-membership lock; released (connection closed) only
    /// after `Drop` has dropped the login ([`ROLE_MEMBERSHIP_LOCK_KEY`]).
    _role_lock: PgConnection,
}

impl Drop for SeedMemberLogin {
    fn drop(&mut self) {
        drop_throwaway_roles(self.admin_opts.clone(), vec![self.login.clone()]);
    }
}

impl TestDb {
    /// A run-prefixed LOGIN (`<prefix>_<8 hex>_seed_login`, a name the EXIT
    /// trap's `*_login` pattern covers) that is a member of the
    /// application roles and of `epigraph_seed`, and holds no privileged
    /// attribute, so only a refusal of seed membership can stop a process
    /// booting on it. Cluster-level memberships only; the EXIT trap of
    /// `scripts/e1-test-db.sh` drops it if the test binary dies first. No
    /// existing role's attributes or password are altered: the grants add
    /// memberships of the throwaway login, which its `DROP ROLE` removes.
    pub async fn seed_member_login(&self) -> SeedMemberLogin {
        let prefix = std::env::var("E1_RUN_PREFIX")
            .expect("E1_RUN_PREFIX must be set (run the suite through scripts/e1-test-db.sh)");
        let tag = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let l = SeedMemberLogin {
            login: format!("{prefix}_{tag}_seed_login"),
            password: uuid::Uuid::new_v4().simple().to_string(),
            admin_opts: self.admin_opts.clone(),
            _role_lock: role_membership_lock(&self.admin_opts, true).await,
        };
        assert!(
            l.login.len() <= 63
                && l.login
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
            "throwaway role name {:?} is not a plain identifier of at most 63 bytes",
            l.login
        );
        let mut stmts = vec![format!(
            "CREATE ROLE {} LOGIN NOSUPERUSER NOBYPASSRLS NOCREATEROLE NOCREATEDB INHERIT \
             PASSWORD '{}'",
            l.login, l.password
        )];
        for r in [
            "epigraph_app",
            "episcience_rw",
            "episcience_queue",
            "episcience_maint_ops",
            "epigraph_seed",
        ] {
            stmts.push(format!("GRANT {r} TO {}", l.login));
        }
        for q in stmts {
            sqlx::query(&q)
                .execute(&self.admin)
                .await
                .unwrap_or_else(|e| panic!("throwaway role fixture ({q}): {e}"));
        }
        l
    }
}

/// `DROP ROLE IF EXISTS` each of `names` (throwaway, run-prefixed roles
/// only), from a fresh thread with its own runtime: Drop may run inside a
/// Tokio runtime, which cannot be blocked on from its own thread.
fn drop_throwaway_roles(opts: PgConnectOptions, names: Vec<String>) {
    let h = std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        rt.block_on(async move {
            if let Ok(mut c) = PgConnection::connect_with(&opts).await {
                for n in names {
                    let _ = sqlx::query(&format!("DROP ROLE IF EXISTS {n}"))
                        .execute(&mut c)
                        .await;
                }
                let _ = c.close().await;
            }
        });
    });
    let _ = h.join();
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let opts = self.admin_opts.clone();
        let name = self.name.clone();
        // A fresh thread with its own runtime: Drop may run inside a Tokio
        // runtime, which cannot be blocked on from its own thread.
        let h = std::thread::spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(_) => return,
            };
            rt.block_on(async move {
                if let Ok(mut c) = PgConnection::connect_with(&opts).await {
                    let _ =
                        sqlx::query(&format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"))
                            .execute(&mut c)
                            .await;
                    let _ = c.close().await;
                }
            });
        });
        let _ = h.join();
    }
}

// ─── Fixtures ───────────────────────────────────────────────────────────────
//
// Agents are inserted on the admin pool (the kernel has no repo call that
// mints a bare fixture agent without an OAuth client) and get their personal
// group through the kernel's own `epigraph_ensure_personal_group`, exactly as
// the OAuth mint provisions a principal. Claims go through the kernel's
// `ClaimRepository::create` with an explicit `TenancyDecl`: never an
// undeclared `claims` insert (on a superuser session the kernel would stamp
// the seed sentinel, which a declared write never produces).

/// A fixture principal: an agent plus its live personal group (admin).
#[derive(Debug, Clone, Copy)]
pub struct Principal {
    pub agent: uuid::Uuid,
    pub personal_group: uuid::Uuid,
}

/// Insert an agent and provision its personal group.
pub async fn principal(pool: &PgPool, label: &str) -> Principal {
    let agent = uuid::Uuid::new_v4();
    let mut pk = [0u8; 32];
    pk[..16].copy_from_slice(agent.as_bytes());
    pk[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    sqlx::query(
        "INSERT INTO public.agents (id, public_key, display_name, agent_type, role, state) \
         VALUES ($1, $2, $3, 'human', 'custom', 'active')",
    )
    .bind(agent)
    .bind(&pk[..])
    .bind(format!("fixture-{label}-{agent}"))
    .execute(pool)
    .await
    .expect("insert fixture agent");
    let personal_group: uuid::Uuid =
        sqlx::query_scalar("SELECT public.epigraph_ensure_personal_group($1)")
            .bind(agent)
            .fetch_one(pool)
            .await
            .expect("epigraph_ensure_personal_group");
    Principal {
        agent,
        personal_group,
    }
}

/// Make `op` a registered human operator, so that an `operator_links` row
/// may name it. From kernel migration 122 on, a BEFORE INSERT trigger on
/// `operator_links` (`epigraph_operator_links_operator_is_human`) refuses
/// any operator without a live `human_operators` row whose recorded human
/// OAuth client is active (SQLSTATE 55000). This gives `op` an active human
/// client and registers it through the kernel's own definer,
/// `epigraph_register_human_operator`, never a raw registry insert. `pool`
/// must be privileged (the clone's admin pool), since the definer is
/// maintenance-only. On a kernel schema without the definer (the pinned rev
/// before 122) the registry does not exist and links need no registration:
/// returns `false` and writes nothing. Returns `true` once `op` is
/// registered, checked through `epigraph_is_human_operator`.
pub async fn human_operator(pool: &PgPool, op: &Principal) -> bool {
    let has_registry: bool = sqlx::query_scalar(
        "SELECT to_regprocedure('public.epigraph_register_human_operator(uuid,text,uuid)') \
         IS NOT NULL",
    )
    .fetch_one(pool)
    .await
    .expect("probe the human-operator registry");
    if !has_registry {
        return false;
    }
    let client: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO public.oauth_clients \
           (client_id, client_name, client_type, allowed_scopes, status, agent_id) \
         VALUES ($1, $2, 'human', ARRAY[]::text[], 'active', $3) RETURNING id",
    )
    .bind(format!("fixture-human-{}", op.agent.simple()))
    .bind(format!("fixture human operator {}", op.agent))
    .bind(op.agent)
    .fetch_one(pool)
    .await
    .expect("the operator's active human OAuth client");
    sqlx::query("SELECT 1 FROM public.epigraph_register_human_operator($1, $2, $3)")
        .bind(op.agent)
        .bind("episcience test fixture: operator of an operator_links row")
        .bind(client)
        .execute(pool)
        .await
        .expect("register the human operator");
    let is_human: bool = sqlx::query_scalar("SELECT public.epigraph_is_human_operator($1)")
        .bind(op.agent)
        .fetch_one(pool)
        .await
        .expect("epigraph_is_human_operator");
    assert!(is_human, "{} must be a registered human operator", op.agent);
    true
}

/// A declared claim through the kernel repository. `truth` >= 0.5 keeps it
/// above the synthesis seed floor.
pub async fn claim(
    pool: &PgPool,
    author: uuid::Uuid,
    content: &str,
    truth: f64,
    decl: epigraph_core::TenancyDecl,
) -> uuid::Uuid {
    let c = epigraph_core::Claim::new(
        content.to_string(),
        epigraph_core::AgentId::from_uuid(author),
        [0u8; 32],
        epigraph_core::TruthValue::new(truth).expect("truth in [0,1]"),
    );
    let stored = epigraph_db::ClaimRepository::create(pool, &c, decl)
        .await
        .expect("ClaimRepository::create");
    stored.id.into()
}

/// `(visibility, owner_group_id)` of a claim, read on the admin pool. Tests
/// assert it before relying on a claim being private: a fixture that silently
/// became public would make every "cannot see" assertion vacuous.
pub async fn claim_pair(pool: &PgPool, id: uuid::Uuid) -> (String, uuid::Uuid) {
    sqlx::query_as("SELECT visibility::text, owner_group_id FROM public.claims WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("claim pair")
}

/// A pending synthesis authored by `author`, declared `(author's personal
/// group, visibility)`, through the repository (the production write path).
pub async fn pending_synthesis(
    pool: &PgPool,
    author: &Principal,
    visibility: episcience_core::Visibility,
) -> uuid::Uuid {
    let id = uuid::Uuid::now_v7();
    episcience_db::SynthesisRepository::create_pending(
        pool,
        id,
        "fixture synthesis",
        author.agent,
        None,
        &[],
        "anthropic",
        "claude-3-7",
        episcience_core::Ownership::new(author.personal_group, visibility),
    )
    .await
    .expect("create_pending");
    id
}

/// A team group: `admin` holds the admin role, each `(agent, role)` in
/// `members` the given role (`writer` / `reader`). Written on the admin pool
/// with the full tenancy pair (no kernel repo creates team groups for a
/// fixture).
pub async fn team_group(
    pool: &PgPool,
    admin: &Principal,
    members: &[(uuid::Uuid, &str)],
) -> uuid::Uuid {
    let id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO public.groups (display_name, did_key, public_key, kind, created_by_agent_id) \
         VALUES ('fixture-team', 'did:test:team:' || gen_random_uuid()::text, \
                 decode(repeat('ab', 32), 'hex'), 'team', $1) RETURNING id",
    )
    .bind(admin.agent)
    .fetch_one(pool)
    .await
    .expect("insert team group");
    let mut all: Vec<(uuid::Uuid, &str)> = vec![(admin.agent, "admin")];
    all.extend_from_slice(members);
    for (agent, role) in all {
        sqlx::query(
            "INSERT INTO public.group_memberships (group_id, agent_id, wrapped_key_share, epoch, role) \
             VALUES ($1, $2, '\\x00'::bytea, 0, $3)",
        )
        .bind(id)
        .bind(agent)
        .bind(role)
        .execute(pool)
        .await
        .expect("insert team membership");
    }
    id
}

/// The kernel viewer of a fixture principal (its live group memberships).
pub async fn viewer_of(pool: &PgPool, p: uuid::Uuid) -> epigraph_db::Viewer {
    epigraph_db::Viewer::resolve(pool, p)
        .await
        .expect("Viewer::resolve")
}

/// Put synthesis `synthesis_id` (owned by `owner`) under a fresh team group in
/// which `owner` is admin and `reader` a READER: the group-ownership
/// replacement for the retired per-agent read share. Re-owned on the admin
/// pool (a privileged session), as the one-shot re-own does; the children
/// follow the parent.
pub async fn reown_to_team_with_reader(
    pool: &PgPool,
    synthesis_id: uuid::Uuid,
    owner: &Principal,
    reader: uuid::Uuid,
) -> uuid::Uuid {
    let team = team_group(pool, owner, &[(reader, "reader")]).await;
    sqlx::query("UPDATE public.syntheses SET owner_group_id = $2 WHERE id = $1")
        .bind(synthesis_id)
        .bind(team)
        .execute(pool)
        .await
        .expect("re-own the synthesis to the team");
    team
}

/// The personal group of a fixture agent created by [`principal`].
pub async fn personal_group_of(pool: &PgPool, agent: uuid::Uuid) -> uuid::Uuid {
    sqlx::query_scalar(
        "SELECT id FROM public.groups WHERE kind = 'personal' \
          AND did_key = 'did:epigraph:personal:' || $1::text",
    )
    .bind(agent)
    .fetch_one(pool)
    .await
    .expect("the agent's personal group (create it with support::principal)")
}

/// A fresh PUBLIC claim (a new fixture principal authors it, in its personal
/// group). For fixtures that attach a claim to an EpiScience row: the claim
/// guard (5035) refuses an attachment to a claim the session cannot see, so
/// a made-up claim id no longer works.
pub async fn any_public_claim(pool: &PgPool) -> uuid::Uuid {
    let author = principal(pool, "claim-author").await;
    claim(
        pool,
        author.agent,
        &format!("fixture public claim {}", uuid::Uuid::new_v4()),
        0.8,
        epigraph_core::TenancyDecl::public(author.personal_group),
    )
    .await
}

// ─── Catalog reads for the ratchets (R1-R5) ─────────────────────────────────

/// One row-security policy on an EpiScience table, as the catalog renders it
/// (`pg_get_expr` with the default search path: kernel helpers unqualified).
#[derive(Debug, Clone)]
pub struct Policy {
    pub table: String,
    pub name: String,
    /// `r` SELECT, `a` INSERT, `w` UPDATE, `d` DELETE, `*` ALL.
    pub cmd: String,
    pub permissive: bool,
    pub using: Option<String>,
    pub check: Option<String>,
}

impl Policy {
    /// Whether this policy applies to command `cmd` (one of `r a w d`).
    pub fn applies_to(&self, cmd: &str) -> bool {
        self.cmd == "*" || self.cmd == cmd
    }

    /// The expressions Postgres evaluates for `cmd`: USING for reads, updates
    /// and deletes; WITH CHECK (or USING, when the policy has none) for
    /// inserts and updates.
    pub fn exprs_for(&self, cmd: &str) -> Vec<&str> {
        let using = self.using.as_deref();
        let check = self.check.as_deref().or(using);
        match cmd {
            "r" | "d" => using.into_iter().collect(),
            "a" => check.into_iter().collect(),
            _ => using.into_iter().chain(check).collect(),
        }
    }
}

/// `(table, policy, command, permissive, USING, WITH CHECK)` as read.
type PolicyRow = (String, String, String, bool, Option<String>, Option<String>);

/// Every policy on the 14 EpiScience tables.
pub async fn policies(pool: &PgPool) -> Vec<Policy> {
    let rows: Vec<PolicyRow> = sqlx::query_as(
        "SELECT c.relname::text, p.polname::text, p.polcmd::text, p.polpermissive, \
                    pg_get_expr(p.polqual, p.polrelid), pg_get_expr(p.polwithcheck, p.polrelid) \
               FROM pg_policy p JOIN pg_class c ON c.oid = p.polrelid \
              WHERE c.relnamespace = 'public'::regnamespace AND c.relname = ANY($1) \
              ORDER BY 1, 2",
    )
    .bind(episcience_db::ledger::EPISCIENCE_TABLES.to_vec())
    .fetch_all(pool)
    .await
    .expect("pg_policy");
    rows.into_iter()
        .map(|(table, name, cmd, permissive, using, check)| Policy {
            table,
            name,
            cmd,
            permissive,
            using,
            check,
        })
        .collect()
}

/// The two bypass arms, first, exactly as the catalog renders them.
pub const BYPASS_ARMS: &str = "(( SELECT epigraph_bypass() AS epigraph_bypass) OR ( SELECT epigraph_definer_bypass() AS epigraph_definer_bypass)";

/// The expression is the bypass arms and nothing else.
pub fn bypass_only(e: &str) -> bool {
    e == format!("{BYPASS_ARMS})")
}

/// The expression opens with the bypass arms (alone, or followed by `OR`).
pub fn bypass_first(e: &str) -> bool {
    bypass_only(e) || e.starts_with(&format!("{BYPASS_ARMS} OR "))
}

/// Apply `sql` to a fresh clone and return it (for the ratchets' mutation
/// cases: each proves its predicate notices one specific drift).
pub async fn mutated_clone(sql: &str) -> TestDb {
    let db = TestDb::fresh().await;
    sqlx::raw_sql(sql)
        .execute(&db.admin)
        .await
        .unwrap_or_else(|e| panic!("apply the mutation {sql:?}: {e}"));
    db
}
