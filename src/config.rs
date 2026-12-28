use crate::deploy::sandbox;
use anyhow::Context;
use clap::builder::FalseyValueParser;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

const MB: u64 = 1024 * 1024;

/// Bytes of memory this server may use: the machine's, or its container's.
fn total_memory() -> u64 {
    let mut sys = sysinfo::System::new();
    sys.refresh_memory();
    match sys.cgroup_limits() {
        Some(limits) if limits.total_memory > 0 => limits.total_memory.min(sys.total_memory()),
        _ => sys.total_memory(),
    }
}

/// `stratos serve` options. Every flag has a matching environment variable.
#[derive(Debug, Clone, clap::Args)]
pub struct ServeArgs {
    #[arg(long, env = "STRATOS_PORT", default_value_t = 7100)]
    pub port: u16,
    /// SQLite file; releases are stored next to it
    #[arg(long, env = "STRATOS_DB", default_value = "data/stratos.db")]
    pub db: String,
    /// Require this key in X-API-Key on every /api request
    #[arg(long, env = "STRATOS_API_KEY", hide_env_values = true)]
    pub api_key: Option<String>,
    #[arg(long, env = "STRATOS_PORT_BASE", default_value_t = 18080)]
    pub port_base: u16,
    /// Default deployment driver for deploys that don't specify one
    #[arg(long, env = "STRATOS_DRIVER", default_value = "process", value_parser = ["process", "docker"])]
    pub driver: String,
    /// Address to listen on; 0.0.0.0 accepts outside connections (needed on Render or in a container)
    #[arg(long, env = "STRATOS_BIND", default_value = "127.0.0.1")]
    pub bind: IpAddr,
    /// Apps are served at <app>.<domain> (and <app>--<env>.<domain>) as well as /run/<app>/<env>/
    #[arg(long, env = "STRATOS_DOMAIN", default_value = "localhost")]
    pub domain: String,
    /// Built releases to keep per environment; going back further than that takes a rebuild
    #[arg(long, env = "STRATOS_KEEP_RELEASES", default_value_t = 2, value_parser = clap::value_parser!(u16).range(1..))]
    pub keep_releases: u16,
    /// Builds to run at the same time; more have to wait [default: half the CPU cores]
    #[arg(long, env = "STRATOS_MAX_BUILDS", value_parser = clap::value_parser!(u16).range(1..))]
    pub max_builds: Option<u16>,
    /// Delete old releases and build caches when less disk space than this is left, in MB
    #[arg(long, env = "STRATOS_MIN_FREE_DISK", default_value_t = 1024)]
    pub min_free_disk: u64,
    /// Restart an app that uses more memory than this, in MB [default: 75% of the server's]
    #[arg(long, env = "STRATOS_APP_MEMORY", value_parser = clap::value_parser!(u64).range(16..))]
    pub app_memory: Option<u64>,
    /// Seconds an app may take to begin its answer; one that answers nothing for that long is restarted
    #[arg(long, env = "STRATOS_RESPONSE_TIMEOUT", default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..))]
    pub response_timeout: u64,
    /// Let apps running as local processes read and write whatever the server can
    #[arg(long, env = "STRATOS_NO_SANDBOX", value_parser = FalseyValueParser::new())]
    pub no_sandbox: bool,
    /// Back up all settings to a secret gist of this GitHub account, encrypted with the API key,
    /// and restore them when starting without any. The token needs the "gist" permission only
    #[arg(long, env = "STRATOS_GITHUB_TOKEN", hide_env_values = true)]
    pub github_token: Option<String>,
    /// Tells the backups of several servers apart
    #[arg(long, env = "STRATOS_BACKUP_NAME", default_value = "stratos")]
    pub backup_name: String,
    #[arg(long, env = "STRATOS_GITHUB_API", default_value = "https://api.github.com", hide = true)]
    pub github_api: String,
    /// Delay before the first automatic restart; doubles on each further attempt
    #[arg(long, env = "STRATOS_RESTART_BACKOFF_MS", default_value_t = 2000)]
    pub restart_backoff_ms: u64,
    /// Don't bring back the deployments that were running when the server last stopped
    #[arg(long, env = "STRATOS_NO_RESUME", value_parser = FalseyValueParser::new())]
    pub no_resume: bool,
    /// Public showcase: deploy the example apps on first boot and let visitors read (not change) everything without a key
    #[arg(long, env = "STRATOS_DEMO", value_parser = FalseyValueParser::new())]
    pub demo: bool,
}

#[derive(Debug, Clone)]
pub struct Config {
    /// HTTP port the Stratos API listens on
    pub port: u16,
    /// SQLite database file
    pub db_path: PathBuf,
    /// Absolute directory holding the database and the releases
    pub data_dir: PathBuf,
    /// Optional API key; when set, every /api request must carry it in X-API-Key
    pub api_key: Option<String>,
    /// First port used for deployed apps
    pub port_base: u16,
    /// Default deployment driver when a deploy request doesn't specify one
    pub default_driver: String,
    /// Suffix for host-based routing, lowercase, no leading dot
    pub domain: String,
    pub keep_releases: usize,
    pub max_builds: usize,
    /// Bytes
    pub min_free_disk: u64,
    /// Bytes
    pub app_memory: u64,
    pub response_timeout: Duration,
    /// Paths to hide from apps; None if they aren't confined
    pub sandbox: Option<Vec<PathBuf>>,
    pub github_token: Option<String>,
    pub github_api: String,
    pub backup_name: String,
    pub restart_backoff: Duration,
    pub resume: bool,
    pub demo: bool,
}

impl Config {
    /// Resolve the options and create the data directory.
    pub fn from_args(args: ServeArgs) -> anyhow::Result<Self> {
        let db_path = PathBuf::from(args.db);
        let parent = match db_path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        let data_dir = parent.canonicalize().with_context(|| format!("resolving {}", parent.display()))?;
        let home = std::env::home_dir();
        let given = |value: Option<String>| value.filter(|v| !v.is_empty());
        let (api_key, github_token) = (given(args.api_key), given(args.github_token));
        if github_token.is_some() && api_key.is_none() {
            anyhow::bail!("backing up to GitHub needs an API key as well (STRATOS_API_KEY), to encrypt the backup with");
        }
        let sandbox =
            (!args.no_sandbox && sandbox::supported()).then(|| sandbox::hidden(&data_dir, &db_path, home.as_deref()));

        Ok(Self {
            port: args.port,
            db_path,
            api_key,
            port_base: args.port_base,
            default_driver: args.driver,
            domain: args.domain.trim_matches('.').to_ascii_lowercase(),
            keep_releases: args.keep_releases as usize,
            max_builds: args.max_builds.map_or_else(
                || std::thread::available_parallelism().map_or(1, |cores| (cores.get() / 2).max(1)),
                usize::from,
            ),
            min_free_disk: args.min_free_disk * MB,
            app_memory: args.app_memory.map_or_else(|| total_memory() / 4 * 3, |mb| mb * MB),
            response_timeout: Duration::from_secs(args.response_timeout),
            sandbox,
            data_dir,
            github_token,
            github_api: args.github_api,
            backup_name: args.backup_name,
            restart_backoff: Duration::from_millis(args.restart_backoff_ms),
            resume: !args.no_resume,
            demo: args.demo,
        })
    }

    pub fn public_port(&self) -> u16 {
        // The app-facing ports live in a range above the API port so they never collide.
        if self.port_base > self.port {
            self.port_base
        } else {
            self.port.saturating_add(1000)
        }
    }

    /// An environment's home directory: tools keep their caches and downloads there.
    pub fn home_dir(&self, env_id: &str) -> PathBuf {
        self.data_dir.join("home").join(env_id)
    }

    /// Files an app wants to keep across deploys.
    pub fn storage_dir(&self, env_id: &str) -> PathBuf {
        self.data_dir.join("storage").join(env_id)
    }

    pub fn releases_dir(&self) -> PathBuf {
        self.data_dir.join("releases")
    }
}
