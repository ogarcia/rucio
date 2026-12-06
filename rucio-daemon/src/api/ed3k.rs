//! ed3k HTTP endpoints.
//!
//! A minimal trigger for the ed3k network: start a download of a file by its
//! BLAKE3 root (= its ed3k file ID). The node dials its configured bootstrap peers
//! and streams the file from whichever serves it, verifying every block, then
//! places it in the download directory and indexes it as a share. Serving the
//! files this node already shares happens automatically in the ed3k accept loop.

use axum::extract::State;
use axum::http::StatusCode;
use axum::{Json, Router, routing};
use serde::{Deserialize, Serialize};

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

/// Request body for `POST /api/v1/ed3k/download`.
#[derive(Deserialize)]
pub struct StartDownloadRequest {
    /// The file's BLAKE3 root as 64 lowercase hex characters.
    pub root: String,
}

type ApiError = (StatusCode, Json<serde_json::Value>);

fn err(code: StatusCode, msg: &str) -> ApiError {
    (code, Json(serde_json::json!({ "error": msg })))
}

/// Parse a 64-hex-character BLAKE3 root into 32 bytes.
fn parse_root(hex: &str) -> Option<[u8; 32]> {
    let hex = hex.trim();
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

/// Start an ed3k download. Returns `202 Accepted`; the transfer runs in the
/// background and the finished file appears in the shared files.
pub async fn start_download(
    State(state): State<AppState>,
    Json(req): Json<StartDownloadRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let handle = state
        .ed3k
        .clone()
        .ok_or_else(|| err(StatusCode::SERVICE_UNAVAILABLE, "ed3k is not enabled"))?;

    let bytes = parse_root(&req.root)
        .ok_or_else(|| err(StatusCode::BAD_REQUEST, "root must be 64 hex characters"))?;
    let root = blake3::Hash::from_bytes(bytes);

    let config = state.config.clone();
    let db = state.db.clone();
    tokio::spawn(async move {
        match crate::ed3k::download_and_finalize(&handle, &config, &db, root).await {
            Ok((path, _)) => {
                tracing::info!(path = %path.display(), "ed3k download finished");
            }
            Err(e) => tracing::warn!(root = %root.to_hex(), error = %e, "ed3k download failed"),
        }
    });

    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "status": "started", "root": req.root })),
    ))
}

/// The ed3k routes, merged into the v1 API when the feature is on.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/ed3k/status", routing::get(status))
        .route("/ed3k/download", routing::post(start_download))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_root_accepts_64_hex_only() {
        assert!(parse_root(&"ab".repeat(32)).is_some());
        assert!(parse_root("short").is_none());
        assert!(parse_root(&"zz".repeat(32)).is_none());
    }
}
