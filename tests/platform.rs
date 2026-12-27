//! End-to-end tests: each one runs the real binary against a throwaway data
//! directory and deploys real processes. They need `git` and `python3` on the PATH.
//!
//! No network: git is told to look for `https://github.com/<repo>` in a local folder.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Answers every request with the contents of `version`, after `delay` seconds.
const WEB_APP: &str = r#"
import http.server, os, time
version, delay = open("version").read(), float(os.environ.get("DELAY", 0))
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        time.sleep(delay)
        self.send_response(200); self.send_header("Content-Length", str(len(version))); self.end_headers()
        self.wfile.write(version.encode())
    def log_message(self, *a): pass
http.server.ThreadingHTTPServer(("127.0.0.1", int(os.environ["PORT"])), H).serve_forever()
"#;

struct Platform {
    child: Child,
    port: u16,
    app_ports: u16,
    dir: PathBuf,
    args: Vec<String>,
    http: reqwest::Client,
}

impl Platform {
    async fn start(args: &[&str]) -> Self {
        static NEXT: AtomicU16 = AtomicU16::new(0);
        // Separate ranges, below the ephemeral ports, so that parallel tests can't collide.
        let base = 20_000 + NEXT.fetch_add(1, Ordering::Relaxed) * 100;
        let dir = std::env::temp_dir().join(format!("stratos-test-{}-{base}", std::process::id()));
        std::fs::create_dir_all(dir.join("github")).unwrap();
        if args.contains(&"--demo") {
            // It deploys this repository's examples as soon as it is up.
            let repo = dir.join("github/JasperRosales/stratos");
            std::fs::create_dir_all(&repo).unwrap();
            let examples = concat!(env!("CARGO_MANIFEST_DIR"), "/examples");
            assert!(Command::new("cp").arg("-r").arg(examples).arg(&repo).status().unwrap().success());
            commit(&repo, "examples");
        }
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let http = reqwest::Client::new();
        let mut p = Self { child: spawn(base, &dir, &args), port: base, app_ports: base + 1, dir, args, http };
        p.ready().await;
        p
    }

    async fn ready(&mut self) {
        until("the server is up", || async { self.http.get(self.url("/api/health")).send().await.is_ok().then_some(()) }).await;
    }

    /// SIGTERM, wait for the exit, start again on the same data.
    async fn restart(&mut self) {
        self.terminate().await;
        self.child = spawn(self.port, &self.dir, &self.args);
        self.ready().await;
    }

    async fn terminate(&mut self) {
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(15);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "server ignored SIGTERM");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    /// Commit `files` to the repository `test/<name>`; returns its link.
    fn source(&self, name: &str, files: &[(&str, &str)]) -> String {
        let dir = self.repo(name);
        for (file, content) in files {
            let file = dir.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, content).unwrap();
        }
        commit(&dir, files.last().map_or("empty", |(_, content)| content.lines().next().unwrap_or("")));
        format!("https://github.com/test/{name}")
    }

    /// Where `test/<name>` really is.
    fn repo(&self, name: &str) -> PathBuf {
        let dir = self.dir.join("github/test").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn web_app(&self, version: &str) -> String {
        self.source("web", &[("app.py", WEB_APP), ("version", version)])
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let mut req = self.http.request(method.parse().unwrap(), self.url(path));
        if let Some(body) = body {
            req = req.json(&body);
        }
        let res = req.send().await.unwrap();
        (res.status().as_u16(), serde_json::from_str(&res.text().await.unwrap()).unwrap_or_default())
    }

    async fn get(&self, path: &str) -> Value {
        let (status, body) = self.call("GET", path, None).await;
        assert_eq!(status, 200, "GET {path}: {body}");
        body
    }

    async fn deploy(&self, app: &str, repo: &str, more: Value) -> String {
        let mut body = json!({ "app": app, "repo": repo, "start_command": "exec python3 -u app.py" });
        body.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        let (status, body) = self.call("POST", "/api/deployments", Some(body)).await;
        assert_eq!(status, 202, "{body}");
        body["deployment"]["id"].as_str().unwrap().to_string()
    }

    /// Wait for one of `statuses`; returns the deployment.
    async fn wait(&self, id: &str, statuses: &[&str]) -> Value {
        let path = format!("/api/deployments/{id}");
        until(&format!("{id} is {statuses:?}"), || async {
            Some(self.get(&path).await).filter(|d| statuses.contains(&d["status"].as_str().unwrap()))
        })
        .await
    }

    async fn deploy_live(&self, app: &str, repo: &str, more: Value) -> Value {
        let id = self.deploy(app, repo, more).await;
        let dep = self.wait(&id, &["running", "failed", "crashed", "stopped"]).await;
        assert_eq!(dep["status"], "running", "{:#?}", self.logs(&id).await);
        dep
    }

    async fn logs(&self, id: &str) -> Vec<String> {
        let rows = self.get(&format!("/api/deployments/{id}/logs?limit=5000")).await;
        rows.as_array().unwrap().iter().map(|r| r["message"].as_str().unwrap().to_string()).collect()
    }

    /// Fetch an app through the gateway.
    async fn visit(&self, path: &str) -> Result<String, String> {
        let res = self.http.get(self.url(path)).send().await.map_err(|e| e.to_string())?;
        let status = res.status();
        let text = res.text().await.map_err(|e| e.to_string())?;
        if status.is_success() { Ok(text) } else { Err(format!("{status}: {text}")) }
    }
}

impl Drop for Platform {
    fn drop(&mut self) {
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=test", "-c", "user.email=test@localhost", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// Commit everything in `dir`; returns the commit's id.
fn commit(dir: &Path, message: &str) -> String {
    if !dir.join(".git").exists() {
        git(dir, &["init", "-q", "-b", "main"]);
    }
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "--allow-empty", "--allow-empty-message", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}

fn spawn(port: u16, dir: &Path, args: &[String]) -> Child {
    Command::new(env!("CARGO_BIN_EXE_stratos"))
        .args(["serve", "--port", &port.to_string(), "--port-base", &(port + 1).to_string()])
        .args(["--restart-backoff-ms", "50", "--db"])
        .arg(dir.join("data/stratos.db"))
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("RUST_LOG", "error")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", format!("url.file://{}/github/.insteadOf", dir.display()))
        .env("GIT_CONFIG_VALUE_0", "https://github.com/")
        .env("GIT_ALLOW_PROTOCOL", "file")
        .stdin(Stdio::null())
        .spawn()
        .unwrap()
}

/// Poll until `check` returns something, for at most 20 seconds.
async fn until<T, F: std::future::Future<Output = Option<T>>>(what: &str, mut check: impl FnMut() -> F) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(value) = check().await {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn port_open(port: u16) -> bool {
    std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()
}

#[tokio::test]
async fn redeploying_and_rolling_back_drops_no_requests() {
    let p = Arc::new(Platform::start(&[]).await);
    let source = p.web_app("one");
    p.deploy_live("web", &source, json!({})).await;
    assert_eq!(p.visit("/run/web/prod/").await.unwrap(), "one");

    // Keep requests coming from several clients throughout.
    let (done, served) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)));
    let clients: Vec<_> = (0..4)
        .map(|_| {
            let (p, done, served) = (p.clone(), done.clone(), served.clone());
            tokio::spawn(async move {
                while !done.load(Ordering::Relaxed) {
                    let body = p.visit("/run/web/prod/").await.expect("a request failed during a deploy");
                    assert!(["one", "two", "three"].contains(&body.as_str()), "{body}");
                    served.fetch_add(1, Ordering::Relaxed);
                }
            })
        })
        .collect();

    p.web_app("two");
    let second = p.deploy_live("web", &source, json!({ "build_command": "sleep 0.3" })).await;
    assert_eq!(p.visit("/run/web/prod/").await.unwrap(), "two");
    p.web_app("three");
    p.deploy_live("web", &source, json!({})).await;
    assert_eq!(p.visit("/run/web/prod/").await.unwrap(), "three");

    // Each rollback goes one release further back, and doesn't build anything.
    let rollback = format!("/api/environments/{}/rollback", second["env_id"].as_str().unwrap());
    for expected in ["two", "one"] {
        let (status, dep) = p.call("POST", &rollback, None).await;
        assert_eq!(status, 202, "{dep}");
        let id = dep["id"].as_str().unwrap();
        p.wait(id, &["running"]).await;
        assert_eq!(p.visit("/run/web/prod/").await.unwrap(), expected);
        assert!(!p.logs(id).await.iter().any(|l| l.starts_with("building:")));
    }
    let (status, body) = p.call("POST", &rollback, None).await;
    assert_eq!((status, body["error"].as_str().unwrap()), (400, "there is no earlier release to roll back to"));

    done.store(true, Ordering::Relaxed);
    for client in clients {
        client.await.unwrap();
    }
    assert!(served.load(Ordering::Relaxed) > 100);
}

#[tokio::test]
async fn deploys_what_the_link_points_to() {
    let p = Platform::start(&[]).await;
    let web = |version| [("apps/web/app.py", WEB_APP), ("apps/web/version", version)];
    let repo = p.source("mono", &web("main"));
    let dir = p.repo("mono");
    git(&dir, &["checkout", "-q", "-b", "fix/login"]);
    p.source("mono", &web("branch"));
    git(&dir, &["checkout", "-q", "main"]);

    // As copied from the browser, without an app name.
    let link = format!("{repo}/tree/main/apps/web");
    let dep = p.deploy_live("", &link, json!({})).await;
    assert_eq!((&dep["app_name"], &dep["repo"], &dep["subdir"]), (&json!("web"), &json!(repo), &json!("apps/web")));
    assert_eq!((&dep["commit_sha"], &dep["commit_message"]), (&json!(git(&dir, &["rev-parse", "HEAD"])), &json!("main")));
    assert_eq!(p.visit("/run/web/prod/").await.unwrap(), "main");
    let release = p.dir.join("data/releases").join(dep["id"].as_str().unwrap());
    assert!(release.join("apps/web/app.py").is_file() && !release.join(".git").exists());

    // Any branch, tag or commit; and each deploy gets the newest one.
    let first = git(&dir, &["rev-parse", "HEAD"]);
    git(&dir, &["tag", "-m", "annotated", "v1"]);
    p.source("mono", &web("newer"));
    for (at, expected) in [("", "newer"), ("fix/login", "branch"), ("v1", "main"), ("main", "newer"), (&first, "main")] {
        p.deploy_live("web", &repo, json!({ "branch": at, "subdir": "apps/web" })).await;
        assert_eq!(p.visit("/run/web/prod/").await.unwrap(), expected, "at '{at}'");
    }

    // A name taken from the link must not replace somebody else's app.
    let other = p.source("web", &[("index.html", "")]);
    let (status, body) = p.call("POST", "/api/deployments", Some(json!({ "repo": other }))).await;
    assert!(status == 400 && body["error"].as_str().unwrap().contains("there already is an app 'web'"), "{body}");
    for bad in ["/etc", "./web", "file:///etc", "https://token@github.com/test/web", "git@github.com:test/web.git"] {
        assert_eq!(p.call("POST", "/api/deployments", Some(json!({ "app": "x", "repo": bad }))).await.0, 400, "{bad}");
    }

    // What can only be found out by fetching ends up in the log.
    let gone = repo.replace("mono", "gone");
    for (repo, more, reason) in [
        (&gone, json!({}), "could not fetch"),
        (&repo, json!({ "branch": "nope" }), "could not fetch"),
        (&repo, json!({ "subdir": "nope" }), "has no folder 'nope'"),
        (&repo, json!({ "start_command": "" }), "could not tell what kind of project"),
    ] {
        let id = p.deploy("web", repo, more).await;
        p.wait(&id, &["failed"]).await;
        let logs = p.logs(&id).await;
        assert!(logs.iter().any(|l| l.contains(reason)), "{logs:#?}");
        assert_eq!(p.visit("/run/web/prod/").await.unwrap(), "main");
    }
}

#[tokio::test]
async fn a_pruned_release_is_rebuilt_from_its_own_commit() {
    let p = Platform::start(&["--keep-releases", "1"]).await;
    let repo = p.web_app("one");
    let first = p.deploy_live("web", &repo, json!({})).await;
    for version in ["two", "three"] {
        p.web_app(version);
        p.deploy_live("web", &repo, json!({})).await;
    }
    let id = first["id"].as_str().unwrap();
    let release = p.dir.join("data/releases").join(id);
    until("the first release is pruned", || async { (!release.exists()).then_some(()) }).await;

    let (status, dep) = p.call("POST", &format!("/api/deployments/{id}/start"), None).await;
    assert_eq!(status, 200, "{dep}");
    let again = p.wait(dep["id"].as_str().unwrap(), &["running"]).await;
    assert_eq!(p.visit("/run/web/prod/").await.unwrap(), "one");
    assert_eq!(again["commit_sha"], first["commit_sha"]);
}

#[tokio::test]
async fn a_replaced_deployment_finishes_its_requests() {
    let p = Arc::new(Platform::start(&[]).await);
    let source = p.web_app("old");
    let old = p.deploy_live("web", &source, json!({ "start_command": "DELAY=1.5 exec python3 app.py" })).await;
    let slow = tokio::spawn({
        let p = p.clone();
        async move { p.visit("/run/web/prod/").await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    p.web_app("new");
    p.deploy_live("web", &source, json!({})).await;
    assert!(!slow.is_finished(), "the switch should have happened during the slow request");
    assert_eq!(p.visit("/run/web/prod/").await.unwrap(), "new");
    assert_eq!(slow.await.unwrap().unwrap(), "old");
    p.wait(old["id"].as_str().unwrap(), &["stopped"]).await;
}

#[tokio::test]
async fn a_failed_deploy_leaves_the_old_one_serving() {
    let p = Platform::start(&[]).await;
    let source = p.web_app("good");
    p.deploy_live("web", &source, json!({})).await;
    p.web_app("bad");

    for broken in [json!({ "build_command": "echo nope; exit 7" }), json!({ "start_command": "exit 1" })] {
        let id = p.deploy("web", &source, broken).await;
        p.wait(&id, &["failed", "crashed"]).await;
        assert_eq!(p.visit("/run/web/prod/").await.unwrap(), "good");
    }
    let releases = std::fs::read_dir(p.dir.join("data/releases")).unwrap().count();
    assert_eq!(releases, 2, "the failed build's checkout should be gone");
}

#[tokio::test]
async fn an_app_that_dies_on_boot_is_retried_then_marked_crashed() {
    let p = Platform::start(&[]).await;
    let source = p.source("dying", &[]);
    let id = p.deploy("dying", &source, json!({ "start_command": "echo last words; exit 3" })).await;
    let dep = p.wait(&id, &["crashed"]).await;
    assert_eq!(dep["restarts"], 3);
    let logs = p.logs(&id).await;
    assert_eq!(logs.iter().filter(|l| *l == "last words").count(), 4);
    assert!(logs.last().unwrap().contains("giving up after 3 restarts"), "{logs:#?}");
}

#[tokio::test]
async fn stopping_takes_the_whole_process_tree_down() {
    let p = Platform::start(&[]).await;
    let source = p.web_app("x");
    // Behind a wrapper that doesn't forward signals, as npm and shell scripts do.
    let wrapped = json!({ "start_command": "python3 app.py & wait; true" });
    let dep = p.deploy_live("tree", &source, wrapped).await;
    let port = dep["port"].as_u64().unwrap() as u16;
    assert!(port_open(port));
    let id = dep["id"].as_str().unwrap();
    let (status, _) = p.call("POST", &format!("/api/deployments/{id}/stop"), None).await;
    assert_eq!((status, port_open(port)), (200, false));
    assert_eq!(p.wait(id, &["stopped"]).await["status"], "stopped");
    assert!(p.visit("/run/tree/prod/").await.unwrap_err().starts_with("404"));

    // Also while it is still starting up.
    let id = p.deploy("tree", &source, json!({ "start_command": "touch started; sleep 60 & sleep 61; true" })).await;
    let release = p.dir.join("data/releases").join(&id);
    until("it has started", || async { release.join("started").exists().then_some(()) }).await;
    let begun = Instant::now();
    p.call("POST", &format!("/api/deployments/{id}/stop"), None).await;
    assert_eq!(p.wait(&id, &["stopped", "failed"]).await["status"], "stopped");
    assert!(begun.elapsed() < Duration::from_secs(4));
}

#[tokio::test]
async fn running_apps_survive_a_platform_restart() {
    let mut p = Platform::start(&[]).await;
    let source = p.web_app("still here");
    let kept = p.deploy_live("kept", &source, json!({})).await;
    let stopped = p.deploy_live("stopped", &source, json!({})).await;
    p.call("POST", &format!("/api/deployments/{}/stop", stopped["id"].as_str().unwrap()), None).await;
    std::fs::remove_dir_all(p.repo("web")).unwrap(); // the release doesn't need it

    p.terminate().await;
    assert!(!port_open(kept["port"].as_u64().unwrap() as u16), "the app outlived the platform");
    p.restart().await;

    p.wait(kept["id"].as_str().unwrap(), &["running"]).await;
    assert_eq!(p.visit("/run/kept/prod/").await.unwrap(), "still here");
    assert_eq!(p.get(&format!("/api/deployments/{}", stopped["id"].as_str().unwrap())).await["status"], "stopped");
}

#[tokio::test]
async fn concurrent_deploys_get_their_own_ports() {
    let p = Platform::start(&[]).await;
    let source = p.web_app("x");
    let names: Vec<String> = (0..8).map(|i| format!("app{i}")).collect();
    let deployed = futures::future::join_all(names.iter().map(|n| p.deploy_live(n, &source, json!({})))).await;
    let mut ports: Vec<u64> = deployed.iter().map(|d| d["port"].as_u64().unwrap()).collect();
    ports.sort_unstable();
    let expected: Vec<u64> = (0..8).map(|i| p.app_ports as u64 + i).collect();
    assert_eq!(ports, expected);

    // Racing into a single environment must leave exactly one of them.
    let ids = futures::future::join_all((0..5).map(|_| p.deploy("race", &source, json!({})))).await;
    until("one deployment is left", || async {
        let all = p.get("/api/deployments?app=race").await;
        let count = |s: &str| all.as_array().unwrap().iter().filter(|d| d["status"] == s).count();
        (count("running") == 1 && count("stopped") == ids.len() - 1).then_some(())
    })
    .await;
}

#[tokio::test]
async fn builds_take_turns_and_let_the_apps_go_first() {
    let p = Platform::start(&["--max-builds", "1"]).await;
    let source = p.web_app("x");
    let busy = p.dir.join("busy"); // mkdir fails if another build is in there
    let build = format!("mkdir {0} && sleep 0.3 && rmdir {0} && nice > build-nice", busy.display());
    let more = json!({ "build_command": build, "start_command": "nice > app-nice; exec python3 app.py" });
    let ids = futures::future::join_all((0..3).map(|i| p.deploy(["a", "b", "c"][i], &source, more.clone()))).await;
    // One that is cancelled while it waits must not hold up the others.
    let cancelled = p.deploy("d", &source, more.clone()).await;
    p.call("POST", &format!("/api/deployments/{cancelled}/stop"), None).await;
    p.wait(&cancelled, &["stopped"]).await;
    for id in &ids {
        let dep = p.wait(id, &["running", "failed"]).await;
        assert_eq!(dep["status"], "running", "{:#?}", p.logs(id).await);
        let read = |file| std::fs::read_to_string(p.dir.join("data/releases").join(id).join(file)).unwrap();
        let (build, app): (i32, i32) = (read("build-nice").trim().parse().unwrap(), read("app-nice").trim().parse().unwrap());
        assert_eq!(build, (app + 10).min(19));
    }
}

#[tokio::test]
async fn logs_are_complete_ordered_and_streamed() {
    let p = Platform::start(&[]).await;
    let script = r#"
import sys, time
out = sys.stdout.buffer
out.write(b"not utf-8: \xff\n"); out.write(b"x" * 20000 + b"\n")
for i in range(3000): out.write(b"line %d\n" % i)
out.flush(); time.sleep(1); print("no newline at the end", end="")
"#;
    let source = p.source("chatty", &[("app.py", script)]);
    let id = p.deploy("chatty", &source, json!({})).await;

    // A tail opened halfway through, resumed after a dropped connection.
    let mut seen: Vec<(i64, String)> = Vec::new();
    for stop_after in [1000, usize::MAX] {
        let mut req = p.http.get(p.url(&format!("/api/deployments/{id}/logs/stream?tail=5000")));
        if let Some((last, _)) = seen.last() {
            req = req.header("Last-Event-ID", last.to_string());
        }
        let mut res = req.send().await.unwrap();
        let (mut text, mut events) = (String::new(), 0);
        'stream: while let Some(chunk) = res.chunk().await.unwrap() {
            text.push_str(std::str::from_utf8(&chunk).unwrap());
            while let Some(end) = text.find("\n\n") {
                let event: String = text.drain(..end + 2).collect();
                let Some(data) = event.lines().find_map(|l| l.strip_prefix("data: ")) else { continue };
                let row: Value = serde_json::from_str(data).unwrap();
                seen.push((row["id"].as_i64().unwrap(), row["message"].as_str().unwrap().to_string()));
                events += 1;
                if events == stop_after || seen.last().unwrap().1 == "app exited cleanly" {
                    break 'stream;
                }
            }
        }
    }
    assert!(seen.windows(2).all(|w| w[0].0 < w[1].0), "out of order or repeated");
    let messages: Vec<String> = seen.into_iter().map(|(_, m)| m).collect();
    assert_eq!(messages, p.logs(&id).await, "the stream and the stored log differ");

    let lines: Vec<&String> = messages.iter().filter(|m| m.starts_with("line ")).collect();
    assert_eq!(lines.len(), 3000);
    assert!(lines.iter().enumerate().all(|(i, l)| **l == format!("line {i}")));
    assert!(messages.contains(&"not utf-8: \u{fffd}".to_string()));
    assert!(messages.contains(&"no newline at the end".to_string()));
    let long: Vec<usize> = messages.iter().filter(|m| m.starts_with("xx")).map(|m| m.len()).collect();
    assert_eq!((long.iter().sum::<usize>(), long.len()), (20000, 3), "a long line is wrapped, not dropped");
}

#[tokio::test]
async fn the_api_key_guards_the_api_and_stays_out_of_the_apps() {
    let p = Platform::start(&["--api-key", "s3cret", "--demo"]).await;
    // Demo mode: anyone may look, nobody without the key may touch or see variables.
    let service = until("the example is up", || async {
        let overview = p.get("/api/overview").await;
        assert_eq!(overview["can_write"], false);
        overview["services"].as_array().unwrap().iter().find(|s| !s["serving"].is_null()).cloned()
    })
    .await;
    let env = service["env_id"].as_str().unwrap();
    for (method, path) in [
        ("GET", format!("/api/environments/{env}/vars")),
        ("POST", format!("/api/environments/{env}/rollback")),
        ("POST", "/api/deployments".to_string()),
        ("DELETE", format!("/api/apps/{}", service["app_id"].as_str().unwrap())),
    ] {
        assert_eq!(p.call(method, &path, None).await.0, 401, "{method} {path}");
    }
    let pid = service["serving"]["pid"].as_u64().unwrap();
    let environ = std::fs::read_to_string(format!("/proc/{pid}/environ")).unwrap();
    assert!(environ.contains("STRATOS_DEPLOYMENT_ID=") && !environ.contains("s3cret"));

    let locked = Platform::start(&["--api-key", "s3cret"]).await;
    assert_eq!(locked.call("GET", "/api/overview", None).await.0, 401);
    assert_eq!(locked.call("GET", "/api/health", None).await.0, 200);
    let res = locked.http.get(locked.url("/api/overview")).header("X-API-Key", "s3cret").send().await.unwrap();
    assert_eq!(res.json::<Value>().await.unwrap()["can_write"], true);
}

#[tokio::test]
async fn metrics_cover_the_real_app_and_its_traffic() {
    let p = Platform::start(&[]).await;
    let hungry = format!("ballast = bytearray(80 * 1024 * 1024)\n{WEB_APP}");
    let source = p.source("hungry", &[("app.py", hungry.as_str()), ("version", "x")]);
    // The app is a grandchild of the process Stratos spawns.
    let dep = p.deploy_live("hungry", &source, json!({ "start_command": "sh -c 'python3 app.py; true'; true" })).await;
    for _ in 0..20 {
        p.visit("/run/hungry/prod/").await.unwrap();
    }
    let path = format!("/api/environments/{}/metrics?seconds=60", dep["env_id"].as_str().unwrap());
    let rows = until("traffic has been sampled", || async {
        let rows = p.get(&path).await.as_array().unwrap().clone();
        let requests: i64 = rows.iter().map(|r| r["requests"].as_i64().unwrap()).sum();
        (requests == 20).then_some(rows)
    })
    .await;
    assert!(rows.iter().any(|r| r["mem_mb"].as_f64().unwrap() > 80.0), "{rows:?}");
    assert!(rows.iter().any(|r| r["p95_ms"].as_f64().is_some_and(|ms| ms > 0.0)), "{rows:?}");
}

#[tokio::test]
async fn the_gateway_routes_by_host_and_by_path() {
    use std::io::{Read, Write};
    // Speaks raw HTTP: reports the request head, redirects, or upgrades to an echo.
    let app = r#"
import os, socket, threading
def serve(c):
    head = b""
    while b"\r\n\r\n" not in head: head += c.recv(4096)
    path = head.split()[1]
    if b"upgrade: echo" in head.lower():
        c.sendall(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\r\n")
        while data := c.recv(100): c.sendall(b"echo " + data)
    elif path == b"/old": c.sendall(b"HTTP/1.1 302 Found\r\nLocation: /new\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
    else: c.sendall(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: %d\r\n\r\n" % len(head) + head)
    c.close()
s = socket.create_server(("127.0.0.1", int(os.environ["PORT"])))
while True: threading.Thread(target=serve, args=(s.accept()[0],), daemon=True).start()
"#;
    let p = Platform::start(&[]).await;
    let source = p.source("raw", &[("app.py", app)]);
    p.deploy_live("Raw", &source, json!({})).await;
    p.deploy_live("Raw", &source, json!({ "env": "staging" })).await;
    let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
    let fetch = |path: &str, host: &str| http.get(p.url(path)).header("Host", host).send();

    // By host the app is a site of its own, API paths included; prod has the short name.
    for host in ["raw.localhost", "raw--staging.localhost:7100"] {
        let res = fetch("/api/a%2Fb?q=1", host).await.unwrap();
        assert!(!res.headers().contains_key("content-security-policy"));
        let head = res.text().await.unwrap().to_lowercase();
        assert!(head.starts_with("get /api/a%2fb?q=1 http/1.1"), "{head}");
        assert!(head.contains(&format!("host: {host}")) && head.contains("x-forwarded-for: 127.0.0.1"), "{head}");
    }
    assert_eq!(fetch("/api/health", "other.localhost").await.unwrap().status(), 404);

    // By path it shares our origin, so it is sandboxed, and its redirects stay inside it.
    let local = format!("127.0.0.1:{}", p.port);
    let res = fetch("/run/Raw/prod/x/y?z=/", &local).await.unwrap();
    let csp = res.headers()["content-security-policy"].to_str().unwrap().to_string();
    assert!(csp.starts_with("sandbox ") && !csp.contains("allow-same-origin"), "{csp}");
    let head = res.text().await.unwrap().to_lowercase();
    assert!(head.starts_with("get /x/y?z=/ http/1.1") && head.contains("x-forwarded-prefix: /run/raw/prod"), "{head}");
    assert_eq!(fetch("/run/Raw/prod/old", &local).await.unwrap().headers()["location"], "/run/Raw/prod/new");
    assert_eq!(fetch("/run/Raw/prod?a=b", &local).await.unwrap().headers()["location"], "/run/Raw/prod/?a=b");

    // Upgraded connections (WebSocket) are piped through.
    let port = p.port;
    let echoed = tokio::task::spawn_blocking(move || {
        let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        c.write_all(b"GET / HTTP/1.1\r\nHost: raw.localhost\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\r\n").unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            c.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        assert!(head.starts_with(b"HTTP/1.1 101"));
        c.write_all(b"hi").unwrap();
        let mut reply = [0; 7];
        c.read_exact(&mut reply).unwrap();
        reply
    });
    assert_eq!(&echoed.await.unwrap(), b"echo hi");
}

#[tokio::test]
async fn the_gateway_adds_no_noticeable_latency() {
    use std::io::{Read, Write};
    // A chunked response, as Node sends, goes out in several small writes.
    let app = r#"
import http.server, os
class H(http.server.BaseHTTPRequestHandler):
    protocol_version, disable_nagle_algorithm = "HTTP/1.1", True
    def do_GET(self):
        self.send_response(200); self.send_header("Transfer-Encoding", "chunked"); self.end_headers()
        self.wfile.write(b"1\r\nx\r\n"); self.wfile.write(b"0\r\n\r\n")
    def log_message(self, *a): pass
http.server.ThreadingHTTPServer(("127.0.0.1", int(os.environ["PORT"])), H).serve_forever()
"#;
    let p = Platform::start(&[]).await;
    let source = p.source("chunked", &[("app.py", app)]);
    p.deploy_live("web", &source, json!({})).await;
    let port = p.port;
    // One keep-alive connection with default socket options, where 40 ms per
    // request of delayed ACKs would show.
    let median = tokio::task::spawn_blocking(move || {
        let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut times: Vec<Duration> = (0..51)
            .map(|_| {
                let begun = Instant::now();
                c.write_all(b"GET /run/web/prod/ HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
                let (mut reply, mut chunk) = (Vec::new(), [0; 1024]);
                while !reply.ends_with(b"\r\n0\r\n\r\n") {
                    let n = c.read(&mut chunk).unwrap();
                    assert!(n > 0, "connection closed");
                    reply.extend_from_slice(&chunk[..n]);
                }
                begun.elapsed()
            })
            .collect();
        times.sort();
        times[25]
    });
    let median = median.await.unwrap();
    assert!(median < Duration::from_millis(20), "median {median:?}");
}

#[tokio::test]
async fn browsers_get_the_dashboard_and_other_clients_the_index() {
    let p = Platform::start(&[]).await;
    assert_eq!(p.get("/").await["name"], "stratos");
    let page = p.http.get(p.url("/")).header("Accept", "text/html,*/*").send().await.unwrap();
    assert!(page.headers()["content-security-policy"].to_str().unwrap().contains("script-src 'self'"));
    let html = page.text().await.unwrap();
    for asset in ["/assets/app.css", "/assets/app.js"] {
        assert!(html.contains(asset));
        let first = p.http.get(p.url(asset)).send().await.unwrap();
        assert_eq!(first.status(), 200);
        let again = p.http.get(p.url(asset)).header("If-None-Match", &first.headers()["etag"]).send().await.unwrap();
        assert_eq!(again.status(), 304);
    }
}
