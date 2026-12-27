use crate::state::AppState;
use std::collections::HashSet;
use std::net::TcpListener;
use std::sync::{Arc, Mutex, PoisonError};

/// A port reserved for one deployment; free again when dropped.
pub struct Lease {
    pub port: u16,
    leased: Arc<Mutex<HashSet<u16>>>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.leased.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.port);
    }
}

/// Reserve a free port for a deployed app: scan upward from the base port,
/// skipping ports leased to other deployments and ports that fail a bind probe.
/// The reservation is made under the lock, so concurrent deploys can't collide.
pub fn lease(state: &AppState) -> anyhow::Result<Lease> {
    let base = state.cfg.public_port();
    let last = base.saturating_add(999);
    let mut leased = state.ports.lock().unwrap_or_else(PoisonError::into_inner);
    let port = (base..=last)
        .find(|p| !leased.contains(p) && TcpListener::bind(("127.0.0.1", *p)).is_ok())
        .ok_or_else(|| anyhow::anyhow!("no free ports available in range {base}..{last}"))?;
    leased.insert(port);
    Ok(Lease { port, leased: state.ports.clone() })
}
