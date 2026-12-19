//! Recovery of legacy HTTP sessions. Only the initialize parameters survive
//! an idle worker; no messages, HTTP headers or repository data are replayed.
use crate::daemon_core::config::SessionSettings;
use crate::mcp::update_notice::UpdateNotices;
use crate::serve_dedup::SessionDedup;
use axum::{
    extract::{Request, State},
    http::{Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use hashlink::LinkedHashMap;
use http_body_util::BodyExt;
use rmcp::transport::streamable_http_server::session::{
    SessionState, SessionStore, SessionStoreError,
};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::time::Instant;

const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_HANDSHAKE: usize = 64 * 1024;

struct Saved {
    init: Box<[u8]>,
    last_used: Instant,
    dispatch: Arc<Dispatch>,
}

#[derive(Default)]
struct Dispatch {
    admission: tokio::sync::Mutex<()>,
    replies: Arc<tokio::sync::RwLock<()>>,
}

#[derive(Default)]
struct Records {
    entries: LinkedHashMap<String, Saved>,
    bytes: usize,
    loads: u64,
    expired: u64,
    evicted: u64,
    oversized: u64,
}

pub(crate) struct Recovery {
    records: Mutex<Records>,
    retention: Duration,
    max_saved: usize,
    dedup: Arc<SessionDedup>,
    // Restored sessions keep their reminder history; it is dropped together
    // with the saved handshake (DELETE, expiry or eviction).
    notices: Arc<UpdateNotices>,
}

impl Recovery {
    pub fn new(
        cfg: SessionSettings,
        dedup: Arc<SessionDedup>,
        notices: Arc<UpdateNotices>,
    ) -> anyhow::Result<Arc<Self>> {
        anyhow::ensure!(
            cfg.idle_sec > 0 && cfg.retention_sec >= cfg.idle_sec && cfg.cleanup_sec > 0 && cfg.max_saved > 0,
            "[mcp.sessions] requires positive idle_sec, cleanup_sec and max_saved, and retention_sec >= idle_sec"
        );
        dedup.manage_http_sessions();
        Ok(Arc::new(Self {
            records: Mutex::default(),
            retention: Duration::from_secs(cfg.retention_sec.into()),
            max_saved: cfg.max_saved,
            dedup,
            notices,
        }))
    }

    fn lock(&self) -> MutexGuard<'_, Records> {
        self.records.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn stats(&self) -> serde_json::Value {
        let r = self.lock();
        serde_json::json!({
            "saved": r.entries.len(), "bytes": r.bytes, "loads": r.loads,
            "expired": r.expired, "evicted": r.evicted, "oversized": r.oversized,
        })
    }

    fn discard(&self, r: &mut Records, id: &str) {
        if let Some(entry) = r.entries.remove(id) {
            r.bytes -= entry.init.len();
            self.dedup.forget(id);
            self.notices.forget(id);
        }
    }

    fn prune(&self, r: &mut Records, now: Instant) {
        while let Some((id, entry)) = r.entries.front() {
            if now.duration_since(entry.last_used) < self.retention {
                break;
            }
            let id = id.clone();
            self.discard(r, &id);
            r.expired += 1;
        }
    }

    pub fn start_cleanup(self: &Arc<Self>, seconds: u32) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(seconds.into())).await;
                let Some(store) = weak.upgrade() else { break };
                let mut records = store.lock();
                store.prune(&mut records, Instant::now());
            }
        });
    }

    fn touch(&self, id: &str) {
        let mut r = self.lock();
        if let Some(entry) = r.entries.to_back(id) {
            entry.last_used = Instant::now();
        }
    }
}

#[async_trait::async_trait]
impl SessionStore for Recovery {
    async fn store(&self, id: &str, state: &SessionState) -> Result<(), SessionStoreError> {
        let init = serde_json::to_vec(state)?.into_boxed_slice();
        let mut r = self.lock();
        let now = Instant::now();
        self.prune(&mut r, now);
        self.discard(&mut r, id);
        if init.len() > MAX_HANDSHAKE {
            // The live worker remains usable. Do not retain oversized client metadata.
            r.oversized += 1;
            return Ok(());
        }
        while r.entries.len() >= self.max_saved || r.bytes + init.len() > MAX_BYTES {
            let Some((key, old)) = r.entries.pop_front() else {
                break;
            };
            r.bytes -= old.init.len();
            r.evicted += 1;
            self.dedup.forget(&key);
            self.notices.forget(&key);
        }
        r.bytes += init.len();
        self.dedup.register(id);
        r.entries.insert(
            id.to_owned(),
            Saved {
                init,
                last_used: now,
                dispatch: Arc::default(),
            },
        );
        Ok(())
    }

    async fn load(&self, id: &str) -> Result<Option<SessionState>, SessionStoreError> {
        let mut r = self.lock();
        self.prune(&mut r, Instant::now());
        let Some(entry) = r.entries.get(id) else {
            return Ok(None);
        };
        let state = serde_json::from_slice(&entry.init)?;
        r.loads += 1;
        Ok(Some(state))
    }

    async fn delete(&self, id: &str) -> Result<(), SessionStoreError> {
        self.discard(&mut self.lock(), id);
        Ok(())
    }
}

/// SessionStore is called on creation, restoration and DELETE only. Ordinary
/// traffic (including ping) must also extend the retention window.
pub(crate) async fn track(
    State(store): State<Arc<Recovery>>,
    request: Request,
    next: Next,
) -> Response {
    // Stateless protocol versions must not refresh another session even
    // when an intermediary has left a stale ID on the request.
    if request
        .headers()
        .get("mcp-protocol-version")
        .is_some_and(|v| v.as_bytes() >= &b"2026-07-28"[..])
    {
        return next.run(request).await;
    }
    let Some(id) = request
        .headers()
        .get("mcp-session-id")
        .and_then(|h| h.to_str().ok())
        .map(str::to_owned)
    else {
        return next.run(request).await;
    };
    let method = request.method().clone();
    let gate = store.lock().entries.get(&id).map(|s| s.dispatch.clone());
    let _admission = match &gate {
        Some(g) => Some(g.admission.lock().await),
        None => None,
    };
    if method == Method::DELETE {
        if let Some(gate) = &gate {
            // An accepted POST can still be sending its SSE reply. Give it
            // time to drain, but never let a stalled reader pin DELETE forever.
            if tokio::time::timeout(Duration::from_secs(2), gate.replies.write())
                .await
                .is_err()
            {
                tracing::warn!("MCP session closed with outstanding replies after drain timeout");
            }
        }
        return next.run(request).await;
    }
    let response = next.run(request).await;
    if response.status().is_success() {
        store.touch(&id);
        // Keep a read lease for this response only. Other POSTs can stream
        // concurrently. A standalone GET stream never holds up a DELETE.
        if method == Method::POST && response.status() == StatusCode::OK {
            if let Some(gate) = &gate {
                let lease = gate.replies.clone().read_owned().await;
                return response.map(|body| {
                    axum::body::Body::new(body.map_frame(move |frame| {
                        let _ = &lease;
                        frame
                    }))
                });
            }
        }
    } else if response.status() == StatusCode::NOT_FOUND {
        return (
            StatusCode::NOT_FOUND,
            "Not Found: Session not found. Send initialize without Mcp-Session-Id, then retry.",
        )
            .into_response();
    }
    response
}

#[cfg(test)]
mod tests;
