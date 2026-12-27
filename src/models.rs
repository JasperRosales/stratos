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
    /// Git repository (https://); a folder's path in rows from before 0.3
    pub repo: String,
    /// Branch, tag or commit asked for (None: the default branch)
    pub branch: Option<String>,
    /// Folder of the app inside the repository (None: the top)
    pub subdir: Option<String>,
    /// What was checked out
    pub commit_sha: Option<String>,
    pub commit_message: Option<String>,
    /// Commands in use, known once the source has been fetched
    pub build_command: Option<String>,
    pub start_command: Option<String>,
    /// Commands asked for instead of the detected ones
    pub build_override: Option<String>,
    pub start_override: Option<String>,
    pub port: Option<i64>,
    pub pid: Option<i64>,
    pub container_id: Option<String>,
    pub restarts: i64,
    pub created_at: String,
    pub started_at: Option<String>,
    /// Deployment whose build produced the artifact this one runs
    pub release_id: Option<String>,
    /// Directory the app runs in (None: docker image)
    pub release_dir: Option<String>,
    /// When the release was first deployed, however often it has been started or rebuilt since
    pub released_at: String,
    /// The artifact exists, so this can be relaunched without rebuilding
    pub built: bool,
}

/// SQL list of the statuses for which `Deployment::is_live` is true.
pub const LIVE: &str = "('queued','building','starting','running','unhealthy')";

impl Deployment {
    /// Deployed from a folder, by a version that could.
    pub fn is_from_folder(&self) -> bool {
        !self.repo.starts_with("https://")
    }

    pub fn is_live(&self) -> bool {
        matches!(
            self.status.as_str(),
            "queued" | "building" | "starting" | "running" | "unhealthy"
        )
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
    /// Requests proxied by the gateway during the sample
    pub requests: i64,
    /// ... of which answered with a 5xx
    pub errors: i64,
    /// 95th percentile time to response headers; None without traffic
    pub p95_ms: Option<f64>,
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
    /// Link to a git repository, or to a folder in one on GitHub or GitLab
    pub repo: String,
    /// Branch, tag or commit (the link's or the default branch otherwise)
    pub branch: Option<String>,
    /// Folder of the app inside the repository (the link's or the top otherwise)
    pub subdir: Option<String>,
    /// App name (taken from the link if missing; created if new)
    pub app: Option<String>,
    /// Environment name within the app, e.g. "prod", "staging" (created if missing)
    #[serde(default = "default_env")]
    pub env: String,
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

#[derive(Debug, Serialize, FromRow)]
pub struct EnvSummary {
    #[serde(flatten)]
    #[sqlx(flatten)]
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
    /// Direct address of this one deployment; changes on every deploy
    pub url: Option<String>,
    pub address: Address,
}

/// Where the gateway serves an environment. Stable across deployments.
#[derive(Debug, Serialize)]
pub struct Address {
    /// Hostname, relative to the port Stratos listens on
    pub host: String,
    /// Path on the Stratos server itself
    pub path: String,
}

/// Everything the dashboard's first screen needs, in one response.
#[derive(Debug, Serialize)]
pub struct Overview {
    pub platform: Health,
    /// False for keyless visitors of a demo instance
    pub can_write: bool,
    pub services: Vec<Service>,
}

/// One environment of one app.
#[derive(Debug, Serialize)]
pub struct Service {
    pub env_id: String,
    pub env_name: String,
    pub app_id: String,
    pub app_name: String,
    pub address: Address,
    /// Deployment receiving traffic, if any
    pub serving: Option<Deployment>,
    /// Newest deployment, which may still be building or have failed
    pub latest: Option<Deployment>,
    /// Last five minutes of the serving deployment, oldest first
    pub metrics: Vec<MetricRow>,
}

#[derive(Debug, Serialize)]
pub struct Health {
    pub status: String,
    pub version: String,
    pub uptime_seconds: i64,
    pub active_deployments: i64,
    pub total_apps: i64,
    /// An X-API-Key is needed to change anything
    pub auth_required: bool,
    /// Reading is open to everyone (`--demo`)
    pub demo: bool,
    /// Suffix of the hostnames apps are served at
    pub domain: String,
    /// How well apps running as local processes are kept apart: "full", "partial" or "none"
    pub isolation: String,
    /// The settings are being backed up; None if that isn't set up
    pub backup: Option<crate::backup::Status>,
}

#[derive(Debug, Serialize)]
pub struct VarOut {
    pub id: String,
    pub env_id: String,
    pub key: String,
    /// Values are always masked in responses
    pub value: String,
}

/// App and environment names appear in hostnames, paths and URLs.
pub fn valid_name(name: &str, max: usize) -> bool {
    (1..=max).contains(&name.len()) && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Hide a secret, leaving its last two characters as a hint when it is long
/// enough that they give nothing away.
pub fn mask(v: &str) -> String {
    match v.char_indices().rev().nth(1) {
        Some((tail, _)) if v.chars().count() >= 8 => format!("••••{}", &v[tail..]),
        _ => "••••".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::mask;

    #[test]
    fn masks_without_splitting_characters() {
        assert_eq!(mask("supersecret"), "••••et");
        assert_eq!(mask("pässwörd→é"), "••••→é");
        assert_eq!(mask("short"), "••••");
        assert_eq!(mask(""), "••••");
    }
}
