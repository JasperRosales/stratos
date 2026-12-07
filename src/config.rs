use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Config {
    /// HTTP port the Stratos API listens on
    pub port: u16,
    /// SQLite database file
    pub db_path: PathBuf,
    /// Optional API key; when set, every /api request must carry it in X-API-Key
    pub api_key: Option<String>,
    /// First port used for deployed apps
    pub port_base: u16,
    /// Default deployment driver when a deploy request doesn't specify one
    pub default_driver: String,
}

impl Config {
    pub fn from_args(port: u16, db: String, api_key: Option<String>, port_base: u16, default_driver: String) -> Self {
        Self {
            port,
            db_path: PathBuf::from(db),
            api_key,
            port_base,
            default_driver,
        }
    }

    pub fn public_port(&self) -> u16 {
        // The app-facing ports live in a range above the API port so they never collide.
        if self.port_base > self.port {
            self.port_base
        } else {
            self.port + 1000
        }
    }
}
