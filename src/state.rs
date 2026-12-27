use crate::backup::Backup;
use crate::config::Config;
use crate::events::Event;
use crate::gateway::{Gateway, Route};
use crate::logs::LogHub;
use dashmap::DashMap;
use sqlx::SqlitePool;
use std::collections::HashSet;
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// Live handle for a deployment that is queued, building or running. The task in
/// `deploy::runner` owns the actual process; this is what the rest of the
/// system uses to cancel it, wait for it, and sample it.
#[derive(Debug)]
pub struct ProcEntry {
    pub env_id: String,
    /// Cancel to request a stop.
    pub token: CancellationToken,
    /// Cancelled once teardown has fully finished.
    pub done: CancellationToken,
    /// Process-group leader (process driver), 0 when nothing is running.
    pub pid: AtomicU32,
    /// Container name for docker-driver deployments (None for process driver).
    pub container: Option<String>,
    /// Set once the deployment has passed its readiness check and taken traffic.
    pub route: OnceLock<Arc<Route>>,
}

impl ProcEntry {
    pub fn new(env_id: &str, container: Option<String>) -> Arc<Self> {
        Arc::new(Self {
            env_id: env_id.to_string(),
            token: CancellationToken::new(),
            done: CancellationToken::new(),
            pid: AtomicU32::new(0),
            container,
            route: OnceLock::new(),
        })
    }

    pub fn is_serving(&self) -> bool {
        self.route.get().is_some()
    }
}

pub struct AppStateInner {
    pub db: SqlitePool,
    pub cfg: Config,
    /// deployment_id -> live entry
    pub procs: DashMap<String, Arc<ProcEntry>>,
    pub gateway: Gateway,
    pub logs: LogHub,
    /// Status changes and metric samples, for the dashboard
    pub events: broadcast::Sender<Event>,
    /// App ports currently leased (see `deploy::ports`)
    pub ports: Arc<Mutex<HashSet<u16>>>,
    /// One permit per build that may run at the same time
    pub builds: tokio::sync::Semaphore,
    pub backup: Option<Backup>,
    /// Serialises the decisions about which deployment owns an environment.
    pub admission: tokio::sync::Mutex<()>,
    /// Cancelled when the server begins shutting down.
    pub shutdown: CancellationToken,
    pub started_at: chrono::DateTime<chrono::Utc>,
}

pub type AppState = Arc<AppStateInner>;

pub async fn new(db: SqlitePool, cfg: Config) -> anyhow::Result<AppState> {
    let logs = LogHub::start(db.clone()).await?;
    Ok(Arc::new(AppStateInner {
        builds: tokio::sync::Semaphore::new(cfg.max_builds),
        backup: Backup::new(&cfg),
        db,
        cfg,
        procs: DashMap::new(),
        gateway: Gateway::new(),
        logs,
        events: broadcast::channel(1024).0,
        ports: Arc::default(),
        admission: tokio::sync::Mutex::new(()),
        shutdown: CancellationToken::new(),
        started_at: chrono::Utc::now(),
    }))
}
