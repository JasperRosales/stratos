//! `stratos serve`: start-up and orderly shutdown.

use crate::config::{Config, ServeArgs};
use crate::deploy::{runner, sandbox};
use crate::state::AppState;
use crate::{api, backup, db, monitor, state};
use anyhow::Context;
use axum::serve::ListenerExt;
use std::future::IntoFuture;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::signal::unix::{signal, SignalKind};

pub async fn run(args: ServeArgs) -> anyhow::Result<()> {
    let addr = SocketAddr::from((args.bind, args.port));
    let cfg = Config::from_args(args)?;

    // Before touching the database: if another Stratos is already running here, we
    // must not mistake its apps for leftovers and kill them.
    let listener = tokio::net::TcpListener::bind(addr).await.with_context(|| format!("listening on {addr}"))?;

    let pool = db::connect(&cfg).await?;
    let st = state::new(pool, cfg).await?;
    if st.cfg.api_key.is_none() && !addr.ip().is_loopback() {
        tracing::warn!("listening on {addr} without an API key: anyone who can reach it can run commands here");
    }

    if st.cfg.sandbox.is_none() {
        let why = if sandbox::supported() { "--no-sandbox" } else { "this system has no Landlock" };
        tracing::warn!("apps are not isolated ({why}): each can read the settings of all others; deploy only code you trust");
    } else if let Some(why) = sandbox::loophole() {
        tracing::warn!("a malicious app could get around its isolation: {why}");
    }

    let resume = runner::reconcile_at_boot(&st).await;
    tokio::spawn(monitor::health_loop(st.clone()));
    tokio::spawn(monitor::metrics_loop(st.clone()));
    tokio::spawn(monitor::prune_loop(st.clone()));

    // Without this, Nagle's algorithm and delayed ACKs add 40 ms to every proxied response
    // whose headers and body are written separately.
    let listener = listener.tap_io(|socket| {
        let _ = socket.set_nodelay(true);
    });
    let app = api::routes(st.clone()).into_make_service_with_connect_info::<SocketAddr>();
    let server = axum::serve(listener, app).with_graceful_shutdown(st.shutdown.clone().cancelled_owned());
    let mut server = tokio::spawn(server.into_future());
    tracing::info!("stratos listening on http://{addr} (dashboard and API)");
    tracing::info!("app port range starts at {}", st.cfg.public_port());

    for dep in resume {
        relaunch(&st, dep).await;
    }
    tokio::spawn(backup::run(st.clone()));

    tokio::select! {
        result = &mut server => return Ok(result??),
        _ = stop_signal()? => {}
    }

    // Remember what is running, refuse new work, let the apps finish, then leave.
    tracing::info!("shutting down; stopping all deployments");
    runner::mark_for_resume(&st).await;
    let settings = backup::snapshot(&st).await.ok();
    st.shutdown.cancel();
    tokio::select! {
        _ = futures::future::join(runner::stop_all(&st), backup::finish(&st, settings)) => {}
        _ = stop_signal()? => tracing::warn!("second signal; not waiting any longer"),
    }
    st.logs.flush().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    st.db.close().await;
    Ok(())
}

/// Bring a deployment back under its own id, from the release it already has.
async fn relaunch(st: &AppState, dep: crate::models::Deployment) {
    let names: Result<(String, String), _> =
        sqlx::query_as("SELECT a.name, e.name FROM environments e JOIN apps a ON a.id = e.app_id WHERE e.id = ?")
            .bind(&dep.env_id)
            .fetch_one(&st.db)
            .await;
    if let Ok((app, env)) = names {
        runner::set_status(st, &dep.id, "queued").await;
        runner::launch(st, dep, &app, &env);
    }
}

/// Ctrl-C, or the SIGTERM that Docker, systemd and Render send.
fn stop_signal() -> anyhow::Result<impl std::future::Future<Output = ()>> {
    let (mut int, mut term) = (signal(SignalKind::interrupt())?, signal(SignalKind::terminate())?);
    Ok(async move {
        tokio::select! {
            _ = int.recv() => {}
            _ = term.recv() => {}
        }
    })
}
