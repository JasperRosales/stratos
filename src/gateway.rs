//! Reverse proxy that gives every environment one stable address, whichever
//! deployment is behind it:
//!
//! * `http://<app>.<domain>/` for `prod`, `http://<app>--<env>.<domain>/` otherwise
//! * `/run/<app>/<env>/` on the Stratos server itself, for hosts without wildcard DNS
//!
//! Switching a route is a single map insert, and each route counts the requests
//! in flight, so a new deployment can take over before the old one is drained
//! and stopped.

use crate::models::Address;
use crate::state::AppState;
use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::uri::{Authority, PathAndQuery, Scheme};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, Version};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use dashmap::DashMap;
use hyper::body::{Frame, Incoming, SizeHint};
use hyper_util::client::legacy::{connect::HttpConnector, Client};
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

/// Apps on `/run/...` share an origin with the dashboard, so their pages run
/// sandboxed: without `allow-same-origin` they can't read its stored API key.
/// Apps on their own hostname are a separate origin and aren't restricted.
const SANDBOX: &str = "sandbox allow-scripts allow-forms allow-modals allow-popups \
                       allow-popups-to-escape-sandbox allow-downloads";

pub struct Gateway {
    /// "app/env" and "host-label." -> route. The keys can't clash: names contain neither '/' nor '.'
    routes: DashMap<String, Arc<Route>>,
    client: Client<HttpConnector, Body>,
}

impl Gateway {
    pub fn new() -> Self {
        let mut connector = HttpConnector::new();
        connector.set_nodelay(true);
        connector.set_connect_timeout(Some(Duration::from_secs(3)));
        let client = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(30))
            .build(connector);
        Self { routes: DashMap::new(), client }
    }

    /// Send an environment's traffic to `route`, atomically replacing the previous one.
    pub fn publish(&self, app: &str, env: &str, route: Arc<Route>) {
        // Two environments can want the same hostname (app "a--b" and env "b" of app "a").
        // The first keeps it; the other is still reachable by path.
        let label = format!("{}.", host_label(app, env));
        let taken = self.routes.get(&label).is_some_and(|r| r.env_id != route.env_id);
        if !taken {
            self.routes.insert(label, route.clone());
        }
        self.routes.insert(format!("{app}/{env}"), route);
    }

    /// Stop routing to a deployment, unless another one has already taken over.
    pub fn withdraw(&self, deployment_id: &str) {
        self.routes.retain(|_, r| r.deployment_id != deployment_id);
    }

    /// The deployment receiving an environment's traffic. While an old one is
    /// still finishing its last requests, that is already the new one.
    pub fn serving(&self, env_id: &str) -> Option<String> {
        self.routes.iter().find(|r| r.env_id == env_id).map(|r| r.deployment_id.clone())
    }

    /// Does the app on `port` react to a request? Any answer will do, even an error.
    pub async fn answers(&self, port: u16, timeout: Duration) -> bool {
        let req = Request::builder()
            .method(Method::HEAD)
            .uri(format!("http://127.0.0.1:{port}/"))
            .header(header::USER_AGENT, "stratos-health-check")
            .body(Body::empty())
            .expect("a valid request");
        tokio::time::timeout(timeout, self.client.request(req)).await.is_ok()
    }

    /// Look up a route and count a request on it.
    fn enter(&self, key: &str) -> Option<InFlight> {
        loop {
            let route = self.routes.get(key)?.clone();
            route.in_flight.fetch_add(1, Ordering::SeqCst);
            let guard = InFlight(route);
            // If the route was switched before we were counted, the old deployment
            // may already look drained. Take the new one instead.
            if self.routes.get(key).is_some_and(|r| Arc::ptr_eq(&r, &guard.0)) {
                return Some(guard);
            }
        }
    }
}

/// One deployment's place behind the gateway, with its traffic statistics.
#[derive(Debug)]
pub struct Route {
    pub deployment_id: String,
    pub env_id: String,
    port: u16,
    in_flight: AtomicUsize,
    stats: Stats,
    /// When it last gave a sign of life, by `clock`
    answered_at: AtomicU64,
    /// Since when it hasn't. Outdated once it answers again
    doubted_at: AtomicU64,
}

/// Milliseconds since the first call.
fn clock() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

impl Route {
    pub fn new(deployment_id: &str, env_id: &str, port: u16) -> Arc<Self> {
        Arc::new(Self {
            deployment_id: deployment_id.to_string(),
            env_id: env_id.to_string(),
            port,
            in_flight: AtomicUsize::new(0),
            stats: Stats::new(),
            answered_at: AtomicU64::new(clock()),
            doubted_at: AtomicU64::new(0),
        })
    }

    pub fn answered(&self) {
        self.answered_at.store(clock(), Ordering::Relaxed);
    }

    /// No answer came for something asked `ago`.
    pub fn doubt(&self, ago: Duration) {
        if self.silent_for().is_none() {
            self.doubted_at.store(clock().saturating_sub(ago.as_millis() as u64), Ordering::Relaxed);
        }
    }

    pub fn answered_within(&self, period: Duration) -> bool {
        clock() - self.answered_at.load(Ordering::Relaxed).min(clock()) < period.as_millis() as u64
    }

    /// How long it has left everything unanswered; None if it is fine, as far as we know.
    pub fn silent_for(&self) -> Option<Duration> {
        let (answered, doubted) = (self.answered_at.load(Ordering::Relaxed), self.doubted_at.load(Ordering::Relaxed));
        (doubted > answered).then(|| Duration::from_millis(clock().saturating_sub(doubted)))
    }

    /// Wait for requests in flight to finish. Returns how many were still open at the deadline.
    pub async fn drained(&self, timeout: Duration) -> usize {
        let deadline = Instant::now() + timeout;
        loop {
            let open = self.in_flight.load(Ordering::SeqCst);
            if open == 0 || Instant::now() >= deadline {
                return open;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// Traffic since the previous call.
    pub fn take_stats(&self) -> Traffic {
        self.stats.take()
    }
}

/// Counts as in flight until dropped, i.e. until the response body has been sent.
struct InFlight(Arc<Route>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct Traffic {
    pub requests: i64,
    pub errors: i64,
    pub p95_ms: Option<f64>,
}

/// Lock-free request counters and a latency histogram with two buckets per
/// doubling, from 1 µs to 16 s, so a percentile is within about 20%.
#[derive(Debug)]
struct Stats {
    errors: AtomicU64,
    latency: [AtomicU64; 48],
}

impl Stats {
    fn new() -> Self {
        Self { errors: AtomicU64::new(0), latency: [const { AtomicU64::new(0) }; 48] }
    }

    fn record(&self, status: StatusCode, elapsed: Duration) {
        if status.is_server_error() {
            self.errors.fetch_add(1, Ordering::Relaxed);
        }
        let micros = elapsed.as_micros().max(1) as f64;
        self.latency[((micros.log2() * 2.0) as usize).min(47)].fetch_add(1, Ordering::Relaxed);
    }

    fn take(&self) -> Traffic {
        let counts: Vec<u64> = self.latency.iter().map(|n| n.swap(0, Ordering::Relaxed)).collect();
        let requests: u64 = counts.iter().sum();
        let rank = (requests as f64 * 0.95).ceil() as u64;
        let mut seen = 0;
        let p95 = counts.iter().position(|n| {
            seen += n;
            seen >= rank
        });
        Traffic {
            requests: requests as i64,
            errors: self.errors.swap(0, Ordering::Relaxed) as i64,
            // Middle of the bucket, in milliseconds.
            p95_ms: p95.filter(|_| requests > 0).map(|i| 2f64.powf((i as f64 + 0.5) / 2.0) / 1000.0),
        }
    }
}

/// Hostname label of an environment; `prod` gets the bare app name.
fn host_label(app: &str, env: &str) -> String {
    match env {
        "prod" => app.to_ascii_lowercase(),
        _ => format!("{app}--{env}").to_ascii_lowercase(),
    }
}

pub fn address(app: &str, env: &str, domain: &str) -> Address {
    Address { host: format!("{}.{domain}", host_label(app, env)), path: format!("/run/{app}/{env}/") }
}

/// Middleware in front of everything else: requests for `<label>.<domain>` go to
/// that app; all other hosts reach the API and the dashboard.
pub async fn by_host(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let host = req.uri().host().or_else(|| {
        let host = req.headers().get(header::HOST)?.to_str().ok()?;
        Some(host.rsplit_once(':').map_or(host, |(name, _port)| name))
    });
    let label = host.and_then(|h| {
        let h = h.to_ascii_lowercase();
        let label = h.strip_suffix(&state.cfg.domain)?;
        (label.len() > 1 && label.ends_with('.')).then(|| label.to_string())
    });
    match label {
        Some(label) => {
            let path = req.uri().path_and_query().map_or("/", |p| p.as_str()).to_string();
            forward(&state, &label, req, &path, None).await
        }
        None => next.run(req).await,
    }
}

/// /run/{app}/{env} -> /run/{app}/{env}/, so relative links in the app resolve.
pub async fn add_slash(req: Request) -> Redirect {
    let query = req.uri().query().map(|q| format!("?{q}")).unwrap_or_default();
    Redirect::permanent(&format!("{}/{query}", req.uri().path()))
}

/// /run/{app}/{env}/{rest}
pub async fn by_path(State(state): State<AppState>, Path(params): Path<Vec<(String, String)>>, req: Request) -> Response {
    let (app, env) = (&params[0].1, &params[1].1);
    // Cut the prefix off the raw URI: the extracted parameters are percent-decoded.
    let full = req.uri().path_and_query().map_or("/", |p| p.as_str());
    let split = full.match_indices('/').nth(3).map_or(full.len(), |(i, _)| i);
    let (prefix, path) = (full[..split].to_string(), full[split..].to_string());

    let mut res = forward(&state, &format!("{app}/{env}"), req, &path, Some(&prefix)).await;
    let headers = res.headers_mut();
    headers.append(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(SANDBOX));
    // An app redirecting to "/login" means its own root, not ours.
    let location = headers.get(header::LOCATION).and_then(|v| v.to_str().ok()).map(str::to_string);
    if let Some(to) = location.filter(|to| to.starts_with('/') && !to.starts_with("//")) {
        if !to.starts_with(&format!("{prefix}/")) {
            set(headers, "location", &format!("{prefix}{to}"));
        }
    }
    res
}

async fn forward(state: &AppState, key: &str, mut req: Request, path: &str, prefix: Option<&str>) -> Response {
    let Some(guard) = state.gateway.enter(key) else {
        return error(StatusCode::NOT_FOUND, "Nothing is deployed at this address.");
    };
    let started = Instant::now();

    let mut uri = axum::http::uri::Parts::default();
    uri.scheme = Some(Scheme::HTTP);
    uri.authority = Authority::try_from(format!("127.0.0.1:{}", guard.0.port)).ok();
    uri.path_and_query = PathAndQuery::try_from(path).ok();
    let Ok(uri) = Uri::from_parts(uri) else {
        return error(StatusCode::BAD_REQUEST, "Invalid request path.");
    };
    *req.uri_mut() = uri;
    *req.version_mut() = Version::HTTP_11;

    let client_ip = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip().to_string());
    let upgrade = upgrade_protocol(req.headers());
    let headers = req.headers_mut();
    strip_hop_by_hop(headers);
    if let Some(ip) = client_ip {
        // Extend the chain a proxy in front of us may have started.
        let chain = match headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
            Some(before) => format!("{before}, {ip}"),
            None => ip,
        };
        set(headers, "x-forwarded-for", &chain);
    }
    if !headers.contains_key("x-forwarded-proto") {
        set(headers, "x-forwarded-proto", "http");
    }
    if let Some(host) = headers.get(header::HOST).cloned() {
        headers.entry("x-forwarded-host").or_insert(host);
    }
    if let Some(prefix) = prefix {
        set(headers, "x-forwarded-prefix", prefix);
    }
    if let Some(protocol) = &upgrade {
        headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        headers.insert(header::UPGRADE, protocol.clone());
    }
    let client_side = upgrade.is_some().then(|| hyper::upgrade::on(&mut req));

    // The app's time starts when it has the request: a large upload may take longer than an answer.
    let mut waiting_since = started;
    let progress = (!req.body().is_end_stream()).then(|| Arc::new(AtomicU64::new(clock())));
    if let Some(progress) = &progress {
        let progress = progress.clone();
        req = req.map(|body| Body::new(Upload { body, progress }));
    }
    let mut answer = std::pin::pin!(state.gateway.client.request(req));
    let answer = loop {
        if let Ok(answer) = tokio::time::timeout_at((waiting_since + state.cfg.response_timeout).into(), &mut answer).await {
            break Some(answer);
        }
        let idle = progress.as_ref().map(|p| Duration::from_millis(clock().saturating_sub(p.load(Ordering::Relaxed))));
        match idle.filter(|idle| *idle < state.cfg.response_timeout) {
            Some(idle) => waiting_since = Instant::now() - idle,
            None => break None,
        }
    };
    let Some(answer) = answer else {
        guard.0.stats.record(StatusCode::GATEWAY_TIMEOUT, started.elapsed());
        guard.0.doubt(state.cfg.response_timeout);
        return error(StatusCode::GATEWAY_TIMEOUT, "The app took too long to answer.");
    };
    let mut res = match answer {
        Ok(res) => res,
        Err(e) => {
            tracing::debug!(error = %e, deployment = %guard.0.deployment_id, "upstream request failed");
            guard.0.stats.record(StatusCode::BAD_GATEWAY, started.elapsed());
            return error(StatusCode::BAD_GATEWAY, "The app is not responding. It may be restarting.");
        }
    };
    guard.0.stats.record(res.status(), started.elapsed());
    guard.0.answered();

    // WebSocket and friends: answer 101, then pipe the two raw connections together.
    if let (StatusCode::SWITCHING_PROTOCOLS, Some(client_side)) = (res.status(), client_side) {
        let app_side = hyper::upgrade::on(&mut res);
        tokio::spawn(async move {
            let _guard = guard;
            if let (Ok(a), Ok(b)) = tokio::join!(client_side, app_side) {
                let _ = tokio::io::copy_bidirectional(&mut TokioIo::new(a), &mut TokioIo::new(b)).await;
            }
        });
        return res.map(|_| Body::empty());
    }

    strip_hop_by_hop(res.headers_mut());
    res.map(|body| Body::new(Tracked { body, _guard: guard }))
}

/// The requested protocol, if this is a genuine `Connection: upgrade` request.
fn upgrade_protocol(headers: &HeaderMap) -> Option<HeaderValue> {
    let asked = connection_tokens(headers).any(|t| t.eq_ignore_ascii_case("upgrade"));
    asked.then(|| headers.get(header::UPGRADE).cloned()).flatten()
}

fn connection_tokens(headers: &HeaderMap) -> impl Iterator<Item = &str> {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
}

/// Remove the headers that describe one connection rather than the message (RFC 9110 §7.6.1).
fn strip_hop_by_hop(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = connection_tokens(headers).filter_map(|t| t.parse().ok()).collect();
    for name in named {
        headers.remove(name);
    }
    for name in ["connection", "keep-alive", "proxy-connection", "te", "trailer", "transfer-encoding", "upgrade"] {
        headers.remove(name);
    }
}

fn set(headers: &mut HeaderMap, name: &'static str, value: &str) {
    if let Ok(value) = HeaderValue::from_str(value) {
        headers.insert(name, value);
    }
}

fn error(status: StatusCode, message: &'static str) -> Response {
    let mut res = (status, [(header::CACHE_CONTROL, "no-store")], format!("{message}\n")).into_response();
    if status == StatusCode::BAD_GATEWAY {
        res.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    }
    res
}

/// Response body that keeps its request counted as in flight until fully sent.
struct Tracked {
    body: Incoming,
    _guard: InFlight,
}

impl HttpBody for Tracked {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }
    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// Request body that notes when the app last accepted some of it.
struct Upload {
    body: Body,
    progress: Arc<AtomicU64>,
}

impl HttpBody for Upload {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let frame = Pin::new(&mut self.body).poll_frame(cx);
        if frame.is_ready() {
            self.progress.store(clock(), Ordering::Relaxed);
        }
        frame
    }
    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishes_switches_and_withdraws() {
        let gw = Gateway::new();
        let (old, new) = (Route::new("d1", "e1", 1), Route::new("d2", "e1", 2));
        gw.publish("Shop", "prod", old.clone());
        let request = gw.enter("shop.").expect("routed by host");
        gw.publish("Shop", "prod", new);

        assert_eq!(gw.enter("Shop/prod").unwrap().0.deployment_id, "d2");
        assert_eq!(gw.serving("e1").as_deref(), Some("d2"));
        assert_eq!(old.in_flight.load(Ordering::SeqCst), 1);
        drop(request);
        assert_eq!(old.in_flight.load(Ordering::SeqCst), 0);

        gw.withdraw("d1"); // already replaced: must not take d2 down
        assert!(gw.enter("shop.").is_some());
        gw.withdraw("d2");
        assert!(gw.enter("shop.").is_none() && gw.enter("Shop/prod").is_none());
    }

    #[test]
    fn hostname_clash_keeps_the_first_owner() {
        let gw = Gateway::new();
        gw.publish("a", "b", Route::new("d1", "e1", 1));
        gw.publish("a--b", "prod", Route::new("d2", "e2", 2));
        assert_eq!(gw.enter("a--b.").unwrap().0.deployment_id, "d1");
        assert_eq!(gw.enter("a--b/prod").unwrap().0.deployment_id, "d2");
    }

    #[test]
    fn silence_ends_with_an_answer() {
        clock();
        std::thread::sleep(Duration::from_millis(20));
        let route = Route::new("d1", "e1", 1);
        assert!(route.answered_within(Duration::from_secs(1)) && route.silent_for().is_none());
        route.doubt(Duration::from_millis(15)); // it has answered something else since
        assert!(route.silent_for().is_none());
        std::thread::sleep(Duration::from_millis(20));
        route.doubt(Duration::from_millis(5));
        assert!(route.silent_for().is_some_and(|silent| silent >= Duration::from_millis(5)));
        std::thread::sleep(Duration::from_millis(10));
        route.doubt(Duration::ZERO); // it is still the same silence
        assert!(route.silent_for().is_some_and(|silent| silent >= Duration::from_millis(15)));
        route.answered();
        assert!(route.silent_for().is_none());
    }

    #[test]
    fn percentile_and_reset() {
        let stats = Stats::new();
        assert_eq!(stats.take(), Traffic::default());
        for _ in 0..98 {
            stats.record(StatusCode::OK, Duration::from_millis(2));
        }
        stats.record(StatusCode::BAD_GATEWAY, Duration::from_secs(60));
        let t = stats.take();
        assert_eq!((t.requests, t.errors), (99, 1));
        let p95 = t.p95_ms.unwrap();
        assert!((1.6..2.4).contains(&p95), "{p95}");
        assert_eq!(stats.take().requests, 0);
    }

    #[test]
    fn hop_by_hop_headers_are_removed() {
        let mut h = HeaderMap::new();
        h.insert("connection", HeaderValue::from_static("keep-alive, X-Private"));
        h.insert("x-private", HeaderValue::from_static("1"));
        h.insert("transfer-encoding", HeaderValue::from_static("chunked"));
        h.insert("accept", HeaderValue::from_static("*/*"));
        strip_hop_by_hop(&mut h);
        assert_eq!(h.keys().map(|k| k.as_str()).collect::<Vec<_>>(), ["accept"]);
    }
}
