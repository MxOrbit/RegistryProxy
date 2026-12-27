use std::{
    cell::Cell,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use ring::digest;
use sqlx::{
    ConnectOptions, Connection, Error, Executor, PgConnection, PgPool, Postgres, Transaction,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use tokio::{
    sync::Semaphore,
    time::{Instant, timeout},
};
use tracing::{Dispatch, dispatcher, instrument::WithSubscriber};

use super::{SQL_BUDGET, circuit::Circuit};
use crate::cache::hex;

pub(crate) const MAX_CONNECTIONS: u32 = 8;
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(2);
const MIGRATION_LOCK: i64 = i64::from_be_bytes(*b"rpmigrat");
const MIGRATIONS: &[&str] = &[include_str!("schema.sql")];

#[derive(Clone)]
pub(crate) struct Db {
    pool: PgPool,
    pub(super) reads: Arc<Circuit>,
    pub(super) writes: Arc<Circuit>,
    ready: Arc<AtomicBool>,
    probe: Arc<Semaphore>,
}

struct Migration {
    version: i32,
    sql: &'static str,
    checksum: String,
}

struct Schema {
    migrations: Vec<Migration>,
    reported: AtomicBool,
    events: Dispatch,
}

fn migrations(scripts: &[&'static str]) -> Vec<Migration> {
    scripts
        .iter()
        .enumerate()
        .map(|(index, &sql)| Migration {
            version: (index + 1) as i32,
            sql,
            checksum: hex(digest::digest(&digest::SHA256, sql.as_bytes()).as_ref()),
        })
        .collect()
}

fn pending_migrations<'a>(
    migrations: &'a [Migration],
    history: &[(i32, String)],
) -> Option<&'a [Migration]> {
    for (index, (version, checksum)) in history.iter().enumerate() {
        let migration = migrations.get(index)?;
        if migration.version != *version || migration.checksum != *checksum {
            return None;
        }
    }
    Some(&migrations[history.len()..])
}

// A single budget spans acquisition, queries and commit. Track the active phase
// inside this future so a timeout never has to log SQL, connection details or parameters.
tokio::task_local! {
    static TIMEOUT_REASON: Cell<&'static str>;
}

pub(super) async fn commit(tx: Transaction<'_, Postgres>) -> Result<(), Error> {
    let _ = TIMEOUT_REASON.try_with(|phase| phase.set("db_commit_timeout"));
    tx.commit().await
}

pub(super) fn reason(error: &Error) -> &'static str {
    match error {
        Error::Database(error) => match error.code().as_deref() {
            Some("55P03") => "db_lock_timeout",
            Some("57014") => "db_query_cancelled",
            Some("40001") => "db_serialization",
            Some("40P01") => "db_deadlock",
            _ => "db_server_error",
        },
        Error::PoolTimedOut => "db_acquire_timeout",
        Error::PoolClosed => "db_pool_closed",
        Error::RowNotFound => "db_lease_lost",
        Error::Io(error) if error.kind() == std::io::ErrorKind::WouldBlock => "db_probe_busy",
        Error::Io(_) | Error::Tls(_) => "db_connection",
        Error::Protocol(_) => "db_protocol",
        _ => "db_error",
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum Failure {
    Open,
    Failed,
}

pub(super) async fn run<T>(
    circuit: &Arc<Circuit>,
    operation: &'static str,
    work: impl Future<Output = Result<T, Error>>,
) -> Result<T, Failure> {
    let attempt = circuit.admit().ok_or(Failure::Open)?;
    let started = Instant::now();
    let result = timed(work).await;
    // Concurrent requests rejected by the startup gate never reached PostgreSQL.
    if matches!(result, Err("db_probe_busy")) {
        return Err(Failure::Failed);
    }
    attempt.finish(result.is_ok());
    result.map_err(|reason| {
        tracing::warn!(
            operation,
            reason,
            elapsed_ms = started.elapsed().as_millis(),
            "cache database operation failed"
        );
        Failure::Failed
    })
}

pub(super) async fn timed<T>(
    work: impl Future<Output = Result<T, Error>>,
) -> Result<T, &'static str> {
    TIMEOUT_REASON
        .scope(Cell::new("db_acquire_timeout"), async {
            match timeout(SQL_BUDGET, work).await {
                Ok(result) => result.map_err(|error| reason(&error)),
                Err(_) => Err(TIMEOUT_REASON.with(Cell::get)),
            }
        })
        .await
}

impl Db {
    pub(crate) fn new(url: &str) -> Result<Self, String> {
        if !url.starts_with("postgres://") && !url.starts_with("postgresql://") {
            return Err("invalid PostgreSQL URL".to_owned());
        }
        let options =
            dispatcher::with_default(&Dispatch::none(), || url.parse::<PgConnectOptions>())
                .map_err(|_| "invalid PostgreSQL URL".to_owned())?
                .extra_float_digits(None)
                .statement_cache_capacity(0)
                .disable_statement_logging();
        let schema = Arc::new(Schema {
            migrations: migrations(MIGRATIONS),
            reported: AtomicBool::new(false),
            events: dispatcher::get_default(Clone::clone),
        });
        let pool = PgPoolOptions::new()
            .max_connections(MAX_CONNECTIONS)
            .min_connections(0)
            .acquire_timeout(ACQUIRE_TIMEOUT)
            .after_connect(move |connection, _| {
                let schema = schema.clone();
                Box::pin(async move {
                    initialize(connection, &schema)
                        .await
                        .map_err(|_| Error::Protocol("cache schema verification failed".into()))
                })
            })
            .connect_lazy_with(options);
        Ok(Self {
            pool,
            reads: Circuit::new("postgres_read"),
            writes: Circuit::new("postgres_write"),
            ready: Arc::new(AtomicBool::new(false)),
            probe: Arc::new(Semaphore::new(1)),
        })
    }

    pub(crate) async fn begin(&self) -> Result<Transaction<'static, Postgres>, Error> {
        self.begin_with_timeout(ACQUIRE_TIMEOUT).await
    }

    pub(crate) async fn begin_with_timeout(
        &self,
        acquire: Duration,
    ) -> Result<Transaction<'static, Postgres>, Error> {
        let _ = TIMEOUT_REASON.try_with(|phase| phase.set("db_acquire_timeout"));
        if acquire.is_zero() {
            return Err(Error::PoolTimedOut);
        }
        let probe = if self.ready.load(Ordering::Acquire) {
            None
        } else {
            Some(
                self.probe
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| Error::Io(std::io::ErrorKind::WouldBlock.into()))?,
            )
        };
        let result = timeout(acquire.min(ACQUIRE_TIMEOUT), async {
            let mut transaction = self.pool.begin().await?;
            configure(&mut transaction).await?;
            Ok(transaction)
        })
        .with_subscriber(Dispatch::none())
        .await
        .unwrap_or(Err(Error::PoolTimedOut));
        if probe.is_some() && result.is_ok() {
            self.ready.store(true, Ordering::Release);
            tracing::info!(mode = "ha", "cache database available");
        } else if result.is_err()
            && self.pool.size() == 0
            && self.ready.swap(false, Ordering::AcqRel)
        {
            tracing::warn!(mode = "ha", "cache database unavailable");
        }
        let _ = TIMEOUT_REASON.try_with(|phase| phase.set("db_query_timeout"));
        result.map_err(|error| match error {
            Error::PoolTimedOut | Error::PoolClosed | Error::Io(_) | Error::Tls(_) => error,
            _ => Error::Protocol("cache database unavailable".into()),
        })
    }
}

async fn configure(transaction: &mut Transaction<'_, Postgres>) -> Result<(), Error> {
    transaction
        .execute(sqlx::raw_sql(
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED;
             SET LOCAL statement_timeout = '2s';
             SET LOCAL lock_timeout = '1s'",
        ))
        .await?;
    Ok(())
}

async fn initialize(connection: &mut PgConnection, schema: &Schema) -> Result<(), Error> {
    let mut transaction = connection.begin().await?;
    configure(&mut transaction).await?;
    if !pending(&mut transaction, schema).await?.is_empty() {
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(MIGRATION_LOCK)
            .persistent(false)
            .execute(&mut *transaction)
            .await?;
        let remaining = pending(&mut transaction, schema).await?;
        for migration in remaining {
            transaction.execute(sqlx::raw_sql(migration.sql)).await?;
            sqlx::query("INSERT INTO registryproxy.migrations (version, checksum) VALUES ($1, $2)")
                .bind(migration.version)
                .bind(&migration.checksum)
                .persistent(false)
                .execute(&mut *transaction)
                .await?;
        }
        if !remaining.is_empty() && !pending(&mut transaction, schema).await?.is_empty() {
            return Err(Error::Protocol("missing cache migration".into()));
        }
    }
    transaction.commit().await?;
    schema.reported.store(false, Ordering::Release);
    Ok(())
}

async fn pending<'a>(
    transaction: &mut Transaction<'_, Postgres>,
    schema: &'a Schema,
) -> Result<&'a [Migration], Error> {
    let exists: bool =
        sqlx::query_scalar("SELECT pg_catalog.to_regclass('registryproxy.migrations') IS NOT NULL")
            .persistent(false)
            .fetch_one(&mut **transaction)
            .await?;
    if !exists {
        return Ok(&schema.migrations);
    }
    let history = sqlx::query_as::<_, (i32, String)>(
        "SELECT version, checksum FROM registryproxy.migrations ORDER BY version LIMIT $1",
    )
    .bind(schema.migrations.len() as i64 + 1)
    .persistent(false)
    .fetch_all(&mut **transaction)
    .await?;
    pending_migrations(&schema.migrations, &history).ok_or_else(|| {
        if !schema.reported.swap(true, Ordering::AcqRel) {
            dispatcher::with_default(&schema.events, || {
                tracing::error!("incompatible cache schema version or checksum");
            });
        }
        Error::Protocol("incompatible cache schema".into())
    })
}

#[cfg(test)]
mod tests {
    use super::{Db, Failure, migrations, pending_migrations, run};

    #[tokio::test]
    async fn startup_probe_contention_does_not_trip_the_read_circuit() {
        let db = Db::new("postgres://localhost/test").unwrap();
        let _probing = db.probe.try_acquire().unwrap();
        for _ in 0..4 {
            let result = run(&db.reads, "lookup", db.begin()).await;
            assert!(matches!(result, Err(Failure::Failed)));
        }
        assert!(!db.reads.blocked());
    }

    #[test]
    fn valid_history_leaves_only_the_unapplied_suffix() {
        let scripts = ["first", "second", "third"];
        let migrations = migrations(&scripts);
        let history = [
            (1, migrations[0].checksum.clone()),
            (2, migrations[1].checksum.clone()),
            (3, migrations[2].checksum.clone()),
        ];
        for applied in 0..=history.len() {
            let pending = pending_migrations(&migrations, &history[..applied]).unwrap();
            let remaining: Vec<_> = pending.iter().map(|migration| migration.sql).collect();
            assert_eq!(remaining, scripts[applied..]);
        }
    }

    #[test]
    fn invalid_versions_and_checksums_reject_the_entire_history() {
        let migrations = migrations(&["first", "second", "third"]);
        let first = (1, migrations[0].checksum.clone());
        let second = (2, migrations[1].checksum.clone());
        let third = (3, migrations[2].checksum.clone());
        for history in [
            vec![second.clone()],
            vec![first.clone(), third.clone()],
            vec![first.clone(), first.clone()],
            vec![(1, String::new()), second.clone(), third.clone()],
            vec![first.clone(), (2, String::new())],
            vec![first, second, third, (4, String::new())],
        ] {
            assert!(
                pending_migrations(&migrations, &history).is_none(),
                "accepted invalid history {history:?}"
            );
        }
    }
}
