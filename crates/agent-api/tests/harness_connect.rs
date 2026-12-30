//! The harness's own database connections (issue #311): a boot whose first connection stalls is retried, a dropped
//! connection fails at once, and a stall that never ends, or a server that is down, fails after three attempts. A
//! refused migration leaves no lock behind.
use crate::common;

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use agent_api::config::Config;
use sqlx::migrate::MigrateError;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tokio::net::{TcpListener, TcpStream};

/// `url` with its server replaced by `127.0.0.1:<port>`.
fn via(url: &str, port: u16) -> String {
    let (credentials, rest) = url.split_once('@').expect("credentials in the test URL");
    let (_, database) = rest.split_once('/').expect("a database in the test URL");
    format!("{credentials}@127.0.0.1:{port}/{database}")
}

/// @verify=CISTALL-1: the first connection is accepted and never answered; later ones reach the real server.
#[tokio::test]
async fn a_boot_whose_first_connection_stalls_succeeds_on_the_next_attempt() {
    // owns the database, so it is dropped with `e` through a connection that does not use the proxy
    let e = common::env_bare().await;
    let url = &e.state.cfg.migrate_database_url;
    let server: PgConnectOptions = url.parse().unwrap();
    let upstream = (server.get_host().to_owned(), server.get_port());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let proxy = tokio::spawn(async move {
        let (_stalled, _) = listener.accept().await.unwrap();
        loop {
            let (mut client, _) = listener.accept().await.unwrap();
            let upstream = upstream.clone();
            tokio::spawn(async move {
                let mut server = TcpStream::connect(upstream).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
            });
        }
    });

    let vars = common::base_env(&via(url, port));
    let cfg = Config::from_lookup(|k| vars.get(k).cloned()).expect("test config");
    let mut refusals: Vec<(u64, String)> = Vec::new();
    let st = common::state_waited_with(cfg, |secs, refusal| {
        refusals.push((secs, refusal));
        async {}
    })
    .await
    .expect("the boot after the stall");
    let (secs, refusal) = refusals.first().expect("the stalled attempt was refused");
    assert_eq!(*secs, 5);
    assert!(
        refusal.contains("connect MIGRATE_DATABASE_URL")
            && refusal.contains("pool timed out while waiting for an open connection"),
        "{refusal}"
    );
    let who: String = sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(&st.db)
        .await
        .unwrap();
    assert_eq!(who, "agent_app", "the retried boot serves the runtime role");
    proxy.abort();
}

/// @verify=CISTALL-2: a server that drops the connection is an error, not a stall.
#[tokio::test]
async fn a_dropped_connection_fails_at_once() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = accepted.clone();
    let server = tokio::spawn(async move {
        loop {
            let (client, _) = listener.accept().await.unwrap();
            count.fetch_add(1, Ordering::SeqCst);
            drop(client);
        }
    });

    let vars = common::base_env(&format!(
        "postgres://postgres:postgres@127.0.0.1:{port}/postgres"
    ));
    let cfg = Config::from_lookup(|k| vars.get(k).cloned()).expect("test config");
    let err = common::state_waited(cfg)
        .await
        .err()
        .expect("a dropped connection refuses the boot");
    let msg = format!("{err:#}");
    assert!(msg.contains("connect MIGRATE_DATABASE_URL"), "{msg}");
    assert!(!msg.contains("pool timed out"), "{msg}");
    assert_eq!(accepted.load(Ordering::SeqCst), 1, "no second attempt");
    server.abort();
}

/// @verify=CISTALL-3: three attempts, waits of 5 s and 10 s, then the last error. The waits are recorded, not slept;
/// the real wait is checked on its own with 1 s.
#[tokio::test]
async fn a_stall_that_never_ends_fails_after_three_attempts() {
    let mut attempts = 0u64;
    let mut waits: Vec<u64> = Vec::new();
    let got: Result<(), sqlx::Error> = common::retry_saturated(
        "stalled",
        || {
            attempts += 1;
            async { Err(sqlx::Error::PoolTimedOut) }
        },
        |secs, _| {
            waits.push(secs);
            async {}
        },
    )
    .await;
    assert!(matches!(got, Err(sqlx::Error::PoolTimedOut)), "{got:?}");
    assert_eq!(attempts, 3);
    assert_eq!(waits, [5, 10]);

    let start = Instant::now();
    common::wait_secs(1, String::new()).await;
    assert!(start.elapsed() >= Duration::from_secs(1));
}

/// @verify=CISTALL-6: sqlx reports a server that refuses connections as a pool timeout, so it is retried like a stall.
#[tokio::test]
async fn a_server_that_is_down_is_retried_like_a_stall() {
    let mut attempts = 0u64;
    let got = common::retry_saturated(
        "down",
        || {
            attempts += 1;
            // the discard port, as in `common::NO_UPSTREAM`: nothing listens, the connection is refused
            PgPoolOptions::new()
                .acquire_timeout(Duration::from_millis(200))
                .connect("postgres://postgres:postgres@127.0.0.1:9/postgres")
        },
        |_, _| async {},
    )
    .await;
    assert!(matches!(got, Err(sqlx::Error::PoolTimedOut)), "{got:?}");
    assert_eq!(attempts, 3);
}

/// @verify=CISTALL-5: after a refused migration, the next one runs at once on every connection of the pool.
#[tokio::test]
async fn a_refused_migration_never_blocks_the_next_one() {
    let url = common::fresh_database().await;
    let owner = common::owner_pool(&url).await;
    let mut first = sqlx::migrate!("./migrations");
    let one: Vec<_> = first.iter().take(1).cloned().collect();
    let mut changed = one.clone();
    changed[0].checksum = Cow::Owned(vec![0]);
    first.migrations = Cow::Owned(one);
    first
        .run(&owner)
        .await
        .expect("apply the first migration only");

    let mut refused = sqlx::migrate!("./migrations");
    refused.migrations = Cow::Owned(changed);
    let (err, owner) =
        common::refused_migration(&refused, owner, &url, "a changed checksum is refused").await;
    assert!(matches!(err, MigrateError::VersionMismatch(_)), "{err:#}");

    // both connections are open at once, so at least one of them is not the one a kept lock would belong to
    let mut a = owner.acquire().await.unwrap();
    let mut b = owner.acquire().await.unwrap();
    for conn in [&mut a, &mut b] {
        tokio::time::timeout(Duration::from_secs(60), first.run(&mut **conn))
            .await
            .expect("no session holds the migration lock")
            .expect("nothing is pending");
    }
}
