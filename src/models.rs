use serde::{Deserialize, Serialize};
use sqlx::FromRow;

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct App {
    pub id: String,
    pub name: String,
    pub description: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Environment {
    pub id: String,
    pub app_id: String,
    pub name: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Deployment {
    pub id: String,
    pub app_id: String,
    pub env_id: String,
    pub status: String,
    /// "process" or "docker"
    pub driver: String,
    pub source_dir: String,
    pub build_command: Option<String>,
    pub start_command: Option<String>,
    pub port: Option<i64>,
    pub pid: Option<i64>,
    pub container_id: Option<String>,
    pub restarts: i64,
    pub created_at: String,
    pub started_at: Option<String>,
}

impl Deployment {
    pub fn is_live(&self) -> bool {
        matches!(
            self.status.as_str(),
            "queued" | "building" | "starting" | "running" | "unhealthy"
        )
    }

    #[allow(dead_code)]
    pub fn is_terminal(&self) -> bool {
        !self.is_live()
    }
}

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct LogRow {
    pub id: i64,
    pub deployment_id: String,
    pub stream: String,
    pub message: String,
    pub ts: String,
}

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct MetricRow {
    pub id: i64,
    pub deployment_id: String,
    pub cpu_percent: f64,
    pub mem_mb: f64,
    pub ts: String,
}

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct EnvVar {
    pub id: String,
    pub env_id: String,
    pub key: String,
    pub value: String,
}

// ---- requests ----

#[derive(Debug, Deserialize)]
pub struct CreateApp {
    pub name: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Deserialize)]
pub struct CreateEnv {
    pub name: String,
}

#[derive(Debug, Deserialize)]
pub struct DeployRequest {
    /// App name (created automatically if missing)
    pub app: String,
    /// Environment name within the app, e.g. "prod", "staging" (created if missing)
    #[serde(default = "default_env")]
    pub env: String,
    /// Absolute or relative path to the app's source directory
    pub source_dir: String,
    /// Optional override for the build command (auto-detected otherwise)
    pub build_command: Option<String>,
    /// Optional override for the start command (auto-detected otherwise)
    pub start_command: Option<String>,
    /// Deployment driver: "process" (default) or "docker"
    pub driver: Option<String>,
}

fn default_env() -> String {
    "prod".to_string()
}

#[derive(Debug, Deserialize)]
pub struct PutVar {
    pub key: String,
    pub value: String,
}

// ---- responses ----

#[derive(Debug, Serialize)]
pub struct AppDetail {
    #[serde(flatten)]
    pub app: App,
    pub environments: Vec<EnvSummary>,
}

#[derive(Debug, Serialize)]
pub struct EnvSummary {
    #[serde(flatten)]
    pub env: Environment,
    pub active_deployments: i64,
}

#[derive(Debug, Serialize)]
pub struct DeployAccepted {
    pub deployment: Deployment,
    pub message: String,
}

#[derive(Debug, Serialize)]
pub struct DeploymentDetail {
    #[serde(flatten)]
    pub deployment: Deployment,
    pub app_name: String,
    pub env_name: String,
    pub latest_metrics: Option<MetricRow>,
    pub url: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Health {
    pub status: String,
    pub version: String,
    pub uptime_seconds: i64,
    pub active_deployments: i64,
    pub total_apps: i64,
}

#[derive(Debug, Serialize)]
pub struct VarOut {
    pub id: String,
    pub env_id: String,
    pub key: String,
    /// Values are always masked in responses
    pub value: String,
}

pub fn mask(v: &str) -> String {
    if v.len() <= 2 {
        "••••".into()
    } else {
        format!("••••{}", &v[v.len() - 2..])
    }
}
