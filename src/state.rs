use crate::config::Config;
use dashmap::DashMap;
use sqlx::SqlitePool;
use std::sync::Arc;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// Live process handle for a running deployment. The supervisor task in
/// `deploy::runner` owns the actual child; this is what the rest of the
/// system uses to cancel it and look up its PID for metrics.
#[derive(Debug)]
pub struct ProcEntry {
    pub token: CancellationToken,
    pub pid: std::sync::atomic::AtomicU32,
    /// Container name for docker-driver deployments (None for process driver).
    pub container: Option<String>,
    #[allow(dead_code)]
    pub port: std::sync::atomic::AtomicU16,
}

impl ProcEntry {
    pub fn new(token: CancellationToken, port: u16, container: Option<String>) -> Arc<Self> {
        Arc::new(Self {
            token,
            pid: std::sync::atomic::AtomicU32::new(0),
            container,
            port: std::sync::atomic::AtomicU16::new(port),
        })
    }
}

pub struct AppStateInner {
    pub db: SqlitePool,
    pub cfg: Config,
    /// deployment_id -> live process entry
    pub procs: DashMap<String, Arc<ProcEntry>>,
    /// broadcast bus for live log events (SSE + `stratos logs -f`)
    pub log_tx: broadcast::Sender<crate::logs::LogEvent>,
    pub started_at: chrono::DateTime<chrono::Utc>,
    /// next candidate app port (monotonically scans from port_base)
    pub next_port: std::sync::atomic::AtomicU16,
}

pub type AppState = Arc<AppStateInner>;

pub fn new(db: SqlitePool, cfg: Config) -> AppState {
    let (log_tx, _) = tokio::sync::broadcast::channel(2048);
    Arc::new(AppStateInner {
        db,
        cfg,
        procs: DashMap::new(),
        log_tx,
        started_at: chrono::Utc::now(),
        next_port: std::sync::atomic::AtomicU16::new(0), // resolved from config at startup
    })
}
