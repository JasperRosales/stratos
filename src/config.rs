use anyhow::Context;
use clap::builder::FalseyValueParser;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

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
    /// Built releases to keep per environment for rollback
    #[arg(long, env = "STRATOS_KEEP_RELEASES", default_value_t = 5, value_parser = clap::value_parser!(u16).range(1..))]
    pub keep_releases: u16,
    /// Builds to run at the same time; more have to wait [default: half the CPU cores]
    #[arg(long, env = "STRATOS_MAX_BUILDS", value_parser = clap::value_parser!(u16).range(1..))]
    pub max_builds: Option<u16>,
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

        Ok(Self {
            port: args.port,
            db_path,
            data_dir,
            api_key: args.api_key.filter(|k| !k.is_empty()),
            port_base: args.port_base,
            default_driver: args.driver,
            domain: args.domain.trim_matches('.').to_ascii_lowercase(),
            keep_releases: args.keep_releases as usize,
            max_builds: args.max_builds.map_or_else(
                || std::thread::available_parallelism().map_or(1, |cores| (cores.get() / 2).max(1)),
                usize::from,
            ),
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

    pub fn releases_dir(&self) -> PathBuf {
        self.data_dir.join("releases")
    }
}
