//! ed3k HTTP endpoints.
//!
//! A read-only status probe for the ed3k node: whether it is running, its ID, the
//! port it listens on and its live transfer activity. Downloads are not triggered
//! here — a file added by its BLAKE3 root is pulled by the multi-network download
//! coordinator, which fetches ed3k blocks alongside Rucio slices into the same
//! `.part`. Serving the files this node already shares happens automatically in
//! the ed3k accept loop.

use axum::extract::State;
use axum::{Json, Router, routing};
use serde::Serialize;

use super::AppState;

/// Response body for `GET /api/v1/ed3k/status`.
#[derive(Serialize)]
pub struct Ed3kStatus {
    /// Whether the ed3k node is running (the `ed3k` feature is compiled in and
    /// enabled at runtime). When false, the other fields are empty.
    pub enabled: bool,
    /// This node's 32-hex-character ed3k node ID, when running.
    pub node_id: Option<String>,
    /// The ed3k UDP port this node listens on, when running.
    pub port: Option<u16>,
    /// How many bootstrap peers are configured to dial for downloads.
    pub bootstrap_peers: usize,
    /// In-flight ed3k downloads right now.
    pub active_downloads: usize,
    /// Peers currently downloading from us over ed3k.
    pub active_uploads: usize,
}

/// ed3k node status: whether the node is running, its ID, listening port and
/// live transfer activity.
pub async fn status(State(state): State<AppState>) -> Json<Ed3kStatus> {
    let resp = match state.ed3k.as_ref() {
        Some(handle) => Ed3kStatus {
            enabled: true,
            node_id: Some(hex::encode(handle.node_id())),
            port: Some(state.config.ed3k.port),
            bootstrap_peers: handle.bootstrap_count(),
            active_downloads: handle.active_downloads(),
            active_uploads: handle.active_uploads(),
        },
        None => Ed3kStatus {
            enabled: false,
            node_id: None,
            port: None,
            bootstrap_peers: 0,
            active_downloads: 0,
            active_uploads: 0,
        },
    };
    Json(resp)
}

/// The ed3k routes, merged into the v1 API when the feature is on.
pub fn router() -> Router<AppState> {
    Router::new().route("/ed3k/status", routing::get(status))
}
