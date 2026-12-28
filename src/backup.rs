//! Keeps a copy of all settings outside this server, for hosts whose disk is
//! wiped on every restart: apps, environments, variables, and which commit of
//! what was running. An empty server that finds a backup rebuilds everything
//! from it.
//!
//! The copy is a secret gist on GitHub. Secret only means unlisted, so it is
//! encrypted with a key derived from the API key, which never leaves the server.

use crate::config::Config;
use crate::deploy::submit;
use crate::models::{App, Deployment, Environment, LIVE};
use crate::state::AppState;
use anyhow::{anyhow, bail, ensure, Context};
use base64::{prelude::BASE64_STANDARD, Engine};
use reqwest::{Method, StatusCode};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, NONCE_LEN};
use ring::pbkdf2;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::Mutex;
use std::time::Duration;

const CHECK_EVERY: Duration = Duration::from_secs(5);
const RETRY_AFTER: Duration = Duration::from_secs(60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// API keys can be guessable, and the gist is readable to whoever has its address. This makes guessing slow.
const KEY_ITERATIONS: NonZeroU32 = NonZeroU32::new(600_000).unwrap();
/// GitHub cuts off longer files.
const MAX_SIZE: usize = 900_000;

/// How the backup is doing. Public, like the rest of `/api/health`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Status {
    pub saved_at: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub apps: Vec<AppSettings>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppSettings {
    pub name: String,
    pub description: String,
    pub environments: Vec<EnvSettings>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnvSettings {
    pub name: String,
    pub vars: BTreeMap<String, String>,
    pub deployed: Option<Deployed>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Deployed {
    pub driver: String,
    pub repo: String,
    pub branch: Option<String>,
    pub subdir: Option<String>,
    pub commit_sha: Option<String>,
    pub commit_message: Option<String>,
    pub build_override: Option<String>,
    pub start_override: Option<String>,
    pub released_at: String,
    /// Somebody stopped it, so it shouldn't come back by itself
    pub stopped: bool,
}

pub struct Backup {
    gist: tokio::sync::Mutex<Gist>,
    status: Mutex<Status>,
}

/// The remote copy, and what we know about it.
struct Gist {
    http: reqwest::Client,
    api: String,
    token: String,
    api_key: String,
    file: String,
    id: Option<String>,
    key: Option<Key>,
    /// What we last put there
    saved: Option<Snapshot>,
    /// Overwriting it loses nothing
    ready: bool,
}

impl Backup {
    pub fn new(cfg: &Config) -> Option<Self> {
        let gist = Gist {
            http: reqwest::Client::new(),
            api: cfg.github_api.trim_end_matches('/').to_string(),
            token: cfg.github_token.clone()?,
            api_key: cfg.api_key.clone()?,
            file: format!("{}.stratos-backup", cfg.backup_name),
            id: None,
            key: None,
            saved: None,
            ready: false,
        };
        Some(Self { gist: tokio::sync::Mutex::new(gist), status: Mutex::default() })
    }

    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    fn report(&self, result: &anyhow::Result<()>) {
        let mut status = self.status.lock().unwrap();
        match result {
            Ok(()) => *status = Status { saved_at: Some(chrono::Utc::now().to_rfc3339()), error: None },
            Err(e) => {
                tracing::warn!("backup: {e:#}");
                status.error = Some(format!("{e:#}"));
            }
        }
    }
}

/// Restore the settings if this server has none, then keep the backup up to date.
pub async fn run(state: AppState) {
    let Some(backup) = &state.backup else {
        return seed_demo(&state).await;
    };
    // Decided once: apps added while the backup can't be read don't make this server's settings complete.
    let apps = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM apps").fetch_one(&state.db).await;
    let empty = apps.unwrap_or(0) == 0;
    while let Err(e) = prepare(&state, backup, empty).await {
        backup.report(&Err(e));
        if !pause(&state, RETRY_AFTER).await {
            return;
        }
    }
    seed_demo(&state).await;
    loop {
        let again_in = match save_changes(&state, backup).await {
            Ok(true) => {
                backup.report(&Ok(()));
                CHECK_EVERY
            }
            Ok(false) => {
                backup.status.lock().unwrap().error = None;
                CHECK_EVERY
            }
            Err(e) => {
                backup.report(&Err(e));
                RETRY_AFTER
            }
        };
        if !pause(&state, again_in).await {
            return;
        }
    }
}

async fn seed_demo(state: &AppState) {
    if state.cfg.demo {
        submit::seed_examples(state).await;
    }
}

/// Sleep, or return false once the server is shutting down.
async fn pause(state: &AppState, period: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(period) => true,
        _ = state.shutdown.cancelled() => false,
    }
}

/// Until this has succeeded, nothing is saved: a server that starts empty and
/// can't read the backup must not replace it with nothing.
async fn prepare(state: &AppState, backup: &Backup, empty: bool) -> anyhow::Result<()> {
    let mut gist = backup.gist.lock().await;
    gist.id = gist.find().await?;
    if let (true, Some(id)) = (empty, gist.id.clone()) {
        let snapshot = gist.load(&id).await?;
        let restored = submit::restore(state, &snapshot).await.map_err(|e| anyhow!("could not restore: {}", e.message))?;
        tracing::info!("restored {restored} apps from the backup");
    }
    gist.ready = true;
    Ok(())
}

/// Returns whether there were any.
async fn save_changes(state: &AppState, backup: &Backup) -> anyhow::Result<bool> {
    let mut gist = backup.gist.lock().await;
    let now = snapshot(state).await?;
    // Once the server is shutting down, everything looks stopped.
    if state.shutdown.is_cancelled() || gist.saved.as_ref() == Some(&now) {
        return Ok(false);
    }
    gist.save(now).await?;
    Ok(true)
}

/// The last save, with a snapshot from before the apps were stopped.
pub async fn finish(state: &AppState, last: Option<Snapshot>) {
    let (Some(backup), Some(last)) = (&state.backup, last) else { return };
    let mut gist = backup.gist.lock().await;
    if gist.ready && gist.saved.as_ref() != Some(&last) {
        let result = gist.save(last).await;
        backup.report(&result);
    }
}

/// The settings as they are now.
pub async fn snapshot(state: &AppState) -> anyhow::Result<Snapshot> {
    let mut snapshot = Snapshot { apps: Vec::new() };
    for app in sqlx::query_as::<_, App>("SELECT * FROM apps ORDER BY name").fetch_all(&state.db).await? {
        let envs: Vec<Environment> = sqlx::query_as("SELECT * FROM environments WHERE app_id = ? ORDER BY name")
            .bind(&app.id)
            .fetch_all(&state.db)
            .await?;
        let mut environments = Vec::new();
        for env in envs {
            let vars: Vec<(String, String)> = sqlx::query_as("SELECT key, value FROM env_vars WHERE env_id = ?")
                .bind(&env.id)
                .fetch_all(&state.db)
                .await?;
            // What is serving; else what is about to; else what last ran.
            let deployment: Option<Deployment> = sqlx::query_as(&format!(
                "SELECT * FROM deployments WHERE env_id = ? \
                 ORDER BY id = ? DESC, status IN {LIVE} DESC, started_at IS NOT NULL DESC, created_at DESC LIMIT 1"
            ))
            .bind(&env.id)
            .bind(state.gateway.serving(&env.id).unwrap_or_default())
            .fetch_optional(&state.db)
            .await?;
            let deployed = deployment.filter(|d| !d.is_from_folder()).map(|d| Deployed {
                stopped: d.status == "stopped",
                driver: d.driver,
                repo: d.repo,
                branch: d.branch,
                subdir: d.subdir,
                commit_sha: d.commit_sha,
                commit_message: d.commit_message,
                build_override: d.build_override,
                start_override: d.start_override,
                released_at: d.released_at,
            });
            environments.push(EnvSettings { name: env.name, vars: vars.into_iter().collect(), deployed });
        }
        snapshot.apps.push(AppSettings { name: app.name, description: app.description, environments });
    }
    Ok(snapshot)
}

impl Gist {
    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> anyhow::Result<(StatusCode, Value)> {
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.api))
            .bearer_auth(&self.token)
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "stratos")
            .timeout(REQUEST_TIMEOUT);
        if let Some(body) = body {
            req = req.json(&body);
        }
        // Without the address: it would give away where the backup is.
        let res = req.send().await.map_err(|e| anyhow!(e.without_url())).context("could not reach GitHub")?;
        let status = res.status();
        match status {
            StatusCode::UNAUTHORIZED => bail!("GitHub does not accept STRATOS_GITHUB_TOKEN; it may have expired"),
            StatusCode::FORBIDDEN => bail!("STRATOS_GITHUB_TOKEN may not read and write gists, or GitHub's rate limit is used up"),
            StatusCode::NOT_FOUND => return Ok((status, Value::Null)),
            _ if !status.is_success() => bail!("GitHub answered with {status}"),
            _ => {}
        }
        Ok((status, res.json().await.map_err(|e| anyhow!(e.without_url())).context("unexpected answer from GitHub")?))
    }

    async fn find(&self) -> anyhow::Result<Option<String>> {
        for page in 1.. {
            let (status, gists) = self.call(Method::GET, &format!("/gists?per_page=100&page={page}"), None).await?;
            ensure!(status != StatusCode::NOT_FOUND, "STRATOS_GITHUB_TOKEN may not read gists");
            let gists = gists.as_array().context("unexpected answer from GitHub")?;
            if let Some(gist) = gists.iter().find(|gist| gist["files"].get(&self.file).is_some()) {
                return Ok(gist["id"].as_str().map(str::to_string));
            }
            if gists.len() < 100 {
                break;
            }
        }
        Ok(None)
    }

    async fn load(&mut self, id: &str) -> anyhow::Result<Snapshot> {
        let (_, gist) = self.call(Method::GET, &format!("/gists/{id}"), None).await?;
        let content = gist["files"][&self.file]["content"].as_str().context("the backup is gone from GitHub")?;
        let sealed: Sealed = serde_json::from_str(content).context("the backup is damaged")?;
        let key = Key::derive(&self.api_key, sealed.salt()?).await?;
        let snapshot = serde_json::from_slice(&key.open(&sealed)?).context("the backup is from another version of Stratos")?;
        self.key = Some(key);
        Ok(snapshot)
    }

    async fn save(&mut self, snapshot: Snapshot) -> anyhow::Result<()> {
        if self.key.is_none() {
            self.key = Some(Key::derive(&self.api_key, random()?).await?);
        }
        let key = self.key.as_ref().expect("just set");
        let content = serde_json::to_string(&key.seal(serde_json::to_vec(&snapshot)?)?)?;
        ensure!(content.len() <= MAX_SIZE, "the settings are too large to back up");
        let files = json!({ &self.file: { "content": content } });

        if let Some(id) = &self.id {
            let (status, _) = self.call(Method::PATCH, &format!("/gists/{id}"), Some(json!({ "files": files }))).await?;
            if status.is_success() {
                self.saved = Some(snapshot);
                return Ok(());
            }
            self.id = None; // deleted on GitHub: start over
        }
        let new = json!({ "description": "Settings of a Stratos server, encrypted", "public": false, "files": files });
        let (status, gist) = self.call(Method::POST, "/gists", Some(new)).await?;
        ensure!(status.is_success(), "STRATOS_GITHUB_TOKEN may not create gists");
        self.id = gist["id"].as_str().map(str::to_string);
        self.saved = Some(snapshot);
        Ok(())
    }
}

/// The backup as it is stored; all fields in base64.
#[derive(Serialize, Deserialize)]
struct Sealed {
    salt: String,
    nonce: String,
    data: String,
}

impl Sealed {
    fn salt(&self) -> anyhow::Result<[u8; 16]> {
        BASE64_STANDARD.decode(&self.salt)?.try_into().map_err(|_| anyhow!("the backup is damaged"))
    }
}

struct Key {
    salt: [u8; 16],
    key: LessSafeKey,
}

impl Key {
    async fn derive(api_key: &str, salt: [u8; 16]) -> anyhow::Result<Self> {
        let api_key = api_key.to_string();
        let key = tokio::task::spawn_blocking(move || {
            let mut key = [0u8; 32];
            pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, KEY_ITERATIONS, &salt, api_key.as_bytes(), &mut key);
            UnboundKey::new(&AES_256_GCM, &key)
        })
        .await?
        .map_err(|_| anyhow!("could not set up the encryption"))?;
        Ok(Self { salt, key: LessSafeKey::new(key) })
    }

    fn seal(&self, mut data: Vec<u8>) -> anyhow::Result<Sealed> {
        let nonce: [u8; NONCE_LEN] = random()?;
        self.key
            .seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::empty(), &mut data)
            .map_err(|_| anyhow!("could not encrypt the backup"))?;
        let encode = |bytes: &[u8]| BASE64_STANDARD.encode(bytes);
        Ok(Sealed { salt: encode(&self.salt), nonce: encode(&nonce), data: encode(&data) })
    }

    fn open(&self, sealed: &Sealed) -> anyhow::Result<Vec<u8>> {
        let nonce = Nonce::try_assume_unique_for_key(&BASE64_STANDARD.decode(&sealed.nonce)?)
            .map_err(|_| anyhow!("the backup is damaged"))?;
        let mut data = BASE64_STANDARD.decode(&sealed.data)?;
        let plain = self
            .key
            .open_in_place(nonce, Aad::empty(), &mut data)
            .map_err(|_| anyhow!("could not decrypt the backup; it was made with another STRATOS_API_KEY"))?;
        Ok(plain.to_vec())
    }
}

fn random<const N: usize>() -> anyhow::Result<[u8; N]> {
    let mut bytes = [0u8; N];
    SystemRandom::new().fill(&mut bytes).map_err(|_| anyhow!("no random numbers available"))?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_the_same_key_opens_a_backup() {
        let key = Key::derive("right", random().unwrap()).await.unwrap();
        let sealed = key.seal(b"API_TOKEN=hunter2".to_vec()).unwrap();
        assert!(!serde_json::to_string(&sealed).unwrap().contains("hunter2"));
        assert_ne!(sealed.data, key.seal(b"API_TOKEN=hunter2".to_vec()).unwrap().data, "the nonce must differ each time");

        let again = Key::derive("right", sealed.salt().unwrap()).await.unwrap();
        assert_eq!(again.open(&sealed).unwrap(), b"API_TOKEN=hunter2");
        let wrong = Key::derive("wrong", sealed.salt().unwrap()).await.unwrap();
        assert!(wrong.open(&sealed).unwrap_err().to_string().contains("STRATOS_API_KEY"));
    }
}
