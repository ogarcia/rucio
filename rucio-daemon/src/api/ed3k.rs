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
use serde::Deserialize;

use super::AppState;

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
    Router::new().route("/ed3k/download", routing::post(start_download))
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
