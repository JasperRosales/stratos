//! Platform-wide event bus: deployment status changes and metric samples,
//! pushed to the dashboard over Server-Sent Events.

use crate::models::MetricRow;
use crate::state::AppState;
use axum::extract::State;
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use futures::stream::{self, Stream};
use serde::Serialize;
use std::convert::Infallible;
use tokio::sync::broadcast::error::RecvError;

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Deployment { id: String, status: String },
    Metrics(MetricRow),
    /// The subscriber fell behind and missed events; refetch.
    Resync,
}

/// GET /api/events
pub async fn stream(State(state): State<AppState>) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>>> {
    let rx = state.events.subscribe();
    let shutdown = state.shutdown.clone();
    let events = stream::unfold((rx, shutdown), |(mut rx, shutdown)| async move {
        let event = tokio::select! {
            _ = shutdown.cancelled() => return None,
            ev = rx.recv() => match ev {
                Ok(ev) => ev,
                Err(RecvError::Lagged(_)) => Event::Resync,
                Err(RecvError::Closed) => return None,
            },
        };
        let sse = SseEvent::default().json_data(&event).expect("events serialize to JSON");
        Some((Ok(sse), (rx, shutdown)))
    });
    Sse::new(events).keep_alive(KeepAlive::default())
}
