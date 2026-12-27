use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::time::Duration;

pub struct DeployOptions {
    pub source: String,
    pub app: String,
    pub env: String,
    pub build_command: Option<String>,
    pub start_command: Option<String>,
    pub docker: bool,
    pub in_place: bool,
}

pub struct Client {
    base: String,
    key: Option<String>,
    http: reqwest::Client,
}

impl Client {
    pub fn new(host: &str) -> Result<Self> {
        Ok(Self {
            base: host.trim_end_matches('/').to_string(),
            key: std::env::var("STRATOS_API_KEY").or_else(|_| std::env::var("MINICLOUD_API_KEY")).ok(),
            http: reqwest::Client::builder().connect_timeout(Duration::from_secs(10)).build()?,
        })
    }

    fn req(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let mut r = self.http.request(method, format!("{}{path}", self.base)).timeout(Duration::from_secs(30));
        if let Some(k) = &self.key {
            r = r.header("X-API-Key", k);
        }
        r
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let resp = req.send().await.with_context(|| format!("cannot reach stratos at {}", self.base))?;
        if resp.status().is_success() {
            return Ok(resp);
        }
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        let error = serde_json::from_str::<Value>(&body).ok().and_then(|v| v["error"].as_str().map(str::to_string));
        bail!("server returned {status}: {}", error.unwrap_or(body))
    }

    pub async fn get(&self, path: &str) -> Result<Value> {
        self.send(self.req(reqwest::Method::GET, path)).await?.json().await.context("decoding response")
    }

    pub async fn post(&self, path: &str, body: Value) -> Result<Value> {
        self.send(self.req(reqwest::Method::POST, path).json(&body)).await?.json().await.context("decoding response")
    }

    pub async fn post_empty(&self, path: &str) -> Result<Value> {
        self.send(self.req(reqwest::Method::POST, path)).await?.json().await.context("decoding response")
    }

    pub async fn put(&self, path: &str, body: Value) -> Result<Value> {
        self.send(self.req(reqwest::Method::PUT, path).json(&body)).await?.json().await.context("decoding response")
    }

    /// Where an environment is reachable from here: by hostname when the server is
    /// addressed as (or through loopback, implies) its app domain, else by path.
    pub fn url_of(&self, address: &Value) -> String {
        let (host, path) = (address["host"].as_str().unwrap_or(""), address["path"].as_str().unwrap_or(""));
        let by_path = format!("{}{path}", self.base);
        let Ok(mut url) = reqwest::Url::parse(&self.base) else { return by_path };
        let server = url.host_str().unwrap_or("").to_string();
        let domain = host.split_once('.').map_or("", |(_, domain)| domain);
        let local = domain == "localhost" && matches!(server.as_str(), "127.0.0.1" | "localhost" | "[::1]");
        if (local || server == domain) && url.set_host(Some(host)).is_ok() {
            return url.to_string();
        }
        by_path
    }

    /// Deploy and follow the build until the deployment is live or has ended.
    pub async fn deploy_and_wait(&self, o: DeployOptions) -> Result<()> {
        let body = serde_json::json!({
            "app": o.app,
            "env": o.env,
            "source_dir": o.source,
            "build_command": o.build_command,
            "start_command": o.start_command,
            "driver": o.docker.then_some("docker"),
            "in_place": o.in_place,
        });
        let v = self.post("/api/deployments", body).await?;
        let id = v["deployment"]["id"].as_str().context("missing deployment id")?;
        println!("deploying  {}", o.source);
        self.wait_until_live(id, &o.app, &o.env).await
    }

    pub async fn wait_until_live(&self, id: &str, app: &str, env: &str) -> Result<()> {
        println!("deployment {id} (app '{app}', env '{env}')");
        let (mut last, mut last_log) = (String::new(), 0);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(900);
        while tokio::time::Instant::now() < deadline {
            // Status first: the lines leading up to it are then sure to be in the log.
            let dep = self.get(&format!("/api/deployments/{id}")).await?;
            let logs = self.get(&format!("/api/deployments/{id}/logs?after_id={last_log}&limit=5000")).await?;
            for row in logs.as_array().into_iter().flatten() {
                last_log = last_log.max(row["id"].as_i64().unwrap_or(0));
                print_log(row);
            }
            let status = dep["status"].as_str().unwrap_or("?");
            if status != last {
                println!("status     {status}");
                last = status.to_string();
            }
            match status {
                "running" => {
                    println!("url        {}", self.url_of(&dep["address"]));
                    println!("done       deployment is live");
                    return Ok(());
                }
                "failed" | "crashed" | "stopped" => bail!("deployment ended in status '{status}'"),
                _ => tokio::time::sleep(Duration::from_millis(250)).await,
            }
        }
        bail!("timed out waiting for deployment")
    }

    /// Print the last `tail` lines, then new ones as they arrive. Reconnects if the
    /// connection drops, continuing after the last line printed.
    pub async fn follow_logs(&self, id: &str, tail: usize) -> Result<()> {
        let mut last_id: Option<String> = None;
        loop {
            let mut req = self
                .req(reqwest::Method::GET, &format!("/api/deployments/{id}/logs/stream?tail={tail}"))
                .timeout(Duration::MAX);
            if let Some(id) = &last_id {
                req = req.header("Last-Event-ID", id);
            }
            match self.send(req).await {
                Ok(mut resp) => {
                    let mut buffer = Vec::new();
                    while let Ok(Some(chunk)) = resp.chunk().await {
                        buffer.extend_from_slice(&chunk);
                        while let Some(end) = buffer.windows(2).position(|w| w == b"\n\n") {
                            let event: Vec<u8> = buffer.drain(..end + 2).collect();
                            for line in String::from_utf8_lossy(&event).lines() {
                                if let Some(id) = line.strip_prefix("id: ") {
                                    last_id = Some(id.to_string());
                                } else if let Some(data) = line.strip_prefix("data: ") {
                                    print_log(&serde_json::from_str(data).unwrap_or_default());
                                }
                            }
                        }
                    }
                }
                // Being refused the first time is an answer; later it may just be a restart.
                Err(e) if last_id.is_none() => return Err(e),
                Err(_) => {}
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

pub fn print_log(row: &Value) {
    println!("[{:<7}] {}", row["stream"].as_str().unwrap_or("?"), row["message"].as_str().unwrap_or(""));
}
