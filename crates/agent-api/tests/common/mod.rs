//! Integration test harness, after care-bus-agents@45ee128 `crates/carebus-api/tests/common/mod.rs`: ONE
//! Postgres 19 container per test binary (memory: rust-tests-one-container-per-binary), a fresh database per
//! test, migrated by `state::build` exactly as production does, served through the RLS runtime role `agent_app`.
//! No seed data exists in the migrations: tests create the tenants and users they need through the owner pool.
#![allow(dead_code)]
pub mod artifacts_fake;
pub mod classes;
pub mod conv;
pub mod design_contract;
pub mod fakes;
pub mod minter;
pub mod platform;
pub mod router_walk;
pub mod services;
pub mod state;
pub mod strata_fake;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use agent_api::config::Config;
use agent_api::state::AppState;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use testcontainers_modules::postgres::Postgres;
use testcontainers_modules::testcontainers::runners::AsyncRunner;
use testcontainers_modules::testcontainers::{ContainerAsync, ImageExt};
use tokio::sync::OnceCell;
use tower::ServiceExt;

pub struct TestEnv {
    pub state: AppState,
    pub app: Router,
    /// Superuser pool on the test database (RLS does not apply): fixtures and assertions only.
    pub owner: PgPool,
    // Drop last, after the router and pools. Reboots of the same database share this guard.
    _database: Option<std::sync::Arc<TestDatabase>>,
}

struct TestDatabase {
    admin: PgConnectOptions,
    name: String,
}

type DatabaseGuards = std::sync::Mutex<HashMap<String, std::sync::Weak<TestDatabase>>>;
static DATABASE_GUARDS: std::sync::LazyLock<DatabaseGuards> =
    std::sync::LazyLock::new(Default::default);

type CleanupRequest = (PgConnectOptions, String);

/// The cleanup worker's last recorded outcome for one database, keyed by name.
///
/// No entry means the request is still queued and has not been attempted yet.
#[derive(Clone, Debug)]
pub enum DatabaseCleanupResult {
    Dropped,
    Failed(String),
}

static CLEANUP_RESULTS: std::sync::LazyLock<
    std::sync::Mutex<HashMap<String, DatabaseCleanupResult>>,
> = std::sync::LazyLock::new(Default::default);

/// The cleanup worker's last recorded outcome for `name`, or `None` while it is still queued.
pub fn database_cleanup_result(name: &str) -> Option<DatabaseCleanupResult> {
    CLEANUP_RESULTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(name)
        .cloned()
}

/// How many databases the process-wide cleanup drains at once.
///
/// A single serial worker falls behind under a full-suite run: every test finishes with a database to
/// drop and each `DROP … WITH (FORCE)` waits on the (saturated) test server, so a burst of finishes
/// leaves a deep backlog and a test that only waits 60 s never sees its own database dropped. A few
/// concurrent drains keep the queue short without swamping the server.
const CLEANUP_CONCURRENCY: usize = 4;
/// A transient connect/drop failure (a saturated server, a lock held for a moment) is retried rather
/// than leaking the database forever.
const CLEANUP_ATTEMPTS: u32 = 3;
const CLEANUP_DROP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

struct DatabaseCleanup {
    sender: std::sync::Mutex<Option<std::sync::mpsc::Sender<CleanupRequest>>>,
    workers: std::sync::Mutex<Vec<std::thread::JoinHandle<()>>>,
}

async fn drop_database(admin: &PgConnectOptions, name: &str) -> Result<(), String> {
    use sqlx::Connection;
    let attempt = async {
        let mut conn = sqlx::PgConnection::connect_with(admin)
            .await
            .map_err(|e| e.to_string())?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS {name} WITH (FORCE)"
        )))
        .execute(&mut conn)
        .await
        .map_err(|e| e.to_string())?;
        Ok::<(), String>(())
    };
    tokio::time::timeout(CLEANUP_DROP_TIMEOUT, attempt)
        .await
        .map_err(|_| format!("DROP exceeded {}s", CLEANUP_DROP_TIMEOUT.as_secs()))?
}

static DATABASE_CLEANUP: std::sync::LazyLock<DatabaseCleanup> = std::sync::LazyLock::new(|| {
    let (sender, receiver) = std::sync::mpsc::channel::<CleanupRequest>();
    let receiver = std::sync::Arc::new(std::sync::Mutex::new(receiver));
    let mut workers = Vec::with_capacity(CLEANUP_CONCURRENCY);
    for _ in 0..CLEANUP_CONCURRENCY {
        let receiver = std::sync::Arc::clone(&receiver);
        workers.push(std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("cleanup runtime");
            loop {
                // Hold the queue lock only for the receive, then release it while the DROP runs so the
                // other workers pick up the next database concurrently.
                let next = receiver
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .recv();
                let Ok((admin, name)) = next else { break };
                let mut last_error = String::new();
                let mut dropped = false;
                for attempt in 1..=CLEANUP_ATTEMPTS {
                    match rt.block_on(drop_database(&admin, &name)) {
                        Ok(()) => {
                            dropped = true;
                            break;
                        }
                        Err(e) => {
                            last_error = e;
                            if attempt < CLEANUP_ATTEMPTS {
                                std::thread::sleep(std::time::Duration::from_millis(
                                    250 * u64::from(attempt),
                                ));
                            }
                        }
                    }
                }
                let result = if dropped {
                    DatabaseCleanupResult::Dropped
                } else {
                    // Safe to name the database: it is `agent_t_<pid>_…`, never a credential.
                    eprintln!("test database cleanup failed for {name}: {last_error}");
                    DatabaseCleanupResult::Failed(last_error)
                };
                CLEANUP_RESULTS
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(name, result);
            }
        }));
    }
    // SAFETY: this callback uses only this process's cleanup queue, and cannot unwind across the C boundary.
    unsafe { libc::atexit(finish_database_cleanup) };
    DatabaseCleanup {
        sender: std::sync::Mutex::new(Some(sender)),
        workers: std::sync::Mutex::new(workers),
    }
});

extern "C" fn finish_database_cleanup() {
    let queue = &*DATABASE_CLEANUP;
    queue
        .sender
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    let workers = std::mem::take(
        &mut *queue
            .workers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    for worker in workers {
        let _ = worker.join();
    }
}

impl Drop for TestDatabase {
    fn drop(&mut self) {
        // Never join here: the test runtime must keep polling to finish or cancel its pending connection
        // handshakes. Blocking it while DROP DATABASE waits for those backends deadlocks PostgreSQL's barrier.
        if let Some(sender) = DATABASE_CLEANUP
            .sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            let _ = sender.send((self.admin.clone(), self.name.clone()));
        }
    }
}

impl TestEnv {
    /// A reboot of an existing database shares its owner's guard; fresh_database() callers retain their database
    /// between reboots. Only env_with() owns a database's lifetime.
    pub fn new(state: AppState, app: Router, owner: PgPool) -> Self {
        let options = owner.connect_options();
        let name = options.get_database().expect("test database name");
        let database = DATABASE_GUARDS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
            .and_then(std::sync::Weak::upgrade);
        Self {
            state,
            app,
            owner,
            _database: database,
        }
    }

    fn owned(state: AppState, app: Router, owner: PgPool) -> Self {
        let options = owner.connect_options();
        let name = options
            .get_database()
            .expect("test database name")
            .to_owned();
        assert!(
            name.starts_with(&format!("agent_t_{}_", std::process::id()))
                && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        );
        let database = std::sync::Arc::new(TestDatabase {
            admin: options.as_ref().clone().database("postgres"),
            name: name.clone(),
        });
        let mut guards = DATABASE_GUARDS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guards.retain(|_, guard| guard.strong_count() > 0);
        guards.insert(name, std::sync::Arc::downgrade(&database));
        Self {
            state,
            app,
            owner,
            _database: Some(database),
        }
    }
}

static DB_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Swap the database name (path segment) in a postgres URL, keeping any query string.
fn with_db_name(url: &str, name: &str) -> String {
    let (head, query) = match url.split_once('?') {
        Some((h, q)) => (h, Some(q)),
        None => (url, None),
    };
    let scheme_end = head.find("://").map(|i| i + 3).unwrap_or(0);
    let base = match head[scheme_end..].find('/') {
        Some(i) => &head[..scheme_end + i],
        None => head,
    };
    match query {
        Some(q) => format!("{base}/{name}?{q}"),
        None => format!("{base}/{name}"),
    }
}

/// One server per test binary: `TEST_DATABASE_URL` when set, otherwise a single throwaway Postgres 19 from the
/// registry (`TEST_PG_REGISTRY`, default `library`). The container
/// lives in a static, so it is removed by an `atexit` hook when the test process exits.
struct Server {
    base: String,
    _container: Option<ContainerAsync<Postgres>>,
}

static SERVER: OnceCell<Server> = OnceCell::const_new();
static CONTAINER_ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Statics are never dropped and the harness runs no reaper, so remove the shared container when the process
/// exits. Scoped to this process's own container id, never a prefix match.
extern "C" fn remove_container() {
    if let Some(id) = CONTAINER_ID.get() {
        let _ = std::process::Command::new("docker")
            .args(["rm", "-f", "-v", id])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

async fn start_container() -> (String, ContainerAsync<Postgres>) {
    let reg = match std::env::var("TEST_PG_REGISTRY") {
        Ok(r) if !r.is_empty() => r,
        _ => "docker.io/library".to_string(),
    };
    let image = format!("{}/postgres", reg.trim_end_matches('/'));
    let mut last = String::new();
    for attempt in 1..=3 {
        match Postgres::default()
            .with_name(&image)
            .with_tag("19-alpine")
            // Parallel migrations use PostgreSQL dynamic shared memory; Docker's default 64 MiB is too small
            // for the full B4 suite. This is a limit, allocated only as the server needs it.
            .with_shm_size(1024 * 1024 * 1024)
            .with_cmd(["postgres", "-c", "max_connections=600", "-c", "fsync=off"])
            .start()
            .await
        {
            Ok(pg) => {
                // Docker can report the container started before the host port mapping is published: poll.
                let mut port = None;
                for _ in 0..40 {
                    match pg.get_host_port_ipv4(5432).await {
                        Ok(p) => {
                            port = Some(p);
                            break;
                        }
                        Err(e) => last = format!("{e:?}"),
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
                if let Some(port) = port {
                    return (
                        format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres"),
                        pg,
                    );
                }
                eprintln!("postgres container port never published (attempt {attempt}/3): {last}");
            }
            Err(e) => {
                last = format!("{e:?}");
                eprintln!("postgres container start failed (attempt {attempt}/3): {last}");
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        }
    }
    panic!("could not start postgres 19 (is Docker running?): {last}");
}

async fn server() -> &'static Server {
    SERVER
        .get_or_init(|| async {
            if let Ok(base) = std::env::var("TEST_DATABASE_URL")
                && !base.is_empty()
            {
                ensure_app_role(&base).await;
                sweep_orphaned_databases(&base).await;
                return Server {
                    base,
                    _container: None,
                };
            }
            let (base, c) = start_container().await;
            if CONTAINER_ID.set(c.id().to_string()).is_ok() {
                // SAFETY: registering a plain `extern "C" fn()` with atexit.
                unsafe { libc::atexit(remove_container) };
            }
            ensure_app_role(&base).await;
            Server {
                base,
                _container: Some(c),
            }
        })
        .await
}

/// On a persistent server (`TEST_DATABASE_URL`), drop the `agent_t_<pid>_…` databases whose test process is gone. A
/// database held by a static environment is never dropped, and a panicking or killed binary never drains its
/// cleanup queue, so without this every workspace run leaks databases until the server's disk is full. A database
/// whose pid is alive (this process, or another run's) is left alone; a recycled pid only skips one.
async fn sweep_orphaned_databases(base: &str) {
    let Ok(admin) = PgPool::connect(base).await else {
        return;
    };
    let names: Vec<String> =
        sqlx::query_scalar("SELECT datname FROM pg_database WHERE datname LIKE 'agent\\_t\\_%'")
            .fetch_all(&admin)
            .await
            .unwrap_or_default();
    for name in names {
        let Some(pid) = name
            .strip_prefix("agent_t_")
            .and_then(|rest| rest.split('_').next())
            .and_then(|pid| pid.parse::<libc::pid_t>().ok())
        else {
            continue;
        };
        // SAFETY: signal 0 only checks that the process exists; nothing is delivered.
        let gone = unsafe { libc::kill(pid, 0) } == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        if gone {
            // another binary may be sweeping the same name: a failure here is not this test's
            let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
                "DROP DATABASE IF EXISTS {name} WITH (FORCE)"
            )))
            .execute(&admin)
            .await;
        }
    }
    admin.close().await;
}

/// The runtime role's test-only password. Production creates `agent_app` LOGIN through the gitops provisioning
/// script with its own secret; migration 0001 creates it NOLOGIN when it is missing.
pub const APP_ROLE_PASSWORD: &str = "agent_app";

/// Once per server, before any database is migrated: `agent_app` exists, may log in, and has the test password.
///
/// ⚠️ Every role statement below takes the advisory lock `hashtext('agent_test_roles')` first.
/// Two callers that reach `ALTER ROLE agent_app` at the same moment make Postgres answer
/// `XX000 tuple concurrently updated` from `pg_authid` — measured 2026-11-19 in the coding
/// sandbox, where 3 of 3811 tests failed exactly that way while every test that reached the same
/// fixtures in a quiet moment passed. The fixtures run once per test, on parallel threads and
/// across test binaries, so the guard must be cross-process: an in-process `OnceCell` does not
/// cover it. The lock is transaction-scoped, so a `DO` block releases it when the statement ends.
async fn ensure_app_role(base: &str) {
    let admin = connect_waited(base, "connect to the test postgres server").await;
    sqlx::query(
        "DO $$ BEGIN
             PERFORM pg_advisory_xact_lock(hashtext('agent_test_roles'));
             IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'agent_app') THEN
                 CREATE ROLE agent_app LOGIN PASSWORD 'agent_app' NOSUPERUSER NOBYPASSRLS;
             ELSE
                 ALTER ROLE agent_app LOGIN PASSWORD 'agent_app' NOSUPERUSER NOBYPASSRLS;
             END IF;
         EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL;
         END $$",
    )
    .execute(&admin)
    .await
    .expect("create the agent_app test role");
    // The platform role (migration 0031 verifies, never creates it; production's DBA step creates it).
    sqlx::query(
        "DO $$ BEGIN
             PERFORM pg_advisory_xact_lock(hashtext('agent_test_roles'));
             IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'agent_platform') THEN
                 CREATE ROLE agent_platform NOLOGIN NOSUPERUSER NOBYPASSRLS;
             END IF;
         EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL;
         END $$",
    )
    .execute(&admin)
    .await
    .expect("create the agent_platform test role");
    grant_platform_membership(&admin).await;
    // The runtime processes' role (B4 0065 creates it NOLOGIN when missing; production's DBA step creates it LOGIN
    // with its own secret). A member of nothing.
    sqlx::query(
        "DO $$ BEGIN
             PERFORM pg_advisory_xact_lock(hashtext('agent_test_roles'));
             IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'agent_runtime') THEN
                 CREATE ROLE agent_runtime LOGIN PASSWORD 'agent_runtime' NOSUPERUSER NOBYPASSRLS;
             ELSE
                 ALTER ROLE agent_runtime LOGIN PASSWORD 'agent_runtime' NOSUPERUSER NOBYPASSRLS;
             END IF;
         EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL;
         END $$",
    )
    .execute(&admin)
    .await
    .expect("create the agent_runtime test role");
    admin.close().await;
}

/// The runtime role's test-only password (see [`ensure_app_role`]).
pub const RUNTIME_ROLE_PASSWORD: &str = "agent_runtime";

/// A pool on `owner`'s database as `agent_runtime` (LOGIN, NOSUPERUSER, NOBYPASSRLS): the runtime processes' role.
pub async fn runtime_pool(owner: &PgPool) -> PgPool {
    let opts = owner
        .connect_options()
        .as_ref()
        .clone()
        .username("agent_runtime")
        .password(RUNTIME_ROLE_PASSWORD);
    pool_waited(PgPoolOptions::new(), opts, "connect as agent_runtime")
        .await
        .expect("connect as agent_runtime")
}

/// `GRANT agent_platform TO agent_app WITH INHERIT FALSE, SET TRUE` (re-granting resets the options).
///
/// Takes the same advisory lock as [`ensure_app_role`]: a `GRANT` is a write to the same catalog
/// (`pg_authid` membership rows), so it races the role statements the same way.
pub async fn grant_platform_membership(admin: &PgPool) {
    let mut tx = admin.begin().await.expect("begin the platform grant");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('agent_test_roles'))")
        .execute(&mut *tx)
        .await
        .expect("lock the test role setup");
    sqlx::query("GRANT agent_platform TO agent_app WITH INHERIT FALSE, SET TRUE")
        .execute(&mut *tx)
        .await
        .expect("grant agent_platform to agent_app");
    tx.commit().await.expect("commit the platform grant");
}

/// Run one role-mutating statement under the same advisory lock as [`ensure_app_role`].
///
/// The `platform_role` fixtures `GRANT`, `REVOKE` and `RENAME` the very roles every other test
/// sets up, so a bare statement can collide with [`ensure_app_role`] on another thread and answer
/// `XX000 tuple concurrently updated`. Same key, same critical section.
pub async fn role_statement(admin: &PgPool, sql: &'static str) {
    let mut tx = admin.begin().await.expect("begin the role statement");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('agent_test_roles'))")
        .execute(&mut *tx)
        .await
        .expect("lock the test role setup");
    sqlx::query(sql)
        .execute(&mut *tx)
        .await
        .expect("role statement");
    tx.commit().await.expect("commit the role statement");
}

/// A superuser pool on the shared test server (role-level fixtures only; roles are server-wide).
pub async fn server_admin() -> PgPool {
    connect_waited(&server().await.base, "connect to the test postgres server").await
}

/// A fresh, empty, unmigrated database on the shared server; returns its owner URL.
pub async fn fresh_database() -> String {
    database().await
}

/// Boot the API on an existing database `url` (migrated to head by `state::build`, as in production): for
/// upgrade tests that seed an older schema first.
pub async fn env_for(url: String) -> TestEnv {
    let e = boot_on(&url, |_| {}).await;
    platform::install(&e).await;
    e
}

/// The SQLSTATE of a database error.
pub fn sqlstate(e: &sqlx::Error) -> Option<String> {
    e.as_database_error()
        .and_then(|d| d.code())
        .map(|c| c.into_owned())
}

/// [`env_with`] that returns the boot error instead of panicking.
pub async fn try_env() -> anyhow::Result<TestEnv> {
    let url = database().await;
    let vars = base_env(&url);
    let cfg = Config::from_lookup(|k| vars.get(k).cloned())?;
    let state = state_waited(cfg).await?;
    let owner = pool_waited(PgPoolOptions::new(), url.parse()?, "owner pool").await?;
    let app = agent_api::router(state.clone());
    let e = TestEnv::new(state, app, owner);
    platform::install(&e).await;
    Ok(e)
}

/// The same URL with another user and password.
fn with_user(url: &str, user: &str, password: &str) -> String {
    let scheme_end = url.find("://").map(|i| i + 3).unwrap_or(0);
    let rest = &url[scheme_end..];
    let host_start = match (rest.find('@'), rest.find('/')) {
        (Some(at), Some(slash)) if at < slash => at + 1,
        (Some(at), None) => at + 1,
        _ => 0,
    };
    format!(
        "{}{user}:{password}@{}",
        &url[..scheme_end],
        &rest[host_start..]
    )
}

/// Is this the shared test server briefly refusing a connection because every slot is in use, rather than a real
/// failure? The CI Postgres runs `max_connections=600` for the whole parallel suite; when the slots are out the
/// server answers "too many clients already" (or the pool gives up waiting for one to free), and the test that
/// happened to ask at that moment is unrelated to the refusal. Measured on the estate runner 2026-11-30: 1-2 of
/// 2552 tests per run panicked in harness setup on exactly this before the test body ran.
/// `msg` must be the error's `{:#}` form (the whole context chain): `Display` alone prints only the outermost
/// context ("state: connect DATABASE_URL …"), which is exactly how the first version of this probe missed the
/// saturation it was written for.
fn saturated(msg: &str) -> bool {
    msg.contains("pool timed out while waiting for an open connection")
        || msg.contains("too many clients already")
        || msg.contains("remaining connection slots are reserved")
}

/// Run `attempt` until it succeeds, at most 3 times; after a [`saturated`] refusal, `wait` gets the seconds to wait (5,
/// then 10) and the refusal. Any other error, and the third refusal, is returned unchanged.
///
/// ⚠️ A server that is DOWN is retried too. sqlx's pool itself retries a refused connection, "too many clients" and
/// "starting up" until its acquire timeout, and then reports the same `PoolTimedOut` as for a connection that hangs
/// (sqlx-core 0.9.1, `PoolInner::connect`). So a dead server fails a boot after about 45 s (3 x 10 s + 15 s) and an
/// owner pool after about 105 s (3 x 30 s + 15 s). Only an error sqlx returns itself, such as a dropped connection, a
/// wrong password or a missing database, fails on the first attempt.
pub async fn retry_saturated<T, E, A, Fut, S, Sleep>(
    what: &str,
    mut attempt: A,
    mut wait: S,
) -> Result<T, E>
where
    E: std::fmt::Display,
    A: FnMut() -> Fut,
    Fut: Future<Output = Result<T, E>>,
    S: FnMut(u64, String) -> Sleep,
    Sleep: Future<Output = ()>,
{
    let mut n = 1u64;
    loop {
        let e = match attempt().await {
            Ok(v) => return Ok(v),
            Err(e) => e,
        };
        let msg = format!("{e:#}");
        if n == 3 || !saturated(&msg) {
            return Err(e);
        }
        eprintln!(
            "{what} attempt {n}/3: the test server is saturated, stalled or down ({msg}); waiting"
        );
        wait(5 * n, msg).await;
        n += 1;
    }
}

/// The wait between two attempts of [`retry_saturated`].
pub async fn wait_secs(secs: u64, _refusal: String) {
    tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
}

/// A pool with the settings `pool` on the test server, through [`retry_saturated`].
async fn pool_waited(
    pool: PgPoolOptions,
    options: PgConnectOptions,
    what: &str,
) -> Result<PgPool, sqlx::Error> {
    retry_saturated(
        what,
        || pool.clone().connect_with(options.clone()),
        wait_secs,
    )
    .await
}

async fn connect_waited(url: &str, what: &str) -> PgPool {
    let options = url.parse().expect("test database URL");
    pool_waited(PgPoolOptions::new(), options, what)
        .await
        .unwrap_or_else(|e| panic!("{what}: {e:#}"))
}

/// [`owner_pool`] with the test's own pool settings.
pub async fn owner_pool_with(pool: PgPoolOptions, url: &str) -> PgPool {
    let options = url.parse().expect("test database URL");
    pool_waited(pool, options, "owner pool")
        .await
        .unwrap_or_else(|e| panic!("owner pool: {e:#}"))
}

/// The superuser pool on the test database `url`. Tests use this, never a bare `PgPool::connect`: a short stall of
/// the shared server must not fail the test that happened to connect during it (issue #311).
pub async fn owner_pool(url: &str) -> PgPool {
    connect_waited(url, "owner pool").await
}

/// Run `migrations`, which must fail, and return the error with a NEW pool on `url`. sqlx returns early from a failed
/// run without releasing its session advisory lock, and that connection goes back to the pool: a later run on any
/// other connection of the pool waits until the idle reaper closes it (20 minutes, issue #311). Closing the pool
/// ends the session, as the exiting process does in production.
pub async fn refused_migration(
    migrations: &sqlx::migrate::Migrator,
    owner: PgPool,
    url: &str,
    why: &str,
) -> (sqlx::migrate::MigrateError, PgPool) {
    let err = migrations.run(&owner).await.expect_err(why);
    owner.close().await;
    (err, owner_pool(url).await)
}

/// Build the test state through [`retry_saturated`]; any other boot error is returned unchanged so a caller that
/// reports errors keeps doing so. Tests use this, never a bare `build_for_tests` (issue #311).
pub async fn state_waited(cfg: Config) -> anyhow::Result<AppState> {
    state_waited_with(cfg, wait_secs).await
}

/// [`state_waited`] with the caller's `wait`, which sees every refusal that is retried.
pub async fn state_waited_with<S, Sleep>(cfg: Config, wait: S) -> anyhow::Result<AppState>
where
    S: FnMut(u64, String) -> Sleep,
    Sleep: Future<Output = ()>,
{
    retry_saturated(
        "state",
        || agent_api::state::build_for_tests(cfg.clone(), TEST_SECRET),
        wait,
    )
    .await
}

/// Boot the API on the existing database `url`, the environment adjusted by `tweak`; no platform offering.
pub async fn boot_on(url: &str, tweak: impl FnOnce(&mut HashMap<String, String>)) -> TestEnv {
    let mut vars = base_env(url);
    tweak(&mut vars);
    let cfg = Config::from_lookup(|k| vars.get(k).cloned()).expect("test config");
    let state = state_waited(cfg).await.expect("state");
    let owner = owner_pool(url).await;
    let app = agent_api::router(state.clone());
    TestEnv::new(state, app, owner)
}

/// A fresh, empty database on the shared server; returns its URL.
async fn database() -> String {
    let srv = server().await;
    let n = DB_COUNTER.fetch_add(1, Ordering::SeqCst);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let name = format!("agent_t_{}_{nanos}_{n}", std::process::id());
    let admin = connect_waited(&srv.base, "connect to the test postgres server").await;
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&admin)
        .await
        .expect("create test database");
    admin.close().await;
    with_db_name(&srv.base, &name)
}

pub const TEST_SECRET: &[u8] = b"agent-api-test-secret";
pub const TEST_ISSUER: &str = "https://issuer.test/realms/portal";
pub const TEST_AUDIENCE: &str = "agent";

/// Where the identity clients point when a test does not start the fake upstream: the discard port, so a call
/// that should not happen fails fast (connection refused) instead of hanging.
pub const NO_UPSTREAM: &str = "http://127.0.0.1:9";

/// The licence token key of every test (bytes 0..32, built at runtime: no key literal is committed).
pub fn test_token_key() -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode((0u8..32).collect::<Vec<u8>>())
}

/// The identity variables (always required, B1 T4) pointed at `upstream` (fakes::upstream's URL, or
/// [`NO_UPSTREAM`]).
pub fn identity_vars(upstream: &str) -> Vec<(&'static str, String)> {
    vec![
        ("AGENT_PUBLIC_URL", "https://agent.test".to_string()),
        ("LICENSE_TOKEN_ENC_KEY", test_token_key()),
        ("KEYCLOAK_ADMIN_TOKEN_URL", format!("{upstream}/token")),
        ("KEYCLOAK_ADMIN_CLIENT_ID", "agent-admin".to_string()),
        ("KEYCLOAK_ADMIN_CLIENT_SECRET", "kc-secret".to_string()),
        (
            "KEYCLOAK_ADMIN_API_URL",
            format!("{upstream}/admin/realms/portal"),
        ),
        ("AGENT_KC_CLIENT_UUID", "cid-agent".to_string()),
        ("LICENSES_ADMIN_TOKEN_URL", format!("{upstream}/token")),
        (
            "LICENSES_ADMIN_CLIENT_ID",
            "agent-licenses-admin".to_string(),
        ),
        ("LICENSES_ADMIN_CLIENT_SECRET", "lic-secret".to_string()),
        ("LICENSES_ADMIN_URL", upstream.to_string()),
    ]
}

/// The environment the API is configured from (parsed by `Config::from_lookup`, as in production).
pub fn base_env(database_url: &str) -> HashMap<String, String> {
    let mut m = HashMap::from([
        (
            "DATABASE_URL".to_string(),
            with_user(database_url, "agent_app", APP_ROLE_PASSWORD),
        ),
        ("MIGRATE_DATABASE_URL".to_string(), database_url.to_string()),
        ("KEYCLOAK_ISSUER".to_string(), TEST_ISSUER.to_string()),
        ("KEYCLOAK_AUDIENCE".to_string(), TEST_AUDIENCE.to_string()),
    ]);
    for (k, v) in identity_vars(NO_UPSTREAM) {
        m.insert(k.to_string(), v);
    }
    // the process-wide fake bundle minter: a tenant without a registered token gets 404 no_app_licence (fail closed)
    minter::env(minter::shared(), &mut m);
    m
}

/// A fresh database; signup dark.
pub async fn env() -> TestEnv {
    env_with(|_| {}).await
}

/// A fresh database, the environment adjusted by `tweak` before the config is parsed.
pub async fn env_with(tweak: impl FnOnce(&mut HashMap<String, String>)) -> TestEnv {
    let e = env_bare_with(tweak).await;
    platform::install(&e).await;
    e
}

/// [`env`] without the platform offering: an empty platform (no layers, tags or vocabulary).
pub async fn env_bare() -> TestEnv {
    env_bare_with(|_| {}).await
}

/// [`env_with`] without the platform offering.
pub async fn env_bare_with(tweak: impl FnOnce(&mut HashMap<String, String>)) -> TestEnv {
    let url = database().await;
    let mut vars = base_env(&url);
    tweak(&mut vars);
    let cfg = Config::from_lookup(|k| vars.get(k).cloned()).expect("test config");
    let state = state_waited(cfg).await.expect("state");
    let owner = owner_pool(&url).await;
    let app = agent_api::router(state.clone());
    TestEnv::owned(state, app, owner)
}

/// How many 25 ms polls a test gives work that runs off the request (a spawned worker notify, a mirror, a release
/// hook): 30 s. The shared CI runner's speed varies (the suite took 2172 s and 3210 s on 2026-12-29), so a 5 s bound
/// failed on work that was only slow (issue #309). A wait ends as soon as its condition holds.
pub const DETACHED_POLLS: usize = 1200;

/// `agent_app` backends of this database that hold a transaction open while the caller's request is suspended (it
/// awaits the test's resolver probe). A held transaction is idle and stays so until the probe returns; the pool's own
/// `after_release` check and a detached hook are neither, so sample until none is left, for at most 5 s (issue #309).
pub async fn held_app_transactions(owner: &PgPool) -> i64 {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let open: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
              WHERE datname = current_database() AND usename = 'agent_app' \
                AND state IN ('idle in transaction', 'idle in transaction (aborted)')",
        )
        .fetch_one(owner)
        .await
        .unwrap();
        if open == 0 || std::time::Instant::now() >= deadline {
            return open;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

/// Inserts a tenant through the owner pool (RLS does not apply to it).
pub async fn insert_tenant(db: &PgPool, id: uuid::Uuid, name: &str) {
    sqlx::query(
        "INSERT INTO tenants (id, name, residency, updated_by) VALUES ($1, $2, 'eu', 'test') \
         ON CONFLICT (id) DO UPDATE SET name = EXCLUDED.name",
    )
    .bind(id)
    .bind(name)
    .execute(db)
    .await
    .unwrap();
}

/// Upserts a fresh `active` licence verdict for `tenant` through the owner pool (B7 gate 2, crate::licensing::gate):
/// the owner ruled fail closed, so a tenant that is not platform-owned gets no agent turn without a verdict row that
/// is `active` and at most `verdict::MAX_AGE_SECONDS` old. Fixtures whose tenants run turns call this; a test that
/// wants the gate to refuse deletes or overwrites the row.
/// `tenant` holds all three of its app licences (inference-router, strata-rag, strata-ingest; 0216), so the
/// app-licence backfill skips it.
pub async fn app_licences_held(db: &PgPool, tenant: uuid::Uuid) {
    sqlx::query(
        "INSERT INTO tenant_app_licence (tenant_id, app_key, licence_id, token_id, provisioned_at) \
         SELECT $1, k, 'lic-' || k, 'tok-' || k, now() \
           FROM unnest(ARRAY['inference-router', 'strata-rag', 'strata-ingest']) AS k \
         ON CONFLICT (tenant_id, app_key) DO UPDATE SET provisioned_at = now()",
    )
    .bind(tenant)
    .execute(db)
    .await
    .unwrap();
}

pub async fn licence_active(db: &PgPool, tenant: uuid::Uuid) {
    sqlx::query(
        "INSERT INTO tenant_licence_verdict (tenant_id, status, reason, licence_id, checked_at) \
         VALUES ($1, 'active', NULL, $2, now()) \
         ON CONFLICT (tenant_id) DO UPDATE \
         SET status = 'active', reason = NULL, licence_id = EXCLUDED.licence_id, checked_at = now()",
    )
    .bind(tenant)
    .bind(format!("lic-test-{tenant}"))
    .execute(db)
    .await
    .unwrap();
}

/// The §R.1 role keys in order (D88): what a first member and a super_admin in a tenant hold.
pub const ALL_ROLES: [&str; 8] = [
    "tenant_admin",
    "job_designer",
    "release_manager",
    "knowledge_manager",
    "integrations_manager",
    "support_manager",
    "support_agent",
    "operator",
];

/// The role keys `role` names: `tenant_admin` = every role (a pre-D88 admin), `tenant_user` or `""` = none (an
/// observer), else a comma-separated list of keys.
pub fn role_keys(role: &str) -> Vec<String> {
    match role {
        "tenant_admin" => ALL_ROLES.iter().map(|r| r.to_string()).collect(),
        "tenant_user" | "" => Vec::new(),
        list => list.split(',').map(|r| r.trim().to_string()).collect(),
    }
}

/// Inserts a member through the owner pool; `role` as [`role_keys`].
pub async fn insert_user(db: &PgPool, sub: &str, tenant: uuid::Uuid, role: &str) {
    sqlx::query(
        "INSERT INTO users (sub, tenant_id, roles, display_name, updated_by) VALUES ($1, $2, $3, $1, 'test')",
    )
    .bind(sub)
    .bind(tenant)
    .bind(role_keys(role))
    .execute(db)
    .await
    .unwrap();
}

pub async fn send(app: &Router, req: Request<Body>) -> (StatusCode, Value) {
    let resp = app
        .clone()
        .oneshot(req)
        .await
        .expect("router is infallible");
    let status = resp.status();
    let bytes = resp.into_body().collect().await.expect("body").to_bytes();
    let v = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()))
    };
    (status, v)
}

pub fn get(uri: &str, token: Option<&str>) -> Request<Body> {
    let mut b = Request::get(uri);
    if let Some(t) = token {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    b.body(Body::empty()).unwrap()
}

pub fn json(method: &str, uri: &str, token: Option<&str>, body: Value) -> Request<Body> {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(t) = token {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    b.body(Body::from(body.to_string())).unwrap()
}

pub fn sign(claims: &Value) -> String {
    use jsonwebtoken::{EncodingKey, Header, encode};
    encode(
        &Header::default(),
        claims,
        &EncodingKey::from_secret(TEST_SECRET).expect("TEST_SECRET is a non-empty literal"),
    )
    .unwrap()
}

pub fn in_five_minutes() -> i64 {
    (chrono::Utc::now() + chrono::Duration::minutes(5)).timestamp()
}

/// A person token from the web client: `aud` = `agent`, `client_roles` on that client.
pub fn person(sub: &str, client_roles: &[&str]) -> String {
    sign(&json!({
        "sub": sub, "preferred_username": sub, "exp": in_five_minutes(),
        "iss": TEST_ISSUER, "aud": TEST_AUDIENCE, "azp": TEST_AUDIENCE,
        "resource_access": {TEST_AUDIENCE: {"roles": client_roles}}
    }))
}

/// The owner / any super_admin.
pub fn super_admin() -> String {
    person("u-super", &["super_admin"])
}

/// A client-credentials service-account token: `azp`, `aud`, realm roles.
pub fn service(azp: &str, aud: &[&str], realm_roles: &[&str]) -> String {
    sign(&json!({
        "sub": format!("service-account-{azp}"), "preferred_username": format!("service-account-{azp}"),
        "exp": in_five_minutes(), "iss": TEST_ISSUER, "aud": aud, "azp": azp,
        "realm_access": {"roles": realm_roles}
    }))
}
