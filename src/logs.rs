//! Log pipeline: every line goes through one writer task that commits in
//! batches, then wakes the live tails. Subscribers read the committed rows back
//! by id, so a tail never drops, repeats or reorders lines, however slow it is.

use crate::models::LogRow;
use crate::state::AppState;
use dashmap::DashMap;
use sqlx::SqlitePool;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::sync::{mpsc, oneshot, watch};

/// Lines waiting for the writer. When full, apps block on their stdout pipe.
const QUEUE: usize = 8192;
/// Most lines committed in one transaction.
const BATCH: usize = 1024;
/// Longer lines are wrapped, so one line can't hold unbounded memory.
const MAX_LINE: usize = 8000;

enum Msg {
    Line(LogRow),
    Flush(oneshot::Sender<()>),
}

/// deployment_id -> id of its last committed line, for each deployment being tailed
type Tails = Arc<DashMap<String, watch::Sender<i64>>>;

pub struct LogHub {
    tx: mpsc::Sender<Msg>,
    tails: Tails,
}

impl LogHub {
    pub async fn start(db: SqlitePool) -> anyhow::Result<Self> {
        // The writer is the only one inserting logs, so it can hand out the ids.
        let last_id: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) FROM sqlite_sequence WHERE name = 'logs'")
            .fetch_one(&db)
            .await?;
        let (tx, rx) = mpsc::channel(QUEUE);
        let tails = Tails::default();
        tokio::spawn(write_loop(db, rx, tails.clone(), last_id));
        Ok(Self { tx, tails })
    }

    /// Wait until everything appended so far is committed.
    pub async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Msg::Flush(tx)).await.is_ok() {
            let _ = rx.await;
        }
    }

    pub fn tail(&self, deployment_id: &str) -> Tail {
        let rx = self
            .tails
            .entry(deployment_id.to_string())
            .or_insert_with(|| watch::channel(0).0)
            .subscribe();
        Tail { rx: Some(rx), deployment_id: deployment_id.to_string(), tails: self.tails.clone() }
    }
}

/// Wakes up whenever new lines have been committed for one deployment.
pub struct Tail {
    rx: Option<watch::Receiver<i64>>,
    deployment_id: String,
    tails: Tails,
}

impl Tail {
    pub async fn changed(&mut self) {
        if let Some(rx) = &mut self.rx {
            let _ = rx.changed().await;
        }
    }
}

impl Drop for Tail {
    fn drop(&mut self) {
        self.rx = None; // so the count below no longer includes this one
        self.tails.remove_if(&self.deployment_id, |_, tx| tx.receiver_count() == 0);
    }
}

async fn write_loop(db: SqlitePool, mut rx: mpsc::Receiver<Msg>, tails: Tails, mut last_id: i64) {
    let mut inbox = Vec::with_capacity(BATCH);
    while rx.recv_many(&mut inbox, BATCH).await > 0 {
        let mut rows = Vec::with_capacity(inbox.len());
        let mut flushes = Vec::new();
        for msg in inbox.drain(..) {
            match msg {
                Msg::Line(mut row) => {
                    last_id += 1;
                    row.id = last_id;
                    rows.push(row);
                }
                Msg::Flush(ack) => flushes.push(ack),
            }
        }

        if !rows.is_empty() {
            if let Err(e) = insert(&db, &rows).await {
                tracing::error!(error = %e, lines = rows.len(), "failed to persist log lines");
            }
            // Later rows overwrite earlier ones: one wake-up per batch is enough.
            for row in &rows {
                if let Some(tail) = tails.get(&row.deployment_id) {
                    tail.send_replace(row.id);
                }
            }
        }
        for ack in flushes {
            let _ = ack.send(());
        }
    }
}

/// Insert a batch in one statement. Lines of deployments deleted in the meantime
/// are skipped rather than failing the whole batch on the foreign key.
async fn insert(db: &SqlitePool, rows: &[LogRow]) -> anyhow::Result<()> {
    let batch: Vec<_> = rows.iter().map(|r| (r.id, &r.deployment_id, &r.stream, &r.message, &r.ts)).collect();
    sqlx::query(
        "INSERT INTO logs (id, deployment_id, stream, message, ts) \
         SELECT value ->> 0, value ->> 1, value ->> 2, value ->> 3, value ->> 4 FROM json_each(?) \
         WHERE EXISTS (SELECT 1 FROM deployments d WHERE d.id = value ->> 1)",
    )
    .bind(serde_json::to_string(&batch)?)
    .execute(db)
    .await?;
    Ok(())
}

/// Append a log line. Waits only when the writer is more than `QUEUE` lines behind.
pub async fn append(state: &AppState, deployment_id: &str, stream: &str, message: impl Into<String>) {
    let row = LogRow {
        id: 0, // assigned by the writer
        deployment_id: deployment_id.to_string(),
        stream: stream.to_string(),
        message: message.into(),
        ts: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    };
    let _ = state.logs.tx.send(Msg::Line(row)).await;
}

/// Convenience for system-level messages about a deployment's lifecycle.
pub async fn system(state: &AppState, deployment_id: &str, message: &str) {
    tracing::info!(deployment = deployment_id, "{message}");
    append(state, deployment_id, "system", message).await;
}

/// Copy a child's output into the log until EOF. Never stops early: invalid
/// UTF-8 is replaced and over-long lines are wrapped, because a reader that
/// quits would leave the app blocked or killed on its next write.
pub async fn capture(state: AppState, deployment_id: String, stream: &'static str, output: impl AsyncRead + Unpin) {
    let mut reader = BufReader::with_capacity(64 * 1024, output);
    let mut line: Vec<u8> = Vec::new();
    loop {
        let chunk = match reader.fill_buf().await {
            Ok(chunk) if !chunk.is_empty() => chunk,
            _ => break,
        };
        let room = MAX_LINE - line.len();
        let (take, complete) = match chunk.iter().take(room + 1).position(|&b| b == b'\n') {
            Some(newline) => (newline, true),
            None => (chunk.len().min(room), false),
        };
        line.extend_from_slice(&chunk[..take]);
        reader.consume(take + complete as usize);

        if complete {
            append(&state, &deployment_id, stream, to_message(&line)).await;
            line.clear();
        } else if line.len() == MAX_LINE {
            let rest = line.split_off(char_boundary(&line));
            append(&state, &deployment_id, stream, to_message(&line)).await;
            line = rest;
        }
    }
    if !line.is_empty() {
        append(&state, &deployment_id, stream, to_message(&line)).await;
    }
}

fn to_message(line: &[u8]) -> String {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    // SQLite would cut the text at a NUL.
    String::from_utf8_lossy(line).replace('\0', "\u{fffd}")
}

/// Last index at which `bytes` can be cut without splitting a UTF-8 character.
fn char_boundary(bytes: &[u8]) -> usize {
    let start = bytes.len().saturating_sub(4);
    (start..bytes.len())
        .rev()
        .find(|&i| bytes[i] & 0xC0 != 0x80) // first byte of the last character
        .filter(|&i| i > 0 && bytes[i] >= 0x80)
        .unwrap_or(bytes.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_between_characters() {
        assert_eq!(char_boundary(b"plain ascii"), 11);
        let text = "abc→"; // the arrow is three bytes
        assert_eq!(char_boundary(&text.as_bytes()[..5]), 3);
        assert_eq!(char_boundary(&[0x80; 8]), 8); // not UTF-8 at all: cut anywhere
    }

    #[test]
    fn cleans_messages() {
        assert_eq!(to_message(b"windows\r"), "windows");
        assert_eq!(to_message(b"bad \xff byte"), "bad \u{fffd} byte");
        assert_eq!(to_message(b"nul\0"), "nul\u{fffd}");
    }
}
