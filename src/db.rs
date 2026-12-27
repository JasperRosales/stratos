use crate::config::Config;
use anyhow::Context;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::SqlitePool;
use std::os::unix::fs::PermissionsExt;

pub async fn connect(cfg: &Config) -> anyhow::Result<SqlitePool> {
    let opts = SqliteConnectOptions::new()
        .filename(&cfg.db_path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true)
        .busy_timeout(std::time::Duration::from_secs(10));

    let pool = SqlitePoolOptions::new()
        .max_connections(10)
        .acquire_timeout(std::time::Duration::from_secs(10))
        .connect_with(opts)
        .await
        .with_context(|| format!("opening database at {}", cfg.db_path.display()))?;

    sqlx::migrate!("./migrations").run(&pool).await.context("running migrations")?;
    // It holds every app's variables. SQLite gives new files beside it the same permissions.
    for suffix in ["", "-wal", "-shm"] {
        let file = format!("{}{suffix}", cfg.db_path.display());
        let _ = std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600));
    }
    Ok(pool)
}
