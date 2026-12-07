use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::time::Duration;

pub struct Client {
    base: String,
    key: Option<String>,
    http: reqwest::Client,
}

impl Client {
    pub fn new(host: &str) -> Self {
        Self {
            base: host.trim_end_matches('/').to_string(),
            key: std::env::var("STRATOS_API_KEY").or_else(|_| std::env::var("MINICLOUD_API_KEY")).ok(),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .unwrap(),
        }
    }

    fn req(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let mut r = self.http.request(method, format!("{}{path}", self.base));
        if let Some(k) = &self.key {
            r = r.header("X-API-Key", k);
        }
        r
    }

    async fn err_for(resp: reqwest::Response) -> anyhow::Error {
        let status = resp.status();
        let msg = resp.text().await.unwrap_or_default();
        anyhow::anyhow!("server returned {status}: {msg}")
    }

    pub async fn get(&self, path: &str) -> Result<Value> {
        let resp = self.req(reqwest::Method::GET, path).send().await?;
        if !resp.status().is_success() {
            bail!(Self::err_for(resp).await);
        }
        resp.json().await.context("decoding response")
    }

    pub async fn post(&self, path: &str, body: Value) -> Result<Value> {
        let resp = self.req(reqwest::Method::POST, path).json(&body).send().await?;
        if !resp.status().is_success() {
            bail!(Self::err_for(resp).await);
        }
        resp.json().await.context("decoding response")
    }

    pub async fn post_empty(&self, path: &str) -> Result<Value> {
        let resp = self.req(reqwest::Method::POST, path).send().await?;
        if !resp.status().is_success() {
            bail!(Self::err_for(resp).await);
        }
        resp.json().await.context("decoding response")
    }

    pub async fn put(&self, path: &str, body: Value) -> Result<Value> {
        let resp = self.req(reqwest::Method::PUT, path).json(&body).send().await?;
        if !resp.status().is_success() {
            bail!(Self::err_for(resp).await);
        }
        resp.json().await.context("decoding response")
    }

    #[allow(dead_code)]
    pub async fn delete(&self, path: &str) -> Result<()> {
        let resp = self.req(reqwest::Method::DELETE, path).send().await?;
        if !resp.status().is_success() {
            bail!(Self::err_for(resp).await);
        }
        Ok(())
    }

    /// Deploy and follow status transitions until terminal.
    pub async fn deploy_and_wait(
        &self,
        source: &str,
        app: &str,
        env: &str,
        build: Option<&str>,
        start: Option<&str>,
        driver: Option<&str>,
    ) -> Result<()> {
        let body = serde_json::json!({
            "app": app,
            "env": env,
            "source_dir": source,
            "build_command": build,
            "start_command": start,
            "driver": driver,
        });
        let v = self.post("/api/deployments", body).await?;
        let id = v["deployment"]["id"].as_str().context("missing deployment id")?.to_string();
        println!("deploying  {source}");
        println!("deployment {id} (app '{app}', env '{env}')");

        let mut last = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(900);
        loop {
            if tokio::time::Instant::now() > deadline {
                bail!("timed out waiting for deployment");
            }
            let dep = self.get(&format!("/api/deployments/{id}")).await?;
            let status = dep["status"].as_str().unwrap_or("?").to_string();
            if status != last {
                println!("status     {status}");
                last = status.clone();
            }
            match status.as_str() {
                "running" => {
                    if let Some(url) = dep["url"].as_str() {
                        println!("url        {url}");
                    }
                    println!("done       deployment is live");
                    return Ok(());
                }
                "failed" | "crashed" | "stopped" => {
                    println!("logs       stratos logs {id}");
                    bail!("deployment ended in status '{status}'");
                }
                _ => {}
            }
            tokio::time::sleep(Duration::from_millis(700)).await;
        }
    }
}
