use crate::state::AppState;
use serde::Serialize;

/// A single log event, persisted in SQLite and fanned out to SSE subscribers.
#[derive(Debug, Clone, Serialize)]
pub struct LogEvent {
    pub deployment_id: String,
    pub stream: String, // stdout | stderr | build | system
    pub message: String,
    pub ts: String,
}

/// Append a log line to the database and broadcast it to live subscribers.
pub async fn append(state: &AppState, deployment_id: &str, stream: &str, message: &str) {
    let ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let ev = LogEvent {
        deployment_id: deployment_id.to_string(),
        stream: stream.to_string(),
        message: message.to_string(),
        ts,
    };
    let _ = state.log_tx.send(ev); // Err just means no live subscribers
    let res = sqlx::query("INSERT INTO logs (deployment_id, stream, message, ts) VALUES (?, ?, ?, ?)")
        .bind(deployment_id)
        .bind(stream)
        .bind(message)
        .bind(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .execute(&state.db)
        .await;
    if let Err(e) = res {
        tracing::error!(error = %e, "failed to persist log line");
    }
}

/// Convenience for system-level messages about a deployment's lifecycle.
pub async fn system(state: &AppState, deployment_id: &str, message: &str) {
    tracing::info!(deployment = deployment_id, "{message}");
    append(state, deployment_id, "system", message).await;
}
